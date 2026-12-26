//! `eft` alone: the conversations, the data they give and the versions of the
//! agent on one screen. Of all that it only changes the conversations, which it
//! names, pins and deletes, and the agent's settings.

use std::borrow::Cow;
use std::collections::HashSet;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tui::buffer::{look, spans};
use tui::draw::one_row;
use tui::keys::{Key, Mouse, MouseDid};
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::{Constraint, Layout, Position, Rect};
use tui::ratatui::style::{Modifier, Style as Look};
use tui::ratatui::text::{Line, Span};
use tui::ratatui::widgets::{
    Block, BorderType, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, StatefulWidget,
    Widget,
};
use tui::{Colors, Panel, Print, Printed, Selection, Spans, Style};
use types::{Commit, ConversationId, Timestamp};
use versions::Version;

use crate::axolotl::{self, Pose};
use crate::copy;
use crate::graph::{self, Node};
use crate::list_cli::words;
use crate::names;
use crate::overview::{Agent, Candidate, Changes, Did, Overview, Plugin, Talk, manifest};
use crate::recent::{self, Pins};
use crate::rename::{Named, Rename};
use crate::run_cli::LEAVE_ALL;
use crate::settings::{Pressed, Settings};
use crate::start::{Asked, Start, folders};
use crate::story::{Story, thousands};
use crate::text::clean_line;
use crate::text::home_short;

/// From this width on, what is chosen is shown beside the list.
const WIDE: u16 = 90;

/// From this width on the page of data has its columns side by side, and how
/// much is between two.
const COLUMNS: u16 = 78;
const BETWEEN: u16 = 3;

/// The widest the cards and the box under them are: on a larger screen they
/// are in the middle of it.
const HOME: u16 = 88;

/// From this width on the cards are two by two. How high one is.
const TWO_BY_TWO: u16 = 56;
const CARD: u16 = 5;

/// The most rows each of the lists under the box has, and how often they are
/// read again.
const LISTED: usize = 5;
const FOLLOW_MS: u64 = 2_000;

/// What opens the settings, above the card of the data, and how wide they are.
const GEAR: &str = "[⚙]";
const SETTINGS: u16 = 72;

const WEEK_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// The rows of one in the list: its name, what it says of it, and an empty
/// one.
const TALL: usize = 3;

/// Shows `store`, or the default one.
pub fn run(store: Option<PathBuf>) -> ExitCode {
    match control(store) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("eft: {}", clean_line(&e));
            ExitCode::FAILURE
        }
    }
}

fn control(store: Option<PathBuf>) -> Result<(), String> {
    if let Some(source) = harness::default_source()
        && !source.exists()
        && store.is_none()
    {
        let source = source.display();
        return Err(format!(
            "there is no agent at {source}; run `eft init` to make one"
        ));
    }
    let store = store.or_else(event_log::default_store);
    let store = store.ok_or("HOME is not set; pass --store DIR")?;
    if !store.is_dir() {
        return Err(format!("there is no store at {}", store.display()));
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("this needs a terminal; `eft list` does not".into());
    }
    let source = harness::default_source();
    let read = || Overview::read(&store, source.as_deref());
    let here = std::env::current_dir().map_err(|e| format!("the current directory: {e}"))?;
    let mut control = Control::new(read()?, store.clone(), source.clone(), here, now_ms());
    let mut panel = Panel::start(Colors::from_env()).map_err(|e| format!("the terminal: {e}"))?;
    let ms = |since: Instant| since.elapsed().as_millis() as u64;
    let (came, mut followed) = (Instant::now(), Instant::now());
    loop {
        let (pose, left) = axolotl::pose(ms(came));
        control.pose = pose;
        panel.draw(|buffer| control.draw(buffer));
        // Another terminal may go on with a conversation meanwhile.
        let left = left.min(FOLLOW_MS.saturating_sub(ms(followed)));
        let keys = panel
            .wait(control.home().then_some(left as i32))
            .map_err(|e| format!("the terminal: {e}"))?;
        if keys.is_empty() && control.home() && ms(followed) >= FOLLOW_MS {
            control.follow(now_ms());
            followed = Instant::now();
        }
        for key in keys {
            match control.key(key) {
                Then::Stay => {}
                Then::Read => control.renew(read()?, now_ms()),
                Then::Chat(chat) => {
                    // Until the chat is drawn over it.
                    control.busy = Some("Starting…");
                    panel.draw(|buffer| control.draw(buffer));
                    control.busy = None;
                    let ran = other_store(&store, source.as_deref()).and_then(|()| {
                        let ran = panel.aside(|| talk_in(&chat));
                        ran.map_err(|e| format!("the terminal: {e}"))?
                    });
                    if ran == Ok(Ended::Exit) {
                        return Ok(());
                    }
                    let ran = ran.map(|_| ());
                    control.came_back(&chat, ran, read()?, now_ms());
                    // What was typed after was for the chat.
                    break;
                }
                Then::Delete(id) => {
                    control.busy = Some("Deleting…");
                    panel.draw(|buffer| control.draw(buffer));
                    control.busy = None;
                    let gone = delete(&store, &id);
                    control.renew(read()?, now_ms());
                    control.failed = gone.err();
                    // What was typed after was for the list as it was.
                    break;
                }
                Then::Copy(text) => {
                    panel.copy(&text);
                    pbcopy(&text);
                }
                Then::Leave => return Ok(()),
            }
        }
    }
}

/// Deletes the conversation `id` for good, with its name and its pin.
fn delete(store: &Path, id: &str) -> Result<(), String> {
    let left = match harness::delete(store, &ConversationId(id.into())) {
        Ok(()) => Ok(()),
        Err(e @ harness::Error::Left(_)) => Err(format!("it is deleted, but {e}")),
        Err(harness::Error::Leased) => {
            return Err("It runs in another terminal, so it was not deleted".into());
        }
        Err(e) => return Err(format!("it can't be deleted: {e}")),
    };
    let mut pins = Pins::read(store);
    let unpinned = if pins.has(id) {
        pins.toggle(id)
    } else {
        Ok(())
    };
    unpinned
        .and_then(|()| names::forget(store, id))
        .map_err(|e| format!("it is deleted, but not its pin or its name: {e}"))
        .and(left)
}

/// A chat to open.
#[derive(Debug, PartialEq, Eq)]
enum Chat {
    New { folder: PathBuf, message: String },
    Resume(String),
}

/// Fails if the agent keeps its conversations in another store than the
/// one shown: a chat would not be in it.
fn other_store(shown: &Path, source: Option<&Path>) -> Result<(), String> {
    // If it can't be told, the chat says why it can't start.
    let agents = source.and_then(|source| harness::agent_store(source).ok());
    let same = |a: &Path| a.canonicalize().ok() == shown.canonicalize().ok();
    match agents {
        Some(agents) if agents.exists() && !same(&agents) => Err(format!(
            "the agent's conversations are in {}, not in the store shown",
            agents.display()
        )),
        _ => Ok(()),
    }
}

/// How you left a chat.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    Back,
    /// With `/exit`, which leaves all of it.
    Exit,
}

/// Runs `eft run` in this terminal until you leave it. Fails with what it
/// said if it could not run.
fn talk_in(chat: &Chat) -> Result<Ended, String> {
    let eft = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut run = Command::new(eft);
    run.args(["run", "--within"]);
    match chat {
        Chat::New { folder, message } => run.arg("--workspace").arg(folder).arg("--").arg(message),
        Chat::Resume(id) => run.arg("--resume").arg(id),
    };
    let mut child = run
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("eft run: {e}"))?;
    let ended = child.wait().map_err(|e| format!("eft run: {e}"))?;
    match ended.code() {
        Some(0) => return Ok(Ended::Back),
        Some(code) if code == i32::from(LEAVE_ALL) => return Ok(Ended::Exit),
        _ => {}
    }
    // What is there now: a command it left running may hold the other end.
    let mut said = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        // SAFETY: fcntl sets the flags of a pipe this process owns.
        unsafe { libc::fcntl(err.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        let _ = err.read_to_end(&mut said);
    }
    let said = String::from_utf8_lossy(&said);
    // Without a word it was a Ctrl-C.
    match said.lines().find_map(|line| line.strip_prefix("eft: ")) {
        Some(why) => Err(why.into()),
        None => Ok(Ended::Back),
    }
}

fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |now| now.as_millis() as u64)
}

/// Puts `text` on the clipboard of a Mac. Its Terminal does not do it when
/// told to, and iTerm2 only once allowed to. Not over ssh, where the Mac is
/// not the one you are at.
fn pbcopy(text: &str) {
    if !cfg!(target_os = "macos") || std::env::var_os("SSH_CONNECTION").is_some() {
        return;
    }
    let child = Command::new("pbcopy")
        // What it reads is UTF-8, whatever the locale is.
        .env("LC_CTYPE", "UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    // The terminal was told too: there is nothing more to do if it fails.
    if let Ok(mut child) = child {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Archive,
    Data,
    Versions,
    Plugins,
}

const PAGES: [(Page, &str); 4] = [
    (Page::Archive, "Archive"),
    (Page::Data, "Data"),
    (Page::Versions, "Versions"),
    (Page::Plugins, "Plugins"),
];

/// The columns of the page of data. Each is made from the one before it.
const DATA: [&str; 3] = ["Trajectories", "Envs", "RL envs"];
const TRAJECTORIES: usize = 0;
const ENVS: usize = 1;
const RL_ENVS: usize = 2;

/// The steps on the page of plugins: those of a turn in the first row, those
/// of training in the second, under it. Each has what its plugins are named
/// for, and what happens in it. The last has those that are off.
const STEPS: [(&str, &[&str], &str); 8] = [
    (
        "context",
        &["messages", "context"],
        "What the model gets to read.",
    ),
    ("model", &["model"], "Answers you, or calls a tool."),
    (
        "policies",
        &["policy"],
        "Allow the call, ask you, or deny it: the strictest vote wins.",
    ),
    ("tools", &["tool"], "Run the call. Then the model goes on."),
    (
        "attributor",
        &["attributor"],
        "Finds what is to blame in your conversations.",
    ),
    ("search", &["search"], "Tries a change that does better."),
    (
        "checks",
        &["resolver", "validator"],
        "Run a task again, and check the change before it can land.",
    ),
    ("off", &[], "eft uses these for nothing now."),
];
const ROW: usize = 4;
const OFF: usize = 7;

/// How high what is chosen under them is.
const ABOUT: u16 = 8;

/// What to do after a key.
#[derive(Debug, PartialEq, Eq)]
enum Then {
    Stay,
    Read,
    /// Put this on the clipboard.
    Copy(String),
    Chat(Chat),
    /// Delete this conversation: you said yes.
    Delete(String),
    Leave,
}

/// What the keys go to.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Focus {
    /// The box on the home page that starts a conversation.
    Start,
    /// This conversation, in the lists under the box.
    Listed(String),
    /// The cards on the home page, one for each page.
    Cards,
    /// The list of the page, or its columns or steps.
    Page,
    /// What is chosen in it.
    Inside,
}

/// What is open over that, and has the keys until it is closed.
enum Over {
    Settings(Settings),
    /// The new name of a conversation, while you type it in its place.
    Rename(Rename),
    /// Whether to delete this conversation, which you are asked.
    Delete(String),
}

struct Control {
    focus: Focus,
    over: Option<Over>,
    seen: Overview,
    store: PathBuf,
    source: Option<PathBuf>,
    /// The one that is open, or whose card is chosen.
    page: Page,
    /// The one chosen in each page.
    chosen: [usize; 4],
    /// The column of the page of data that the keys go to; and where each is,
    /// as last drawn, and its list, with the first one it shows.
    column: usize,
    frames: [Rect; 3],
    columns: [(Rect, usize); 3],
    /// The step of the page of plugins that the keys go to; and where the
    /// plugins of each are, as last drawn, and the first one it shows.
    step: usize,
    steps: [(Rect, usize); 8],
    /// What is chosen, once it was read: of which page and place in it.
    open: Option<(Page, usize, Open)>,
    /// Where things are, as last drawn.
    name: Rect,
    cards: [Rect; 4],
    /// How many cards are side by side.
    across: usize,
    list: Rect,
    top: usize,
    pane: Rect,
    /// The room in the pane, for its text.
    inner: Rect,
    /// Where on the text the mouse went down, if it still is, and what it
    /// went over since: a row and a column of all of it.
    pressed: Option<(usize, usize)>,
    selection: Option<Selection>,
    /// The selection was put on the clipboard.
    copied: bool,
    /// The box that starts a conversation.
    start: Start,
    pins: Pins,
    /// Where the lists under the box are, as last drawn, each with the first
    /// one it shows.
    lists: [(Rect, usize); 3],
    /// What the axolotl beside the cards does.
    pose: Pose,
    /// Where what opens the settings is, as last drawn.
    gear: Rect,
    /// What it does now, while it takes no keys.
    busy: Option<&'static str>,
    /// Why the last chat could not run.
    failed: Option<String>,
    /// When all of it was read.
    now: u64,
}

/// What one of a list opens on.
enum Open {
    /// Lines, and how many of their rows are scrolled away.
    Lines(Vec<Spans>, usize),
    Story(Story),
}

/// How far the wheel goes in lines, and a page.
const WHEEL: usize = 3;
const PAGE: usize = 10;

/// The list of a page.
struct List {
    title: String,
    /// What it says above the list.
    note: Option<(Style, String)>,
    items: Vec<Item>,
}

/// One of a list: its name, and what it says of it.
struct Item {
    name: String,
    about: Spans,
    /// What is drawn before it, in each of its rows.
    before: [Spans; TALL],
}

/// What is in the graph of the versions, from the top.
enum Shown<'a> {
    Commit(&'a Version),
    Changes(&'a Changes),
}

/// The colours of the lines of the graph: that of `main`, then the forks.
const LINES: [Style; 5] = [
    Style::Rgb(97, 175, 239),
    Style::Ask,
    Style::Code,
    Style::You,
    Style::Math,
];

impl Control {
    fn new(
        seen: Overview,
        store: PathBuf,
        source: Option<PathBuf>,
        here: PathBuf,
        now: u64,
    ) -> Control {
        let pins = Pins::read(&store);
        let start = Start::new(here, folders(&seen.conversations, now));
        Control {
            focus: Focus::Start,
            over: None,
            seen,
            store,
            source,
            page: Page::Archive,
            chosen: [0; 4],
            column: 0,
            frames: [Rect::ZERO; 3],
            columns: [(Rect::ZERO, 0); 3],
            step: 0,
            steps: [(Rect::ZERO, 0); 8],
            open: None,
            name: Rect::ZERO,
            cards: [Rect::ZERO; 4],
            across: 1,
            list: Rect::ZERO,
            top: 0,
            pane: Rect::ZERO,
            inner: Rect::ZERO,
            pressed: None,
            selection: None,
            copied: false,
            pins,
            lists: [(Rect::ZERO, 0); 3],
            start,
            pose: Pose::default(),
            gear: Rect::ZERO,
            busy: None,
            failed: None,
            now,
        }
    }

    /// Takes what was read again. The same one stays chosen in each page,
    /// wherever it is now, or its place if it is gone.
    fn renew(&mut self, seen: Overview, now: u64) {
        let was = PAGES.map(|(page, _)| {
            let k = self.chosen[page as usize];
            self.all(page).into_iter().nth(k)
        });
        self.start.set_folders(folders(&seen.conversations, now));
        self.pins = Pins::read(&self.store);
        (self.seen, self.now) = (seen, now);
        for ((page, _), was) in PAGES.into_iter().zip(was) {
            let is = |id: &String| Some(id) == was.as_ref();
            if let Some(k) = self.all(page).iter().position(is) {
                self.chosen[page as usize] = k;
            }
        }
        self.open = None;
    }

    /// What tells apart each one of the list of `page`, in its order.
    fn all(&self, page: Page) -> Vec<String> {
        match page {
            Page::Archive => self.ids().collect(),
            Page::Data => {
                let column = self.column(self.column).into_iter();
                column.map(|t| t.id.clone()).collect()
            }
            Page::Versions => {
                let shown = self.seen.agent.as_ref().map(shown).unwrap_or_default();
                let id = |shown: &Shown| match shown {
                    Shown::Commit(v) => v.commit.0.clone(),
                    Shown::Changes(c) => c.id(),
                };
                shown.iter().map(id).collect()
            }
            Page::Plugins => {
                let step = self.step(self.step).into_iter();
                step.map(|p| p.name.clone()).collect()
            }
        }
    }

    /// Reads what other terminals did with the conversations.
    fn follow(&mut self, now: u64) {
        let agent = std::mem::replace(&mut self.seen.agent, Err(String::new()));
        let mut seen = Overview {
            conversations: self.seen.conversations.clone(),
            unread: Vec::new(),
            agent,
        };
        seen.follow(&self.store);
        self.renew(seen, now);
    }

    /// Whether the home page is shown, and not one of the others.
    fn home(&self) -> bool {
        matches!(self.focus, Focus::Start | Focus::Listed(_) | Focus::Cards)
    }

    fn inside(&self) -> bool {
        self.focus == Focus::Inside
    }

    fn settings(&self) -> Option<&Settings> {
        match &self.over {
            Some(Over::Settings(settings)) => Some(settings),
            _ => None,
        }
    }

    /// The new name of the conversation `id`, on `width` columns, while you
    /// type it.
    fn renaming(&self, id: &str, width: usize) -> Option<Line<'static>> {
        match &self.over {
            Some(Over::Rename(rename)) if rename.id == id => Some(rename.row(width)),
            _ => None,
        }
    }

    /// The conversations under the box.
    fn sections(&self) -> [Vec<&Talk>; 3] {
        recent::sections(&self.seen.conversations, &self.pins, self.now)
    }

    /// In which list the chosen one is, and where in it.
    fn place(&self) -> Option<(usize, usize)> {
        let Focus::Listed(id) = &self.focus else {
            return None;
        };
        let all = self.sections();
        let at = |list: &Vec<&Talk>| list.iter().position(|t| t.id == *id);
        (0..all.len()).find_map(|k| Some((k, at(&all[k])?)))
    }

    /// A key to the lists under the box, or `None` if it is not for them.
    fn list_key(&mut self, key: &Key) -> Option<Then> {
        // One that is gone from the lists takes the keys back to the box.
        let Some((list, row)) = self.place() else {
            self.go_home();
            return Some(Then::Stay);
        };
        let all = self.sections();
        let here = all[list][row].id.clone();
        let near = |list: usize| {
            all[list]
                .get(row)
                .or(all[list].last())
                .map(|t| t.id.clone())
        };
        let to = match key {
            Key::Escape => None,
            Key::Up if row == 0 => None,
            Key::Up => Some(all[list][row - 1].id.clone()),
            Key::Down => all[list].get(row + 1).map(|t| t.id.clone()).or(Some(here)),
            Key::Left => (0..list).rev().find_map(near).or(Some(here)),
            Key::Right => (list + 1..all.len()).find_map(near).or(Some(here)),
            Key::Enter => return Some(self.open_listed(&here)),
            Key::Char('p') => {
                self.pin(&here);
                return Some(Then::Stay);
            }
            Key::Char('R') => {
                self.over = Some(Over::Rename(Rename::new(here)));
                return Some(Then::Stay);
            }
            _ => return None,
        };
        match to {
            Some(id) => self.focus = Focus::Listed(id),
            None => self.go_home(),
        }
        Some(Then::Stay)
    }

    /// Opens the chat of the conversation `id`. While another eft runs it,
    /// only its page: one at a time writes to it.
    fn open_listed(&mut self, id: &str) -> Then {
        let is = |t: &Talk| t.id == id;
        match self.seen.conversations.iter().position(is) {
            Some(k) => self.go_on(k),
            None => Then::Stay,
        }
    }

    /// Opens the chat of the `k`th conversation, or its page.
    fn go_on(&mut self, k: usize) -> Then {
        let Some(talk) = self.seen.conversations.get(k) else {
            return Then::Stay;
        };
        if !talk.live {
            return Then::Chat(Chat::Resume(talk.id.clone()));
        }
        self.go(Page::Archive as usize);
        self.chosen[Page::Archive as usize] = k;
        self.enter();
        self.failed = Some("It runs in another terminal: here you can read it".into());
        Then::Stay
    }

    /// Pins the conversation `id`, or takes the pin off.
    fn pin(&mut self, id: &str) {
        if let Err(e) = self.pins.toggle(id) {
            self.failed = Some(format!("the pins can't be written: {e}"));
        }
    }

    /// A key to the new name of a conversation.
    fn rename_key(&mut self, key: Key) {
        let Some(Over::Rename(rename)) = &mut self.over else {
            return;
        };
        match rename.key(key) {
            Named::NotYet => return,
            Named::Never => {}
            Named::As(name) => match names::set(&self.store, &rename.id, &name) {
                Ok(name) => {
                    let mut talks = self.seen.conversations.iter_mut();
                    if let Some(talk) = talks.find(|t| t.id == rename.id) {
                        talk.name = Some(name);
                    }
                }
                Err(e) => self.failed = Some(format!("the names can't be written: {e}")),
            },
        }
        self.over = None;
    }

    /// `chat` was left, or could not run. `seen` is what there is now.
    fn came_back(&mut self, chat: &Chat, ran: Result<(), String>, seen: Overview, now: u64) {
        let had: HashSet<String> = self.ids().collect();
        self.renew(seen, now);
        match chat {
            // However it ended, the message was sent if a conversation has
            // it: not after a Ctrl-C before the chat was there.
            Chat::New { .. } => {
                let new = |t: &Talk| !had.contains(&t.id) && !t.said.is_empty();
                if self.seen.conversations.iter().any(new) {
                    self.start.sent();
                }
            }
            // It is the last one that did something now.
            Chat::Resume(_) if ran.is_ok() => self.chosen[Page::Archive as usize] = 0,
            Chat::Resume(_) => {}
        }
        if self.home() {
            self.go_home();
        }
        self.failed = ran.err();
    }

    fn ids(&self) -> impl Iterator<Item = String> {
        self.seen.conversations.iter().map(|t| t.id.clone())
    }

    fn at(&self) -> usize {
        self.page as usize
    }

    fn open_settings(&mut self) {
        let source = self.source.as_deref().ok_or("HOME is not set".to_string());
        match source.and_then(Settings::open) {
            Ok(settings) => self.over = Some(Over::Settings(settings)),
            Err(e) => self.failed = Some(e),
        }
    }

    /// A key while the settings are open.
    fn settings_key(&mut self, key: Key) -> Then {
        let (Some(Over::Settings(settings)), Some(source)) = (&mut self.over, &self.source) else {
            return Then::Stay;
        };
        settings.saved = false;
        if let Key::Mouse(m) = key
            && !settings.deleting()
        {
            let at = Position::new(m.col, m.row);
            if m.what != MouseDid::Press {
                // The wheel and a drag do nothing.
            } else if self.name.contains(at) {
                self.over = None;
                self.go_home();
            } else {
                settings.click(at);
            }
            return Then::Stay;
        }
        match settings.key(&key, source) {
            Ok(Pressed::Here) => {}
            Ok(Pressed::Saved) => return Then::Read,
            Ok(Pressed::Other) => match key {
                Key::Char('q') | Key::CtrlD => return Then::Leave,
                Key::Escape | Key::Backspace | Key::Left | Key::Char('s') => self.over = None,
                _ => {}
            },
            Err(e) => self.failed = Some(e),
        }
        Then::Stay
    }

    fn key(&mut self, key: Key) -> Then {
        if !matches!(key, Key::Mouse(_)) {
            self.unselect();
        }
        self.failed = None;
        // A click closes a question or a name; the wheel does nothing there.
        let moved = matches!(&key, Key::Mouse(m) if m.what != MouseDid::Press);
        match &self.over {
            Some(Over::Settings(_)) => return self.settings_key(key),
            Some(_) if moved => return Then::Stay,
            Some(Over::Rename(_)) => {
                match key {
                    Key::Mouse(_) => self.over = None,
                    key => self.rename_key(key),
                }
                return Then::Stay;
            }
            Some(Over::Delete(id)) => {
                // All but a yes leaves it there.
                let then = match key {
                    Key::Char('y') => Then::Delete(id.clone()),
                    _ => Then::Stay,
                };
                self.over = None;
                return then;
            }
            None => {}
        }
        match self.focus {
            Focus::Start if !matches!(key, Key::Mouse(_)) => return self.start_key(key),
            Focus::Listed(_) => {
                if let Some(then) = self.list_key(&key) {
                    return then;
                }
            }
            _ => {}
        }
        match key {
            Key::Mouse(m) => return self.mouse(m),
            Key::Char('q') | Key::CtrlD => return Then::Leave,
            Key::Char('r') => return Then::Read,
            Key::Char('s') => self.open_settings(),
            Key::Char('n') if !self.inside() => self.go_home(),
            Key::Char(c @ '1'..='4') => self.go(c as usize - '1' as usize),
            Key::Tab if self.home() => self.go(self.at()),
            Key::Tab => self.go((self.at() + 1) % PAGES.len()),
            key if self.home() => self.card(key),
            key => {
                let then = match self.page {
                    Page::Archive => self.archive_key(&key),
                    Page::Data => self.data_key(&key),
                    Page::Plugins => self.plugins_key(&key),
                    Page::Versions => None,
                };
                if let Some(then) = then {
                    return then;
                }
                self.page_key(key);
            }
        }
        Then::Stay
    }

    /// A key to the box that starts a conversation.
    fn start_key(&mut self, key: Key) -> Then {
        match self.start.key(key) {
            Asked::Nothing => {}
            Asked::Start(message) => {
                return Then::Chat(Chat::New {
                    folder: self.start.folder.clone(),
                    message,
                });
            }
            Asked::Up => self.focus = Focus::Cards,
            Asked::Down => {
                let first = self.sections().into_iter().flatten().next();
                if let Some(id) = first.map(|t| t.id.clone()) {
                    self.focus = Focus::Listed(id);
                }
            }
            Asked::Leave => return Then::Leave,
            Asked::NoCommand(name) => {
                let why = "is not a command here, so it was not sent";
                self.failed = Some(format!("{name} {why}"));
            }
        }
        Then::Stay
    }

    /// A key that only the archive takes.
    fn archive_key(&mut self, key: &Key) -> Option<Then> {
        let k = self.chosen[Page::Archive as usize];
        let id = self.seen.conversations.get(k).map(|t| t.id.clone());
        match key {
            Key::Enter => return Some(self.go_on(k)),
            Key::Char('p') if !self.inside() => {
                if let Some(id) = id {
                    self.pin(&id);
                }
            }
            Key::Char('R') => {
                self.over = id.map(Rename::new).map(Over::Rename);
                // Where its name is.
                self.focus = Focus::Page;
            }
            Key::Char('D') if !self.inside() => self.over = id.map(Over::Delete),
            _ => return None,
        }
        Some(Then::Stay)
    }

    /// A key that only the page of data takes: to go to another column.
    fn data_key(&mut self, key: &Key) -> Option<Then> {
        if self.inside() {
            return None;
        }
        match key {
            Key::Left if self.column > 0 => self.go_to_column(self.column - 1),
            Key::Right => self.go_to_column((self.column + 1).min(DATA.len() - 1)),
            _ => return None,
        }
        Some(Then::Stay)
    }

    /// A key that only the page of plugins takes.
    fn plugins_key(&mut self, key: &Key) -> Option<Then> {
        let arrow = matches!(key, Key::Left | Key::Right | Key::Up | Key::Down);
        arrow.then(|| {
            self.go_step(key);
            Then::Stay
        })
    }

    /// A key to a page that is as in the others.
    fn page_key(&mut self, key: Key) {
        match key {
            Key::Escape | Key::Backspace | Key::Left if self.inside() => self.focus = Focus::Page,
            Key::Escape | Key::Backspace | Key::Left => self.go_home(),
            key if self.inside() => self.inside_key(key),
            Key::Enter | Key::Right => self.enter(),
            Key::Up => self.choose(|n| n.saturating_sub(1)),
            Key::Down => self.choose(|n| n + 1),
            Key::PageUp => self.choose(|n| n.saturating_sub(PAGE)),
            Key::PageDown => self.choose(|n| n + PAGE),
            Key::Home => self.choose(|_| 0),
            Key::End => self.choose(|_| usize::MAX),
            _ => {}
        }
    }

    /// A key to the cards.
    fn card(&mut self, key: Key) {
        let at = self.at();
        let row = self.across;
        match key {
            Key::Enter | Key::Char(' ') => self.go(at),
            Key::Left => self.page = PAGES[at.saturating_sub(1)].0,
            Key::Right => self.page = PAGES[(at + 1).min(PAGES.len() - 1)].0,
            Key::Up if at >= row => self.page = PAGES[at - row].0,
            Key::Down if at + row < PAGES.len() => self.page = PAGES[at + row].0,
            // Under the last row is the box.
            Key::Down => self.focus = Focus::Start,
            _ => {}
        }
    }

    /// A key to what is chosen.
    fn inside_key(&mut self, key: Key) {
        match &mut self.open {
            Some((.., Open::Story(story))) => match key {
                Key::Up => story.step(false),
                Key::Down => story.step(true),
                Key::Right | Key::Char(' ') => story.toggle(),
                Key::Char('a') => story.toggle_all(),
                Key::Char('n') => story.turn(true),
                Key::Char('p') => story.turn(false),
                Key::PageUp => story.page(false),
                Key::PageDown => story.page(true),
                Key::Home => story.ends(false),
                Key::End => story.ends(true),
                _ => {}
            },
            Some((.., Open::Lines(_, top))) => match key {
                Key::Up => *top = top.saturating_sub(1),
                Key::Down => *top = top.saturating_add(1),
                Key::PageUp => *top = top.saturating_sub(PAGE),
                Key::PageDown => *top = top.saturating_add(PAGE),
                Key::Home => *top = 0,
                Key::End => *top = usize::MAX,
                _ => {}
            },
            None => {}
        }
    }

    fn unselect(&mut self) {
        (self.pressed, self.selection, self.copied) = (None, None, false);
    }

    /// The text of what is chosen, all its rows, and the first shown.
    fn text(&self) -> (Cow<'_, [Line<'static>]>, usize) {
        let (rows, top): (Cow<[Line]>, usize) = match &self.open {
            Some((.., Open::Story(story))) => (story.text().into(), story.place().1),
            Some((.., Open::Lines(lines, top))) => {
                let rows = lines.iter().flat_map(|l| wrapped(l, self.inner.width));
                (rows.collect::<Vec<_>>().into(), *top)
            }
            None => (Vec::new().into(), 0),
        };
        // It may be scrolled past the end since it was drawn.
        let most = rows.len().saturating_sub(self.inner.height.into());
        (rows, top.min(most))
    }

    /// Whether that text has frames of our own in it.
    fn framed(&self) -> bool {
        matches!(self.open, Some((.., Open::Story(_))))
    }

    /// Scrolls what is chosen.
    fn wheel(&mut self, down: bool) {
        match &mut self.open {
            Some((.., Open::Story(story))) => story.wheel(down),
            Some((.., Open::Lines(_, top))) if down => *top = top.saturating_add(WHEEL),
            Some((.., Open::Lines(_, top))) => *top = top.saturating_sub(WHEEL),
            None => {}
        }
    }

    /// Where on the text the mouse is: on its nearest row that is shown.
    fn on_text(&self, m: Mouse) -> Option<(usize, usize)> {
        let (text, top) = self.text();
        let row = m.row.saturating_sub(self.inner.y);
        let row = usize::from(row.min(self.inner.height.saturating_sub(1)));
        let col = usize::from(m.col.saturating_sub(self.inner.x));
        Some((top.saturating_add(row).min(text.len().checked_sub(1)?), col))
    }

    fn mouse(&mut self, m: Mouse) -> Then {
        let at = Position::new(m.col, m.row);
        let down = m.what == MouseDid::WheelDown;
        match m.what {
            MouseDid::Press => {
                self.unselect();
                // The list of folders may be over it.
                if self.gear.contains(at) && !self.start.picking() {
                    self.open_settings();
                    return Then::Stay;
                }
                if self.home() {
                    if self.start.click(at) {
                        self.focus = Focus::Start;
                        return Then::Stay;
                    }
                    // What you typed stays in the box, without the keys.
                    if self.focus == Focus::Start {
                        self.focus = Focus::Cards;
                    }
                }
                if let Some(id) = self.listed_at(at) {
                    self.focus = Focus::Listed(id.clone());
                    return self.open_listed(&id);
                }
                if let Some(page) = self.cards.iter().position(|c| c.contains(at)) {
                    self.go(page);
                } else if self.name.contains(at) {
                    self.go_home();
                } else if self.list.contains(at) {
                    let k = self.top + usize::from(m.row - self.list.y) / TALL;
                    if k < self.items().items.len() {
                        self.chosen[self.page as usize] = k;
                        self.enter();
                    }
                } else if let Some(k) = self.frames.iter().position(|c| c.contains(at)) {
                    self.go_to_column(k);
                    let (list, top) = self.columns[k];
                    let row = top + usize::from(m.row.saturating_sub(list.y)) / TALL;
                    if list.contains(at) && row < self.column(k).len() {
                        self.chosen[self.page as usize] = row;
                        self.enter();
                    }
                } else if let Some(k) = self.steps.iter().position(|s| s.0.contains(at)) {
                    let (list, top) = self.steps[k];
                    self.choose_in(k, top + usize::from(m.row - list.y));
                } else if self.pane.contains(at) {
                    self.enter();
                    // It is a click if it goes up where it went down.
                    if self.inner.contains(at) {
                        self.pressed = self.on_text(m);
                    }
                }
            }
            MouseDid::WheelUp | MouseDid::WheelDown if self.home() => {}
            MouseDid::WheelUp | MouseDid::WheelDown => {
                if self.pane.contains(at) {
                    self.wheel(down);
                } else if down {
                    self.choose(|n| n + 1);
                } else {
                    self.choose(|n| n.saturating_sub(1));
                }
            }
            MouseDid::Drag => {
                if let Some(from) = self.pressed {
                    // Past the edge, there is more to select.
                    if m.row < self.inner.top() {
                        self.wheel(false);
                    } else if m.row >= self.inner.bottom() {
                        self.wheel(true);
                    }
                    if let Some(to) = self.on_text(m) {
                        let margin = 0;
                        self.selection = Some(Selection { from, to, margin });
                    }
                }
            }
            MouseDid::Release => {
                if self.pressed.take().is_none() {
                    return Then::Stay;
                }
                match self.selection.filter(Selection::moved) {
                    Some(selection) => {
                        let text = copy::text(&selection, &self.text().0, self.framed());
                        if !text.trim().is_empty() {
                            self.copied = true;
                            return Then::Copy(text);
                        }
                    }
                    None => {
                        self.selection = None;
                        if let Some((.., Open::Story(story))) = &mut self.open {
                            story.click(m.row);
                        }
                    }
                }
            }
        }
        Then::Stay
    }

    /// The conversation under the box that is drawn at `at`.
    fn listed_at(&self, at: Position) -> Option<String> {
        let k = self.lists.iter().position(|(list, _)| list.contains(at))?;
        let (list, top) = self.lists[k];
        let row = top + usize::from(at.y - list.y);
        self.sections()[k].get(row).map(|t| t.id.clone())
    }

    /// Goes to the home page, in the box.
    fn go_home(&mut self) {
        self.focus = Focus::Start;
    }

    /// Goes to a page, on its list.
    fn go(&mut self, page: usize) {
        self.page = PAGES[page].0;
        self.focus = Focus::Page;
    }

    /// The keys go to what is chosen, if anything is. That of a plugin is
    /// all in sight.
    fn enter(&mut self) {
        self.load();
        self.focus = match self.open {
            Some(_) if self.page != Page::Plugins => Focus::Inside,
            _ => Focus::Page,
        };
    }

    fn choose(&mut self, to: impl Fn(usize) -> usize) {
        let last = self.items().items.len().saturating_sub(1);
        let page = self.at();
        self.chosen[page] = to(self.chosen[page]).min(last);
    }

    /// Reads what is chosen, unless it was.
    fn load(&mut self) {
        let (page, k) = (self.page, self.chosen[self.at()]);
        if !matches!(&self.open, Some((t, n, _)) if (*t, *n) == (page, k)) {
            self.open = self.details().map(|open| (page, k, open));
        }
    }

    /// The conversations in a column of the page of data, the latest first.
    fn column(&self, column: usize) -> Vec<&Talk> {
        let all = self.seen.conversations.iter();
        let trajectories = all.filter(|t| !t.said.is_empty());
        match column {
            TRAJECTORIES => trajectories.collect(),
            ENVS => trajectories.filter(|t| t.files().is_ok()).collect(),
            // It needs a check, and nothing can name one yet.
            _ => Vec::new(),
        }
    }

    /// Where the chosen conversation is in another column, if it is there.
    fn related(&self, column: usize) -> Option<usize> {
        let of = self.column(self.column);
        let id = &of.get(self.chosen[Page::Data as usize])?.id;
        self.column(column).iter().position(|t| t.id == *id)
    }

    /// The keys go to `column`, to the same conversation if it is there.
    fn go_to_column(&mut self, column: usize) {
        if column != self.column {
            self.chosen[Page::Data as usize] = self.related(column).unwrap_or(0);
            self.column = column;
            self.open = None;
        }
    }

    /// The plugins of a step, in the order of `eft.toml`.
    fn step(&self, step: usize) -> Vec<&Plugin> {
        let all = self.plugins().unwrap_or_default().iter();
        let uses = STEPS[step].1;
        let is = |p: &&Plugin| match step {
            OFF => p.on.is_empty(),
            _ => p.on.iter().any(|on| uses.contains(on)),
        };
        all.filter(is).collect()
    }

    /// The keys go to the `k`th plugin of `step`, or its last one.
    fn choose_in(&mut self, step: usize, k: usize) {
        let last = self.step(step).len().saturating_sub(1);
        self.chosen[Page::Plugins as usize] = k.min(last);
        self.step = step;
        self.open = None;
    }

    /// An arrow on the page of plugins. Up and down go on in the other row.
    fn go_step(&mut self, key: &Key) {
        let (step, k) = (self.step, self.chosen[Page::Plugins as usize]);
        // With none off, there is no such step.
        let end = OFF - usize::from(self.step(OFF).is_empty());
        match key {
            Key::Left if step == 0 => self.go_home(),
            Key::Left => self.choose_in(step - 1, k),
            Key::Right => self.choose_in((step + 1).min(end), k),
            Key::Up if k > 0 => self.choose_in(step, k - 1),
            Key::Up if step >= ROW => self.choose_in(step - ROW, usize::MAX),
            Key::Down if k + 1 < self.step(step).len() => self.choose_in(step, k + 1),
            Key::Down if step < ROW => self.choose_in((step + ROW).min(end), 0),
            _ => {}
        }
    }

    /// What `plugin` did in all the conversations, in a line, or nothing if
    /// the log says nothing of it.
    fn did(&self, plugin: &str) -> String {
        let of = |t: &Talk| t.did.get(plugin).cloned();
        let all: Vec<Did> = self.seen.conversations.iter().filter_map(of).collect();
        let sum = |what: &str, of: fn(&Did) -> usize| match all.iter().map(of).sum() {
            0 => None,
            n => Some(format!("{what} {n}")),
        };
        let did = [
            sum("replied", |d| d.replies),
            sum("ran", |d| d.calls),
            sum("allowed", |d| d.allowed),
            sum("asked you", |d| d.asked),
            sum("denied", |d| d.denied),
        ];
        let did: Vec<String> = did.into_iter().flatten().collect();
        if did.is_empty() {
            return String::new();
        }
        let talks = count(all.len(), "conversation");
        format!("{}, in {talks}", did.join(" · "))
    }

    /// What a column of the page of data shows.
    fn data(&self, column: usize) -> List {
        let talks = self.column(column);
        let mut note = String::from(match column {
            TRAJECTORIES => "What the agent did, step by step.",
            ENVS => "The files a conversation started from.",
            _ => "An env with a task and a check.\n\nNone yet: eft can't add a check.",
        });
        if column == ENVS && talks.is_empty() {
            note.push_str("\n\nNone yet.");
            // Why, the most common first.
            let mut whys: Vec<(usize, &str)> = Vec::new();
            for why in self
                .column(TRAJECTORIES)
                .iter()
                .filter_map(|t| t.files().err())
            {
                match whys.iter_mut().find(|(_, w)| *w == why) {
                    Some((n, _)) => *n += 1,
                    None => whys.push((1, why)),
                }
            }
            whys.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
            for (n, why) in whys {
                note.push_str(&format!("\n{n}: {}", clean_line(why)));
            }
        }
        let item = |t: &Talk| {
            let about = match column {
                TRAJECTORIES => format!(
                    "{} · {}",
                    count(t.calls, "call"),
                    count(t.allowed + t.denied, "answer")
                ),
                _ => place(t),
            };
            Item::new(task(t), vec![(Style::Dim, about)])
        };
        List {
            title: format!("{} {}", DATA[column], talks.len()),
            note: Some((Style::Dim, note)),
            items: talks.into_iter().map(item).collect(),
        }
    }

    fn items(&self) -> List {
        let seen = &self.seen;
        let unread = seen.unread.first().map(|first| {
            let n = count(seen.unread.len(), "log");
            (
                Style::Error,
                format!("{n} can't be read: {}", clean_line(first)),
            )
        });
        let dim = |text: String| (Style::Dim, text);
        match self.page {
            Page::Archive => List {
                title: count(seen.conversations.len(), "conversation"),
                note: unread,
                items: seen
                    .conversations
                    .iter()
                    .map(|t| {
                        let mut about = vec![dim(format!(
                            "{} · {} · {}",
                            day(t.last),
                            count(t.calls, "call"),
                            place(t)
                        ))];
                        if self.pins.has(&t.id) {
                            about.insert(0, (Style::You, "pinned · ".into()));
                        }
                        let state = words(&t.state);
                        if state != "idle" {
                            about.insert(0, (Style::Ask, format!("{state} · ")));
                        }
                        Item::new(task(t), about)
                    })
                    .collect(),
            },
            Page::Data => {
                let data = self.data(self.column);
                List {
                    note: unread.or(data.note),
                    ..data
                }
            }
            Page::Versions => {
                let agent = match &seen.agent {
                    Ok(agent) => agent,
                    Err(e) => {
                        let why = format!("The agent's source can't be read: {}", clean_line(e));
                        return List {
                            title: "versions".into(),
                            note: Some((Style::Error, why)),
                            items: Vec::new(),
                        };
                    }
                };
                let forks = agent.forks().count();
                let how = "No fork now: `eft cand new` makes one, to change the agent in.";
                let none = (forks == 0).then(|| dim(how.into()));
                List {
                    title: format!(
                        "{} on main, {}",
                        count(agent.versions.len(), "version"),
                        count(forks, "fork")
                    ),
                    note: unread.or(none),
                    items: self.graph(agent),
                }
            }
            Page::Plugins => match self.plugins() {
                Ok(_) => List {
                    title: String::new(),
                    note: None,
                    items: self
                        .step(self.step)
                        .iter()
                        .map(|p| Item::new(clean_line(&p.name), Vec::new()))
                        .collect(),
                },
                Err(e) => List {
                    title: "plugins".into(),
                    note: Some((
                        Style::Error,
                        format!("The plugins can't be read: {}", clean_line(e)),
                    )),
                    items: Vec::new(),
                },
            },
        }
    }

    /// The commits of the agent, each beside its place in the graph.
    fn graph(&self, agent: &Agent) -> Vec<Item> {
        let shown = shown(agent);
        let dirs: Vec<String> = agent.changes.iter().map(Changes::id).collect();
        let mut dirs = dirs.iter();
        let nodes: Vec<Node> = shown
            .iter()
            .map(|shown| match shown {
                Shown::Commit(v) => Node {
                    id: &v.commit.0,
                    parents: v.parents.iter().map(|p| p.0.as_str()).collect(),
                    open: false,
                },
                Shown::Changes(c) => Node {
                    id: dirs.next().map_or("", String::as_str),
                    parents: vec![&c.on.0],
                    open: true,
                },
            })
            .collect();
        let main = agent.versions.first().map_or("", |v| &v.commit.0);
        let drawn = graph::draw(&nodes, main);
        let items = shown.iter().zip(drawn);
        let item = |(shown, drawn): (&Shown, [Vec<graph::Piece>; TALL])| {
            let mut item = match shown {
                Shown::Commit(v) => self.commit(agent, v),
                Shown::Changes(c) => {
                    let files = count(c.files.len(), "file");
                    let about = format!("{files} · eft uses only what is committed");
                    let of = |cand: &&Candidate| cand.dir.as_ref() == Some(&c.dir);
                    let on = match agent.candidates.iter().find(of) {
                        Some(cand) => format!("cand/{}", cand.id),
                        None => "the source".into(),
                    };
                    let name = format!("Not committed in {}", clean_line(&on));
                    Item::new(name, vec![(Style::Dim, about)])
                }
            };
            item.before = drawn.map(|row| {
                let piece = |(lane, c): (usize, char)| (LINES[lane % LINES.len()], c.into());
                row.into_iter().map(piece).collect()
            });
            item
        };
        items.map(item).collect()
    }

    /// A commit in the list: its message, and the branches it is the last
    /// of.
    fn commit(&self, agent: &Agent, v: &Version) -> Item {
        let mut about: Spans = Vec::new();
        let mut say = |style, text: String| {
            about.push((style, text));
            about.push((Style::Dim, " · ".into()));
        };
        if v.commit == agent.live {
            say(Style::Math, "live".into());
        }
        for branch in &v.branches {
            let cand = agent.candidate(branch);
            match cand {
                None if branch == "main" => say(LINES[0], "main".into()),
                None => say(Style::Ask, clean_line(branch)),
                Some(c) => {
                    let style = match c.rejected {
                        Some(_) => Style::Error,
                        None => Style::Ask,
                    };
                    say(style, format!("{} {}", clean_line(branch), c.state));
                }
            }
        }
        let mut rest = format!(
            "{} · {}",
            short(&v.commit),
            day(v.at).split(' ').next().unwrap_or_default()
        );
        match self.seen.ran_on(&v.commit).count() {
            0 => {}
            n => rest.push_str(&format!(" · ran {}", count(n, "time"))),
        }
        about.push((Style::Dim, rest));
        Item::new(clean_line(&v.subject), about)
    }

    /// What a commit opens on.
    fn about_version(&self, agent: &Agent, v: &Version) -> Vec<Spans> {
        let mut out = vec![
            field("version", &v.commit.0),
            field("change", &v.subject),
            field("date", &day(v.at)),
        ];
        if !v.tags.is_empty() {
            out.push(field("tags", &v.tags.join(", ")));
        }
        for branch in &v.branches {
            let far = match agent.apart(v) {
                _ if branch == "main" => String::new(),
                (0, 0) => ", where main is".into(),
                (ahead, behind) => {
                    format!(", {ahead} ahead of main and {behind} behind")
                }
            };
            out.push(field("branch", &format!("{branch}{far}")));
            let Some(c) = agent.candidate(branch) else {
                continue;
            };
            out.push(field("state", &c.state));
            if let Some(why) = &c.rejected {
                out.push(field("rejected", why));
            }
            if let Some(dir) = &c.dir {
                out.push(field("directory", &home_short(&dir.display().to_string())));
            }
        }
        out.push(Vec::new());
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
        // Yes and no to a conversation of two versions count in both.
        let on: Vec<&Talk> = self.seen.ran_on(&v.commit).collect();
        if !on.is_empty() {
            let sum = |of: fn(&Talk) -> u64| thousands(on.iter().map(|t| of(t)).sum());
            out.push(title("Conversations that ran on it"));
            out.push(vec![(
                Style::Dim,
                format!(
                    "you allowed {} calls and denied {}, for {} tokens",
                    sum(|t| t.allowed as u64),
                    sum(|t| t.denied as u64),
                    sum(|t| t.tokens)
                ),
            )]);
            for t in on {
                out.push(field(&day(t.last), &format!("{}  {}", t.id, task(t))));
            }
            out.push(Vec::new());
        }
        out.push(command(&format!("eft run --version {}", short(&v.commit))));
        // Only a commit of main can be gone back to.
        if agent.versions.iter().any(|m| m.commit == v.commit) {
            out.push(command(&format!("eft rollback {}", short(&v.commit))));
        }
        for c in v.branches.iter().filter_map(|b| agent.candidate(b)) {
            out.push(command(&format!("eft cand submit {}", c.id)));
        }
        out
    }

    /// What the chosen one opens on.
    fn details(&self) -> Option<Open> {
        let k = self.chosen[self.at()];
        match self.page {
            Page::Archive => {
                let t = self.seen.conversations.get(k)?;
                Some(self.story(t))
            }
            Page::Data => {
                let t = *self.column(self.column).get(k)?;
                Some(match self.column {
                    TRAJECTORIES => self.story(t),
                    _ => Open::Lines(env(t, &self.store), 0),
                })
            }
            Page::Versions => {
                let agent = self.seen.agent.as_ref().ok()?;
                Some(Open::Lines(
                    match shown(agent).get(k)? {
                        Shown::Commit(version) => self.about_version(agent, version),
                        Shown::Changes(changes) => about_changes(changes),
                    },
                    0,
                ))
            }
            Page::Plugins => {
                let source = self.source.as_deref()?;
                self.plugins().ok()?;
                let mut lines = vec![vec![(Style::Dim, STEPS[self.step].2.into())], Vec::new()];
                let untrained = self.seen.agent.as_ref().ok()?.untrained.as_ref();
                if let Some(plugin) = self.step(self.step).get(k) {
                    lines.extend(about_plugin(plugin, &self.did(&plugin.name), source));
                } else if self.step >= ROW {
                    lines.push(vec![match untrained {
                        Some(e) => (Style::Error, clean_line(e)),
                        None => (Style::Dim, "None yet: train.toml names them.".into()),
                    }]);
                }
                Some(Open::Lines(lines, 0))
            }
        }
    }

    /// How a conversation went, or why its log can't be read.
    fn story(&self, t: &Talk) -> Open {
        match Story::read(&self.store, t) {
            Ok(story) => Open::Story(story),
            Err(e) => Open::Lines(vec![field("conversation", &t.id), field("log", &e)], 0),
        }
    }

    /// Draws the whole screen.
    fn draw(&mut self, buffer: &mut Buffer) {
        let [bar, body, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(buffer.area);
        (self.list, self.pane, self.cards) = (Rect::ZERO, Rect::ZERO, [Rect::ZERO; 4]);
        self.lists = [(Rect::ZERO, 0); 3];
        self.frames = [Rect::ZERO; 3];
        self.steps = [(Rect::ZERO, 0); 8];
        self.gear = Rect::ZERO;
        if self.settings().is_some() {
            return self.draw_settings(buffer);
        }
        if self.home() {
            return self.draw_home(buffer);
        }
        if self.page == Page::Plugins && self.plugins().is_ok() {
            return self.draw_plugins(buffer);
        }
        self.bar(bar, buffer);
        self.choose(|n| n);
        if self.page == Page::Data && !self.inside() {
            self.draw_columns(body, buffer);
            return self.keys(keys, buffer);
        }
        self.load();
        if self.open.is_none() {
            self.focus = Focus::Page;
        }
        let [list, pane] = if self.page == Page::Data {
            [Rect::ZERO, body]
        } else if body.width >= WIDE {
            // The graph of the versions has more to show.
            let list = match self.page {
                Page::Versions => (body.width * 9 / 20).clamp(40, 80),
                _ => (body.width / 3).clamp(34, 56),
            };
            Layout::horizontal([Constraint::Length(list), Constraint::Min(0)]).areas(body)
        } else if self.inside() {
            [Rect::ZERO, body]
        } else {
            [body, Rect::ZERO]
        };
        let (items, chosen) = (self.items(), self.chosen[self.at()]);
        (self.list, self.top) =
            self.draw_list(items, Some(chosen), !self.inside(), self.top, list, buffer);
        self.draw_pane(pane, buffer);
        self.keys(keys, buffer);
    }

    /// The columns of the page of data, each with an arrow to the next, or
    /// only the one that the keys go to if there is no room.
    fn draw_columns(&mut self, area: Rect, buffer: &mut Buffer) {
        let mut at = [Rect::ZERO; 3];
        if area.width >= COLUMNS {
            at = Layout::horizontal([Constraint::Fill(1); 3])
                .spacing(BETWEEN)
                .areas(area);
            for column in &at[1..] {
                let y = area.y + area.height / 2;
                buffer.set_string(column.x - 2, y, "→", look(Style::Dim));
            }
        } else {
            at[self.column] = area;
        }
        self.frames = at;
        for (k, area) in at.into_iter().enumerate() {
            let on = k == self.column;
            let (list, chosen) = if on {
                (self.items(), Some(self.chosen[self.at()]))
            } else {
                (self.data(k), self.related(k))
            };
            self.columns[k] = self.draw_list(list, chosen, on, self.columns[k].1, area, buffer);
        }
    }

    /// The steps of a turn and of training, and what is chosen, in the middle
    /// of the screen, and the keys in its last row.
    fn draw_plugins(&mut self, buffer: &mut Buffer) {
        // There may be fewer since they were read again.
        if self.step == OFF && self.step(OFF).is_empty() {
            self.choose_in(0, 0);
        }
        self.choose(|n| n);
        self.load();
        let all = buffer.area;
        let width = all.width.min(HOME);
        let x = all.x + (all.width - width) / 2;
        let [body, keys] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)])
            .areas(Rect::new(x, all.y, width, all.height));
        // A frame, the names of the steps, and a row for each plugin. If there
        // is no room, those of a turn scroll.
        let most = |steps: std::ops::Range<usize>| {
            let most = steps.map(|k| self.step(k).len()).max().unwrap_or(0);
            3 + most.max(1) as u16
        };
        let training = most(ROW..STEPS.len()).min(3 + LISTED as u16);
        let rest = 2 + training + ABOUT;
        let turn = most(0..ROW).min(body.height.saturating_sub(rest)).max(4);
        let above = body.height.saturating_sub(rest + turn) / 2;
        let mut y = body.y + above;
        let mut row = |high: u16| {
            let row = Rect::new(body.x, y, body.width, high).intersection(body);
            y += high;
            row
        };
        let (name, _) = (row(1), row(1));
        self.bar(name, buffer);
        self.draw_row("Chat", 0, row(turn), buffer);
        self.draw_row("Training", ROW, row(training), buffer);
        self.draw_pane(row(ABOUT), buffer);
        self.keys(Rect::new(all.x, keys.y, all.width, keys.height), buffer);
    }

    /// The steps from `first` on, side by side in a frame, each with its
    /// plugins under its name and an arrow to the next.
    fn draw_row(&mut self, title: &str, first: usize, area: Rect, buffer: &mut Buffer) {
        let lit = (first..first + ROW).contains(&self.step);
        let inner = framed(title, lit, area, buffer);
        let at: [Rect; ROW] = Layout::horizontal([Constraint::Fill(1); ROW]).areas(inner);
        for (k, at) in (first..).zip(at) {
            let plugins = self.step(k);
            if at.height == 0 || (k == OFF && plugins.is_empty()) {
                continue;
            }
            let room = usize::from(at.width).saturating_sub(3);
            let here = k == self.step;
            let style = if here { Style::Bold } else { Style::Dim };
            buffer.set_stringn(at.x + 2, at.y, STEPS[k].0, room, look(style));
            // The last of a turn, and what is off, are at the end.
            if k + 1 < first + ROW && k + 1 != OFF {
                buffer.set_string(at.right() - 1, at.y, "→", look(Style::Dim));
            }
            let list = Rect::new(at.x, at.y + 1, at.width, at.height - 1);
            let chosen = here.then_some(self.chosen[Page::Plugins as usize]);
            let top = chosen.map_or(0, |c| (c + 1).saturating_sub(list.height.into()));
            if plugins.is_empty() {
                let bar = if here { "▌ " } else { "  " };
                buffer.set_stringn(list.x, list.y, bar, 2, look(Style::You));
                buffer.set_stringn(list.x + 2, list.y, "none", room, look(Style::Border));
            }
            for (n, (p, y)) in plugins.iter().skip(top).zip(list.rows()).enumerate() {
                let style = match p.is {
                    Some(_) => Style::Plain,
                    None => Style::Error,
                };
                let mut name =
                    Line::from(spans(&one_row(&vec![(style, clean_line(&p.name))], room)));
                if chosen == Some(top + n) {
                    buffer.set_string(y.x, y.y, "▌", look(Style::You));
                    name = name.style(Look::new().add_modifier(Modifier::BOLD));
                }
                buffer.set_line(y.x + 2, y.y, &name, room as u16);
            }
            self.steps[k] = (list, top);
        }
    }

    /// What opens the settings, at the end of the row just above the cards, or
    /// of the row of the name if there is no other: over the corner of the last
    /// card in their first row, as far inside it as the name is on the left.
    fn draw_gear(&mut self, row: Rect, buffer: &mut Buffer) {
        let gear = Line::from(Span::styled(GEAR, look(Style::Dim)));
        let wide = gear.width() as u16;
        // It covers nothing in a row with no room.
        if row.height == 0 || row.width < 8 * wide {
            return;
        }
        self.gear = Rect::new(row.right() - wide - 1, row.y, wide, 1);
        gear.render(self.gear, buffer);
    }

    /// The settings, in the middle of the screen, and the keys in its last
    /// row.
    fn draw_settings(&mut self, buffer: &mut Buffer) {
        let all = buffer.area;
        let high = self.settings().map_or(0, Settings::height) + 2;
        let width = all.width.min(SETTINGS);
        let x = all.x + (all.width - width) / 2;
        let [body, keys] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)])
            .areas(Rect::new(x, all.y, width, all.height));
        // The name, an empty row and the frame.
        let above = body.height.saturating_sub(high + 2) / 2;
        let gap = u16::from(body.height >= high + 2);
        let [_, name, _, frame, _] = Layout::vertical([
            Constraint::Length(above),
            Constraint::Length(1),
            Constraint::Length(gap),
            Constraint::Max(high),
            Constraint::Min(0),
        ])
        .areas(body);
        self.bar(name, buffer);
        let inner = framed("", true, frame, buffer);
        if let Some(Over::Settings(settings)) = &mut self.over {
            settings.draw(inner, buffer);
        }
        self.keys(Rect::new(all.x, keys.y, all.width, keys.height), buffer);
    }

    /// The name of the program and the page, which go back to the cards.
    fn bar(&mut self, area: Rect, buffer: &mut Buffer) {
        let mut line = vec![Span::raw(" ")];
        for (style, c) in tui::draw::gradient("eft") {
            line.push(Span::styled(c, look(style).add_modifier(Modifier::BOLD)));
        }
        let page = match self.settings() {
            Some(_) => Some("Settings"),
            None if self.home() => None,
            None => Some(PAGES[self.at()].1),
        };
        if let Some(page) = page {
            line.push(Span::styled(" › ", look(Style::Dim)));
            line.push(Span::styled(page, look(Style::Bold)));
        }
        let line = Line::from(line);
        self.name = Rect::new(area.x, area.y, line.width() as u16, 1).intersection(area);
        line.render(area, buffer);
    }

    /// The name, the cards and the box, in the middle of the screen, and the
    /// keys in its last row.
    fn draw_home(&mut self, buffer: &mut Buffer) {
        let all = buffer.area;
        let width = all.width.min(HOME);
        self.across = if width >= TWO_BY_TWO { 2 } else { 1 };
        let x = all.x + (all.width - width) / 2;
        let [body, keys] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)])
            .areas(Rect::new(x, all.y, width, all.height));
        // The name, the cards, and a box of one row, each with an empty row
        // before the next. A longer message grows the box down, so that
        // nothing moves while you type.
        let cards = CARD * (PAGES.len() / self.across) as u16;
        let most = self.sections().iter().map(Vec::len).max().unwrap_or(0);
        // Under it the lists, each with its name, if there is room.
        let lists = 1 + 1 + most.clamp(1, LISTED) as u16;
        let high = 1 + 1 + cards + 1 + 3;
        let high = (high + lists).min(body.height.max(high));
        let above = body.height.saturating_sub(high) / 2;
        let gap = u16::from(body.height >= high);
        let [_, name, under, rest] = Layout::vertical([
            Constraint::Length(above),
            Constraint::Length(1),
            Constraint::Length(gap),
            Constraint::Min(0),
        ])
        .areas(body);
        self.bar(name, buffer);
        self.draw_gear(if gap > 0 { under } else { name }, buffer);
        self.draw_cards(rest, buffer);
        self.keys(keys, buffer);
    }

    /// A card for each page, and the box that starts a conversation.
    fn draw_cards(&mut self, area: Rect, buffer: &mut Buffer) {
        // The box first, and the cards in the room above it.
        let high = self.start.height(area.width).min(area.height);
        let whole = area;
        let mut area = area;
        area.height -= high;
        let count = PAGES.len() / self.across;
        let rows = vec![Constraint::Max(CARD); count];
        let rows = Layout::vertical(rows).split(area);
        let columns = Layout::horizontal(vec![Constraint::Fill(1); self.across]);
        let cards = rows.iter().flat_map(|row| columns.split(*row).to_vec());
        for (card, at) in self.cards.iter_mut().zip(cards) {
            *card = at;
        }
        for (k, (page, name)) in PAGES.into_iter().enumerate() {
            let lit = page == self.page && self.focus == Focus::Cards;
            let inner = framed(name, lit, self.cards[k], buffer);
            let width = usize::from(inner.width).saturating_sub(2);
            let mut about = self.about(page);
            // With no room for all, what needs you is the last to go.
            if inner.height < 3 && page != Page::Data && !about[2].is_empty() {
                about.swap(1, 2);
            }
            for (row, y) in about.iter().zip(inner.top()..inner.bottom()) {
                let line = Line::from(spans(&one_row(row, width)));
                buffer.set_line(inner.x + 1, y, &line, width as u16);
            }
        }
        let cards = self.cards[0].union(self.cards[PAGES.len() - 1]);
        axolotl::draw(cards, self.pose, buffer);
        // Under the cards, with an empty row if there is one.
        let cards = (CARD * count as u16 + 1).min(area.height);
        let place = Rect::new(area.x, area.y + cards, area.width, high);
        self.start.draw(place, self.focus == Focus::Start, buffer);
        let under = (self.start.bottom() + 1).min(whole.bottom());
        let lists = Rect::new(area.x, under, area.width, whole.bottom() - under);
        self.draw_lists(lists, buffer);
        self.start.draw_picker(whole, self.now, buffer);
    }

    /// The conversations under the box, in three lists side by side, each
    /// with its name above it.
    fn draw_lists(&mut self, area: Rect, buffer: &mut Buffer) {
        if area.height < 2 || area.width < TWO_BY_TWO {
            return;
        }
        let place = self.place();
        let columns: [Rect; 3] = Layout::horizontal([Constraint::Fill(1); 3])
            .spacing(2)
            .areas(area);
        let mut lists = self.lists;
        for (k, (talks, column)) in self.sections().iter().zip(columns).enumerate() {
            let style = match k {
                recent::NEEDS if !talks.is_empty() => Style::Ask,
                _ => Style::Dim,
            };
            let name = look(style).add_modifier(Modifier::BOLD);
            let width = usize::from(column.width) - 2;
            buffer.set_string(column.x + 2, column.y, recent::NAMES[k], name);
            let rows = Rect::new(
                column.x,
                column.y + 1,
                column.width,
                (column.height - 1).min(LISTED as u16),
            );
            if talks.is_empty() {
                buffer.set_string(rows.x + 2, rows.y, "none", look(Style::Border));
            }
            let chosen = place.filter(|(list, _)| *list == k).map(|(_, row)| row);
            // The chosen one is in sight.
            let top = chosen.map_or(0, |c| (c + 1).saturating_sub(rows.height.into()));
            for (row, (t, y)) in talks
                .iter()
                .skip(top)
                .zip(rows.top()..rows.bottom())
                .enumerate()
            {
                let (style, when) = recent::when(t, self.now);
                let room = width.saturating_sub(when.len() + 2);
                let mut name = Line::from(spans(&one_row(&vec![(Style::Plain, task(t))], room)));
                if chosen == Some(top + row) {
                    buffer.set_string(rows.x, y, "▌", look(Style::You));
                    name = name.style(Look::new().add_modifier(Modifier::BOLD));
                }
                if let Some(renaming) = self.renaming(&t.id, room) {
                    name = renaming;
                }
                buffer.set_line(rows.x + 2, y, &name, room as u16);
                let x = rows.right().saturating_sub(when.len() as u16);
                buffer.set_string(x, y, when, look(style));
            }
            lists[k] = (rows, top);
        }
        self.lists = lists;
    }

    /// The plugins of the version that runs.
    fn plugins(&self) -> Result<&[Plugin], &str> {
        let agent = self.seen.agent.as_ref().map_err(String::as_str)?;
        let plugins = agent.plugins.as_ref();
        plugins.map(Vec::as_slice).map_err(String::as_str)
    }

    /// What the card of `page` says, a row each: how many there are, a word
    /// about them, and only then what is wrong or waits for you.
    fn about(&self, page: Page) -> [Spans; 3] {
        let seen = &self.seen;
        let bold = |text: String| vec![(Style::Bold, text)];
        let dim = |text: String| vec![(Style::Dim, text)];
        let error = |text: String| vec![(Style::Error, text)];
        match page {
            Page::Archive => {
                let all = &seen.conversations;
                let week = self.now.saturating_sub(WEEK_MS);
                let lately = all.iter().filter(|t| t.last.as_ms() >= week).count();
                let unread = seen.unread.len();
                [
                    bold(count(all.len(), "conversation")),
                    dim(format!("{lately} this week")),
                    if unread > 0 {
                        error(format!("{} can't be read", count(unread, "log")))
                    } else {
                        Vec::new()
                    },
                ]
            }
            Page::Data => [
                bold(match self.column(TRAJECTORIES).len() {
                    1 => "1 trajectory".into(),
                    n => format!("{n} trajectories"),
                }),
                dim(count(self.column(ENVS).len(), "env")),
                dim(count(self.column(RL_ENVS).len(), "RL env")),
            ],
            Page::Versions => {
                let agent = match &seen.agent {
                    Ok(agent) => agent,
                    Err(e) => return [error(clean_line(e)), Vec::new(), Vec::new()],
                };
                let is = agent.versions.iter().find(|v| v.commit == agent.live);
                let tag = is.and_then(|v| v.tags.last());
                let yours = tag.map_or_else(|| short(&agent.live), |tag| clean_line(tag));
                let mut open = Vec::new();
                let forks = agent.forks().count();
                if forks > 0 {
                    open.push(count(forks, "fork"));
                }
                if !agent.changes.is_empty() {
                    open.push("not all committed".into());
                }
                [
                    bold(count(agent.versions.len(), "version")),
                    dim(format!("eft {} · yours {yours}", env!("CARGO_PKG_VERSION"))),
                    if open.is_empty() {
                        Vec::new()
                    } else {
                        vec![(Style::Ask, open.join(" · "))]
                    },
                ]
            }
            Page::Plugins => match self.plugins() {
                Ok(all) => {
                    let missing = all.iter().filter(|p| p.is.is_none()).count();
                    let off = all.iter().filter(|p| p.on.is_empty()).count();
                    let have = all.len() - missing;
                    [
                        bold(count(have, "plugin")),
                        dim(format!("{} active", have - off)),
                        if missing > 0 {
                            error(format!("{missing} missing"))
                        } else {
                            Vec::new()
                        },
                    ]
                }
                Err(e) => [error(clean_line(e)), Vec::new(), Vec::new()],
            },
        }
    }

    /// The keys that do something now, each with what it does.
    fn does(&self) -> &'static [(&'static str, &'static str)] {
        match &self.over {
            Some(Over::Settings(settings)) => return settings.keys(),
            Some(Over::Rename(_)) => return &[("enter", "save"), ("esc", "cancel")],
            Some(Over::Delete(_)) => return &[("y", "delete"), ("esc", "keep")],
            None => {}
        }
        let story = matches!(self.open, Some((.., Open::Story(_))));
        match &self.focus {
            Focus::Start if self.start.picking() => &[
                ("↑↓", "choose"),
                ("enter", "take"),
                ("tab", "go in"),
                ("esc", "back"),
            ],
            Focus::Start => &[
                ("enter", "start"),
                ("tab", "folder"),
                ("↑", "cards"),
                ("↓", "conversations"),
                ("/exit", "leave"),
            ],
            Focus::Listed(_) => &[
                ("←→↑↓", "choose"),
                ("enter", "open"),
                ("p", "pin"),
                ("R", "rename"),
                ("n", "new chat"),
                ("q", "leave"),
            ],
            Focus::Cards => &[
                ("n", "new chat"),
                ("←→↑↓", "choose"),
                ("enter", "open"),
                ("s", "settings"),
                ("r", "read again"),
                ("q", "leave"),
            ],
            Focus::Page => match self.page {
                Page::Data => &[
                    ("←→", "column"),
                    ("↑↓", "choose"),
                    ("enter", "open"),
                    ("esc", "home"),
                    ("r", "read again"),
                    ("q", "leave"),
                ],
                Page::Plugins => &[
                    ("←→↑↓", "choose"),
                    ("esc", "home"),
                    ("r", "read again"),
                    ("q", "leave"),
                ],
                Page::Archive if story => &[
                    ("↑↓", "choose"),
                    ("enter", "continue"),
                    ("→", "read"),
                    ("p", "pin"),
                    ("R", "rename"),
                    ("D", "delete"),
                    ("esc", "home"),
                    ("q", "leave"),
                ],
                Page::Archive | Page::Versions => &[
                    ("↑↓", "choose"),
                    ("enter", "open"),
                    ("esc", "home"),
                    ("r", "read again"),
                    ("q", "leave"),
                ],
            },
            Focus::Inside if !story => &[("↑↓", "scroll"), ("esc", "list"), ("q", "leave")],
            Focus::Inside if self.page == Page::Data => &[
                ("↑↓", "part"),
                ("space", "open or close"),
                ("a", "all"),
                ("n p", "turn"),
                ("esc", "data"),
                ("q", "leave"),
            ],
            Focus::Inside => &[
                ("↑↓", "part"),
                ("space", "open or close"),
                ("a", "all"),
                ("n p", "turn"),
                ("enter", "continue"),
                ("esc", "list"),
                ("q", "leave"),
            ],
        }
    }

    /// The last row: what it does now or why it could not, or else the keys.
    fn keys(&self, area: Rect, buffer: &mut Buffer) {
        if let Some(does) = self.busy {
            let line = Span::styled(does, look(Style::Ask));
            return in_the_middle(vec![line], area, buffer);
        }
        if matches!(self.over, Some(Over::Delete(_)))
            || self.settings().is_some_and(Settings::deleting)
        {
            let ask = Span::styled("Delete it for good?", look(Style::Error));
            return in_the_middle(self.said(vec![ask]), area, buffer);
        }
        if let Some(why) = &self.failed {
            let why = vec![(Style::Error, clean_line(why))];
            let row = one_row(&why, usize::from(area.width));
            return in_the_middle(spans(&row), area, buffer);
        }
        let mut line = Vec::new();
        if self.copied {
            line.push(Span::styled("Copied", look(Style::Math)));
        }
        if self.settings().is_some_and(|s| s.saved) {
            line.push(Span::styled("Saved", look(Style::Math)));
        }
        in_the_middle(self.said(line), area, buffer);
    }

    /// `line`, and after it the keys.
    fn said(&self, mut line: Vec<Span<'static>>) -> Vec<Span<'static>> {
        for (key, does) in self.does() {
            if !line.is_empty() {
                line.push(Span::raw("   "));
            }
            line.push(Span::styled(*key, look(Style::Bold)));
            line.push(Span::styled(format!(" {does}"), look(Style::Dim)));
        }
        line
    }

    /// A list, with the chosen one in sight. The keys go to it if it is
    /// `lit`, and `top` is the first one it showed. Says where its rows are,
    /// and the first one it shows now.
    fn draw_list(
        &self,
        list: List,
        chosen: Option<usize>,
        lit: bool,
        top: usize,
        area: Rect,
        buffer: &mut Buffer,
    ) -> (Rect, usize) {
        let List { title, note, items } = list;
        let mut inner = framed(&title, lit, area, buffer);
        if let Some((style, note)) = note {
            let rows = wrapped(&vec![(style, note)], inner.width);
            let [above, rest] = Layout::vertical([
                Constraint::Length(rows.len() as u16 + 1),
                Constraint::Min(0),
            ])
            .areas(inner);
            Paragraph::new(rows).render(above, buffer);
            inner = rest;
        }
        let fit = (usize::from(inner.height) + 1) / TALL;
        let fit = fit.max(1);
        let top = chosen.map_or(top, |c| top.min(c).max((c + 1).saturating_sub(fit)));
        // No empty room under the last while there are more above.
        let top = top.min(items.len().saturating_sub(fit));
        let width = usize::from(inner.width).saturating_sub(3);
        for (k, item) in items.iter().enumerate().skip(top).take(fit) {
            let y = inner.y + ((k - top) * TALL) as u16;
            let on = chosen == Some(k);
            // Room for what is drawn before it, and at least half for it.
            let far = item.before.iter().map(|b| Line::from(line(b)).width());
            let far = far.max().unwrap_or(0).min(width / 2);
            for (before, y) in item.before.iter().zip(y..inner.bottom()) {
                buffer.set_line(inner.x + 2, y, &Line::from(line(before)), far as u16);
            }
            let width = width - far;
            let name = one_row(&vec![(Style::Plain, item.name.clone())], width);
            let mut name = Line::from(spans(&name));
            let talk = self.seen.conversations.get(k);
            if self.page == Page::Archive
                && let Some(renaming) = talk.and_then(|t| self.renaming(&t.id, width))
            {
                name = renaming;
            }
            let about = Line::from(spans(&one_row(&item.about, width)));
            let bar = if lit { Style::You } else { Style::Border };
            for (line, y) in [(name, y), (about, y + 1)] {
                if y >= inner.bottom() {
                    break;
                }
                if on {
                    buffer.set_string(inner.x, y, "▌", look(bar));
                }
                buffer.set_line(inner.x + 2 + far as u16, y, &line, width as u16);
            }
            if on {
                let row = Rect::new(inner.x, y, inner.width, 1).intersection(inner);
                buffer.set_style(row, Look::new().add_modifier(Modifier::BOLD));
            }
        }
        scrollbar(area, items.len(), top, fit, buffer);
        (inner, top)
    }

    /// What is chosen.
    fn draw_pane(&mut self, area: Rect, buffer: &mut Buffer) {
        self.pane = area;
        let name = {
            let k = self.chosen[self.at()];
            self.items().items.into_iter().nth(k).map(|i| i.name)
        };
        let inside = self.inside();
        let mut inner = framed(&name.unwrap_or_default(), inside, area, buffer);
        // A column between it and the scrollbar.
        inner.width = inner.width.saturating_sub(1);
        // What was selected is not in the same place at another width.
        if inner.width != self.inner.width {
            self.unselect();
        }
        self.inner = inner;
        let height = usize::from(inner.height);
        let (all, top) = match &mut self.open {
            Some((.., Open::Story(story))) => {
                story.draw(inner, buffer, inside);
                story.place()
            }
            Some((.., Open::Lines(lines, top))) => {
                let rows: Vec<Line> = lines.iter().flat_map(|l| wrapped(l, inner.width)).collect();
                let all = rows.len();
                *top = (*top).min(all.saturating_sub(height));
                let shown: Vec<Line> = rows.into_iter().skip(*top).take(height).collect();
                Paragraph::new(shown).render(inner, buffer);
                (all, *top)
            }
            None => (0, 0),
        };
        if let Some(selection) = self.selection.filter(Selection::moved) {
            let shown = (&self.text().0[..], self.framed());
            copy::mark(&selection, shown, top, inner, buffer);
        }
        scrollbar(area, all, top, height, buffer);
    }
}

/// `text`, as it is, as spans.
fn line(text: &Spans) -> Vec<Span<'static>> {
    let span = |(style, text): &(Style, String)| Span::styled(text.clone(), look(*style));
    text.iter().map(span).collect()
}

/// Draws `line` in the middle of `area`, or from its start if it is wider.
fn in_the_middle(line: Vec<Span>, area: Rect, buffer: &mut Buffer) {
    let line = Line::from(line);
    let before = area.width.saturating_sub(line.width() as u16) / 2;
    buffer.set_line(area.x + before, area.y, &line, area.width - before);
}

/// Draws a frame in `area`, lit if the keys go to what is in it, and
/// returns the room in it.
fn framed(title: &str, lit: bool, area: Rect, buffer: &mut Buffer) -> Rect {
    let (edge, name) = match lit {
        true => (Style::You, look(Style::Bold)),
        false => (Style::Border, look(Style::Dim)),
    };
    let room = usize::from(area.width).saturating_sub(6);
    let title = one_row(&vec![(Style::Plain, title.to_string())], room);
    let title = format!(" {} ", tui::draw::plain(&title));
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(look(edge));
    if !title.trim().is_empty() {
        block = block.title(Span::styled(title, name));
    }
    let inner = block.inner(area);
    block.render(area, buffer);
    inner
}

/// A scrollbar on the right edge of the frame in `area`, if not all of it
/// is shown.
fn scrollbar(area: Rect, all: usize, top: usize, shown: usize, buffer: &mut Buffer) {
    if all <= shown || area.height < 3 {
        return;
    }
    let mut state = ScrollbarState::new(all - shown + 1)
        .position(top)
        .viewport_content_length(shown);
    let edge = Rect::new(area.x, area.y + 1, area.width, area.height - 2);
    Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(None)
        .thumb_symbol("┃")
        .thumb_style(look(Style::Dim))
        .render(edge, buffer, &mut state);
}

impl Item {
    fn new(name: String, about: Spans) -> Item {
        let before = Default::default();
        Item {
            name,
            about,
            before,
        }
    }
}

impl Changes {
    /// A name of its own in the graph, which no commit has.
    fn id(&self) -> String {
        format!("in {}", self.dir.display())
    }
}

impl Agent {
    /// The branches beside `main`.
    fn forks(&self) -> impl Iterator<Item = &String> {
        let all = self.graph.iter().flat_map(|v| &v.branches);
        all.filter(|branch| *branch != "main")
    }

    /// The candidate whose branch this is.
    fn candidate(&self, branch: &str) -> Option<&Candidate> {
        let id = branch.strip_prefix("cand/")?;
        self.candidates.iter().find(|c| c.id == id)
    }

    /// How many commits `v` has that `main` does not, and the other way.
    fn apart(&self, v: &Version) -> (usize, usize) {
        let made_from =
            |v: &'_ Version| -> Vec<String> { v.parents.iter().map(|p| p.0.clone()).collect() };
        let all: Vec<(String, Vec<String>)> = self
            .graph
            .iter()
            .map(|v| (v.commit.0.clone(), made_from(v)))
            .collect();
        let parents = all
            .iter()
            .map(|(id, from)| (id.as_str(), from.iter().map(String::as_str).collect()))
            .collect();
        let main = self.versions.first().map_or("", |v| &v.commit.0);
        graph::apart(&parents, &v.commit.0, main)
    }
}

/// The commits of `agent`, the latest first, and what is not committed just
/// before the commit it was changed from.
fn shown(agent: &Agent) -> Vec<Shown<'_>> {
    let mut all = Vec::new();
    for v in &agent.graph {
        let on = agent.changes.iter().filter(|c| c.on == v.commit);
        all.extend(on.map(Shown::Changes));
        all.push(Shown::Commit(v));
    }
    all
}

/// What changes that are not committed open on.
fn about_changes(c: &Changes) -> Vec<Spans> {
    const FILES: usize = 30;
    let dir = home_short(&c.dir.display().to_string());
    let mut out = vec![
        field("directory", &dir),
        field("changed from", &short(&c.on)),
        Vec::new(),
        title("Files that are not committed"),
    ];
    let files = c.files.iter().take(FILES);
    out.extend(files.map(|file| vec![(Style::Plain, clean_line(file))]));
    if c.files.len() > FILES {
        let more = format!("… {} more", c.files.len() - FILES);
        out.push(vec![(Style::Dim, more)]);
    }
    out.push(Vec::new());
    out.push(title("To make a version of them"));
    out.push(command(&format!("cd {dir} && git add -A && git commit")));
    out
}

/// What a plugin is, what it `did`, and where it is in `source`.
fn about_plugin(p: &Plugin, did: &str, source: &Path) -> Vec<Spans> {
    let Some(is) = &p.is else {
        let why = match p.on.first() {
            Some(&"attributor" | &"search" | &"resolver" | &"validator") => {
                "train.toml names it, but it is not in the source."
            }
            _ => "eft.toml names it, but it is not in plugins/: eft can't start.",
        };
        return vec![vec![(Style::Error, why.into())]];
    };
    let source = source.join(&is.path).display().to_string();
    let rows = [
        (Style::Plain, clean_line(&is.description)),
        (Style::Plain, did.into()),
        (Style::Dim, clean_line(&home_short(&source))),
    ];
    let rows = rows.into_iter().filter(|(_, text)| !text.is_empty());
    rows.map(|row| vec![row]).collect()
}

/// What an env opens on: its files and how to get them, and what there is
/// of a task and a check, which an RL env has too.
fn env(t: &Talk, store: &Path) -> Vec<Spans> {
    let mut out = vec![field("conversation", &t.id), field("workspace", &place(t))];
    if let Ok(commit) = t.files() {
        let left = match t.snapshot.as_ref().map_or(0, |s| s.left_out) {
            0 => String::new(),
            n => format!(", with {n} left out"),
        };
        out.push(field("files", &format!("{}{left}", commit.0)));
    }
    out.push(field("check", "none: there is no way to name one yet"));
    out.push(Vec::new());
    out.push(title("Task"));
    let task = t.said.iter().take(1).flat_map(|said| said.lines());
    out.extend(task.map(|l| vec![(Style::You, clean_line(l))]));
    if let Ok(commit) = t.files() {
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
        (Style::Plain, clean_line(value)),
    ]
}

pub(crate) fn title(text: &str) -> Spans {
    vec![(Style::Bold, text.into())]
}

pub(crate) fn command(text: &str) -> Spans {
    vec![(Style::Code, clean_line(text))]
}

/// `text` in rows as wide as there is room.
fn wrapped(text: &Spans, width: u16) -> Vec<Line<'static>> {
    let last = text.len().saturating_sub(1);
    let mut out = Printed::default();
    for (k, (style, text)) in text.iter().enumerate() {
        // The other rows of a field are under its value.
        match k < last {
            true => out.lead(*style, text),
            false => out.print(*style, text),
        }
    }
    out.print(Style::Plain, "\n");
    let rows = out.rows(usize::from(width));
    rows.iter().map(|row| Line::from(spans(row))).collect()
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
    clean_line(&home_short(t.workspace.as_deref().unwrap_or("-")))
}

/// What a conversation is called: its name, or the first line you sent.
fn task(t: &Talk) -> String {
    if let Some(name) = &t.name {
        return clean_line(name);
    }
    let first = t
        .said
        .first()
        .and_then(|s| s.lines().find(|l| !l.trim().is_empty()));
    clean_line(first.unwrap_or("(nothing sent)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::tests::settings;
    use crate::start::Folder;
    use tui::buffer::snapshot;
    use types::{ConversationState, Snapshot};

    fn at(day: u32) -> Timestamp {
        format!("2026-12-{day:02}T10:15:02.123Z").parse().unwrap()
    }

    fn commit(c: char) -> Commit {
        Commit(c.to_string().repeat(40))
    }

    fn plugin(name: &str, description: &str, on: &[&'static str]) -> Plugin {
        Plugin {
            name: name.into(),
            is: Some(versions::Installed {
                name: name.into(),
                path: format!("plugins/{name}"),
                description: description.into(),
            }),
            on: on.to_vec(),
        }
    }

    fn talk(id: &str, day: u32, version: char, said: &[&str]) -> Talk {
        Talk {
            id: id.into(),
            name: None,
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
            did: Default::default(),
            live: false,
            size: 0,
        }
    }

    /// Four conversations, one of them an env, and two
    /// versions with a fork of the first, which has changes that are not
    /// committed too. As it opens.
    fn opened() -> Control {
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
            parents: if c == 'a' {
                Vec::new()
            } else {
                vec![commit('a')]
            },
            branches: match c {
                'b' => vec!["main".into()],
                'c' => vec!["cand/3f9a1c2e".into()],
                _ => Vec::new(),
            },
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
                graph: vec![
                    version('c', 3, &[], "Try another policy"),
                    version('b', 2, &["h/2026-12-02.1"], "Add policy-no-rm"),
                    version('a', 1, &[], "eft init"),
                ],
                changes: vec![Changes {
                    dir: "/c/3f9a1c2e".into(),
                    on: commit('c'),
                    files: vec!["eft.toml".into(), "new \u{1b}[2J.md".into()],
                }],
                candidates: vec![Candidate {
                    state: "rejected".into(),
                    id: "3f9a1c2e".into(),
                    commit: commit('c'),
                    dir: Some("/c/3f9a1c2e".into()),
                    rejected: Some("it does not build".into()),
                }],
                plugins: Ok(vec![
                    plugin("policy-base", "Allows reads in the workspace.", &["policy"]),
                    plugin("model-http", "", &["model", "context"]),
                    Plugin {
                        name: "tool-typo".into(),
                        is: None,
                        on: vec!["tool"],
                    },
                    plugin("tool-old", "An old \x1b[2J tool.", &[]),
                ]),
                untrained: None,
            }),
            unread: Vec::new(),
        };
        let now = at(4).as_ms() + 3 * 60 * 60 * 1000;
        Control::new(
            seen,
            "/s".into(),
            Some("/no/source".into()),
            "/w/app".into(),
            now,
        )
    }

    /// The same, on the cards.
    fn home() -> Control {
        let mut control = opened();
        control.key(Key::Up);
        control
    }

    /// The same, on the first page.
    fn control() -> Control {
        let mut control = home();
        control.key(Key::Char('1'));
        control
    }

    /// The screen after `keys`, on `width` by `height`.
    fn drawn(control: &mut Control, keys: &[Key], width: u16, height: u16) -> Buffer {
        for key in keys {
            control.key(key.clone());
        }
        let mut buffer = Buffer::empty(Rect::new(0, 0, width, height));
        control.draw(&mut buffer);
        buffer
    }

    /// A click: down, then up.
    fn click(control: &mut Control, col: u16, row: u16) {
        for what in [MouseDid::Press, MouseDid::Release] {
            assert_eq!(control.key(mouse(what, col, row)), Then::Stay);
        }
    }

    fn after(control: &mut Control, keys: &[Key], width: u16, height: u16) -> String {
        snapshot(&drawn(control, keys, width, height), false)
    }

    fn press(col: u16, row: u16) -> Key {
        mouse(MouseDid::Press, col, row)
    }

    fn mouse(what: MouseDid, col: u16, row: u16) -> Key {
        Key::Mouse(Mouse { what, col, row })
    }

    #[test]
    fn each_page_wide_and_narrow() {
        let mut all: Vec<String> = ['1', '2', '3', '4']
            .iter()
            .flat_map(|&page| [(110, 16), (44, 12)].map(|(w, h)| (page, w, h)))
            .map(|(page, w, h)| after(&mut control(), &[Key::Char(page)], w, h))
            .collect();
        // Once with how it looks.
        let looks = drawn(&mut control(), &[Key::Char('2')], 100, 9);
        all.push(snapshot(&looks, true));
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn what_one_of_each_page_opens_on() {
        let rows = [
            // An env, changes, a fork, and a version.
            vec![Key::Char('2'), Key::Right, Key::Enter],
            vec![Key::Char('3'), Key::Enter],
            vec![Key::Char('3'), Key::Down, Key::Enter],
            vec![Key::Char('3'), Key::Down, Key::Down, Key::Enter],
            // A plugin, one that says nothing, one that is missing, one that
            // is off, and a step with none.
            vec![Key::Char('4'), Key::Right, Key::Right],
            vec![Key::Char('4')],
            vec![Key::Char('4'), Key::Right, Key::Right, Key::Right],
            vec![
                Key::Char('4'),
                Key::Right,
                Key::Right,
                Key::Right,
                Key::Down,
            ],
            vec![Key::Char('4'), Key::Down],
        ];
        let all = rows.map(|keys| after(&mut control(), &keys, 80, 20));
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn the_columns_of_data_mark_the_same_conversation() {
        let mut c = control();
        // The second trajectory is the only env, so it is marked there.
        let mut all = vec![snapshot(
            &drawn(&mut c, &[Key::Char('2'), Key::Down], 110, 14),
            true,
        )];
        c.key(Key::Right);
        assert_eq!((c.column, c.chosen[1]), (1, 0));
        // Back on the same one, and not on the first.
        c.key(Key::Left);
        assert_eq!((c.column, c.chosen[1]), (0, 1));
        // Right stops at the last, which is empty: nothing opens.
        for _ in 0..3 {
            c.key(Key::Right);
        }
        c.key(Key::Enter);
        assert_eq!((c.column, c.inside()), (2, false));
        // From the first, left goes home, and Escape does from any.
        c.key(Key::Escape);
        assert!(c.home());
        c.go(1);
        for _ in 0..3 {
            c.key(Key::Left);
        }
        assert!(c.home());
        // With no files kept, it says why.
        for t in &mut c.seen.conversations {
            t.snapshot = None;
        }
        all.push(after(&mut c, &[Key::Up, Key::Char('2')], 80, 16));
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn what_is_read_again_keeps_what_is_chosen_on_each_page() {
        for (page, name) in PAGES {
            let mut c = control();
            c.go(page as usize);
            (c.step, c.chosen) = (3, [1, 1, 1, 0]);
            let was = c.all(page)[c.chosen[page as usize]].clone();
            let mut seen = opened().seen;
            seen.conversations
                .insert(0, talk("conv_new", 5, 'b', &["New"]));
            let agent = seen.agent.as_mut().unwrap();
            let new = Version {
                commit: commit('d'),
                ..agent.graph[0].clone()
            };
            agent.graph.insert(0, new);
            let plugins = agent.plugins.as_mut().unwrap();
            plugins.insert(0, plugin("tool-new", "", &["tool"]));
            c.renew(seen, c.now);
            let k = c.chosen[page as usize];
            assert_eq!(c.all(page)[k], was, "{name}");
            assert_ne!(k, 0, "{name}: it moved down");
        }
    }

    #[test]
    fn a_click_in_a_column_of_data_opens_one() {
        let mut c = control();
        let shown = after(&mut c, &[Key::Char('2')], 110, 16);
        let row = shown.lines().position(|l| l.contains("Write a parser"));
        let row = row.unwrap() as u16;
        // In the empty column nothing opens, but the keys go there.
        after(&mut c, &[press(80, row)], 110, 16);
        assert_eq!((c.column, c.inside()), (2, false));
        // The env is the first of its column.
        let env = shown.lines().position(|l| {
            let cells: Vec<char> = l.chars().collect();
            cells[40..].iter().collect::<String>().contains("Write")
        });
        let shown = after(&mut c, &[press(45, env.unwrap() as u16)], 110, 16);
        assert!(c.inside() && c.column == 1);
        assert!(shown.contains(&"5".repeat(40)), "{shown}");
        // Left goes back to the column, and then to the one before.
        c.key(Key::Left);
        assert_eq!((c.column, c.inside()), (1, false));
        c.key(Key::Left);
        assert_eq!(c.column, 0);
    }

    #[test]
    fn the_plugins_are_in_the_steps_of_a_turn_and_of_training() {
        let mut c = control();
        let policy = Did {
            allowed: 2,
            asked: 1,
            ..Did::default()
        };
        for t in c.seen.conversations.iter_mut().take(2) {
            t.did = [("policy-base".into(), policy.clone())].into();
        }
        let missing = Plugin {
            is: None,
            ..plugin("no-task-ids", "", &["validator"])
        };
        let agent = c.seen.agent.as_mut().ok().unwrap();
        agent.plugins.as_mut().unwrap().extend([
            plugin("tool-a", "", &["tool"]),
            plugin("tool-b", "", &["tool"]),
            plugin("attrib-trace", "Says why.", &["attributor"]),
            plugin("search-policy", "", &["search"]),
            missing,
        ]);
        let keys = [Key::Char('4'), Key::Right, Key::Right];
        let mut all = vec![snapshot(&drawn(&mut c, &keys, 110, 24), true)];
        // Up and down go through a step, then to the one in the other row.
        let ways = [
            (Key::Right, (3, 0)),
            (Key::Down, (3, 1)),
            (Key::Down, (3, 2)),
            (Key::Down, (OFF, 0)),
            (Key::Right, (OFF, 0)),
            (Key::Left, (6, 0)),
            (Key::Up, (2, 0)),
            (Key::Up, (2, 0)),
        ];
        for (key, at) in ways {
            c.key(key);
            assert_eq!((c.step, c.chosen[3]), at);
        }
        // With less room, what is chosen is still in sight.
        c.choose_in(3, 2);
        all.push(after(&mut c, &[], 50, 18));
        assert!(all[1].contains("▌ tool-b"));
        // A click chooses.
        let shown = after(&mut c, &[], 80, 24);
        let row = shown.lines().position(|l| l.contains("search-policy"));
        c.key(press(26, row.unwrap() as u16));
        assert_eq!((c.step, c.inside()), (5, false));
        // With none off any more, the keys leave that step.
        c.choose_in(OFF, 0);
        let agent = c.seen.agent.as_mut().ok().unwrap();
        agent.untrained = Some("train.toml: it lacks gate.cap".into());
        agent.plugins = Ok(vec![plugin("chat", "", &["messages"])]);
        after(&mut c, &[], 80, 24);
        assert_eq!(c.step, 0);
        all.push(after(&mut c, &[Key::Down], 80, 24));
        for key in [Key::Escape, Key::Left] {
            c.go(3);
            c.choose_in(0, 0);
            c.key(key);
            assert!(c.home());
        }
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn a_source_or_a_log_that_cannot_be_read_is_said() {
        let mut c = control();
        c.seen.agent = Err("/no/source is not a git repo".into());
        c.seen.unread = vec!["conv_x: corrupt".into()];
        let all = ['1', '3', '4'].map(|page| after(&mut c, &[Key::Char(page)], 60, 9));
        insta::assert_snapshot!(all.join("\n"));
        // There is nothing to open.
        c.key(Key::Right);
        assert!(!c.inside() && c.open.is_none());
    }

    #[test]
    fn the_choice_stays_in_the_list_and_in_sight() {
        let mut c = control();
        // Room for one of the list.
        let last = after(&mut c, &[Key::End, Key::Down, Key::PageDown], 60, 6);
        assert!(last.contains("Fix the"), "{last}");
        let first = after(&mut c, &[Key::PageUp, Key::Home, Key::Up], 60, 6);
        assert!(first.contains("Sort the photos"), "{first}");
        // Each page keeps its own, and Escape goes back to it.
        c.key(Key::Down);
        for key in [Key::Char('2'), Key::Char('1'), Key::Right] {
            c.key(key);
        }
        assert!(c.inside());
        c.key(Key::Escape);
        assert_eq!((c.chosen, c.inside()), ([1, 0, 0, 0], false));
        // A list that got shorter, and one that is empty.
        c.seen.conversations.truncate(1);
        assert!(after(&mut c, &[], 60, 6).contains("Sort the photos"));
        c.seen.conversations.clear();
        c.open = None;
        assert_eq!(c.key(Key::Enter), Then::Stay);
        after(&mut c, &[Key::Down, Key::Right], 60, 6);
        assert!(!c.inside() && c.open.is_none());
    }

    #[test]
    fn a_click_opens_one_and_the_wheel_moves() {
        let mut c = control();
        // The frame, the room under the list and the keys choose nothing.
        after(&mut c, &[Key::Char('3')], 110, 16);
        for row in [1, 14, 15] {
            c.key(press(3, row));
            assert_eq!((c.chosen[2], c.inside()), (0, false), "{row}");
        }
        // The first row of the second, then its second.
        for row in [5, 6] {
            let shown = after(&mut c, &[press(3, row)], 110, 16);
            assert!(shown.contains(&"c".repeat(40)), "{shown}");
            assert!(c.inside());
            c.key(Key::Escape);
        }
        c.key(mouse(MouseDid::WheelUp, 3, 6));
        assert_eq!(c.chosen[2], 0);
        // On the right it scrolls what is there, and chooses nothing.
        after(&mut c, &[Key::Down], 110, 8);
        let shown = after(&mut c, &[mouse(MouseDid::WheelDown, 60, 4)], 110, 8);
        assert!(!shown.contains(&"c".repeat(40)), "{shown}");
        assert_eq!((c.chosen[2], c.inside()), (1, false));
    }

    #[test]
    fn a_card_for_each_page_wide_and_narrow() {
        let mut all = vec![
            snapshot(&drawn(&mut home(), &[], 120, 24), true),
            after(&mut home(), &[Key::Down], 80, 13),
            after(&mut home(), &[Key::Right], 44, 22),
            after(&mut home(), &[], 44, 12),
        ];
        let mut c = home();
        c.seen.agent = Err("/no/source is not a git repo".into());
        c.seen.unread = vec!["conv_x: corrupt".into()];
        all.push(after(&mut c, &[], 88, 16));
        c.seen.conversations.clear();
        all.push(after(&mut c, &[], 88, 16));
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn the_cards_open_the_pages_and_escape_goes_back() {
        let mut c = home();
        let shown = after(&mut c, &[], 88, 18);
        for (k, (_, name)) in PAGES.iter().enumerate() {
            // A click on the card, by its name.
            let (y, row) = shown
                .lines()
                .enumerate()
                .find(|(_, row)| row.contains(&format!(" {name} ")))
                .unwrap();
            let col = row[..row.find(name).unwrap()].chars().count() as u16;
            let page = after(&mut c, &[press(col, y as u16 + 1)], 88, 18);
            assert!(page.contains(&format!(" eft › {name}")), "{page}");
            assert!(!c.home() && c.at() == k);
            // Escape goes to the list, then to the cards, on the same one.
            // In the data, right goes to the next column; and a plugin is all
            // in sight, with nothing to go back from.
            match PAGES[k].0 {
                Page::Data => c.key(Key::Enter),
                _ => c.key(Key::Right),
            };
            if PAGES[k].0 != Page::Plugins {
                c.key(Key::Escape);
            }
            assert!(!c.home() && !c.inside());
            assert_eq!(
                after(&mut c, &[Key::Escape], 88, 18).lines().nth(1),
                shown.lines().nth(1)
            );
            // In the box, with the cards above it.
            assert!(c.home() && c.at() == k && c.focus == Focus::Start);
            c.key(Key::Up);
        }
        // With the keys, which stop at the ends.
        for key in [
            Key::Right,
            Key::Left,
            Key::Left,
            Key::Left,
            Key::Right,
            Key::Enter,
        ] {
            c.key(key);
        }
        assert!(!c.home() && c.at() == 1);
        // Two by two, up and down go a row, and to the box and back.
        c.key(Key::Escape);
        c.key(Key::Up);
        after(&mut c, &[], 80, 13);
        let mut seen = Vec::new();
        for key in [Key::Down, Key::Down, Key::Up, Key::Left, Key::Up, Key::Up] {
            c.key(key);
            seen.push(c.at());
        }
        assert_eq!(seen, [3, 3, 3, 2, 0, 0]);
        // Under the last row is the box, and up from it the card you left.
        for (width, height, downs) in [(200, 50, 2), (80, 18, 2), (44, 30, 4)] {
            let mut c = home();
            after(&mut c, &[], width, height);
            for _ in 1..downs {
                c.key(Key::Down);
                assert!(c.focus != Focus::Start, "{width}");
            }
            let last = c.at();
            c.key(Key::Down);
            assert!(c.focus == Focus::Start, "{width}");
            c.key(Key::Char('q'));
            c.key(Key::Up);
            assert!(
                c.home() && c.focus != Focus::Start && c.at() == last,
                "{width}"
            );
        }
        c.key(Key::Char('2'));
        // The name goes back, from inside too; elsewhere there is nothing.
        after(&mut c, &[Key::Enter], 88, 18);
        assert!(c.inside());
        after(&mut c, &[press(3, 0)], 88, 18);
        assert!(c.home() && !c.inside());
        after(
            &mut c,
            &[press(3, 0), mouse(MouseDid::WheelDown, 3, 4)],
            88,
            18,
        );
        assert!(c.home() && c.chosen == [0; 4]);
    }

    #[test]
    fn a_drag_on_the_right_copies_what_it_goes_over() {
        let mut c = control();
        let shown = after(&mut c, &[Key::Char('3'), Key::Down, Key::Down], 110, 16);
        let row = |text: &str| shown.lines().position(|l| l.contains(text)).unwrap() as u16;
        // From the first cell of the date to past the end of the next row.
        let (date, tags) = (row("2026-12-02 10:15"), row("tags"));
        let line: Vec<char> = shown.lines().nth(date.into()).unwrap().chars().collect();
        let cells = |from: usize| line[from..].iter().take(16).collect::<String>();
        let col = (50..110).find(|&k| cells(k) == "2026-12-02 10:15").unwrap() as u16;
        c.key(press(col, date));
        c.key(mouse(MouseDid::Drag, 109, tags));
        let marked = drawn(&mut c, &[], 110, 16);
        let on = |x, y| marked[(x, y)].modifier.contains(Modifier::REVERSED);
        assert!(on(col, date) && !on(col - 1, date) && !on(109, date));
        let copied = c.key(mouse(MouseDid::Release, 109, tags));
        let text = "2026-12-02 10:15\ntags            h/2026-12-02.1";
        assert_eq!(copied, Then::Copy(text.into()));
        assert!(after(&mut c, &[], 110, 16).contains("Copied"));
        // A key ends it, and so does a click.
        assert!(!after(&mut c, &[Key::Up], 110, 16).contains("Copied"));
        assert!(c.selection.is_none());
        click(&mut c, col, date);
        assert!(c.selection.is_none() && !c.copied);
        // Over nothing but the room under the text, there is nothing to copy.
        c.key(press(1, 12));
        c.key(mouse(MouseDid::Drag, 60, 5));
        assert_eq!(c.key(mouse(MouseDid::Release, 60, 5)), Then::Stay);
    }

    #[test]
    fn a_drag_faster_than_the_screen_selects_what_is_under_the_mouse() {
        let mut c = control();
        after(&mut c, &[Key::Char('3'), Key::Down, Key::Down], 110, 8);
        c.key(press(60, 2));
        // Past the end many times, with nothing drawn, then back in.
        for _ in 0..50 {
            c.key(mouse(MouseDid::Drag, 109, 7));
        }
        c.key(mouse(MouseDid::Drag, 109, 3));
        let to = c.selection.unwrap().to.0;
        let (rows, _) = c.text();
        // The frame is 1 row down, with room for 4.
        assert_eq!(to, rows.len() - 4 + 1);
    }

    #[test]
    fn a_drag_past_the_edge_scrolls_and_goes_on() {
        let mut c = control();
        after(&mut c, &[Key::Char('3'), Key::Down, Key::Down], 110, 8);
        c.key(press(60, 2));
        let mut before = String::new();
        loop {
            c.key(mouse(MouseDid::Drag, 109, 7));
            let now = after(&mut c, &[], 110, 8);
            if now == before {
                break;
            }
            before = now;
        }
        let Then::Copy(text) = c.key(mouse(MouseDid::Release, 109, 7)) else {
            panic!("nothing copied");
        };
        for part in [
            "Add policy-no-rm",
            "Conversations that ran",
            "eft rollback bbbbbbbb",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn the_box_starts_a_conversation_and_enter_goes_on_with_one() {
        let mut c = home();
        c.start.set_folders(vec![
            Folder {
                path: "/w/app".into(),
                last: Some(c.now - 60_000),
            },
            Folder {
                path: "/w/web".into(),
                last: None,
            },
        ]);
        // The keys are text now, those of the pages too.
        let text = "q1 r\u{1b}n".chars().map(Key::Char);
        let keys: Vec<Key> = [Key::Char('n')].into_iter().chain(text).collect();
        let mut all = vec![after(&mut opened(), &[], 90, 18)];
        all.push(snapshot(&drawn(&mut c, &keys, 90, 18), true));
        all.push(after(&mut c, &[Key::Tab, Key::Down], 90, 18));
        c.key(Key::Enter);
        let started = c.key(Key::Enter);
        let chat = Chat::New {
            folder: "/w/web".into(),
            message: "q1 rn".into(),
        };
        assert_eq!(started, Then::Chat(chat));
        // Said until the chat is there.
        c.busy = Some("Starting…");
        let shown = after(&mut c, &[], 90, 18);
        assert!(shown.contains("Starting…") && !shown.contains("ctrl-j"));
        c.busy = None;
        let Then::Chat(chat) = started else {
            unreachable!()
        };
        // It could not run: why, and the message is still there.
        let now = c.now;
        let why = Err("no \u{1b}[2J key".into());
        c.came_back(&chat, why, home().seen, now);
        all.push(after(&mut c, &[], 90, 18));
        insta::assert_snapshot!(all.join("\n"));
        assert!(!after(&mut c, &[Key::Left], 90, 18).contains("[2J key"));
        assert!(c.focus == Focus::Start);
        // A Ctrl-C before it was sent: it is there too, though a
        // conversation started.
        let with = |id: &str, said: &[&str]| {
            let mut seen = home().seen;
            seen.conversations.insert(0, talk(id, 5, 'b', said));
            seen
        };
        c.came_back(&chat, Ok(()), with("conv_none", &[]), now);
        assert!(after(&mut c, &[], 90, 18).contains("❯ q1 rn"));
        // It was sent, and then the chat broke: not to send twice.
        let sent = with("conv_sent", &["q1 rn"]);
        c.came_back(&chat, Err("disk full".into()), sent, now);
        let shown = after(&mut c, &[], 90, 18);
        assert!(shown.contains("What should eft do?") && shown.contains("disk full"));
        // And ready for the next one.
        assert!(c.focus == Focus::Start);
        let slash: Vec<Key> = "/clear".chars().map(Key::Char).collect();
        let said = after(&mut c, &[&slash[..], &[Key::Enter]].concat(), 90, 18);
        assert!(said.contains("/clear is not a command here"), "{said}");
        c.key(Key::Up);
        assert_eq!(c.key(Key::Char('q')), Then::Leave);

        // In Archive, from the list and from inside, and nowhere else.
        c.renew(home().seen, now);
        c.key(Key::Char('1'));
        c.key(Key::Down);
        let on = || Then::Chat(Chat::Resume("conv_full".into()));
        assert_eq!(c.key(Key::Enter), on());
        after(&mut c, &[Key::Right], 90, 18);
        assert!(c.inside());
        assert_eq!(c.key(Key::Enter), on());
        let chat = Chat::Resume("conv_full".into());
        c.came_back(&chat, Ok(()), home().seen, now);
        assert_eq!(c.chosen[0], 0);
        assert_eq!(c.key(Key::Char('2')), Then::Stay);
        assert_eq!(c.key(Key::Enter), Then::Stay);
        c.key(Key::Escape);
        // From a list, n goes to the box.
        c.key(Key::Char('n'));
        assert!(c.focus == Focus::Start);
    }

    #[test]
    fn a_click_types_in_the_box_or_picks_the_folder() {
        let mut c = home();
        c.start.set_folders(vec![Folder {
            path: "/w/web".into(),
            last: None,
        }]);
        let shown = after(&mut c, &[], 120, 24);
        let row =
            |shown: &str, text: &str| shown.lines().position(|l| l.contains(text)).unwrap() as u16;
        let (ask, place) = (row(&shown, "What should"), row(&shown, "What should") + 1);
        after(&mut c, &[press(30, ask)], 120, 24);
        assert!(c.focus == Focus::Start && !c.start.picking());
        let list = after(&mut c, &[press(30, place)], 120, 24);
        assert!(c.start.picking());
        after(&mut c, &[press(30, row(&list, "/w/web"))], 120, 24);
        assert!(!c.start.picking() && c.start.folder == Path::new("/w/web"));
        // Outside the list closes it, and a card opens its page.
        after(
            &mut c,
            &[Key::Tab, press(20, row(&shown, "Archive") + 1)],
            120,
            24,
        );
        assert!(c.home() && !c.start.picking());
        c.key(press(20, row(&shown, "Archive") + 1));
        assert!(!c.home() && c.focus != Focus::Start);
    }

    #[test]
    fn the_home_page_is_in_the_middle_and_does_not_move_while_you_type() {
        let mut c = home();
        let shown = drawn(&mut c, &[], 200, 60);
        let cells = shown.content.iter().enumerate();
        let used: Vec<(usize, usize)> = cells
            // Without the axolotl, which is beside the cards.
            .filter(|(_, cell)| !" ▀▄█".contains(cell.symbol()))
            .map(|(k, _)| (k % 200, k / 200))
            // Without the keys.
            .filter(|(_, y)| *y < 59)
            .collect();
        let (left, right) = (
            used.iter().map(|c| c.0).min().unwrap(),
            used.iter().map(|c| c.0).max().unwrap(),
        );
        let (top, bottom) = (used[0].1, used[used.len() - 1].1);
        assert_eq!((left, 199 - right), (56, 56));
        assert!(top.abs_diff(58 - bottom) <= 1, "{top} {bottom}");
        // The keys too, whatever they are.
        for keys in [&[][..], &[Key::Up], &[Key::Char('1')], &[Key::Right]] {
            let shown = after(&mut c, keys, 200, 60);
            let keys = shown.lines().last().unwrap().trim_end_matches('┊');
            let left = keys.len() - keys.trim_start().len();
            let right = keys.len() - keys.trim_end().len();
            assert!(left.abs_diff(right) <= 1 && left > 40, "{keys:?}");
        }
        let mut c = opened();
        after(&mut c, &[], 200, 60);
        let before = c.cards;
        c.key(Key::Char('n'));
        c.key(Key::Paste("one\ntwo\nthree\nfour".into()));
        assert!(after(&mut c, &[], 200, 60).contains("four"));
        assert_eq!(c.cards, before);
    }

    #[test]
    fn the_axolotl_is_beside_the_cards_if_there_is_room() {
        let screens = [
            (120, 30, Pose::Looks),
            (120, 30, Pose::Blinks),
            (120, 30, Pose::Folds),
            (96, 30, Pose::Looks),
            (95, 30, Pose::Looks),
            (120, 12, Pose::Looks),
        ];
        let all = screens.map(|(width, height, pose)| {
            let mut c = home();
            c.pose = pose;
            let shown = snapshot(&drawn(&mut c, &[], width, height), false);
            let rows = shown.lines().filter(|row| row.contains(['▀', '▄', '█']));
            rows.map(|row| row.chars().take(30).collect::<String>() + "\n")
                .collect::<String>()
        });
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn a_conversation_is_renamed_under_the_box_and_in_the_archive() {
        let (_tmp, mut c) = with_pins();
        c.key(Key::Down);
        c.focus = Focus::Listed("conv_full".into());
        let typed = |c: &mut Control, text: &str| {
            text.chars().for_each(|x| {
                c.key(Key::Char(x));
            })
        };
        // Its name is gone from its place, and what you type is there.
        let mut all = vec![after(&mut c, &[Key::Char('R')], 90, 26)];
        typed(&mut c, "Date parser q");
        all.push(after(&mut c, &[], 90, 26));
        assert_eq!(c.key(Key::Enter), Then::Stay);
        assert!(c.over.is_none());
        all.push(after(&mut c, &[], 90, 26));
        let name = |c: &Control| {
            let mut talks = c.seen.conversations.iter();
            talks.find(|t| t.id == "conv_full").unwrap().name.clone()
        };
        assert_eq!(name(&c).as_deref(), Some("Date parser q"));
        // Escape, and Enter with nothing typed, leave it as it was.
        for keys in [
            &[Key::Char('R'), Key::Char('x'), Key::Escape][..],
            &[Key::Char('R'), Key::Char(' '), Key::Enter],
        ] {
            let shown = after(&mut c, keys, 90, 26);
            assert!(shown.contains("▌ Date parser q"), "{shown}");
        }
        // The same in the archive, also from inside of one.
        c.go(0);
        let k = c
            .seen
            .conversations
            .iter()
            .position(|t| t.id == "conv_full");
        c.chosen[0] = k.unwrap();
        c.enter();
        c.key(Key::Char('R'));
        typed(&mut c, "Dates");
        all.push(after(&mut c, &[], 90, 16));
        c.key(Key::Enter);
        assert_eq!(name(&c).as_deref(), Some("Dates"));
        // A name longer than its place shows its end.
        c.key(Key::Char('R'));
        typed(&mut c, &"a long name ".repeat(20));
        for (width, height) in [(1, 1), (3, 2), (9, 4), (90, 16), (200, 60)] {
            after(&mut c, &[], width, height);
        }
        insta::assert_snapshot!(all.join("\n"));
    }

    /// As it opens, over a store where pins can be kept.
    fn with_pins() -> (tempfile::TempDir, Control) {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = opened();
        c.store = tmp.path().into();
        c.pins = Pins::read(tmp.path());
        (tmp, c)
    }

    #[test]
    fn the_conversations_under_the_box_are_chosen_opened_and_pinned() {
        let (_tmp, mut c) = with_pins();
        // One waits for an answer, one runs, and one has nothing sent.
        let asks = ConversationState::AwaitingAnswer;
        (c.seen.conversations[1].state, c.seen.conversations[1].live) = (asks, true);
        let mut all = vec![snapshot(&drawn(&mut c, &[Key::Down], 90, 26), true)];
        let on = |c: &Control| match &c.focus {
            Focus::Listed(id) => id.clone(),
            _ => String::new(),
        };
        // The first there is, and it stays at the ends.
        assert_eq!(on(&c), "conv_full");
        let mut seen = Vec::new();
        for key in [
            Key::Down,
            Key::Left,
            Key::Right,
            Key::Down,
            Key::Down,
            Key::Up,
        ] {
            c.key(key);
            seen.push(on(&c));
        }
        let (full, big, old) = ("conv_full", "conv_big", "conv_old");
        assert_eq!(seen, [full, full, big, old, old, big]);
        // Enter goes on with it.
        assert_eq!(c.key(Key::Enter), Then::Chat(Chat::Resume(big.into())));
        // Pinned, it moves, and stays the chosen one.
        c.key(Key::Char('p'));
        assert_eq!((on(&c), c.place()), (big.into(), Some((0, 0))));
        all.push(after(&mut c, &[], 90, 26));
        // One that asks is not in two places, though it is pinned.
        for key in [Key::Right, Key::Char('p')] {
            c.key(key);
        }
        assert_eq!(c.place(), Some((recent::NEEDS, 0)));
        assert_eq!(c.sections().map(|s| s.len()), [1, 1, 1]);
        // Its page opens, as another terminal has the chat.
        let shown = after(&mut c, &[Key::Enter], 90, 26);
        assert!(shown.contains("eft › Archive") && shown.contains("another terminal"));
        assert!(!c.home() && c.inside() && c.chosen[0] == 1);
        all.push(after(&mut c, &[Key::Escape], 90, 26));
        insta::assert_snapshot!(all.join("\n"));
        // Up from the first is the box, and so is Escape.
        for keys in [
            &[Key::Down, Key::Up][..],
            &[Key::Down, Key::Down, Key::Escape],
        ] {
            c.go_home();
            after(&mut c, keys, 90, 26);
            assert!(c.focus == Focus::Start);
        }
    }

    #[test]
    fn a_click_opens_a_conversation_under_the_box() {
        let (_tmp, mut c) = with_pins();
        let shown = after(&mut c, &[], 90, 26);
        let row = shown.lines().position(|l| l.contains("Fix the")).unwrap() as u16;
        let line = shown.lines().nth(row.into()).unwrap();
        let col = line.chars().take_while(|c| *c == ' ').count() as u16;
        assert_eq!(
            c.key(press(col, row)),
            Then::Chat(Chat::Resume("conv_old".into()))
        );
        // Beside the lists there is nothing.
        assert_eq!(c.key(press(col, row + 1)), Then::Stay);
        assert_eq!(c.key(press(3, row)), Then::Stay);
    }

    #[test]
    fn more_than_there_is_room_for_scrolls_with_the_choice() {
        let (_tmp, mut c) = with_pins();
        c.seen.conversations = (0..9)
            .map(|n| talk(&format!("conv_{n}"), 4, 'b', &[&format!("Task {n}.")]))
            .collect();
        let shown = after(&mut c, &[Key::Down], 90, 26);
        assert!(shown.contains("Task 4.") && !shown.contains("Task 5."));
        let shown = after(&mut c, &vec![Key::Down; 7], 90, 26);
        assert!(shown.contains("▌ Task 7.") && !shown.contains("Task 2."));
    }

    #[test]
    fn the_archive_pins_too_and_keeps_its_choice_when_the_order_changes() {
        let (_tmp, mut c) = with_pins();
        c.go(0);
        let shown = after(&mut c, &[Key::Down, Key::Char('p')], 110, 16);
        assert!(shown.contains("pinned · 2026-12-03"), "{shown}");
        let mut seen = opened().seen;
        seen.conversations.swap(0, 1);
        let now = c.now;
        c.renew(seen, now);
        assert_eq!(c.chosen[0], 0);
        assert!(c.pins.has("conv_full"));
    }

    #[test]
    fn a_conversation_is_deleted_in_the_archive_once_you_say_yes() {
        use event_log::{BlobStore, Content, EventDraft, JsonlStore, LocalBlobStore, LogStore};
        use types::{Body, By, InputBody};
        let (tmp, mut c) = with_pins();
        let store = tmp.path();
        let (log, blobs) = (JsonlStore::new(store), LocalBlobStore::new(store));
        let id = ConversationId("conv_full".into());
        let message = blobs.put(b"Now run them").unwrap();
        let blob = message.blob.clone();
        let fence = log.acquire(&id).unwrap();
        let draft = EventDraft {
            ts: at(3),
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::InputUser(InputBody { message }),
        };
        log.append(&id, draft, fence).unwrap();
        c.pin(&id.0);
        names::set(store, &id.0, "Dates").unwrap();

        // Under the box there is no such key.
        c.key(Key::Down);
        c.focus = Focus::Listed(id.0.clone());
        c.key(Key::Char('D'));
        assert!(c.home() && c.over.is_none());
        // In the archive it asks, and only a yes is one.
        c.go(0);
        let list = after(&mut c, &[Key::Down], 90, 9);
        let asks = after(&mut c, &[Key::Char('D')], 90, 9);
        insta::assert_snapshot!([list, asks].join("\n"));
        for no in [Key::Escape, Key::Enter, Key::Char('D'), press(3, 3)] {
            c.over = Some(Over::Delete(id.0.clone()));
            assert_eq!(c.key(no), Then::Stay);
            assert!(c.over.is_none() && !c.home() && !c.inside() && c.chosen[0] == 1);
        }
        c.key(Key::Char('D'));
        c.key(mouse(MouseDid::WheelDown, 3, 3));
        assert_eq!(c.key(Key::Char('y')), Then::Delete(id.0.clone()));
        assert!(c.over.is_none());
        // Nor from inside of one, or on another page.
        after(&mut c, &[Key::Right, Key::Char('D')], 90, 9);
        assert!(c.inside() && c.over.is_none());
        after(&mut c, &[Key::Char('2'), Key::Char('D')], 90, 9);
        assert!(c.over.is_none());

        // Not while it runs. Then all of it is gone.
        let why = delete(store, &id.0).unwrap_err();
        assert!(why.contains("another terminal"), "{why}");
        assert!(Pins::read(store).has(&id.0));
        log.release(&id, fence).unwrap();
        delete(store, &id.0).unwrap();
        assert!(log.conversations().unwrap().is_empty());
        assert_eq!(blobs.get(&blob).unwrap(), Content::Missing);
        assert!(!Pins::read(store).has(&id.0));
        assert!(names::read(store).unwrap().is_empty());
        assert!(delete(store, &id.0).is_err());
    }

    #[test]
    fn enter_in_the_archive_only_reads_one_that_runs_elsewhere() {
        let mut c = control();
        c.seen.conversations[0].live = true;
        for keys in [&[Key::Enter][..], &[Key::Enter]] {
            let shown = after(&mut c, keys, 90, 12);
            assert!(c.inside() && shown.contains("another terminal"), "{shown}");
        }
    }

    #[test]
    fn the_settings_are_in_the_middle_of_the_screen() {
        let open = |keys: &[&str]| {
            let mut c = home();
            c.over = Some(Over::Settings(settings(keys)));
            c
        };
        let down = [Key::Down, Key::Down, Key::Down];
        let typed = [Key::Enter, Key::DeleteToStart, Key::Char('9')];
        let choose = [
            &[Key::End][..],
            &[const { Key::Up }; 5],
            &[Key::Enter, Key::Right],
        ]
        .concat();
        let delete = [Key::End, Key::Up, Key::Char('D')];
        let new = [Key::End, Key::Up, Key::Up, Key::Enter];
        let paste = |text: &str| [Key::Paste(text.into()), Key::Enter];
        let url = [
            &new[..],
            &paste("issues"),
            &paste("https://b.example/mcp")[..1],
        ]
        .concat();
        let key = [&url[..], &[Key::Enter, Key::Paste("sk-1234".into())]].concat();
        let mut name = vec![Key::End, Key::Enter, Key::Paste("github".into())];
        let naming = name.clone();
        let describe = [Key::End, Key::Up, Key::Char('e'), Key::Char('!')];
        let about = ["github To open pull requests", "openai For work"];
        name.extend([Key::Enter, Key::Paste("sk-1234".into())]);
        let all = [
            snapshot(&drawn(&mut open(&["openai"]), &[], 100, 23), true),
            after(&mut open(&[]), &[&down[..], &typed].concat(), 80, 22),
            // With no room for all, the chosen one is in sight.
            after(&mut open(&["openai"]), &[Key::End], 50, 8),
            after(&mut open(&["openai"]), &choose, 80, 22),
            after(&mut open(&["openai"]), &delete, 80, 10),
            after(&mut open(&["openai"]), &naming, 80, 10),
            after(&mut open(&["openai"]), &name, 80, 10),
            after(&mut open(&["openai"]), &url, 80, 10),
            after(&mut open(&["openai"]), &key, 80, 10),
            after(&mut open(&about), &[Key::End, Key::Up], 80, 10),
            after(&mut open(&about), &describe, 80, 10),
        ];
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn the_settings_go_back_to_the_page_they_were_opened_on() {
        let mut c = control();
        c.key(Key::Char('3'));
        for leave in [Key::Escape, Key::Char('s')] {
            c.over = Some(Over::Settings(settings(&[])));
            assert!(after(&mut c, &[], 100, 20).contains("eft › Settings"));
            assert_eq!(c.key(leave), Then::Stay);
            assert!(after(&mut c, &[], 100, 20).contains("eft › Versions"));
        }
        // From above the cards, and from a page. This one has no source
        // to read, which is said.
        c.key(Key::Char('n'));
        let shown = after(&mut c, &[], 100, 20);
        let on = |l: &str| l.find(GEAR).map(|at| l[..at].chars().count() as u16);
        let mut rows = shown.lines().enumerate();
        let (row, col) = rows.find_map(|(y, l)| Some((y as u16, on(l)?))).unwrap();
        c.key(press(col + 1, row));
        assert!(c.home() && c.failed.take().is_some());
        c.key(Key::Char('n'));
        c.key(Key::Up);
        c.key(Key::Char('s'));
        assert!(c.failed.take().is_some());
        c.key(Key::Char('n'));
        // In the box it is a letter.
        c.key(Key::Char('s'));
        assert!(c.over.is_none() && c.failed.is_none());
    }

    #[test]
    fn a_click_on_a_setting_changes_it_and_a_click_beside_it_does_not() {
        let mut c = control();
        c.over = Some(Over::Settings(settings(&["openai"])));
        let shown = after(&mut c, &[], 100, 20);
        let row = |of: &str| shown.lines().position(|l| l.contains(of)).unwrap() as u16;
        let typing = |c: &Control| c.settings().is_some_and(Settings::typing);
        click(&mut c, 40, row("Context"));
        assert!(typing(&c));
        click(&mut c, 40, row("Context"));
        assert!(typing(&c));
        click(&mut c, 2, row("Context"));
        assert!(!typing(&c));
    }

    #[test]
    fn no_screen_is_too_small() {
        for (width, height) in [(0, 0), (1, 1), (3, 2), (10, 4), (200, 3), (90, 5)] {
            let mut c = home();
            after(&mut c, &[], width, height);
            after(&mut c, &[Key::Char('n')], width, height);
            c.over = Some(Over::Settings(settings(&[])));
            after(&mut c, &[Key::End, Key::Enter], width, height);
            c.over = None;
            c.key(Key::Paste("long ".repeat(200)));
            after(&mut c, &[], width, height);
            after(&mut c, &[Key::Tab], width, height);
            for key in [Key::Escape, Key::Escape] {
                c.key(key);
            }
            for page in ['1', '2', '3', '4'] {
                let open = [Key::Char(page), Key::Right, Key::End, Key::Down];
                for keys in [&open[..1], &open] {
                    after(&mut c, keys, width, height);
                }
            }
        }
    }
}
