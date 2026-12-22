//! `eft control`: the conversations, the envs and the versions of the agent
//! on one screen. It only reads.

use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Args;
use tui::draw::{Line, Row, one_row};
use tui::keys::{Key, MouseDid};
use tui::{Colors, Panel, Spans, Style};
use types::{Commit, Timestamp};
use unicode_width::UnicodeWidthStr;

use crate::exit_codes;
use crate::list_cli::words;
use crate::log_cli::clean;
use crate::overview::{Lacks, Overview, Talk, manifest};
use crate::run_cli::home_short;
use crate::story::Story;

/// The widest a column is, but for the last, which has the rest.
const COLUMN: usize = 28;

#[derive(Args)]
#[command(after_help = concat!(
    "Examples:\n",
    "  eft control\n\n",
    "Three tabs: the conversations; the envs, which are conversations whose\n",
    "task could be done again; and the versions of the agent, with the\n",
    "candidates. It changes nothing.\n\n",
    "An env needs the files its conversation started from, a task, and a\n",
    "check. eft keeps the files of each conversation it starts, in\n",
    "snapshots.git in the store. There is no way to name a check yet.\n\n",
    "Tab, 1, 2 and 3 change the tab. Up and Down choose, Enter opens, and\n",
    "Escape goes back. A click does the same. r reads all of it again, and\n",
    "q leaves.\n\n",
    "A conversation opens turn by turn: what you sent, what the agent said,\n",
    "and a line for each tool call, which a click opens on what it did, who\n",
    "allowed it and what it gave. To select text, hold Option or Shift, as\n",
    "your terminal has it.\n\n",
    exit_codes!()
))]
pub struct ControlArgs {
    /// The store [default: ~/.eft/store].
    #[arg(long, value_name = "DIR")]
    store: Option<PathBuf>,
}

pub fn run(args: ControlArgs) -> ExitCode {
    match control(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("eft: {}", clean(&e));
            ExitCode::FAILURE
        }
    }
}

fn control(args: ControlArgs) -> Result<(), String> {
    let store = args.store.or_else(event_log::default_store);
    let store = store.ok_or("HOME is not set; pass --store DIR")?;
    if !store.is_dir() {
        return Err(format!("there is no store at {}", store.display()));
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("eft control needs a terminal; `eft list` does not".into());
    }
    let source = eft::default_source();
    let read = || Overview::read(&store, source.as_deref());
    let mut control = Control::new(read()?, store.clone(), source.clone());
    let mut panel = Panel::start(Colors::from_env()).map_err(|e| format!("the terminal: {e}"))?;
    loop {
        let (width, height) = panel.size();
        panel.draw(control.screen(width, height));
        for key in panel.wait().map_err(|e| format!("the terminal: {e}"))? {
            match control.key(key, height) {
                Then::Stay => {}
                Then::Read => control.renew(read()?),
                Then::Leave => return Ok(()),
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Conversations,
    Envs,
    Versions,
}

const TABS: [(Tab, &str); 3] = [
    (Tab::Conversations, "Conversations"),
    (Tab::Envs, "Envs"),
    (Tab::Versions, "Versions"),
];

/// What the first row starts with, before the tabs.
const TITLE: &str = " eft control  ";

/// What to do after a key.
enum Then {
    Stay,
    Read,
    Leave,
}

/// The rows above and under the list: the tabs, a rule, what the tab says,
/// the names of the columns, and the keys.
const AROUND: usize = 6;

struct Control {
    seen: Overview,
    store: PathBuf,
    source: Option<PathBuf>,
    tab: Tab,
    /// The row chosen in each tab.
    chosen: [usize; 3],
    /// What is open, and how many of its rows are scrolled away.
    open: Option<(Open, usize)>,
    /// The first row of the list that was shown last.
    top: usize,
}

/// What a row opens on.
enum Open {
    Lines(Vec<Spans>),
    Story(Story),
}

/// The rows above what is open, and those above the list.
const ABOVE: usize = 2;
const ABOVE_LIST: usize = 5;

/// How far the wheel goes.
const WHEEL: usize = 3;

/// The list of a tab.
struct List {
    /// What it says above the list.
    about: String,
    header: Vec<&'static str>,
    /// Each with whether it is dim.
    rows: Vec<(Vec<String>, bool)>,
}

impl Control {
    fn new(seen: Overview, store: PathBuf, source: Option<PathBuf>) -> Control {
        Control {
            seen,
            store,
            source,
            tab: Tab::Conversations,
            chosen: [0; 3],
            open: None,
            top: 0,
        }
    }

    /// Takes what was read again. The same row stays chosen, by its place.
    fn renew(&mut self, seen: Overview) {
        self.seen = seen;
        self.open = None;
    }

    fn at(&self) -> usize {
        self.tab as usize
    }

    fn key(&mut self, key: Key, height: usize) -> Then {
        let page = height.saturating_sub(AROUND).max(1);
        match key {
            Key::Char('q') | Key::CtrlD => return Then::Leave,
            Key::Char('r') => return Then::Read,
            Key::Char(c @ '1'..='3') => self.go(c as usize - '1' as usize),
            Key::Tab => self.go((self.at() + 1) % TABS.len()),
            Key::Escape | Key::Backspace | Key::Left => self.open = None,
            Key::Enter | Key::Right if self.open.is_none() => {
                self.open = self.details().map(|open| (open, 0));
            }
            Key::Mouse(m) => match m.what {
                MouseDid::Press => self.click(usize::from(m.col), usize::from(m.row), height),
                MouseDid::WheelUp => self.step(|n| n.saturating_sub(WHEEL)),
                MouseDid::WheelDown => self.step(|n| n + WHEEL),
                MouseDid::Drag | MouseDid::Release => {}
            },
            Key::Char(c @ ('a' | 'n' | 'p')) => {
                if let Some((Open::Story(story), top)) = &mut self.open {
                    match c {
                        'a' => story.toggle_all(),
                        'n' => *top = story.next(*top),
                        _ => *top = story.previous(*top),
                    }
                }
            }
            Key::Up => self.step(|n| n.saturating_sub(1)),
            Key::Down => self.step(|n| n + 1),
            Key::PageUp => self.step(|n| n.saturating_sub(page)),
            Key::PageDown => self.step(|n| n + page),
            Key::Home => self.step(|_| 0),
            Key::End => self.step(|_| usize::MAX),
            _ => {}
        }
        Then::Stay
    }

    fn go(&mut self, tab: usize) {
        self.tab = TABS[tab].0;
        self.open = None;
    }

    /// A click: on a tab, on a row of the list, which opens, or on a line
    /// of what is open that opens on more.
    fn click(&mut self, col: usize, row: usize, height: usize) {
        if row == 0 {
            let mut end = TITLE.width();
            for (k, (_, name)) in TABS.iter().enumerate() {
                let start = end;
                end += tab(k, name).width();
                if (start..end).contains(&col) {
                    return self.go(k);
                }
            }
        } else if row + 1 == height {
            // The keys.
        } else if let Some((open, top)) = &mut self.open {
            if let (Open::Story(story), Some(row)) = (open, row.checked_sub(ABOVE)) {
                story.click(*top + row);
            }
        } else if let Some(row) = row.checked_sub(ABOVE_LIST) {
            let at = self.top + row;
            if at < self.list().rows.len() {
                let tab = self.at();
                self.chosen[tab] = at;
                self.open = self.details().map(|open| (open, 0));
            }
        }
    }

    /// Moves what is open, or the choice. `screen` holds it to the end.
    fn step(&mut self, to: impl Fn(usize) -> usize) {
        let last = self.list().rows.len().saturating_sub(1);
        let tab = self.at();
        match &mut self.open {
            Some((_, top)) => *top = to(*top),
            None => self.chosen[tab] = to(self.chosen[tab]).min(last),
        }
    }

    /// The conversations in the order of the tab of envs: those that lack
    /// the least first.
    fn envs(&self) -> Vec<&Talk> {
        let mut envs: Vec<&Talk> = self.seen.conversations.iter().collect();
        envs.sort_by_key(|t| match t.lacks() {
            Lacks::Check => 0,
            Lacks::Task => 1,
            Lacks::Files(_) => 2,
        });
        envs
    }

    fn list(&self) -> List {
        let seen = &self.seen;
        match self.tab {
            Tab::Conversations => List {
                about: count(seen.conversations.len(), "conversation"),
                header: vec![
                    "LAST ACTIVITY (UTC)",
                    "STATE",
                    "VERSION",
                    "WORKSPACE",
                    "TASK",
                ],
                rows: seen
                    .conversations
                    .iter()
                    .map(|t| {
                        let ran = t.versions.last().map_or("-".into(), short);
                        (
                            vec![day(t.last), words(&t.state), ran, place(t), task(t)],
                            false,
                        )
                    })
                    .collect(),
            },
            Tab::Envs => {
                let envs = self.envs();
                let kept = envs
                    .iter()
                    .filter(|t| !matches!(t.lacks(), Lacks::Files(_)));
                List {
                    about: format!(
                        "{} of {} kept the files they started from. None has a check yet.",
                        kept.count(),
                        count(envs.len(), "conversation")
                    ),
                    header: vec!["FILES", "TASK", "CHECK", "WORKSPACE", "WHAT"],
                    rows: envs
                        .into_iter()
                        .map(|t| {
                            let has = |yes| if yes { "yes" } else { "no" }.to_string();
                            let files = !matches!(t.lacks(), Lacks::Files(_));
                            let row = vec![
                                has(files),
                                has(!t.said.is_empty()),
                                has(false),
                                place(t),
                                task(t),
                            ];
                            (row, !files)
                        })
                        .collect(),
                }
            }
            Tab::Versions => {
                let header = vec![
                    "VERSION",
                    "DATE",
                    "",
                    "CONVERSATIONS",
                    "ALLOWED/DENIED",
                    "CHANGE",
                ];
                let agent = match &seen.agent {
                    Ok(agent) => agent,
                    Err(e) => {
                        let about = format!("The agent's source can't be read: {}", clean(e));
                        return List {
                            about,
                            header,
                            rows: Vec::new(),
                        };
                    }
                };
                let candidates = agent.candidates.iter().map(|c| {
                    let state = if c.rejected.is_some() {
                        "rejected"
                    } else {
                        "candidate"
                    };
                    let row = vec![
                        short(&c.commit),
                        "-".into(),
                        state.into(),
                        "-".into(),
                        "-".into(),
                        format!("cand/{}", c.id),
                    ];
                    (row, true)
                });
                let versions = agent.versions.iter().map(|v| {
                    let on: Vec<&Talk> = seen.ran_on(&v.commit).collect();
                    // Yes and no to a conversation of two versions count in both.
                    let (yes, no) = on
                        .iter()
                        .fold((0, 0), |(yes, no), t| (yes + t.allowed, no + t.denied));
                    let live = if v.commit == agent.live { "live" } else { "" };
                    let row = vec![
                        short(&v.commit),
                        day(v.at),
                        live.into(),
                        on.len().to_string(),
                        format!("{yes}/{no}"),
                        clean(&v.subject),
                    ];
                    (row, false)
                });
                List {
                    about: format!(
                        "{}, {}",
                        count(agent.versions.len(), "version"),
                        count(agent.candidates.len(), "candidate")
                    ),
                    header,
                    rows: candidates.chain(versions).collect(),
                }
            }
        }
    }

    /// The lines that the chosen row opens on.
    fn details(&self) -> Option<Open> {
        let k = self.chosen[self.at()];
        match self.tab {
            Tab::Conversations => {
                let t = self.seen.conversations.get(k)?;
                Some(match Story::read(&self.store, t) {
                    Ok(story) => Open::Story(story),
                    Err(e) => Open::Lines(vec![field("conversation", &t.id), field("log", &e)]),
                })
            }
            Tab::Envs => {
                let envs = self.envs();
                Some(Open::Lines(env(envs.get(k)?, &self.store)))
            }
            Tab::Versions => {
                let agent = self.seen.agent.as_ref().ok()?;
                match agent.candidates.get(k) {
                    Some(c) => {
                        let mut out = vec![field("candidate", &c.id), field("commit", &c.commit.0)];
                        if let Some(dir) = &c.dir {
                            out.push(field("directory", &dir.display().to_string()));
                        }
                        if let Some(why) = &c.rejected {
                            out.push(field("rejected", why));
                        }
                        out.push(Vec::new());
                        out.push(command(&format!("eft cand submit {}", c.id)));
                        Some(Open::Lines(out))
                    }
                    None => {
                        let v = agent.versions.get(k - agent.candidates.len())?;
                        let mut out = vec![
                            field("version", &v.commit.0),
                            field("tags", &some(v.tags.join(", "))),
                            field("date", &day(v.at)),
                            field("change", &v.subject),
                            Vec::new(),
                        ];
                        match manifest(self.source.as_deref(), &v.commit) {
                            Ok(m) => out.extend([
                                field("model", &m.model.name),
                                field("policies", &some(m.plugins.policies.join(", "))),
                                field("tools", &some(m.plugins.tools.join(", "))),
                                field("context", &some(m.plugins.context.join(", "))),
                            ]),
                            Err(e) => out.push(field("eft.toml", &e)),
                        }
                        out.push(Vec::new());
                        out.push(title("Conversations that ran on it"));
                        for t in self.seen.ran_on(&v.commit) {
                            out.push(field(&day(t.last), &format!("{}  {}", t.id, task(t))));
                        }
                        out.push(Vec::new());
                        out.push(command(&format!("eft run --version {}", short(&v.commit))));
                        out.push(command(&format!("eft rollback {}", short(&v.commit))));
                        Some(Open::Lines(out))
                    }
                }
            }
        }
    }

    /// The whole screen.
    fn screen(&mut self, width: usize, height: usize) -> Vec<Row> {
        let mut tabs: Spans = vec![(Style::Bold, TITLE.into())];
        for (k, (tab, name)) in TABS.iter().enumerate() {
            let style = if *tab == self.tab {
                Style::You
            } else {
                Style::Dim
            };
            tabs.push((style, self::tab(k, name)));
        }
        let mut rows = vec![
            one_row(&tabs, width),
            one_row(&vec![(Style::Border, "─".repeat(width))], width),
        ];
        let room = height.saturating_sub(ABOVE + 1);
        let keys = if let Some((open, top)) = &mut self.open {
            let (all, keys): (Vec<Row>, _) = match open {
                Open::Lines(lines) => (
                    lines.iter().flat_map(|l| wrapped(l, width)).collect(),
                    " ↑↓ scroll · esc back · q leave",
                ),
                Open::Story(story) => (
                    story.rows(width),
                    " click a ▸ to open it · a all · n/p next, previous turn · ↑↓ scroll · esc back",
                ),
            };
            *top = (*top).min(all.len().saturating_sub(room));
            rows.extend(all.into_iter().skip(*top).take(room));
            keys
        } else {
            rows.extend(self.listed(width, height));
            " ↑↓ choose · enter open · tab next · r read again · q leave"
        };
        rows.resize(height.saturating_sub(1), Row::new());
        rows.push(one_row(&vec![(Style::Dim, keys.into())], width));
        // On a screen with no room for them all, the first.
        rows.truncate(height);
        rows
    }

    /// The list, with the chosen row in sight.
    fn listed(&mut self, width: usize, height: usize) -> Vec<Row> {
        let list = self.list();
        let tab = self.at();
        let chosen = self.chosen[tab].min(list.rows.len().saturating_sub(1));
        self.chosen[tab] = chosen;
        let mut about: Spans = vec![(Style::Plain, format!(" {}", list.about))];
        if let Some(first) = self.seen.unread.first() {
            let n = count(self.seen.unread.len(), "log");
            about.push((
                Style::Error,
                format!("  {n} can't be read: {}", clean(first)),
            ));
        }
        let header: Vec<String> = list.header.iter().map(|h| h.to_string()).collect();
        let widths: Vec<usize> = (0..header.len())
            .map(|k| {
                let cells = list.rows.iter().map(|r| &r.0[k]).chain([&header[k]]);
                cells.map(|c| c.width()).max().unwrap_or(0).min(COLUMN)
            })
            .collect();
        let row = |cells: &[String], style| {
            let mut text = String::from(" ");
            for (k, cell) in cells.iter().enumerate() {
                if k + 1 == cells.len() {
                    text.push_str(cell);
                } else {
                    let cell = tui::draw::plain(&one_row(&vec![(style, cell.clone())], widths[k]));
                    let gap = widths[k].saturating_sub(cell.width()) + 2;
                    text.push_str(&cell);
                    text.push_str(&" ".repeat(gap));
                }
            }
            one_row(&vec![(style, text)], width)
        };
        let mut out = vec![one_row(&about, width), Row::new(), row(&header, Style::Dim)];
        let room = height.saturating_sub(AROUND).max(1);
        let top = (chosen + 1).saturating_sub(room);
        self.top = top;
        for (k, (cells, dim)) in list.rows.iter().enumerate().skip(top).take(room) {
            let mut row = row(cells, if *dim { Style::Dim } else { Style::Plain });
            if k == chosen {
                let used: usize = row.iter().map(|c| c.width).sum();
                let rest = " ".repeat(width.saturating_sub(used));
                row.extend(one_row(&vec![(Style::Plain, rest)], width));
                row.iter_mut().for_each(|c| c.selected = true);
            }
            out.push(row);
        }
        out
    }
}

/// What an env opens on: the three things it needs, and how to get its
/// files.
fn env(t: &Talk, store: &Path) -> Vec<Spans> {
    let mut out = vec![field("conversation", &t.id), field("workspace", &place(t))];
    let commit = t.snapshot.as_ref().and_then(|s| s.commit.as_ref());
    match (commit, t.lacks()) {
        (Some(commit), _) => {
            let left = t.snapshot.as_ref().map_or(0, |s| s.left_out);
            let left = match left {
                0 => String::new(),
                n => format!(", with {n} left out"),
            };
            out.push(field("files", &format!("{}{left}", commit.0)));
        }
        (None, Lacks::Files(why)) => out.push(field("files", &format!("none: {why}"))),
        (None, _) => {}
    }
    out.push(field("check", "none: there is no way to name one yet"));
    out.push(Vec::new());
    out.push(title("Task"));
    match t.said.first() {
        Some(said) => out.extend(said.lines().map(|l| vec![(Style::You, clean(l))])),
        None => out.push(vec![(Style::Dim, "none: nothing was sent".into())]),
    }
    if let Some(commit) = commit {
        let repo = home_short(&store.join("snapshots.git").display().to_string());
        out.push(Vec::new());
        out.push(title("To put its files in a new directory"));
        out.push(command(&format!(
            "mkdir env && git --git-dir {repo} archive {} | tar -x -C env",
            short(commit)
        )));
    }
    out
}

pub(crate) fn field(name: &str, value: &str) -> Spans {
    vec![
        (Style::Dim, format!("{name:<15} ")),
        (Style::Plain, clean(value)),
    ]
}

pub(crate) fn title(text: &str) -> Spans {
    vec![(Style::Bold, text.into())]
}

pub(crate) fn command(text: &str) -> Spans {
    vec![(Style::Code, clean(text))]
}

/// `spans` in rows as wide as the screen.
fn wrapped(spans: &Spans, width: usize) -> Vec<Row> {
    let mut line = Line::default();
    let mut rows = Vec::new();
    for (style, text) in spans {
        rows.extend(line.push(*style, text, width));
    }
    rows.extend(line.end(width));
    rows
}

fn tab(k: usize, name: &str) -> String {
    format!("  {} {name}", k + 1)
}

pub(crate) fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

fn some(text: String) -> String {
    if text.is_empty() { "-".into() } else { text }
}

pub(crate) fn short(commit: &Commit) -> String {
    commit.0.get(..8).unwrap_or(&commit.0).into()
}

/// As `2026-12-21 17:11`, in UTC, as `eft list` has it.
pub(crate) fn day(at: Timestamp) -> String {
    let at = at.to_string();
    at.get(..16).unwrap_or(&at).replace('T', " ")
}

fn place(t: &Talk) -> String {
    clean(&home_short(t.workspace.as_deref().unwrap_or("-")))
}

/// The first line of what you sent first.
fn task(t: &Talk) -> String {
    let first = t
        .said
        .first()
        .and_then(|s| s.lines().find(|l| !l.trim().is_empty()));
    clean(first.unwrap_or("-"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overview::{Agent, Candidate};
    use tui::draw::{plain, snapshot};
    use tui::keys::Mouse;
    use types::{ConversationState, Snapshot};
    use versions::Version;

    fn at(day: u32) -> Timestamp {
        format!("2026-12-{day:02}T10:15:02.123Z").parse().unwrap()
    }

    fn commit(c: char) -> Commit {
        Commit(c.to_string().repeat(40))
    }

    fn talk(id: &str, day: u32, version: char, said: &[&str]) -> Talk {
        Talk {
            id: id.into(),
            state: ConversationState::Idle,
            last: at(day),
            workspace: Some("/w/app".into()),
            snapshot: Some(Snapshot {
                commit: Some(commit('5')),
                left_out: 2,
                error: None,
            }),
            versions: vec![commit(version)],
            said: said.iter().map(|s| s.to_string()).collect(),
            allowed: 3,
            denied: 1,
            calls: 9,
            tokens: 1234,
        }
    }

    /// Four conversations, one for each thing an env can lack, and two
    /// versions with a candidate.
    fn control() -> Control {
        let old = Talk {
            snapshot: None,
            ..talk("conv_old", 1, 'a', &["Fix the \x1b[2J build"])
        };
        let big = Talk {
            snapshot: Some(Snapshot {
                error: Some("the workspace has more than 200 MB of files".into()),
                ..Snapshot::default()
            }),
            ..talk("conv_big", 4, 'b', &["Sort the photos"])
        };
        let task = "\nWrite a parser for dates, with tests for leap years\n\nUse no crate.";
        let version = |c, day, tags: &[&str], subject: &str| Version {
            commit: commit(c),
            at: at(day),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            subject: subject.into(),
        };
        let seen = Overview {
            conversations: vec![
                big,
                talk("conv_full", 3, 'b', &[task, "Now run them"]),
                talk("conv_empty", 2, 'b', &[]),
                old,
            ],
            agent: Ok(Agent {
                live: commit('a'),
                versions: vec![
                    version('b', 2, &["h/2026-12-02.1"], "Add policy-no-rm"),
                    version('a', 1, &[], "eft init"),
                ],
                candidates: vec![Candidate {
                    id: "3f9a1c2e".into(),
                    commit: commit('c'),
                    dir: Some("/c/3f9a1c2e".into()),
                    rejected: Some("it does not build".into()),
                }],
            }),
            unread: Vec::new(),
        };
        Control::new(seen, "/s".into(), Some("/no/source".into()))
    }

    /// The screen after `keys`.
    fn after(control: &mut Control, keys: &[Key], width: usize, height: usize) -> String {
        for key in keys {
            control.key(key.clone(), height);
        }
        let rows = control.screen(width, height);
        assert_eq!(rows.len(), height);
        snapshot(&rows, width)
    }

    #[test]
    fn each_tab_wide_and_narrow() {
        let all: Vec<String> = ['1', '2', '3']
            .iter()
            .flat_map(|&tab| [(100, 11), (44, 9)].map(|(w, h)| (tab, w, h)))
            .map(|(tab, w, h)| after(&mut control(), &[Key::Char(tab)], w, h))
            .collect();
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn what_a_row_of_each_tab_opens_on() {
        let open = [Key::Down, Key::Enter];
        let rows = [
            // An env with its files.
            vec![Key::Char('2'), Key::Enter],
            // An env without them, a candidate, and a version.
            vec![Key::Char('2'), Key::End, Key::Enter],
            vec![Key::Char('3'), Key::Enter],
            [&[Key::Char('3')], &open[..]].concat(),
        ];
        let all = rows.map(|keys| after(&mut control(), &keys, 90, 20));
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn a_source_or_a_log_that_cannot_be_read_is_said() {
        let mut c = control();
        c.seen.agent = Err("/no/source is not a git repo".into());
        c.seen.unread = vec!["conv_x: corrupt".into()];
        insta::assert_snapshot!(after(&mut c, &[Key::Char('3')], 90, 6));
        // There is nothing to open.
        c.key(Key::Enter, 6);
        assert!(c.open.is_none());
    }

    #[test]
    fn the_choice_stays_in_the_list_and_in_sight() {
        let mut c = control();
        // Room for one row of the list.
        let last = after(&mut c, &[Key::End, Key::Down, Key::PageDown], 90, 7);
        assert!(last.contains("Fix the"), "{last}");
        let first = after(&mut c, &[Key::PageUp, Key::Home, Key::Up], 90, 7);
        assert!(first.contains("Sort the photos"), "{first}");
        // Each tab keeps its own, and Escape goes back to it.
        c.key(Key::Down, 7);
        for key in [Key::Char('2'), Key::Char('1'), Key::Enter, Key::Escape] {
            c.key(key, 7);
        }
        assert_eq!(c.chosen, [1, 0, 0]);
        // A list that got shorter, and one that is empty.
        c.seen.conversations.truncate(1);
        assert!(after(&mut c, &[], 90, 7).contains("Sort the photos"));
        c.seen.conversations.clear();
        after(&mut c, &[Key::Down, Key::Enter], 90, 7);
        assert!(c.open.is_none());
    }

    #[test]
    fn a_click_goes_to_a_tab_opens_a_row_and_the_wheel_moves() {
        let mouse = |what, col, row| Key::Mouse(Mouse { what, col, row });
        let press = |col, row| mouse(MouseDid::Press, col, row);
        let mut c = control();
        let first = plain(&c.screen(90, 12)[0]);
        for (k, (_, name)) in TABS.iter().enumerate().rev() {
            let col = first.find(name).unwrap() as u16;
            c.key(press(col, 0), 12);
            assert_eq!(c.at(), k, "{name}");
        }
        // The rows above the list and the keys under it open nothing.
        c.key(Key::Char('3'), 12);
        c.screen(90, 12);
        for row in [1, 2, 4, 8, 11] {
            c.key(press(3, row), 12);
            assert!(c.open.is_none(), "{row}");
        }
        c.key(press(3, 6), 12);
        assert!(plain(&c.screen(90, 12)[2]).contains(&"b".repeat(40)));
        c.key(Key::Escape, 12);
        c.key(mouse(MouseDid::WheelUp, 3, 6), 12);
        assert_eq!(c.chosen[2], 0);
        // In a list that is scrolled, the row that is seen there.
        c.key(Key::Char('2'), 7);
        c.key(Key::End, 7);
        c.screen(90, 7);
        c.key(press(3, 5), 7);
        assert_eq!((c.chosen[1], c.open.is_some()), (3, true));
    }

    #[test]
    fn no_screen_is_too_small() {
        for (width, height) in [(0, 0), (1, 1), (3, 2), (10, 4), (200, 3)] {
            let mut c = control();
            for keys in [&[][..], &[Key::Enter, Key::End]] {
                after(&mut c, keys, width, height);
            }
        }
    }
}
