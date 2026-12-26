//! `eft` alone: the conversations, the data they give and the versions of the
//! agent on one screen. Of all that it only changes the conversations, which it
//! names, pins and deletes, and the agent's settings.

mod archive;
mod data;
mod home;
mod keys;
mod list;
mod mouse;
mod plugins;
#[cfg(test)]
mod tests;
mod versions;

use std::collections::HashSet;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tui::buffer::look;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::{Constraint, Layout, Rect};
use tui::ratatui::style::Modifier;
use tui::ratatui::text::{Line, Span};
use tui::ratatui::widgets::Widget;
use tui::{Colors, Panel, Selection, Spans, Style};

use crate::axolotl;
use crate::axolotl::Pose;
use crate::list_cli::words;
use crate::overview::{Overview, Talk};
use crate::recent::Pins;
use crate::rename::Rename;
use crate::run_cli::LEAVE_ALL;
use crate::settings::Settings;
use crate::start::{Start, folders};
use crate::story::Story;
use crate::text::clean_line;
use archive::{delete, place, task};
use data::{TRAJECTORIES, env};
use list::{Item, List, count, framed};
use plugins::{ROW, STEPS, about_plugin};
use versions::{Shown, about_changes, shown};

pub(crate) use list::day;

/// From this width on, what is chosen is shown beside the list.
const WIDE: u16 = 90;

/// How often the lists under the box are read again.
const FOLLOW_MS: u64 = 2_000;

/// How wide the settings are.
const SETTINGS: u16 = 72;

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
                Then::Skills => {
                    // Their plugin may have to be built first.
                    control.busy = Some("Reading the skills…");
                    panel.draw(|buffer| control.draw(buffer));
                    control.busy = None;
                    control.read_skills();
                }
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

/// What to do after a key.
#[derive(Debug, PartialEq, Eq)]
enum Then {
    Stay,
    Read,
    /// Read the skills, for their window of the settings.
    Skills,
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

    /// The settings, in the middle of the screen, and the keys in its last
    /// row.
    fn draw_settings(&mut self, buffer: &mut Buffer) {
        let all = buffer.area;
        let width = all.width.min(SETTINGS);
        let x = all.x + (all.width - width) / 2;
        let [body, keys] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)])
            .areas(Rect::new(x, all.y, width, all.height));
        let high = match self.settings() {
            // A skill gets all the room there is.
            Some(settings) if settings.reading().is_some() => body.height.saturating_sub(2),
            settings => settings.map_or(0, Settings::height) + 2,
        };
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
            Some(settings) => match settings.window() {
                Some(window) => Some(match settings.reading() {
                    Some(skill) => format!("Settings › {window} › {skill}"),
                    None => format!("Settings › {window}"),
                }),
                None => Some("Settings".into()),
            },
            None if self.home() => None,
            None => Some(PAGES[self.at()].1.into()),
        };
        if let Some(page) = page {
            line.push(Span::styled(" › ", look(Style::Dim)));
            line.push(Span::styled(page, look(Style::Bold)));
        }
        let line = Line::from(line);
        self.name = Rect::new(area.x, area.y, line.width() as u16, 1).intersection(area);
        line.render(area, buffer);
    }
}
