//! A conversation in parts, from its log: each turn has what you sent, what
//! the agent thought, its tool calls and its answer. A part opens on what it
//! holds, and so does each of the tool calls in one.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use event_log::{BlobStore, Content, JsonlStore, LocalBlobStore, LogStore};
use serde_json::Value;
use tui::buffer::{look, spans};
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::Rect;
use tui::ratatui::style::{Modifier, Style as Look};
use tui::ratatui::text::{Line, Span};
use tui::{Print, Printed, Style};
use types::{
    BlobRef, Body, CallId, CallState, ConversationId, ConversationState, EndReason, Event,
    Timestamp, Vote,
};
use unicode_width::UnicodeWidthStr;

use crate::control_cli::{count, day, short};
use crate::list_cli::words;
use crate::markdown::{Markdown, Piece};
use crate::overview::Talk;
use crate::run_cli::{clean, cut, home_short, summary, took};

/// What a call opens on of a text, at most.
const LINES: usize = 40;
const LINE_CHARS: usize = 400;

/// Calls that took less than this don't say how long.
const QUICK_MS: u64 = 1000;

/// How far the wheel goes, and a key in a part longer than the screen.
const FAR: usize = 3;

/// What is said of a call you denied.
const DENIED: &str = "you denied it";

/// What is said of a turn that failed, before why.
const FAILED: &str = "The turn failed: ";

/// The colour of the answer.
const ANSWER: Style = Style::Rgb(97, 175, 239);

/// Where a part is, by turn and place in it, and which of its calls, if it
/// is one of them.
type At = (usize, usize, Option<usize>);

pub struct Story {
    /// What it says of the whole.
    head: Vec<Vec<(Style, String)>>,
    turns: Vec<Turn>,
    open: HashSet<At>,
    /// What the keys act on.
    chosen: At,
    /// The first row shown.
    top: usize,
    /// The chosen part must be in sight at the next drawing.
    follow: bool,
    /// As last drawn: where, and what each row is of, with whether a click
    /// on it opens that.
    area: Rect,
    rows: Vec<Option<(At, bool)>>,
    text: Vec<Line<'static>>,
}

struct Turn {
    title: String,
    took: Duration,
    parts: Vec<Part>,
}

struct Part {
    kind: Kind,
    /// Text, as Markdown if the model wrote it.
    text: String,
    calls: Vec<Shown>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    User,
    /// What the model reasoned, and what it said before it called tools.
    Reflection,
    Calls,
    Answer,
    /// Why a turn ended early.
    Ended(Style),
}

impl Kind {
    fn name(self) -> (Style, &'static str) {
        match self {
            Kind::User => (Style::You, "User"),
            Kind::Reflection => (Style::Ask, "Reflection"),
            Kind::Calls => (Style::Code, "Tool calls"),
            Kind::Answer => (ANSWER, "Answer"),
            Kind::Ended(style) => (style, "Ended"),
        }
    }
}

/// A tool call, as it is shown.
struct Shown {
    /// The tool, and for a file its operation; then all of the line.
    tool: String,
    line: String,
    /// How it went, in a mark and in words.
    mark: (Style, &'static str),
    note: Option<(Style, String)>,
    /// What it opens on: a name and a text, a row each.
    rows: Vec<(String, String, Style)>,
}

/// A row, and what it is of.
type Drawn = (Line<'static>, Option<(At, bool)>);

/// One tool call, as its events have it.
#[derive(Default)]
struct Call {
    tool: String,
    args: String,
    /// Each policy's vote that said something, with who cast it.
    votes: Vec<(String, String)>,
    /// Whether it asked you, and what came of it.
    asked: bool,
    answer: Option<&'static str>,
    state: Option<CallState>,
    reason: Option<String>,
    output: Option<String>,
    began: Option<Timestamp>,
    ended: Option<Timestamp>,
}

impl Story {
    /// Reads the log of `t`.
    pub fn read(store: &Path, t: &Talk) -> Result<Story, String> {
        let log = JsonlStore::new(store);
        let blobs = LocalBlobStore::new(store);
        let id = ConversationId(t.id.clone());
        let events = log.read(&id, 1, u32::MAX).map_err(|e| e.to_string())?;
        let text = |blob: &BlobRef| match blobs.get(&blob.blob) {
            Ok(Content::Present(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
            Ok(Content::Redacted { reason }) => format!("[redacted: {reason}]"),
            Ok(Content::Missing) => "[missing]".into(),
            Err(e) => format!("[can't be read: {e}]"),
        };
        Ok(Story::tell(t, &events, &text))
    }

    /// Tells `events`, whose blobs hold what `text` says.
    fn tell(t: &Talk, events: &[Event], text: &dyn Fn(&BlobRef) -> String) -> Story {
        let workspace = t.workspace.as_deref().unwrap_or("");
        let calls = calls(events, text);
        // A turn goes on to its end, and what comes after is of the next.
        let turns: Vec<Turn> = events
            .split_inclusive(|e| matches!(e.body, Body::TurnEnded(_)))
            .filter(|turn| turn.iter().any(|e| tells(&e.body)))
            .enumerate()
            .map(|(k, events)| turn(k + 1, events, &calls, workspace, text))
            .collect();
        Story {
            head: summed(t, events, &calls, &turns),
            turns,
            open: HashSet::new(),
            chosen: (0, 0, None),
            top: 0,
            follow: false,
            area: Rect::ZERO,
            rows: Vec::new(),
            text: Vec::new(),
        }
    }

    /// All its rows, as last drawn.
    pub fn text(&self) -> &[Line<'static>] {
        &self.text
    }

    /// Everything that can be chosen now, from the first.
    fn all(&self) -> Vec<At> {
        let mut all = Vec::new();
        for (n, turn) in self.turns.iter().enumerate() {
            for (k, part) in turn.parts.iter().enumerate() {
                all.push((n, k, None));
                if self.open.contains(&(n, k, None)) {
                    all.extend((0..part.calls.len()).map(|c| (n, k, Some(c))));
                }
            }
        }
        all
    }

    /// Opens what is chosen, or closes it.
    pub fn toggle(&mut self) {
        if !self.open.remove(&self.chosen) && self.all().contains(&self.chosen) {
            self.open.insert(self.chosen);
        }
        self.follow = true;
    }

    /// Opens everything, or closes it if everything is open.
    pub fn toggle_all(&mut self) {
        let mut all = HashSet::new();
        for (n, turn) in self.turns.iter().enumerate() {
            for (k, part) in turn.parts.iter().enumerate() {
                all.insert((n, k, None));
                all.extend((0..part.calls.len()).map(|c| (n, k, Some(c))));
            }
        }
        if self.open == all {
            self.open.clear();
            self.chosen.2 = None;
        } else {
            self.open = all;
        }
        self.follow = true;
    }

    /// Chooses the part after the chosen one, or the one before. In one
    /// that goes on past the screen, scrolls there first.
    pub fn step(&mut self, down: bool) {
        let of = |r: &Option<(At, bool)>| r.is_some_and(|(at, _)| at == self.chosen);
        let first = self.rows.iter().position(of).unwrap_or(0);
        let last = self.rows.iter().rposition(of).unwrap_or(0);
        let end = self.top.saturating_add(self.area.height.into());
        if down && last >= end && first < end {
            return self.scroll(|top| top.saturating_add(FAR.min(last + 1 - end)));
        }
        if !down && first < self.top && last >= self.top {
            return self.scroll(|top| top - FAR.min(top - first));
        }
        let all = self.all();
        let k = all.iter().position(|&at| at == self.chosen).unwrap_or(0);
        let to = if down { k + 1 } else { k.saturating_sub(1) };
        match all.get(to) {
            Some(&at) if to != k => {
                self.chosen = at;
                self.follow = true;
            }
            // Past the first and the last there may be more to see.
            _ => self.scroll(|top| if down { top.saturating_add(FAR) } else { 0 }),
        }
    }

    /// Goes to the next turn, or the start of this one or the one before.
    pub fn turn(&mut self, next: bool) {
        let (n, k, call) = self.chosen;
        let to = match next {
            true => n + 1,
            false if k > 0 || call.is_some() => n,
            false => n.saturating_sub(1),
        };
        if to < self.turns.len() {
            self.chosen = (to, 0, None);
            let at = |r: &Option<(At, bool)>| r.is_some_and(|(at, _)| at.0 == to);
            // Its title is just above, with an empty row.
            if let Some(row) = self.rows.iter().position(at) {
                self.top = row.saturating_sub(1);
            }
        }
    }

    pub fn ends(&mut self, last: bool) {
        let all = self.all();
        if let Some(&at) = if last { all.last() } else { all.first() } {
            self.chosen = at;
        }
        self.top = if last { usize::MAX } else { 0 };
    }

    /// Moves what is shown. `draw` holds it to the end.
    pub fn scroll(&mut self, to: impl Fn(usize) -> usize) {
        self.top = to(self.top);
        self.follow = false;
    }

    pub fn wheel(&mut self, down: bool) {
        self.scroll(|top| match down {
            true => top.saturating_add(FAR),
            false => top.saturating_sub(FAR),
        });
    }

    pub fn page(&mut self, down: bool) {
        let page = usize::from(self.area.height).saturating_sub(2).max(1);
        self.scroll(|top| match down {
            true => top.saturating_add(page),
            false => top.saturating_sub(page),
        });
    }

    /// A click on the screen's row `y`: chooses the part there, and on its
    /// line opens or closes it.
    pub fn click(&mut self, y: u16) {
        let Some(row) = y.checked_sub(self.area.y) else {
            return;
        };
        if row >= self.area.height {
            return;
        }
        if let Some(&Some((at, opens))) = self.rows.get(self.top.saturating_add(row.into())) {
            self.chosen = at;
            if opens {
                self.toggle();
            }
        }
    }

    /// How many rows it has, and the first that is shown: for a scrollbar.
    pub fn place(&self) -> (usize, usize) {
        (self.rows.len(), self.top)
    }

    /// Draws it in `area`, with what is chosen marked if the keys go to it.
    pub fn draw(&mut self, area: Rect, buffer: &mut Buffer, active: bool) {
        let drawn = self.lines(usize::from(area.width), active);
        self.area = area;
        (self.text, self.rows) = drawn.into_iter().unzip();
        let height = usize::from(area.height);
        if std::mem::take(&mut self.follow) {
            let of = |r: &Option<(At, bool)>| r.is_some_and(|(at, _)| at == self.chosen);
            let first = self.rows.iter().position(of).unwrap_or(0);
            let last = self.rows.iter().rposition(of).unwrap_or(0);
            // As much of it as fits, and always its line.
            self.top = self.top.max((last + 1).saturating_sub(height)).min(first);
        }
        self.top = self.top.min(self.text.len().saturating_sub(height));
        let shown = self.text.iter().skip(self.top).take(height);
        for (line, y) in shown.zip(area.y..) {
            buffer.set_line(area.x, y, line, area.width);
        }
    }

    /// All of it on `width` columns.
    fn lines(&self, width: usize, active: bool) -> Vec<Drawn> {
        let mut out: Vec<Drawn> = Vec::new();
        for spans in &self.head {
            let spans = [vec![(Style::Plain, " ".into())], spans.clone()].concat();
            out.push((fit(&spans, width), None));
        }
        for (n, turn) in self.turns.iter().enumerate() {
            let rule = "─".repeat(width.saturating_sub(turn.title.width() + 5));
            let title = vec![
                (Style::Border, " ── ".to_string()),
                (Style::Bold, turn.title.clone()),
                (Style::Border, format!(" {rule}")),
            ];
            out.push((Line::default(), None));
            out.push((fit(&title, width), None));
            for (k, part) in turn.parts.iter().enumerate() {
                self.part((n, k, None), part, width, active, &mut out);
            }
        }
        out
    }

    /// A part: a line if it is closed, and a box if it is open.
    fn part(&self, at: At, part: &Part, width: usize, active: bool, out: &mut Vec<Drawn>) {
        let (style, name) = part.kind.name();
        let chosen = active && self.chosen == at;
        let bold = look(style).add_modifier(Modifier::BOLD);
        let n = part.calls.len();
        let name = match n {
            0 => name.to_string(),
            _ => format!("{name} · {n}"),
        };
        if !self.open.contains(&at) {
            let mut line = vec![
                Span::styled(if chosen { "▌" } else { " " }, bold),
                Span::styled(format!("▸ {name}  "), bold),
            ];
            let used: usize = line.iter().map(Span::width).sum();
            let room = width.saturating_sub(used + 1);
            line.extend(fit(&part.preview(), room).spans);
            out.push((Line::from(line), Some((at, true))));
            return;
        }
        // The chosen box is drawn with thick lines.
        let [tl, tr, bl, br, h, v] = match chosen {
            true => ["┏", "┓", "┗", "┛", "━", "┃"],
            false => ["╭", "╮", "╰", "╯", "─", "│"],
        };
        let edge = look(style);
        let inner = width.saturating_sub(2);
        let title = format!(" ▾ {name} ");
        let rest = inner.saturating_sub(title.width() + 1);
        out.push((
            Line::from(vec![
                Span::styled(format!("{tl}{h}"), edge),
                Span::styled(title, bold),
                Span::styled(format!("{}{tr}", h.repeat(rest)), edge),
            ]),
            Some((at, true)),
        ));
        let mut boxed = |mut spans: Vec<Span<'static>>, of| {
            let used: usize = spans.iter().map(Span::width).sum();
            spans.insert(0, Span::styled(v, edge));
            spans.push(Span::raw(" ".repeat(inner.saturating_sub(used))));
            spans.push(Span::styled(v, edge));
            out.push((Line::from(spans), of));
        };
        for spans in text_rows(part, inner) {
            boxed(spans, Some((at, false)));
        }
        for (c, call) in part.calls.iter().enumerate() {
            let at = (at.0, at.1, Some(c));
            let open = self.open.contains(&at);
            let chosen = active && self.chosen == at;
            for (k, spans) in call.head(open, chosen, inner).into_iter().enumerate() {
                boxed(spans, Some((at, k == 0)));
            }
            if open {
                for spans in call.details(inner) {
                    boxed(spans, Some((at, false)));
                }
            }
        }
        let line = format!("{bl}{}{br}", h.repeat(inner));
        // The bottom of the tool calls is of none of them.
        let of = part.calls.is_empty().then_some((at, false));
        out.push((Line::styled(line, edge), of));
    }
}

impl Part {
    fn new(kind: Kind, text: String) -> Part {
        Part {
            kind,
            text,
            calls: Vec::new(),
        }
    }

    /// What its line says of it when it is closed.
    fn preview(&self) -> Vec<(Style, String)> {
        if self.calls.is_empty() {
            // Its first line with a word in it, without the marks of Markdown.
            let rows = text_rows(self, usize::from(u16::MAX)).into_iter();
            let mut lines = rows
                .map(|row| row.iter().map(|s| s.content.as_ref()).collect::<String>())
                .filter(|l| l.contains(char::is_alphanumeric));
            let first = lines.next().unwrap_or_default().trim().to_string();
            let more = if lines.next().is_some() { " …" } else { "" };
            return vec![(Style::Dim, first + more)];
        }
        let names: Vec<String> = self.calls.iter().map(|c| c.tool.clone()).collect();
        let mut out = vec![(Style::Dim, tools(&names))];
        let bad = self.calls.iter().filter(|c| c.mark.0 == Style::Error);
        match bad.count() {
            0 => {}
            n => out.insert(0, (Style::Error, format!("✗ {n}  "))),
        }
        out
    }
}

impl Call {
    /// The tool, and for a file its operation.
    fn name(&self, workspace: &str) -> String {
        let words = if self.tool == "fs" { 2 } else { 1 };
        let line = head(self, workspace);
        line.split(' ').take(words).collect::<Vec<_>>().join(" ")
    }
}

impl Shown {
    fn new(call: &Call, workspace: &str) -> Shown {
        let line = head(call, workspace);
        let tool = call.name(workspace);
        let (mark, mut note) = went(call);
        if let (Some(began), Some(ended)) = (call.began, call.ended) {
            let time = between(began, ended);
            if time >= Duration::from_millis(QUICK_MS) {
                let took = took(time);
                note = Some(match note {
                    Some((style, note)) => (style, format!("{note} · {took}")),
                    None => (Style::Dim, took),
                });
            }
        }
        Shown {
            tool,
            line,
            mark,
            note,
            rows: details(call),
        }
    }

    /// Its line, with how it went at the right, or under it when that is
    /// too long.
    fn head(&self, open: bool, chosen: bool, width: usize) -> Vec<Vec<Span<'static>>> {
        let strong = |look: Look| match chosen {
            true => look.add_modifier(Modifier::BOLD),
            false => look,
        };
        let mut spans = vec![
            Span::styled(if chosen { "▌" } else { " " }, look(Style::Code)),
            Span::styled(if open { "▾ " } else { "▸ " }, look(Style::Dim)),
            Span::styled(format!("{} ", self.mark.1), look(self.mark.0)),
        ];
        let used: usize = spans.iter().map(Span::width).sum();
        let (style, note) = self.note.clone().unwrap_or((Style::Dim, String::new()));
        let beside = note.width() * 2 < width;
        let taken = if beside { note.width() + 2 } else { 0 };
        let room = width.saturating_sub(used + taken + 1);
        let rest = self.line.strip_prefix(&self.tool).unwrap_or("");
        let text = [
            (Style::Code, self.tool.clone()),
            (Style::Plain, rest.to_string()),
        ];
        let line = fit(&text, room);
        let gap = width.saturating_sub(used + line.width() + note.width() + 1);
        spans.extend(
            line.spans
                .into_iter()
                .map(|s| Span::styled(s.content, strong(s.style))),
        );
        let note = Span::styled(note, look(style));
        if beside {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(note);
            return vec![spans];
        }
        let mut out = vec![spans];
        out.extend(set_in(5, (style, &note.content), width));
        out
    }

    /// What it opens on, on `width` columns.
    fn details(&self, width: usize) -> Vec<Vec<Span<'static>>> {
        let names = self.rows.iter().map(|r| r.0.width()).max().unwrap_or(0);
        let mut out = Printed::default();
        for (name, text, style) in &self.rows {
            out.lead(Style::Dim, &format!("    {name:<names$}  "));
            out.print(*style, &format!("{text}\n"));
        }
        let mut rows: Vec<Vec<Span>> = out.rows(width).iter().map(spans).collect();
        rows.push(Vec::new());
        rows
    }
}

/// `text` in rows on `width` columns, `far` columns in.
fn set_in(far: usize, (style, text): (Style, &str), width: usize) -> Vec<Vec<Span<'static>>> {
    let mut out = Printed::default();
    out.lead(Style::Plain, &" ".repeat(far.saturating_sub(1)));
    out.print(style, &format!("{text}\n"));
    out.rows(width).iter().map(spans).collect()
}

/// `spans` on one line, cut where `width` ends.
fn fit(text: &[(Style, String)], width: usize) -> Line<'static> {
    Line::from(spans(&tui::draw::one_row(&text.to_vec(), width)))
}

/// The text of a part, on `width` columns.
fn text_rows(part: &Part, width: usize) -> Vec<Vec<Span<'static>>> {
    let mut out = Printed::default();
    match part.kind {
        Kind::Calls => return Vec::new(),
        Kind::Reflection | Kind::Answer => say(&mut out, &part.text),
        Kind::User => out.print(Style::Plain, &format!("{}\n", part.text)),
        Kind::Ended(style) => out.print(style, &format!("{}\n", part.text)),
    }
    out.rows(width).iter().map(spans).collect()
}

/// What there is to know of the whole at a glance: how it ended, when, and
/// a row for each thing there is something to say of.
fn summed(
    t: &Talk,
    events: &[Event],
    calls: &HashMap<&CallId, Call>,
    turns: &[Turn],
) -> Vec<Vec<(Style, String)>> {
    let workspace = t.workspace.as_deref().unwrap_or("");
    let last = events.iter().rev().find_map(|e| match &e.body {
        Body::TurnEnded(t) => Some(t.reason),
        _ => None,
    });
    let state = match (&t.state, last) {
        (ConversationState::Running { .. }, _)
        | (ConversationState::AwaitingAnswer | ConversationState::Recovering, _) => {
            (Style::Ask, capital(&words(&t.state)))
        }
        (_, None) if turns.is_empty() => (Style::Dim, "Nothing sent".into()),
        (_, None) => (Style::Dim, "Not ended".into()),
        (_, Some(EndReason::Completed)) => (Style::Math, "Completed".into()),
        (_, Some(EndReason::StoppedByYou)) => (Style::Ask, "Stopped by you".into()),
        (_, Some(EndReason::BudgetExhausted)) => (Style::Error, "Out of budget".into()),
        (_, Some(EndReason::Failed)) => {
            let why = turns.last().and_then(|t| t.parts.last());
            let why = why.and_then(|p| p.text.strip_prefix(FAILED)?.lines().next());
            (Style::Error, format!("Failed: {}", why.unwrap_or("-")))
        }
    };
    let when = events.first().map_or(t.last, |e| e.ts);
    let mut about = vec![String::new(), day(when)];
    if !turns.is_empty() {
        about.push(count(turns.len(), "turn"));
        about.push(took(turns.iter().map(|t| t.took).sum()));
    }
    let about = (Style::Dim, about.join(" · "));
    let mut out = vec![vec![state, about], Vec::new()];
    let mut row = |name: &str, what: Vec<(Style, String)>| {
        let mut row = vec![(Style::Dim, format!("{name:<11}"))];
        row.extend(what);
        out.push(row);
    };
    let plain = |text: String| vec![(Style::Plain, text)];
    if !workspace.is_empty() {
        row("Folder", plain(clean(&home_short(workspace))));
    }

    let mut agent: Vec<String> = Vec::new();
    let (mut read, mut wrote) = (0, 0);
    for e in events {
        if let Body::ModelResponse(r) = &e.body {
            let model = clean(&r.model);
            if !agent.contains(&model) {
                agent.push(model);
            }
            read += r.tokens.input;
            wrote += r.tokens.output;
        }
    }
    if !t.versions.is_empty() {
        let ran: Vec<String> = t.versions.iter().map(short).collect();
        agent.push(format!("version {}", ran.join(", ")));
    }
    if !agent.is_empty() {
        row("Agent", plain(agent.join(" · ")));
    }

    // The tool calls, in the order they came.
    let ran: Vec<&Call> = events
        .iter()
        .filter(|e| matches!(e.body, Body::CallProposed(_)))
        .filter_map(|e| calls.get(e.call.as_ref()?))
        .filter(|c| c.tool != agent_loop::MODEL_TOOL)
        .collect();
    if !ran.is_empty() {
        let names: Vec<String> = ran.iter().map(|c| c.name(workspace)).collect();
        let mut what = plain(count(ran.len(), "call"));
        // What you denied is in the row of what you were asked.
        let bad = ran.iter().filter(|c| went(c).0.0 == Style::Error);
        let bad: Vec<_> = bad.filter(|c| c.answer != Some(DENIED)).collect();
        let refused = bad.iter().filter(|c| c.state == Some(CallState::Refused));
        let refused = refused.count();
        for (n, how) in [(bad.len() - refused, "failed"), (refused, "refused")] {
            if n > 0 {
                what.push((Style::Error, format!(" · {n} {how}")));
            }
        }
        what.push((Style::Dim, format!(" · {}", tools(&names))));
        row("Tools", what);
    }
    let answers: Vec<String> = [(t.allowed, "allowed"), (t.denied, "denied")]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, how)| format!("{n} {how}"))
        .collect();
    if !answers.is_empty() {
        row("Approvals", plain(answers.join(", ")));
    }
    let mut edited: Vec<String> = Vec::new();
    for call in ran.iter().filter(|c| c.state == Some(CallState::Done)) {
        let args: Value = serde_json::from_str(&call.args).unwrap_or(Value::Null);
        if let ("fs", Some("edit_file" | "write_file"), Some(path)) = (
            call.tool.as_str(),
            args["op"].as_str(),
            args["path"].as_str(),
        ) {
            let path = clean(path.strip_prefix(&format!("{workspace}/")).unwrap_or(path));
            if !edited.contains(&path) {
                edited.push(path);
            }
        }
    }
    if !edited.is_empty() {
        let mut what = plain(count(edited.len(), "file"));
        what.push((Style::Dim, format!(" · {}", edited.join(", "))));
        row("Edited", what);
    }
    if read + wrote > 0 {
        let what = format!("{} in, {} out", thousands(read), thousands(wrote));
        row("Tokens", plain(what));
    }
    let resume = format!("eft run --resume {}", clean(&t.id));
    row("Resume", vec![(Style::Code, resume)]);
    out
}

/// `text` with a capital first.
fn capital(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    first.unwrap_or_default() + chars.as_str()
}

/// Each of `names` once, in the order they first came, with how often.
fn tools(names: &[String]) -> String {
    let mut seen: Vec<(&str, usize)> = Vec::new();
    for name in names {
        match seen.iter_mut().find(|(tool, _)| tool == name) {
            Some((_, n)) => *n += 1,
            None => seen.push((name, 1)),
        }
    }
    let tool = |(tool, n): &(&str, usize)| match n {
        1 => tool.to_string(),
        n => format!("{tool} ×{n}"),
    };
    seen.iter().map(tool).collect::<Vec<_>>().join(", ")
}

/// Whether something of it is shown.
fn tells(body: &Body) -> bool {
    matches!(
        body,
        Body::InputUser(_) | Body::InputSteer(_) | Body::ModelResponse(_) | Body::TurnEnded(_)
    )
}

/// What became of each tool call.
fn calls<'a>(events: &'a [Event], text: &dyn Fn(&BlobRef) -> String) -> HashMap<&'a CallId, Call> {
    let mut calls: HashMap<&CallId, Call> = HashMap::new();
    for e in events {
        let Some(id) = &e.call else { continue };
        if let Body::CallProposed(p) = &e.body {
            // What a model call was given is the whole conversation so far.
            let model = p.tool == agent_loop::MODEL_TOOL;
            let call = Call {
                tool: p.tool.clone(),
                args: if model { String::new() } else { text(&p.args) },
                ..Call::default()
            };
            calls.insert(id, call);
            continue;
        }
        let Some(call) = calls.get_mut(id) else {
            continue;
        };
        let model = call.tool == agent_loop::MODEL_TOOL;
        match &e.body {
            // Declared again if you edited it.
            Body::CallDeclared(d) if !model => call.args = text(&d.args),
            Body::CallVote(v) => {
                let by = match &e.by {
                    types::By::Plugin { plugin, .. } => plugin.clone(),
                    types::By::Kernel => "eft".into(),
                };
                let vote = match v.vote {
                    Vote::Allow => "allow",
                    Vote::Ask => "ask you",
                    Vote::Deny => "deny",
                    Vote::Failed => "failed, so deny",
                    Vote::Abstain => continue,
                };
                let why = v.reason.as_ref().map(|r| format!(": {r}"));
                call.votes
                    .push((by, vote.to_string() + &why.unwrap_or_default()));
            }
            Body::CallState(s) => {
                match s.state {
                    CallState::Asking => call.asked = true,
                    CallState::Enforcing => call.began = Some(e.ts),
                    CallState::Deciding if call.asked => call.answer = Some("you edited it"),
                    _ => {}
                }
                if call.asked && call.answer.is_none() {
                    call.answer = match kernel::said(s) {
                        Some(kernel::Said::Allow) => Some("you allowed it"),
                        Some(kernel::Said::Deny) => Some(DENIED),
                        None => None,
                    };
                }
                if s.state.is_final() {
                    (call.state, call.reason) = (Some(s.state), s.reason.clone());
                    call.ended = Some(e.ts);
                }
            }
            Body::CallResult(r) => {
                (call.state, call.ended) = (Some(r.state), Some(e.ts));
                call.output = (!model).then(|| text(&r.output));
            }
            _ => {}
        }
    }
    calls
}

/// Turn `n`, as its events tell it.
fn turn(
    n: usize,
    events: &[Event],
    calls: &HashMap<&CallId, Call>,
    workspace: &str,
    text: &dyn Fn(&BlobRef) -> String,
) -> Turn {
    // From what you sent: what came before is of the turn before.
    let start = events.iter().find(|e| tells(&e.body)).or(events.first());
    let mut facts = vec![format!("Turn {n}")];
    let mut time = Duration::ZERO;
    if let (Some(start), Some(end)) = (start, events.last()) {
        facts.push(day(start.ts));
        time = between(start.ts, end.ts);
        facts.push(took(time));
    }
    let tokens = events.iter().map(|e| match &e.body {
        Body::ModelResponse(r) => r.tokens.input + r.tokens.output,
        _ => 0,
    });
    facts.push(format!("{} tokens", thousands(tokens.sum())));

    let mut parts: Vec<Part> = Vec::new();
    // Why the last model call failed, for a turn that does not say it.
    let mut failure = None;
    for e in events {
        match &e.body {
            Body::InputUser(m) | Body::InputSteer(m) => {
                let mut said = clean(text(&m.message).trim());
                if matches!(e.body, Body::InputSteer(_)) {
                    said.push_str("\n(sent while it worked)");
                }
                parts.push(Part::new(Kind::User, said));
            }
            Body::ModelResponse(r) => {
                let reply: Value = serde_json::from_str(&text(&r.response)).unwrap_or(Value::Null);
                let said = clean(reply["content"].as_str().unwrap_or("").trim());
                let acts = reply["tool_calls"]
                    .as_array()
                    .is_some_and(|c| !c.is_empty());
                let thought = r.reasoning.as_ref().map(|b| clean(text(b).trim()));
                let mut thought = thought.unwrap_or_default();
                if thought.is_empty() && r.tokens.reasoning > 0 {
                    let n = thousands(r.tokens.reasoning);
                    thought =
                        format!("*It thought for {n} tokens, which the provider does not show.*");
                }
                if acts && !said.is_empty() {
                    if !thought.is_empty() {
                        thought.push_str("\n\n");
                    }
                    thought.push_str(&said);
                }
                if !thought.is_empty() {
                    parts.push(Part::new(Kind::Reflection, thought));
                }
                if !acts && !said.is_empty() {
                    parts.push(Part::new(Kind::Answer, said));
                }
            }
            Body::CallProposed(_) => {
                let call = e.call.as_ref().and_then(|id| calls.get(id));
                let Some(call) = call.filter(|c| c.tool != agent_loop::MODEL_TOOL) else {
                    continue;
                };
                // The calls that come together are one part.
                if parts.last().is_none_or(|p| p.kind != Kind::Calls) {
                    parts.push(Part::new(Kind::Calls, String::new()));
                }
                if let Some(part) = parts.last_mut() {
                    part.calls.push(Shown::new(call, workspace));
                }
            }
            Body::CallState(s) if matches!(s.state, CallState::Failed | CallState::Refused) => {
                let call = e.call.as_ref().and_then(|id| calls.get(id));
                if call.is_some_and(|c| c.tool == agent_loop::MODEL_TOOL) {
                    failure.clone_from(&s.reason);
                }
            }
            Body::TurnEnded(t) => {
                let (style, text) = match t.reason {
                    EndReason::Completed => continue,
                    EndReason::StoppedByYou => (Style::Ask, "You stopped the turn.".to_string()),
                    EndReason::BudgetExhausted => (Style::Error, "Its budget is spent.".into()),
                    EndReason::Failed => {
                        let why = t.error.as_ref().or(failure.as_ref());
                        let why = why.map_or("no reason given", String::as_str);
                        (Style::Error, format!("{FAILED}{}", clean(why)))
                    }
                };
                parts.push(Part::new(Kind::Ended(style), text));
            }
            _ => {}
        }
    }
    Turn {
        title: facts.join(" · "),
        took: time,
        parts,
    }
}

/// The model's text, as the Markdown it is, and a line's end.
fn say(out: &mut Printed, text: &str) {
    let mut markdown = Markdown::default();
    let mut pieces = markdown.push(text);
    pieces.extend(markdown.end());
    for piece in pieces {
        match piece {
            Piece::Text(style, text) => out.print(style, &text),
            Piece::Lead(style, text) => out.lead(style, &text),
            Piece::Rule(style) => out.rule(style),
            Piece::Table(grid) => out.grid(grid),
        }
    }
    if !out.at_line_start() {
        out.print(Style::Plain, "\n");
    }
}

/// The line of a call: what it did, with the paths of the workspace short.
fn head(call: &Call, workspace: &str) -> String {
    let mut head = summary(&call.tool, &call.args);
    if !workspace.is_empty() {
        let workspace = clean(workspace);
        head = head.replace(&format!(" (in {workspace})"), "");
        head = head.replace(&format!("{workspace}/"), "");
        if let Some(start) = head.strip_suffix(&workspace) {
            head = format!("{start}.");
        }
    }
    head
}

/// How a call went, as a mark, and what is worth saying of it: what you
/// answered, and that it did not go well.
fn went(call: &Call) -> ((Style, &'static str), Option<(Style, String)>) {
    let why = call.reason.as_deref().map(clean).unwrap_or_default();
    let bad = match call.state {
        Some(CallState::Refused) if call.answer == Some(DENIED) => Some(String::new()),
        Some(CallState::Refused) => Some(format!("refused: {why}")),
        Some(CallState::Failed) => Some(format!("failed: {why}")),
        Some(CallState::Cancelled) => Some("cancelled".into()),
        None => Some("it did not end".into()),
        _ => exit_code(call)
            .filter(|&code| code != 0)
            .map(|code| format!("exit code {code}")),
    };
    let mark = match bad {
        Some(_) => (Style::Error, "✗"),
        None => (Style::Math, "✓"),
    };
    let style = if bad.is_some() {
        Style::Error
    } else {
        Style::Dim
    };
    let said: Vec<String> = [call.answer.map(String::from), bad]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    (mark, (!said.is_empty()).then(|| (style, said.join(" · "))))
}

fn exit_code(call: &Call) -> Option<i64> {
    let output: Value = serde_json::from_str(call.output.as_deref()?).ok()?;
    (call.tool == "shell").then(|| output["exit_code"].as_i64())?
}

/// What a call opens on: what it was given, who decided on it, and what it
/// gave.
fn details(call: &Call) -> Vec<(String, String, Style)> {
    let mut rows = Vec::new();
    let mut add = |name: &str, text: &str, style| lines(&mut rows, name, text, style);
    let args: Value = serde_json::from_str(&call.args).unwrap_or(Value::Null);
    let arg = |key: &str| args[key].as_str().map(clean).unwrap_or_default();
    match (call.tool.as_str(), args["op"].as_str()) {
        ("shell", _) => {
            add("command", &arg("command"), Style::Bold);
            add("in", &arg("cwd"), Style::Plain);
        }
        ("fs", Some(op)) => {
            add("path", &arg("path"), Style::Bold);
            match op {
                "edit_file" => {
                    add("old", &arg("old_text"), Style::Error);
                    add("new", &arg("new_text"), Style::Math);
                }
                "write_file" => add("content", &arg("content"), Style::Math),
                "search_text" => add("text", &arg("text"), Style::Plain),
                _ => {}
            }
        }
        _ => {
            let args = serde_json::to_string_pretty(&args).unwrap_or_default();
            add("arguments", &clean(&args), Style::Plain);
        }
    }
    for (by, vote) in &call.votes {
        add("decided by", &clean(&format!("{by}: {vote}")), Style::Dim);
    }
    if let Some(answer) = call.answer {
        add("", answer, Style::Ask);
    }
    if let Some(output) = &call.output {
        let shell: Option<Value> = (call.tool == "shell")
            .then(|| serde_json::from_str(output).ok())
            .flatten();
        let output = match &shell {
            Some(v) => {
                let s = |key: &str| v[key].as_str().unwrap_or("");
                s("stdout").to_string() + s("stderr")
            }
            None => output.clone(),
        };
        match clean(output.trim_end()) {
            output if output.is_empty() => add("gave", "nothing", Style::Dim),
            output => add("gave", &output, Style::Plain),
        }
    }
    rows
}

/// Adds `text` to `rows`, a row for each of its lines, the first with
/// `name`.
fn lines(rows: &mut Vec<(String, String, Style)>, name: &str, text: &str, style: Style) {
    let all: Vec<&str> = text.lines().collect();
    for (k, line) in all.iter().take(LINES).enumerate() {
        let name = if k == 0 { name } else { "" };
        rows.push((name.into(), cut(line, LINE_CHARS), style));
    }
    if all.len() > LINES {
        let more = format!("… {} more lines", all.len() - LINES);
        rows.push((String::new(), more, Style::Dim));
    }
}

/// `n`, short: `950`, `12.3k`, `4.6M`.
pub(crate) fn thousands(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_949 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

fn between(from: Timestamp, to: Timestamp) -> Duration {
    Duration::from_millis(to.as_ms().saturating_sub(from.as_ms()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tui::buffer::snapshot;
    use types::*;

    /// A log written by hand. A blob's "digest" is its text.
    #[derive(Default)]
    struct Log(Vec<Event>, u64);

    impl Log {
        fn push(&mut self, call: Option<&str>, by: By, body: Body) {
            self.0.push(Event {
                v: ENVELOPE_VERSION,
                seq: self.0.len() as u64 + 1,
                ts: Timestamp::from_ms(1_796_292_902_000 + self.1),
                conversation: ConversationId("conv_1".into()),
                call: call.map(|c| CallId(c.into())),
                cand: None,
                by,
                body,
                prev: None,
            });
        }

        fn you(&mut self, message: &str) {
            let message = blob(message);
            self.push(None, By::Kernel, Body::InputUser(InputBody { message }));
        }

        fn model(&mut self, thought: Option<&str>, said: &str, acts: &[&str]) {
            let response = ModelResponse {
                model: "m".into(),
                response: blob(&json!({"content": said, "tool_calls": acts}).to_string()),
                tokens: Tokens {
                    input: 100,
                    output: 20,
                    reasoning: thought.map_or(0, |_| 7),
                },
                reasoning: thought.map(blob),
            };
            self.push(None, By::Kernel, Body::ModelResponse(response));
        }

        fn state(&mut self, call: &str, state: CallState, reason: Option<&str>) {
            let change = CallStateChange {
                state,
                verdict: None,
                reason: reason.map(Into::into),
                deadline: None,
            };
            self.push(Some(call), By::Kernel, Body::CallState(change));
        }

        /// The call, up to the policy's vote.
        fn call(&mut self, id: &str, tool: &str, args: Value, vote: Vote, why: &str) {
            let (tool, args) = (tool.to_string(), blob(&args.to_string()));
            self.push(
                Some(id),
                By::Kernel,
                Body::CallProposed(CallProposed { tool, args }),
            );
            self.state(id, CallState::Deciding, None);
            let by = By::Plugin {
                plugin: "policy-base".into(),
                artifact: Digest("d".into()),
            };
            let reason = Some(why.to_string());
            self.push(Some(id), by, Body::CallVote(CallVote { vote, reason }));
            if vote == Vote::Ask {
                self.state(id, CallState::Asking, None);
            }
        }

        fn runs(&mut self, id: &str, ms: u64, output: &str) {
            self.state(id, CallState::Granted, None);
            self.state(id, CallState::Enforcing, None);
            self.1 += ms;
            let result = CallResult {
                state: CallState::Done,
                output: blob(output),
                retention: Retention::Summarizable,
            };
            self.push(Some(id), By::Kernel, Body::CallResult(result));
        }

        fn end(&mut self, reason: EndReason, error: Option<&str>) {
            let ended = TurnEnded {
                reason,
                commit: Commit("a".repeat(40)),
                error: error.map(Into::into),
            };
            self.push(None, By::Kernel, Body::TurnEnded(ended));
            let state = ConversationState::Ended { reason };
            self.push(None, By::Kernel, Body::ConversationState(state));
        }

        fn talk(&self) -> Talk {
            Talk {
                id: "conv_1".into(),
                state: ConversationState::Idle,
                last: self.0.last().unwrap().ts,
                workspace: Some("/w/app".into()),
                snapshot: None,
                versions: vec![Commit("a".repeat(40))],
                said: Vec::new(),
                allowed: 1,
                denied: 1,
                calls: 5,
                tokens: 360,
            }
        }

        fn story(&self) -> Story {
            Story::tell(&self.talk(), &self.0, &|b| b.blob.0.clone())
        }
    }

    fn blob(text: &str) -> BlobRef {
        BlobRef {
            blob: Digest(text.into()),
            size: text.len() as u64,
        }
    }

    /// Each way a call can go, over three turns.
    fn log() -> Log {
        let mut log = Log::default();
        log.you("Why does the build fail?\nFix it.");
        log.model(
            Some("I should read it first."),
            "I'll look at `Cargo.toml`.",
            &["fs"],
        );
        let shell = |command: &str| json!({"command": command, "cwd": "/w/app"});
        let read = json!({"op": "read_file", "path": "/w/app/Cargo.toml"});
        log.call("1", "fs", read, Vote::Allow, "reads inside the workspace");
        log.runs("1", 20, "[package]\n\nname = \"app\"");
        log.call(
            "2",
            "shell",
            shell("cargo build"),
            Vote::Ask,
            "runs a command",
        );
        log.runs(
            "2",
            4_000,
            &json!({"exit_code": 101, "stdout": "", "stderr": "error: \x1b[31mno\n"}).to_string(),
        );
        let edit = json!({"op": "edit_file", "path": "/w/app/Cargo.toml", "old_text": "2023", "new_text": "2024"});
        log.call("3", "fs", edit, Vote::Allow, "in the workspace");
        log.runs("3", 5, "");
        log.model(None, "**Fixed.** It was:\n\n- the edition", &[]);
        log.end(EndReason::Completed, None);
        log.you("Now push it");
        log.call("4", "shell", shell("git push"), Vote::Ask, "runs a command");
        log.state("4", CallState::Refused, Some(kernel::DENIED_BY_YOU));
        log.call("5", "shell", shell("rm -rf /"), Vote::Deny, "destroys");
        log.state("5", CallState::Refused, Some("denied by policy"));
        log.end(EndReason::StoppedByYou, None);
        log.you("Are you there?");
        log.push(
            Some("6"),
            By::Kernel,
            Body::CallProposed(CallProposed {
                tool: agent_loop::MODEL_TOOL.into(),
                args: blob("{}"),
            }),
        );
        log.state("6", CallState::Failed, Some("HTTP 500"));
        log.end(EndReason::Failed, None);
        log
    }

    /// The screen, with the keys going to it.
    fn screen(story: &mut Story, width: u16, height: u16) -> Buffer {
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        story.draw(buffer.area, &mut buffer, true);
        buffer
    }

    fn texts(story: &mut Story, height: u16) -> Vec<String> {
        let shown = snapshot(&screen(story, 80, height), false);
        shown.lines().map(String::from).collect()
    }

    fn row(rows: &[String], text: &str) -> u16 {
        let k = rows.iter().position(|r| r.contains(text));
        k.unwrap_or_else(|| panic!("no {text:?} in {rows:#?}")) as u16
    }

    #[test]
    fn a_conversation_in_parts_closed_and_open() {
        let mut story = log().story();
        let mut shown = vec![
            snapshot(&screen(&mut story, 80, 36), true),
            snapshot(&screen(&mut story, 38, 46), false),
        ];
        story.toggle_all();
        shown.push(snapshot(&screen(&mut story, 80, 80), false));
        insta::assert_snapshot!(shown.join("\n"));
        // Everything closed is a line each.
        story.toggle_all();
        let rows = texts(&mut story, 80);
        assert!(!rows.iter().any(|r| r.contains('▾')), "{rows:#?}");
    }

    #[test]
    fn a_click_opens_the_tool_calls_then_one_of_them() {
        let mut story = log().story();
        let closed = texts(&mut story, 60);
        let click = |story: &mut Story, text: &str| {
            let rows = texts(story, 60);
            story.click(row(&rows, text));
            texts(story, 60)
        };
        click(&mut story, "Tool calls · 3");
        let edit = click(&mut story, "fs edit Cargo.toml");
        row(&edit, "new         2024");
        // On what it opened on, or past the end, a click opens nothing.
        assert_eq!(click(&mut story, "new         2024"), edit);
        story.click(59);
        story.click(999);
        assert_eq!(texts(&mut story, 60), edit);
        let shut = click(&mut story, "fs edit Cargo.toml");
        assert!(!shut.iter().any(|r| r.contains("2024")), "{shut:#?}");
        click(&mut story, "Tool calls · 3");
        story.ends(false);
        assert_eq!(texts(&mut story, 60), closed);
    }

    #[test]
    fn the_keys_go_from_part_to_part_and_from_turn_to_turn() {
        let mut story = log().story();
        texts(&mut story, 60);
        let mut seen = vec![story.chosen];
        for _ in 0..3 {
            story.step(true);
            seen.push(story.chosen);
        }
        assert_eq!(seen, [0, 1, 2, 3].map(|part| (0, part, None)));
        // Open, the tool calls have more to go to.
        story.step(false);
        story.toggle();
        texts(&mut story, 60);
        story.step(true);
        assert_eq!(story.chosen, (0, 2, Some(0)));
        story.turn(false);
        assert_eq!(story.chosen, (0, 0, None));
        for turn in [1, 2, 2] {
            story.turn(true);
            assert_eq!(story.chosen, (turn, 0, None));
        }
        story.turn(false);
        assert_eq!(story.chosen, (1, 0, None));
        // Past the last there is nothing.
        story.ends(true);
        story.step(true);
        assert_eq!(story.chosen, (2, 1, None));
    }

    #[test]
    fn a_part_longer_than_the_screen_scrolls_before_the_next_is_chosen() {
        let mut log = Log::default();
        let lines: Vec<String> = (0..30).map(|k| format!("line {k}.")).collect();
        log.you(&lines.join("\n"));
        log.model(None, "Done.", &[]);
        log.end(EndReason::Completed, None);
        let mut story = log.story();
        story.toggle();
        // Every line is seen on the way down, and its first line on the way up.
        let mut seen = texts(&mut story, 12);
        while story.chosen == (0, 0, None) {
            story.step(true);
            seen.extend(texts(&mut story, 12));
        }
        for line in &lines {
            row(&seen, line);
        }
        row(&texts(&mut story, 12), "Answer");
        let mut steps = 0;
        while !texts(&mut story, 12).iter().any(|r| r.contains("▾ User")) {
            story.step(false);
            steps += 1;
            assert!(steps < 20);
        }
        assert_eq!(story.chosen, (0, 0, None));
    }

    #[test]
    fn a_conversation_with_nothing_sent_has_no_turn() {
        let mut log = Log::default();
        let idle = Body::ConversationState(ConversationState::Idle);
        log.push(None, By::Kernel, idle);
        let mut story = log.story();
        let rows = texts(&mut story, 10);
        assert!(!rows.iter().any(|r| r.contains("Turn")), "{rows:?}");
        row(&rows, "Nothing sent · 2026-12-03 10:15 ");
        story.toggle();
        story.toggle_all();
        story.turn(true);
        story.step(true);
        story.ends(true);
        assert_eq!(texts(&mut story, 10), rows);
    }

    #[test]
    fn the_first_row_says_how_it_is_going() {
        let mut log = log();
        let first = |log: &Log, state: Option<ConversationState>| {
            let mut talk = log.talk();
            talk.state = state.unwrap_or(talk.state);
            let mut story = Story::tell(&talk, &log.0, &|b| b.blob.0.clone());
            let row = texts(&mut story, 9)[0].clone();
            row.split(" · ").next().unwrap().trim().to_string()
        };
        assert_eq!(first(&log, None), "Failed: HTTP 500");
        let waits = Some(ConversationState::AwaitingAnswer);
        assert_eq!(first(&log, waits), "Waiting for your answer");
        let runs = Some(ConversationState::Running { step: 2 });
        assert_eq!(first(&log, runs), "Running, step 2");
        for (reason, says) in [
            (EndReason::Completed, "Completed"),
            (EndReason::StoppedByYou, "Stopped by you"),
            (EndReason::BudgetExhausted, "Out of budget"),
        ] {
            log.end(reason, None);
            assert_eq!(first(&log, None), says);
        }
        let mut sent = Log::default();
        sent.you("Hey");
        assert_eq!(first(&sent, None), "Not ended");
    }

    #[test]
    fn a_big_number_is_short() {
        let shown = [0, 999, 1_000, 262_929, 999_949, 999_950, 4_600_000].map(thousands);
        assert_eq!(
            shown,
            ["0", "999", "1.0k", "262.9k", "999.9k", "1.0M", "4.6M"]
        );
    }
}
