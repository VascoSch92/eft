//! A conversation told turn by turn, from its log: what you sent, what the
//! model said, and each tool call, on a line that opens on the rest of it.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use event_log::{BlobStore, Content, JsonlStore, LocalBlobStore, LogStore};
use serde_json::Value;
use tui::draw::Row;
use tui::{Fold, Print, Printed, Style};
use types::{BlobRef, Body, CallId, CallState, ConversationId, EndReason, Event, Timestamp, Vote};

use crate::control_cli::{count, day, short};
use crate::markdown::{Markdown, Piece};
use crate::overview::Talk;
use crate::run_cli::{clean, cut, home_short, summary, took};

/// What a call opens on of a text, at most.
const LINES: usize = 40;
const LINE_CHARS: usize = 400;

/// Calls that took less than this don't say how long.
const QUICK_MS: u64 = 1000;

pub struct Story {
    /// What it says of the whole, then each turn, then how to go on.
    parts: Vec<Printed>,
    /// Whether the last `toggle_all` opened them.
    opened: bool,
    /// As last laid out: the width, the first row of each part, and what
    /// each row opens, as a part and a fold of it.
    width: usize,
    starts: Vec<usize>,
    folds: Vec<Option<(usize, usize)>>,
}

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
        let turns: Vec<Printed> = events
            .split_inclusive(|e| matches!(e.body, Body::TurnEnded(_)))
            .filter(|turn| turn.iter().any(|e| tells(&e.body)))
            .enumerate()
            .map(|(k, events)| turn(k + 1, events, &calls, workspace, text))
            .collect();

        let mut head = Printed::default();
        let ran: Vec<String> = t.versions.iter().map(short).collect();
        let place = clean(&home_short(workspace));
        head.print(Style::Bold, &format!("{place}\n"));
        let mut facts = vec![
            day(t.last),
            count(turns.len(), "turn"),
            count(t.calls, "tool call"),
            format!("{} tokens", t.tokens),
        ];
        if t.allowed + t.denied > 0 {
            facts.push(format!("you allowed {}, denied {}", t.allowed, t.denied));
        }
        if !ran.is_empty() {
            facts.push(format!("version {}", ran.join(", ")));
        }
        head.print(Style::Dim, &format!("{}\n\n", facts.join(" · ")));
        let mut parts = vec![head];
        parts.extend(turns);
        let mut foot = Printed::default();
        foot.rule(Style::Border);
        foot.print(Style::Dim, "\nTo go on with it: ");
        foot.print(Style::Code, &format!("eft run --resume {}\n", clean(&t.id)));
        parts.push(foot);
        Story {
            parts,
            opened: false,
            width: 0,
            starts: Vec::new(),
            folds: Vec::new(),
        }
    }

    /// All of it on `width` columns.
    pub fn rows(&mut self, width: usize) -> Vec<Row> {
        self.width = width;
        self.starts.clear();
        self.folds.clear();
        let mut rows = Vec::new();
        for (p, part) in self.parts.iter().enumerate() {
            self.starts.push(rows.len());
            for (fold, row) in part.rows_and_folds(width) {
                self.folds.push(fold.map(|k| (p, k)));
                rows.push(row);
            }
        }
        rows
    }

    /// A click on row `at`: opens or closes the call whose line it is.
    pub fn click(&mut self, at: usize) {
        if let Some(&Some((part, fold))) = self.folds.get(at) {
            self.parts[part].toggle(fold);
        }
    }

    /// Opens every call, or closes them again.
    pub fn toggle_all(&mut self) {
        self.opened = !self.opened;
        for part in &mut self.parts {
            part.open_all(self.opened);
        }
    }

    /// The first row of the turn after row `top`, and of the one before.
    pub fn next(&self, top: usize) -> usize {
        let next = self.starts.iter().find(|&&row| row > top);
        next.copied().unwrap_or(top)
    }

    pub fn previous(&self, top: usize) -> usize {
        let last = self.starts.iter().rfind(|&&row| row < top);
        last.copied().unwrap_or(0)
    }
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
                        Some(kernel::Said::Deny) => Some("you denied it"),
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

/// What a line is. An empty line sets apart those of another kind.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    You,
    Said,
    Did,
    Eft,
}

/// Turn `n`, as its events tell it.
fn turn(
    n: usize,
    events: &[Event],
    calls: &HashMap<&CallId, Call>,
    workspace: &str,
    text: &dyn Fn(&BlobRef) -> String,
) -> Printed {
    let mut out = Printed::default();
    // From what you sent: what came before is of the turn before.
    let start = events.iter().find(|e| tells(&e.body)).or(events.first());
    let start = start.map(|e| e.ts);
    let mut facts = vec![format!("Turn {n}")];
    if let (Some(start), Some(end)) = (start, events.last()) {
        facts.push(day(start));
        facts.push(took(between(start, end.ts)));
    }
    let tokens: u64 = events
        .iter()
        .map(|e| match &e.body {
            Body::ModelResponse(r) => r.tokens.input + r.tokens.output,
            _ => 0,
        })
        .sum();
    facts.push(format!("{tokens} tokens"));
    out.print(Style::Bold, &facts[0]);
    out.print(Style::Dim, &format!(" · {} ", facts[1..].join(" · ")));
    out.rule(Style::Border);
    out.print(Style::Plain, "\n");

    let mut last = None;
    let mut apart = |out: &mut Printed, kind: Kind| {
        if last != Some(kind) || matches!(kind, Kind::You | Kind::Said) {
            out.print(Style::Plain, "\n");
        }
        last = Some(kind);
    };
    let mut folds = 0;
    let mut fold = |out: &mut Printed, fold: Fold| {
        out.fold_line(folds, fold);
        out.print(Style::Plain, "\n");
        folds += 1;
    };
    // Why the last model call failed, for a turn that does not say it.
    let mut failure = None;
    for e in events {
        match &e.body {
            Body::InputUser(m) | Body::InputSteer(m) => {
                apart(&mut out, Kind::You);
                let message = clean(text(&m.message).trim());
                for (k, line) in message.split('\n').enumerate() {
                    out.lead(Style::You, if k == 0 { "❯ " } else { "  " });
                    out.print(Style::You, &format!("{line}\n"));
                }
                if matches!(e.body, Body::InputSteer(_)) {
                    out.print(Style::Dim, "  sent while it worked\n");
                }
            }
            Body::ModelResponse(r) => {
                if let Some(thought) = &r.reasoning {
                    let thought = clean(text(thought).trim());
                    if !thought.is_empty() {
                        apart(&mut out, Kind::Did);
                        let head = match r.tokens.reasoning {
                            0 => "thought".into(),
                            n => format!("thought for {n} tokens"),
                        };
                        let mut rows = Vec::new();
                        lines(&mut rows, "", &thought);
                        fold(&mut out, Fold { head, rows });
                    }
                }
                let reply: Option<Value> = serde_json::from_str(&text(&r.response)).ok();
                let said = reply.as_ref().and_then(|v| v["content"].as_str());
                let said = clean(said.unwrap_or("").trim());
                if !said.is_empty() {
                    apart(&mut out, Kind::Said);
                    say(&mut out, &said);
                }
            }
            Body::CallProposed(_) => {
                let call = e.call.as_ref().and_then(|id| calls.get(id));
                let Some(call) = call.filter(|c| c.tool != agent_loop::MODEL_TOOL) else {
                    continue;
                };
                apart(&mut out, Kind::Did);
                let rows = details(call);
                let head = head(call, workspace);
                fold(&mut out, Fold { head, rows });
                if let Some((style, note)) = note(call) {
                    out.print(style, &format!("    {note}\n"));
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
                    EndReason::StoppedByYou => (Style::Ask, "you stopped the turn".to_string()),
                    EndReason::BudgetExhausted => {
                        (Style::Error, "the turn ended: its budget is spent".into())
                    }
                    EndReason::Failed => {
                        let why = t.error.as_ref().or(failure.as_ref());
                        let why = why.map_or("no reason given", String::as_str);
                        (Style::Error, format!("the turn failed: {}", clean(why)))
                    }
                };
                apart(&mut out, Kind::Eft);
                out.print(style, &format!("{text}\n"));
            }
            _ => {}
        }
    }
    out.print(Style::Plain, "\n");
    out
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

/// The line of a call: what it did, with the paths of the workspace short,
/// and how long it took if that was long.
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
    if let (Some(began), Some(ended)) = (call.began, call.ended) {
        let time = between(began, ended);
        if time >= Duration::from_millis(QUICK_MS) {
            head.push_str(&format!(" · {}", took(time)));
        }
    }
    head
}

/// What is said under the line of a call without opening it: what you
/// answered, and that it did not go well.
fn note(call: &Call) -> Option<(Style, String)> {
    let why = call.reason.as_deref().map(clean).unwrap_or_default();
    let bad = match call.state {
        _ if call.answer == Some("you denied it") => None,
        Some(CallState::Refused) => Some(format!("refused: {why}")),
        Some(CallState::Failed) => Some(format!("failed: {why}")),
        Some(CallState::Cancelled) => Some("cancelled".into()),
        None => Some("it did not end".into()),
        _ => exit_code(call)
            .filter(|&code| code != 0)
            .map(|code| format!("exit code {code}")),
    };
    match (call.answer, bad) {
        (None, None) => None,
        (Some(answer), None) => Some((Style::Ask, answer.into())),
        (None, Some(bad)) => Some((Style::Error, bad)),
        (Some(answer), Some(bad)) => Some((Style::Error, format!("{answer} · {bad}"))),
    }
}

fn exit_code(call: &Call) -> Option<i64> {
    let output: Value = serde_json::from_str(call.output.as_deref()?).ok()?;
    (call.tool == "shell").then(|| output["exit_code"].as_i64())?
}

/// What a call opens on: what it was given, who decided on it, and what it
/// gave.
fn details(call: &Call) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let args: Value = serde_json::from_str(&call.args).unwrap_or(Value::Null);
    let arg = |key: &str| args[key].as_str().map(clean);
    match (call.tool.as_str(), args["op"].as_str()) {
        ("shell", _) => {
            lines(&mut rows, "command", &arg("command").unwrap_or_default());
            lines(&mut rows, "in", &arg("cwd").unwrap_or_default());
        }
        ("fs", Some(op)) => {
            lines(&mut rows, "path", &arg("path").unwrap_or_default());
            for (op_is, key, name) in [
                ("edit_file", "old_text", "old"),
                ("edit_file", "new_text", "new"),
                ("write_file", "content", "content"),
                ("search_text", "text", "text"),
            ] {
                if op == op_is {
                    lines(&mut rows, name, &arg(key).unwrap_or_default());
                }
            }
        }
        _ => {
            let args = serde_json::to_string_pretty(&args).unwrap_or_default();
            lines(&mut rows, "arguments", &clean(&args));
        }
    }
    for (by, vote) in &call.votes {
        lines(&mut rows, "decided by", &clean(&format!("{by}: {vote}")));
    }
    if let Some(answer) = call.answer {
        lines(&mut rows, "", answer);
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
        let output = clean(output.trim_end());
        lines(
            &mut rows,
            "gave",
            if output.is_empty() {
                "nothing"
            } else {
                &output
            },
        );
    }
    rows
}

/// Adds `text` to `rows`, a row for each of its lines, the first with
/// `name`.
fn lines(rows: &mut Vec<(String, String)>, name: &str, text: &str) {
    let all: Vec<&str> = text.lines().collect();
    for (k, line) in all.iter().take(LINES).enumerate() {
        let name = if k == 0 { name } else { "" };
        // An empty row would be no row of this text.
        let line = if line.is_empty() { " " } else { line };
        rows.push((name.into(), cut(line, LINE_CHARS)));
    }
    if all.len() > LINES {
        rows.push((String::new(), format!("… {} more lines", all.len() - LINES)));
    }
}

fn between(from: Timestamp, to: Timestamp) -> Duration {
    Duration::from_millis(to.as_ms().saturating_sub(from.as_ms()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tui::draw::{plain, snapshot};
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

        fn model(&mut self, thought: Option<&str>, said: &str) {
            let response = ModelResponse {
                model: "m".into(),
                response: blob(&json!({"content": said}).to_string()),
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

        fn story(&self) -> Story {
            let t = Talk {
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
            };
            Story::tell(&t, &self.0, &|b| b.blob.0.clone())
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
        log.model(None, "**Fixed.** It was:\n\n- the edition");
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

    #[test]
    fn a_conversation_turn_by_turn_closed_and_open() {
        let mut story = log().story();
        let mut shown = vec![snapshot(&story.rows(80), 80), snapshot(&story.rows(36), 36)];
        story.toggle_all();
        shown.push(snapshot(&story.rows(80), 80));
        insta::assert_snapshot!(shown.join("\n"));
    }

    #[test]
    fn a_click_opens_the_call_on_its_line_and_no_other() {
        let mut story = log().story();
        let texts = |s: &mut Story| s.rows(80).iter().map(plain).collect::<Vec<_>>();
        let closed = texts(&mut story);
        let push = closed
            .iter()
            .position(|r| r.contains("shell git push"))
            .unwrap();
        story.click(push);
        let open = texts(&mut story);
        assert_eq!(open[push], " ▾ shell git push");
        assert_eq!(open.iter().filter(|r| r.starts_with(" ▾")).count(), 1);
        // On what it opened on, or past the end, a click does nothing.
        story.click(push + 1);
        story.click(9_999);
        assert_eq!(texts(&mut story), open);
        story.click(push);
        assert_eq!(texts(&mut story), closed);
    }

    #[test]
    fn next_and_previous_go_from_turn_to_turn() {
        let mut story = log().story();
        let rows: Vec<String> = story.rows(80).iter().map(plain).collect();
        let mut at = 0;
        for n in 1..=3 {
            at = story.next(at);
            assert!(rows[at].starts_with(&format!(" Turn {n} ")), "{}", rows[at]);
        }
        at = story.previous(at);
        assert!(rows[at].starts_with(" Turn 2 "), "{}", rows[at]);
        assert_eq!(story.previous(0), 0);
        let end = story.next(usize::MAX - 1);
        assert_eq!(end, usize::MAX - 1);
    }

    #[test]
    fn a_conversation_with_nothing_sent_has_no_turn() {
        let mut log = Log::default();
        log.push(
            None,
            By::Kernel,
            Body::ConversationState(ConversationState::Idle),
        );
        let mut story = log.story();
        let rows: Vec<String> = story.rows(80).iter().map(plain).collect();
        assert!(!rows.iter().any(|r| r.contains("Turn")), "{rows:?}");
        assert!(rows.iter().any(|r| r.contains("0 turns")), "{rows:?}");
    }
}
