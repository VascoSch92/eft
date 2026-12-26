//! The settings of the agent, on a page of `eft` alone: the values of its
//! `eft.toml` that you may want to change, each typed in its place and
//! saved as a commit. The plugins are not among them: one that is wrong
//! can stop the agent, or let it do more than you want. Only the one that
//! tells it of your skills goes on and off here, with the skills it finds.
//!
//! It opens on a list of windows, each with the settings of one kind. Those
//! of your MCP servers are in `eft.toml` too. Your secrets are there by their
//! names. A value is never shown, nor is it in a
//! commit: it goes from what you type to `secrets.toml`, with what you say
//! that it is for.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness::{FileSecrets, Skill};
use tui::buffer::look;
use tui::keys::{Key, MouseDid};
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::{Position, Rect};
use tui::ratatui::style::{Modifier, Style as Look};
use tui::ratatui::text::Line;
use tui::{Spans, Style, draw::one_row};
use types::Allow;
use versions::{KeyEntry, Manifest, McpServer, SKILLS, Setting, Versions, check_server};

use crate::rename::{Named, Rename};
use crate::run_cli::allowed;
use crate::skill::Reading;
use crate::text::clean_line;

/// The room for the names, before the values.
const NAMES: usize = 18;

const MINUTE: u64 = 60_000;
const NO_LIMIT: &str = "no limit";

/// What is shown for the value of a secret, however long it is.
const HIDDEN: &str = "••••••••";

/// The settings of one kind, which the list opens.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Window {
    Model,
    Limits,
    Permissions,
    Skills,
    Servers,
    Secrets,
}

const WINDOWS: [(Window, &str); 6] = [
    (Window::Model, "Model"),
    (Window::Limits, "Limits"),
    (Window::Permissions, "Permissions"),
    (Window::Skills, "Skills"),
    (Window::Servers, "MCP servers"),
    (Window::Secrets, "Secrets"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
    Model,
    Url,
    Key,
    Reply,
    Context,
    Calls,
    Tokens,
    Time,
    Permissions,
    Wait,
    /// Whether the agent is told of your skills.
    Skills,
    /// One of them: its name is in place of the value.
    Skill,
    /// One of your MCP servers: its name is in place of the value.
    Mcp,
    NewMcp,
    /// One of your secrets: its name is in place of the value.
    Secret,
    NewSecret,
}

impl What {
    fn name(self) -> &'static str {
        match self {
            What::Model => "Model",
            What::Url => "URL",
            What::Key => "Key",
            What::Reply => "Longest reply",
            What::Context => "Context",
            What::Calls => "Calls per turn",
            What::Tokens => "Tokens per turn",
            What::Time => "Time per turn",
            What::Permissions => "Permissions",
            What::Wait => "Wait for you",
            What::Skills => "Skills",
            What::Skill => "Skill",
            What::Mcp => "MCP server",
            What::NewMcp => "New MCP server",
            What::Secret => "Secret",
            What::NewSecret => "New secret",
        }
    }

    /// Where it is in `eft.toml`.
    fn path(self) -> &'static [&'static str] {
        match self {
            What::Model => &["model", "name"],
            What::Url => &["model", "url"],
            What::Key => &["model", "key", "secret"],
            What::Reply => &["model", "max_tokens"],
            What::Context => &["model", "context_tokens"],
            What::Calls => &["budget", "model_calls"],
            What::Tokens => &["budget", "tokens"],
            What::Time => &["budget", "wall_ms"],
            What::Permissions => &["allow"],
            What::Wait => &["ask_ms"],
            What::Skills | What::Skill => &[],
            What::Mcp | What::NewMcp | What::Secret | What::NewSecret => &[],
        }
    }

    fn unit(self) -> &'static str {
        match self {
            What::Model | What::Url | What::Key => "",
            What::Calls | What::Tokens | What::Permissions => "",
            What::Skills | What::Skill => "",
            What::Mcp | What::NewMcp | What::Secret | What::NewSecret => "",
            What::Reply | What::Context => " tokens",
            What::Time | What::Wait => " min",
        }
    }

    /// The window it is in.
    fn window(self) -> Window {
        match self {
            What::Model | What::Url | What::Key | What::Reply | What::Context => Window::Model,
            What::Calls | What::Tokens | What::Time => Window::Limits,
            What::Permissions | What::Wait => Window::Permissions,
            What::Skills | What::Skill => Window::Skills,
            What::Mcp | What::NewMcp => Window::Servers,
            What::Secret | What::NewSecret => Window::Secrets,
        }
    }

    /// What was typed for it, as `eft.toml` has it.
    fn read(self, typed: &str, keys: &[(String, String)]) -> Result<Setting, String> {
        let typed = typed.trim();
        let text = || Ok(Setting::Text(typed.into()));
        match self {
            What::Model => text(),
            What::Url if gateway::encrypted_or_local(typed) => text(),
            What::Url => Err("The URL starts with https://, or http:// on this machine".into()),
            What::Key if keys.iter().any(|(k, _)| k == typed) => text(),
            // Not said again: it may be the key itself.
            What::Key => Err("No secret has that name: New secret, under Secrets, adds one".into()),
            What::Permissions => allowed(typed).and_then(|_| text()),
            What::Tokens | What::Time if typed.eq_ignore_ascii_case(NO_LIMIT) => Ok(Setting::Gone),
            What::Time | What::Wait => number(typed.trim_end_matches("min"), MINUTE),
            _ => number(typed.trim_end_matches("tokens"), 1),
        }
    }
}

/// The number that is typed, as `64000`, `64,000`, `64k` or `1.5`, in
/// `unit`s.
fn number(typed: &str, unit: u64) -> Result<Setting, String> {
    let typed: String = typed
        .chars()
        .filter(|c| !matches!(c, ' ' | ',' | '_'))
        .collect();
    let (digits, times) = match typed.char_indices().last() {
        Some((at, 'k' | 'K')) => (&typed[..at], 1e3),
        Some((at, 'm' | 'M')) => (&typed[..at], 1e6),
        _ => (&typed[..], 1.0),
    };
    // Not `inf`, `1e9` or `-1`, which are numbers to Rust.
    let plain = digits.chars().all(|c| c.is_ascii_digit() || c == '.');
    let n = digits.parse::<f64>().ok().filter(|_| plain);
    let n = n.ok_or("That is not a number")? * times * unit as f64;
    let n = n.round();
    if n < 1.0 {
        return Err("It must be more than 0".into());
    }
    if n > f64::from(u32::MAX) {
        return Err("That is too much".into());
    }
    Ok(Setting::Number(n as u32))
}

/// `n` with a comma after every three digits.
fn commas(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (k, c) in digits.chars().enumerate() {
        if k > 0 && (digits.len() - k).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// What the keys do now.
#[derive(Default)]
enum Doing {
    /// They choose a row.
    #[default]
    Rows,
    Typing(Typed, Box<Rename>),
    /// The new permissions, between arrows.
    Permitting(Allow),
    /// Whether the agent is told of your skills, between arrows.
    Switching(bool),
    /// The chosen skill is shown, in place of the list.
    Reading(Box<Reading>),
    /// You are asked if the chosen secret or MCP server goes for good.
    Deleting,
}

impl Doing {
    fn typing(what: Typed, from: Rename) -> Doing {
        Doing::Typing(what, Box::new(from))
    }
}

/// What is typed. A new secret and a new MCP server take several, one after
/// the other: each holds those before it.
enum Typed {
    /// The value of the chosen one.
    Value,
    NewSecret,
    Secret,
    /// What a secret is for.
    About,
    NewServer,
    Url {
        server: String,
    },
    Key {
        server: String,
        url: String,
    },
}

/// What a key did.
#[derive(Debug, PartialEq, Eq)]
pub enum Pressed {
    /// It was for the page, or changed only a secret.
    Here,
    /// There is a version more.
    Saved,
    /// It is none of the page's.
    Other,
}

pub struct Settings {
    /// Each with its value as it is shown, but for the unit.
    /// Those of a window are together, in the order of `WINDOWS`.
    rows: Vec<(What, String)>,
    /// The chosen one, in the open window.
    chosen: usize,
    /// The window that is open, or else chosen in the list.
    window: usize,
    open: bool,
    doing: Doing,
    /// Your skills, or why they can't be read, once their window opened.
    skills: Option<Result<Vec<Skill>, String>>,
    /// Your MCP servers.
    servers: BTreeMap<String, McpServer>,
    /// The names of your secrets, each with what it is for.
    keys: Vec<(String, String)>,
    /// The file they are in.
    secrets: PathBuf,
    /// The last one was saved just now.
    pub saved: bool,
    /// Where the rows are, as last drawn: each with its place in `rows`, or
    /// that of the window in the list.
    drawn: Vec<(Rect, usize)>,
}

impl Settings {
    /// The settings of the version of `source` that runs.
    pub fn open(source: &Path) -> Result<Settings, String> {
        let read = || {
            let versions = Versions::open(source)?;
            versions.manifest(&versions.head()?)
        };
        let manifest = read().map_err(|e| e.to_string())?;
        let path = harness::default_secrets().ok_or("HOME is not set")?;
        let secrets = FileSecrets::open(&path).map_err(|e| e.to_string())?;
        let about = |name: &str| (name.into(), secrets.about(name).into());
        let keys = secrets.names().map(about).collect();
        Ok(Settings::new(&manifest, keys, path))
    }

    fn new(m: &Manifest, keys: Vec<(String, String)>, secrets: PathBuf) -> Settings {
        let limit = |n: Option<u64>| n.map_or(NO_LIMIT.into(), commas);
        // Not rounded: what is shown is what is there.
        let minutes = |ms: u64| (ms as f64 / MINUTE as f64).to_string();
        let mut rows = vec![(What::Model, m.model.name.clone())];
        rows.push((What::Url, m.model.url.clone().unwrap_or_default()));
        // A model that needs no key has none to name.
        if let Some(key) = &m.model.key {
            rows.push((What::Key, key.secret.clone()));
        }
        let time = m.budget.wall_ms.map_or(NO_LIMIT.into(), minutes);
        rows.extend([
            (What::Reply, commas(m.model.max_tokens.into())),
            (What::Context, commas(m.model.context_tokens.into())),
            (What::Calls, commas(m.budget.model_calls)),
            (What::Tokens, limit(m.budget.tokens)),
            (What::Time, time),
            (What::Permissions, m.allow.name().into()),
            (What::Wait, minutes(m.ask_ms.unwrap_or(harness::ASK_MS))),
        ]);
        let told = m.plugins.context.iter().any(|name| name == SKILLS);
        rows.push((What::Skills, on_off(told).into()));
        rows.extend(m.mcp.keys().map(|name| (What::Mcp, name.clone())));
        rows.push((What::NewMcp, String::new()));
        rows.extend(keys.iter().map(|(name, _)| (What::Secret, name.clone())));
        rows.push((What::NewSecret, String::new()));
        Settings {
            rows,
            chosen: 0,
            window: 0,
            open: false,
            doing: Doing::default(),
            skills: None,
            servers: m.mcp.clone(),
            keys,
            secrets,
            saved: false,
            drawn: Vec::new(),
        }
    }

    /// Whether you are asked if the chosen one goes for good.
    pub fn deleting(&self) -> bool {
        matches!(self.doing, Doing::Deleting)
    }

    /// The name of the window that is open.
    pub fn window(&self) -> Option<&'static str> {
        self.open.then_some(WINDOWS[self.window].1)
    }

    /// The skill that is shown.
    pub fn reading(&self) -> Option<&str> {
        match &self.doing {
            Doing::Reading(skill) => Some(&skill.name),
            _ => None,
        }
    }

    /// The wheel scrolls a skill, and nothing else here.
    pub fn wheel(&mut self, down: bool) {
        if let Doing::Reading(skill) = &mut self.doing {
            skill.wheel(down);
        }
    }

    /// The rows of a window. None is empty.
    fn within(&self, window: Window) -> Range<usize> {
        let is = |row: &(What, String)| row.0.window() == window;
        let start = self.rows.iter().position(is).unwrap_or(0);
        start..start + self.rows.iter().filter(|row| is(row)).count()
    }

    /// Opens the `k`th window, on its first row.
    fn enter(&mut self, k: usize) {
        (self.window, self.open) = (k, true);
        self.chosen = self.shown().start;
    }

    /// Whether the window of the skills is open, and they are not read yet.
    pub fn wants_skills(&self) -> bool {
        self.open && WINDOWS[self.window].0 == Window::Skills && self.skills.is_none()
    }

    /// Reads the skills of a conversation in `workspace`.
    pub fn read_skills(&mut self, source: &Path, workspace: &Path) {
        let read = || {
            let secrets = FileSecrets::open(&self.secrets).map_err(|e| e.to_string())?;
            let found = harness::skills(source, workspace, Arc::new(secrets));
            found.map_err(|e| e.to_string())
        };
        self.found(read());
    }

    fn found(&mut self, skills: Result<Vec<Skill>, String>) {
        self.skills = Some(skills);
        self.list_skills();
    }

    /// Puts the skills below what turns them on.
    fn list_skills(&mut self) {
        let Some(Ok(skills)) = &self.skills else {
            return;
        };
        let at = self.within(Window::Skills).start + 1;
        let rows = skills.iter().map(|s| (What::Skill, s.name.clone()));
        self.rows.splice(at..at, rows);
    }

    /// The skill in the `k`th row.
    fn skill(&self, k: usize) -> Option<&Skill> {
        let skills = self.skills.as_ref()?.as_ref().ok()?;
        skills.get(k.checked_sub(self.within(Window::Skills).start + 1)?)
    }

    /// The keys that do something now.
    pub fn keys(&self) -> &'static [(&'static str, &'static str)] {
        match &self.doing {
            Doing::Typing(typed, _) => match typed {
                Typed::Value | Typed::Secret => &[("enter", "save"), ("esc", "cancel")],
                Typed::NewSecret => &[("enter", "its value"), ("esc", "cancel")],
                Typed::About => &[("enter", "save what it is for"), ("esc", "leave it")],
                Typed::NewServer => &[("enter", "its URL"), ("esc", "cancel")],
                Typed::Url { .. } => &[("enter", "its key"), ("esc", "cancel")],
                Typed::Key { .. } => &[
                    ("enter", "save, or leave it empty if it needs none"),
                    ("esc", "cancel"),
                ],
            },
            Doing::Permitting(_) | Doing::Switching(_) => {
                &[("←→", "choose"), ("enter", "save"), ("esc", "cancel")]
            }
            Doing::Deleting => &[("y", "delete"), ("esc", "keep")],
            Doing::Reading(_) => &[("↑↓", "scroll"), ("esc", "back"), ("q", "leave")],
            Doing::Rows if !self.open => &[
                ("↑↓", "choose"),
                ("enter", "open"),
                ("esc", "back"),
                ("q", "leave"),
            ],
            Doing::Rows => match self.on() {
                What::Skill => &[
                    ("↑↓", "choose"),
                    ("enter", "read"),
                    ("esc", "back"),
                    ("q", "leave"),
                ],
                What::Secret => &[
                    ("↑↓", "choose"),
                    ("enter", "change"),
                    ("e", "describe"),
                    ("D", "delete"),
                    ("esc", "back"),
                    ("q", "leave"),
                ],
                What::Mcp => &[
                    ("↑↓", "choose"),
                    ("enter", "change"),
                    ("D", "delete"),
                    ("esc", "back"),
                    ("q", "leave"),
                ],
                _ => &[
                    ("↑↓", "choose"),
                    ("enter", "change"),
                    ("esc", "back"),
                    ("q", "leave"),
                ],
            },
        }
    }

    fn on(&self) -> What {
        self.rows[self.chosen].0
    }

    /// A key, whose change is saved in `source`. What can't be saved stays as
    /// you typed or chose it.
    pub fn key(&mut self, key: &Key, source: &Path) -> Result<Pressed, String> {
        match &mut self.doing {
            Doing::Rows if self.open => return Ok(self.row_key(key)),
            Doing::Rows => return Ok(self.list_key(key)),
            Doing::Typing(..) => return self.typed(key.clone(), source),
            Doing::Permitting(now) => match key {
                Key::Left => *now = beside(*now).0,
                Key::Right => *now = beside(*now).1,
                Key::Enter => {
                    let name = now.name();
                    let saved = self.save(name, source)?;
                    self.doing = Doing::Rows;
                    return Ok(saved);
                }
                Key::Escape | Key::CtrlD => self.doing = Doing::Rows,
                _ => {}
            },
            Doing::Switching(on) => match key {
                Key::Left | Key::Right => *on = !*on,
                Key::Enter => {
                    let on = *on;
                    let set = Versions::open(source).and_then(|v| v.set_skills(on));
                    let set = set.map_err(|e| e.to_string())?;
                    self.doing = Doing::Rows;
                    return self.wrote(set.is_some(), source);
                }
                Key::Escape | Key::CtrlD => self.doing = Doing::Rows,
                _ => {}
            },
            Doing::Reading(skill) => match key {
                Key::Up => skill.scroll(|top| top.saturating_sub(1)),
                Key::Down => skill.scroll(|top| top.saturating_add(1)),
                Key::PageUp => skill.page(false),
                Key::PageDown => skill.page(true),
                Key::Home => skill.scroll(|_| 0),
                Key::End => skill.scroll(|_| usize::MAX),
                Key::Escape | Key::Backspace | Key::Left => self.doing = Doing::Rows,
                _ => return Ok(Pressed::Other),
            },
            // The wheel does nothing; all but a yes keeps it.
            Doing::Deleting if matches!(key, Key::Mouse(m) if m.what != MouseDid::Press) => {}
            Doing::Deleting => {
                self.doing = Doing::Rows;
                if *key == Key::Char('y') {
                    return self.delete(source);
                }
            }
        }
        Ok(Pressed::Here)
    }

    /// A key to the list of windows.
    fn list_key(&mut self, key: &Key) -> Pressed {
        match key {
            Key::Up => self.window = self.window.saturating_sub(1),
            Key::Down => self.window = (self.window + 1).min(WINDOWS.len() - 1),
            Key::Home => self.window = 0,
            Key::End => self.window = WINDOWS.len() - 1,
            Key::Enter | Key::Right => self.enter(self.window),
            _ => return Pressed::Other,
        }
        Pressed::Here
    }

    /// A key to the rows of a window.
    fn row_key(&mut self, key: &Key) -> Pressed {
        let rows = self.shown();
        match key {
            Key::Up => self.chosen = self.chosen.saturating_sub(1).max(rows.start),
            Key::Down => self.chosen = (self.chosen + 1).min(rows.end - 1),
            Key::Home => self.chosen = rows.start,
            Key::End => self.chosen = rows.end - 1,
            Key::Escape | Key::Backspace | Key::Left => self.open = false,
            Key::Enter => self.edit(),
            Key::Char('D') if matches!(self.on(), What::Mcp | What::Secret) => {
                self.doing = Doing::Deleting;
            }
            Key::Char('e') if self.on() == What::Secret => self.describe(),
            _ => return Pressed::Other,
        }
        Pressed::Here
    }

    /// The chosen value is typed now, from what it is. The permissions are
    /// one of three, and the value of a secret starts empty.
    fn edit(&mut self) {
        let (what, value) = &self.rows[self.chosen];
        let name = || what.name().to_string();
        self.doing = match what {
            What::Permissions => allowed(value).map_or(Doing::Rows, Doing::Permitting),
            What::Skills => Doing::Switching(value == on_off(true)),
            What::Skill => match self.skill(self.chosen) {
                Some(skill) => Doing::Reading(Box::new(Reading::new(skill))),
                None => Doing::Rows,
            },
            What::Secret => Doing::typing(Typed::Secret, hidden(value.clone())),
            What::NewSecret => Doing::typing(Typed::NewSecret, Rename::new(name())),
            What::NewMcp => Doing::typing(Typed::NewServer, Rename::new(name())),
            What::Mcp => {
                let url = &self.servers[value].url;
                Doing::typing(Typed::Value, Rename::from(value.clone(), url))
            }
            _ => Doing::typing(Typed::Value, Rename::from(name(), value)),
        };
    }

    /// What the chosen secret is for is typed now, from what it is.
    fn describe(&mut self) {
        let name = &self.rows[self.chosen].1;
        let mut typing = Rename::from(name.clone(), self.about(name));
        typing.optional = true;
        self.doing = Doing::typing(Typed::About, typing);
    }

    fn about(&self, name: &str) -> &str {
        let of = self.keys.iter().find(|(key, _)| key == name);
        of.map_or("", |(_, about)| about)
    }

    /// A key while something is typed. If it can't be taken, it stays as you
    /// typed it.
    fn typed(&mut self, key: Key, source: &Path) -> Result<Pressed, String> {
        let Doing::Typing(what, mut typing) = std::mem::take(&mut self.doing) else {
            return Ok(Pressed::Here);
        };
        let lines = matches!(&key, Key::Paste(text) if text.trim().contains('\n'));
        let taken = if typing.hidden && lines {
            Err("That is more than one line: `eft secret set NAME < FILE` takes it".into())
        } else {
            match typing.key(key) {
                Named::NotYet => {
                    self.doing = Doing::Typing(what, typing);
                    return Ok(Pressed::Here);
                }
                Named::Never => return Ok(Pressed::Here),
                Named::As(typed) => {
                    let taken = self.take(&what, &typing.id, &typed, source);
                    if taken.is_err() {
                        typing.set(&typed);
                    }
                    taken
                }
            }
        };
        if taken.is_err() {
            self.doing = Doing::Typing(what, typing);
        }
        taken
    }

    /// Takes what was typed: saves it, or has the next thing typed. `id` is
    /// the name of the secret it is of.
    fn take(
        &mut self,
        what: &Typed,
        id: &str,
        typed: &str,
        source: &Path,
    ) -> Result<Pressed, String> {
        let said = |e: harness::Error| e.to_string();
        if let Typed::Value = what {
            return self.save(typed, source);
        }
        let typed = typed.trim();
        match what {
            Typed::Value => {}
            Typed::NewSecret => {
                if self.keys.iter().any(|(k, _)| k == typed) {
                    return Err("A secret has that name: choose it to change it".into());
                }
                if !FileSecrets::is_name(typed) {
                    return Err("A name has only letters, digits, `-`, `_` and `.`".into());
                }
                self.doing = Doing::typing(Typed::Secret, hidden(typed.into()));
            }
            Typed::Secret => {
                FileSecrets::set(&self.secrets, id, typed).map_err(said)?;
                let new = self.on() == What::NewSecret;
                self.read(source)?;
                self.choose(What::Secret, id);
                self.saved = true;
                if new && self.on() == What::Secret {
                    self.describe();
                }
            }
            Typed::About => {
                FileSecrets::describe(&self.secrets, id, typed).map_err(said)?;
                self.read(source)?;
                self.saved = true;
            }
            Typed::NewServer => {
                // Any safe URL: only the name is there to check.
                check_server(typed, "https://localhost").map_err(|e| sentence(&e))?;
                if self.servers.contains_key(typed) {
                    return Err("A server has that name: choose it to change it".into());
                }
                let server = typed.into();
                self.doing = Doing::typing(Typed::Url { server }, Rename::new("Its URL".into()));
            }
            Typed::Url { server } => {
                check_server(server, typed).map_err(|e| sentence(&e))?;
                let (server, url) = (server.clone(), typed.into());
                self.doing = Doing::typing(Typed::Key { server, url }, its_key());
            }
            Typed::Key { server, url } => return self.add(server, url, typed, source),
        }
        Ok(Pressed::Here)
    }

    /// Saves a new MCP server. Its `key` goes to your secrets, as
    /// `mcp-<name>`, and only that name to `eft.toml`.
    fn add(&mut self, name: &str, url: &str, key: &str, source: &Path) -> Result<Pressed, String> {
        let secret = (!key.is_empty()).then(|| format!("mcp-{name}"));
        if let Some(secret) = &secret {
            FileSecrets::set(&self.secrets, secret, key).map_err(|e| e.to_string())?;
        }
        let server = McpServer {
            url: url.into(),
            about: None,
            key: secret.map(KeyEntry::bearer),
        };
        let added = Versions::open(source).and_then(|v| v.add_mcp(name, &server));
        added.map_err(|e| e.to_string())?;
        self.read(source)?;
        self.choose(What::Mcp, name);
        self.saved = true;
        Ok(Pressed::Saved)
    }

    /// Chooses the row of the secret or the MCP server `name`.
    fn choose(&mut self, what: What, name: &str) {
        let on = |row: &(What, String)| row.0 == what && row.1 == name;
        self.chosen = self.rows.iter().position(on).unwrap_or(self.chosen);
    }

    /// Deletes the chosen secret or MCP server.
    fn delete(&mut self, source: &Path) -> Result<Pressed, String> {
        let (what, name) = &self.rows[self.chosen];
        let server = *what == What::Mcp;
        if server {
            let removed = Versions::open(source).and_then(|v| v.remove_mcp(name));
            removed.map_err(|e| e.to_string())?;
        } else {
            FileSecrets::remove(&self.secrets, name).map_err(|e| e.to_string())?;
        }
        self.read(source)?;
        Ok(match server {
            true => Pressed::Saved,
            false => Pressed::Here,
        })
    }

    /// The settings and the secrets as they are now, whatever else changed
    /// there.
    fn read(&mut self, source: &Path) -> Result<(), String> {
        let now = Settings::open(source)?;
        (self.rows, self.keys, self.servers) = (now.rows, now.keys, now.servers);
        self.list_skills();
        // It may be gone, and it was in this window.
        let rows = self.within(WINDOWS[self.window].0);
        self.chosen = self.chosen.clamp(rows.start, rows.end - 1);
        Ok(())
    }

    /// Saves what was typed for the chosen one, if that is another value than
    /// it had.
    fn save(&mut self, typed: &str, source: &Path) -> Result<Pressed, String> {
        let (what, was) = &self.rows[self.chosen];
        let server = (*what == What::Mcp).then_some(was);
        let was = server.map_or(was, |name| &self.servers[name].url);
        if typed.trim() == was {
            return Ok(Pressed::Here);
        }
        let (path, to) = match server {
            Some(name) => {
                check_server(name, typed.trim()).map_err(|e| sentence(&e))?;
                (vec!["mcp", name, "url"], Setting::Text(typed.trim().into()))
            }
            None => (what.path().to_vec(), what.read(typed, &self.keys)?),
        };
        let message = format!("Set {} to {}", path.join("."), said(*what, &to));
        let set = Versions::open(source).and_then(|v| v.set(&path, &to, &message));
        let set = set.map_err(|e| e.to_string())?;
        self.wrote(set.is_some(), source)
    }

    /// Reads the settings again, after a commit or none if nothing changed.
    fn wrote(&mut self, saved: bool, source: &Path) -> Result<Pressed, String> {
        self.read(source)?;
        self.saved = saved;
        Ok(match saved {
            true => Pressed::Saved,
            false => Pressed::Here,
        })
    }

    /// A click: on a window it opens it, on a value it changes that one, and anywhere else it
    /// leaves the one that was typed as it is.
    pub fn click(&mut self, at: Position) {
        if self.reading().is_some() {
            return;
        }
        let on = self.drawn.iter().find(|(row, _)| row.contains(at));
        let on = on.map(|(_, k)| *k);
        if !self.open {
            if let Some(k) = on {
                self.enter(k);
            }
            return;
        }
        if !matches!(self.doing, Doing::Rows) && on == Some(self.chosen) {
            return;
        }
        self.doing = Doing::Rows;
        if let Some(k) = on {
            self.chosen = k;
            self.edit();
        }
    }

    /// How many rows it needs: those of the largest window, so that opening
    /// one moves nothing. The skills are known only then, and scroll.
    pub fn height(&self) -> u16 {
        let each = WINDOWS.map(|(window, _)| match window {
            Window::Skills => 1,
            _ => self.within(window).len(),
        });
        each.into_iter().fold(WINDOWS.len(), usize::max) as u16
    }

    /// The rows that are shown: the windows, or what is in the open one.
    fn shown(&self) -> Range<usize> {
        match self.open {
            true => self.within(WINDOWS[self.window].0),
            false => 0..WINDOWS.len(),
        }
    }

    pub fn draw(&mut self, area: Rect, buffer: &mut Buffer) {
        self.drawn.clear();
        if let Doing::Reading(skill) = &mut self.doing {
            return skill.draw(area, buffer);
        }
        let rows = self.shown();
        let chosen = if self.open { self.chosen } else { self.window };
        // The chosen one stays in sight.
        let top = (chosen - rows.start + 1).saturating_sub(area.height.into());
        let width = usize::from(area.width).saturating_sub(NAMES + 3);
        for (k, y) in rows.skip(top).zip(area.top()..area.bottom()) {
            let row = Rect::new(area.x, y, area.width, 1);
            self.drawn.push((row, k));
            let on = k == chosen;
            let (name, value) = match (self.open, &self.doing) {
                (true, Doing::Typing(_, typing)) if on => {
                    (clean_line(&typing.id), typing.row(width))
                }
                (open, doing) => {
                    let (name, value) = match (open, doing) {
                        (false, _) => (WINDOWS[k].1.into(), self.sum(WINDOWS[k].0)),
                        (true, Doing::Permitting(allow)) if on => {
                            (self.rows[k].0.name().into(), permissions("", Some(*allow)))
                        }
                        (true, Doing::Switching(told)) if on => {
                            let told = format!("‹ {} ›", on_off(*told));
                            (self.rows[k].0.name().into(), self.told(told))
                        }
                        (true, _) => self.row(k),
                    };
                    (
                        name,
                        Line::from(tui::buffer::spans(&one_row(&value, width))),
                    )
                }
            };
            let name = one_row(&vec![(Style::Dim, name)], NAMES - 1);
            let name = Line::from(tui::buffer::spans(&name));
            buffer.set_line(area.x + 2, y, &name, area.width.saturating_sub(2));
            if width == 0 {
                continue;
            }
            buffer.set_line(area.x + 2 + NAMES as u16, y, &value, width as u16);
            if on {
                buffer.set_string(area.x, y, "▌", look(Style::You));
                buffer.set_style(row, Look::new().add_modifier(Modifier::BOLD));
            }
        }
    }

    /// What the list says of a window: the most that matters of what is in it.
    fn sum(&self, window: Window) -> Spans {
        let rows = &self.rows[self.within(window)];
        let first = || clean_line(&rows[0].1);
        let names = |what: What| {
            let names: Vec<_> = rows.iter().filter(|(w, _)| *w == what).collect();
            let names: Vec<_> = names.iter().map(|(_, name)| clean_line(name)).collect();
            match names.is_empty() {
                true => vec![(Style::Dim, "none".into())],
                false => vec![(Style::Plain, names.join(", "))],
            }
        };
        match window {
            Window::Model => {
                let mut said = vec![(Style::Plain, first())];
                let key = rows.iter().find(|(what, _)| *what == What::Key);
                if key.is_some_and(|(_, key)| !self.has(key)) {
                    said.push((Style::Error, " · its key is not set".into()));
                }
                said
            }
            Window::Limits => vec![(Style::Plain, format!("{} calls per turn", first()))],
            Window::Permissions => permissions(&rows[0].1, None),
            Window::Skills => self.told(first()),
            Window::Servers => {
                let mut said = names(What::Mcp);
                let keys = self.servers.values().filter_map(|s| s.key.as_ref());
                if keys.into_iter().any(|key| !self.has(&key.secret)) {
                    said.push((Style::Error, " · a key is not set".into()));
                }
                said
            }
            Window::Secrets => names(What::Secret),
        }
    }

    /// Whether there is a secret `name`.
    fn has(&self, name: &str) -> bool {
        self.keys.iter().any(|(key, _)| key == name)
    }

    /// Whether the agent is told of your skills, and how many there are.
    fn told(&self, on: String) -> Spans {
        let mut said = vec![(Style::Plain, on)];
        match &self.skills {
            None => {}
            Some(Ok(skills)) => {
                let n = skills.iter().filter(|s| s.about.is_ok()).count();
                said.push((Style::Dim, format!(" · {n} found")));
            }
            Some(Err(why)) => said.push((Style::Error, format!(" · {}", clean_line(why)))),
        }
        said
    }

    /// The name and the value of the `k`th row.
    fn row(&self, k: usize) -> (String, Spans) {
        let (what, value) = &self.rows[k];
        let name = match what {
            What::Secret | What::Mcp | What::Skill => clean_line(value),
            _ => what.name().into(),
        };
        let mut shown = vec![(Style::Plain, clean_line(&with_unit(*what, value)))];
        if *what == What::Permissions {
            shown = permissions(value, None);
        }
        if *what == What::Skills {
            shown = self.told(value.clone());
        }
        if let Some(skill) = self.skill(k).filter(|_| *what == What::Skill) {
            shown = vec![match &skill.about {
                Ok(about) => (Style::Dim, clean_line(about)),
                Err(why) => (Style::Error, clean_line(why)),
            }];
        }
        if *what == What::Secret {
            shown = vec![(Style::Plain, HIDDEN.into())];
            if self.rows.contains(&(What::Key, value.clone())) {
                shown.push((Style::Dim, " · the model's key".into()));
            }
            let about = self.about(value);
            if !about.is_empty() {
                shown.push((Style::Dim, format!(" · {}", clean_line(about))));
            }
            let of = self.servers.iter().filter(|(_, s)| uses(s, value));
            for (name, _) in of {
                shown.push((Style::Dim, format!(" · the key of {}", clean_line(name))));
            }
        }
        if *what == What::Mcp {
            let server = &self.servers[value];
            shown = vec![(Style::Plain, clean_line(&server.url))];
            if let Some(key) = &server.key {
                let missing = !self.has(&key.secret);
                shown.push(match missing {
                    true => (Style::Error, " · its key is not set".into()),
                    false => (Style::Dim, " · with a key".into()),
                });
            }
        }
        if *what == What::Key && !self.has(value) {
            shown.push((Style::Error, " · not set".into()));
        }
        (name, shown)
    }
}

/// The new value of the secret `name`, which is not shown.
fn hidden(name: String) -> Rename {
    let mut typing = Rename::new(name);
    typing.hidden = true;
    typing
}

/// The key of a new MCP server, which is not shown and may be left empty.
fn its_key() -> Rename {
    let mut typing = hidden("Its key".into());
    typing.optional = true;
    typing
}

/// Whether `server` gets the secret `name`.
fn uses(server: &McpServer, name: &str) -> bool {
    server.key.as_ref().is_some_and(|k| k.secret == name)
}

/// `why` as the last row says it.
fn sentence(why: &str) -> String {
    let mut chars = why.chars();
    let first = chars.next().map(|c| c.to_ascii_uppercase());
    first.into_iter().chain(chars).collect()
}

/// What is before `allow` and after it, of the three.
fn beside(allow: Allow) -> (Allow, Allow) {
    match allow {
        Allow::Ask => (Allow::Ask, Allow::Edits),
        Allow::Edits => (Allow::Ask, Allow::All),
        Allow::All => (Allow::Edits, Allow::All),
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// The permissions and what they mean: those of `value`, or between arrows
/// those that are chosen now.
fn permissions(value: &str, choosing: Option<Allow>) -> Vec<(Style, String)> {
    let shown = choosing.or(allowed(value).ok()).unwrap_or_default();
    let means = match shown {
        Allow::Ask => "before each call a policy asks about",
        Allow::Edits => "files in the workspace without asking",
        Allow::All => "every call without asking",
    };
    let name = match choosing {
        Some(_) => format!("‹ {} ›", shown.name()),
        None => shown.name().into(),
    };
    vec![(Style::Plain, name), (Style::Dim, format!(" · {means}"))]
}

fn with_unit(what: What, value: &str) -> String {
    match value {
        NO_LIMIT => value.into(),
        _ => format!("{value}{}", what.unit()),
    }
}

/// What the message of the commit says it is set to.
fn said(what: What, to: &Setting) -> String {
    match to {
        Setting::Text(text) => text.clone(),
        Setting::Number(n) => match what {
            What::Time | What::Wait => {
                with_unit(what, &(f64::from(*n) / MINUTE as f64).to_string())
            }
            _ => commas((*n).into()),
        },
        Setting::Gone => NO_LIMIT.into(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const TOML: &str = "[plugins]\nmessages = \"m\"\nmodels = [\"a\"]\n\n[model]\n\
        adapter = \"a\"\nname = \"small-model\"\nurl = \"https://example.com/v1\"\n\
        max_tokens = 16000\ncontext_tokens = 64000\n\
        key = { secret = \"openai\", header = \"authorization\", prefix = \"Bearer \" }\n\n\
        [budget]\nmodel_calls = 50\ntokens = 4000000\nwall_ms = 90000\n\n\
        [mcp.docs]\nurl = \"https://a.example/mcp\"\nkey = \"openai\"\n";

    /// The settings of an agent, with these secrets.
    pub(crate) fn settings(keys: &[&str]) -> Settings {
        let manifest = toml::from_str(TOML).unwrap();
        // A name, or a name and what it is for.
        let keys = keys.iter().map(|k| k.split_once(' ').unwrap_or((k, "")));
        let keys = keys.map(|(k, about)| (k.into(), about.into())).collect();
        // No file: a test here writes no secret.
        Settings::new(&manifest, keys, "/nonexistent/secrets.toml".into())
    }

    /// As if `n` skills were read, the second of them a bad one.
    pub(crate) fn with_skills(s: &mut Settings, n: usize) {
        let skill = |k: usize| Skill {
            name: format!("skill-{k}"),
            path: format!("~/.agents/skills/skill-{k}/SKILL.md"),
            about: match k {
                2 => Err("it has no description".into()),
                _ => Ok(format!("Use it for the task {k}")),
            },
            text: format!(
                "# Task {k}\n\nDo it in **two** steps:\n\n1. Read `a.txt`.\n2. Say what is \
                 in it, all of it, and in as many words as it takes to fill more than a row.\n"
            ),
            left_out: if k == 3 { 1234 } else { 0 },
        };
        s.found(Ok((1..=n).map(skill).collect()));
    }

    impl Settings {
        pub(crate) fn typing(&self) -> bool {
            matches!(self.doing, Doing::Typing(..))
        }
    }

    /// What is typed, as the screen has it.
    fn shown(s: &Settings) -> String {
        match &s.doing {
            Doing::Typing(_, typing) => typing.row(40).to_string(),
            _ => String::new(),
        }
    }

    #[test]
    fn a_number_is_read_as_people_write_it() {
        let read = |what: What, typed: &str| what.read(typed, &[]);
        for (typed, n) in [
            ("64000", 64_000),
            (" 64,000 tokens", 64_000),
            ("64k", 64_000),
            ("1.5M", 1_500_000),
        ] {
            assert_eq!(read(What::Reply, typed), Ok(Setting::Number(n)), "{typed}");
        }
        for (typed, ms) in [("30", 1_800_000), ("1.5 min", 90_000)] {
            assert_eq!(read(What::Time, typed), Ok(Setting::Number(ms)), "{typed}");
        }
        for typed in ["0", "-1", "inf", "1e3", "k", ".", "many", "5000M", "1 h"] {
            assert!(read(What::Calls, typed).is_err(), "{typed}");
        }
        // Only the budget may have no limit, and never on the calls.
        assert_eq!(read(What::Tokens, "No limit"), Ok(Setting::Gone));
        assert_eq!(read(What::Time, NO_LIMIT), Ok(Setting::Gone));
        assert!(read(What::Calls, NO_LIMIT).is_err());
        assert!(read(What::Wait, NO_LIMIT).is_err());
    }

    #[test]
    fn a_url_that_would_send_the_key_in_the_clear_is_refused() {
        let ok = |typed: &str| What::Url.read(typed, &[]).is_ok();
        assert!(ok("https://example.com/v1") && ok("http://localhost:8080/v1"));
        assert!(!ok("http://example.com/v1") && !ok("example.com") && !ok("https://"));
    }

    #[test]
    fn a_key_typed_in_place_of_its_name_is_refused_and_not_repeated() {
        let keys = [("openai".to_string(), String::new())];
        assert!(What::Key.read("openai", &keys).is_ok());
        let e = What::Key.read("sk-12345", &keys).unwrap_err();
        assert!(!e.contains("sk-12345"), "{e}");
    }

    #[test]
    fn a_new_secret_has_a_name_and_then_a_value_that_is_not_shown() {
        let nowhere = Path::new("/nonexistent");
        let mut s = settings(&["openai"]);
        for key in [Key::End, Key::Enter, Key::End, Key::Enter] {
            s.key(&key, nowhere).unwrap();
        }
        let typed = |s: &mut Settings, text: &str| {
            s.key(&Key::DeleteToStart, nowhere).unwrap();
            s.key(&Key::Paste(text.into()), nowhere)?;
            s.key(&Key::Enter, nowhere)
        };
        // Neither one that is there, which would be lost, nor a bad one.
        for name in ["openai", "my key", "a/b"] {
            assert!(
                typed(&mut s, name).is_err() && s.keys()[0].1 == "its value",
                "{name}"
            );
        }
        assert_eq!(typed(&mut s, "github"), Ok(Pressed::Here));
        assert!(s.typing() && s.keys()[0].1 == "save");
        // Neither the screen nor an error has the value.
        assert!(typed(&mut s, "sk-one\nsk-two").is_err());
        let e = typed(&mut s, " sk-12345\n").unwrap_err();
        assert!(!e.contains("sk-1"), "{e}");
        assert_eq!(shown(&s), "•••••••• ");
    }

    #[test]
    fn a_new_server_has_a_name_a_safe_url_and_a_key_that_is_not_shown() {
        let nowhere = Path::new("/nonexistent");
        let mut s = settings(&["openai"]);
        for key in [Key::End, Key::Up, Key::Enter, Key::End, Key::Enter] {
            s.key(&key, nowhere).unwrap();
        }
        let typed = |s: &mut Settings, text: &str| {
            s.key(&Key::DeleteToStart, nowhere).unwrap();
            s.key(&Key::Paste(text.into()), nowhere)?;
            s.key(&Key::Enter, nowhere)
        };
        for name in ["docs", "a b", "a.b"] {
            assert!(typed(&mut s, name).is_err(), "{name}");
            assert_eq!(s.keys()[0].1, "its URL");
        }
        assert_eq!(typed(&mut s, "issues"), Ok(Pressed::Here));
        for url in ["b.example", "http://b.example/mcp"] {
            assert!(typed(&mut s, url).is_err(), "{url}");
            assert_eq!(s.keys()[0].1, "its key");
        }
        assert_eq!(typed(&mut s, "https://b.example/mcp"), Ok(Pressed::Here));
        // Neither the screen nor an error has the key, and it stays typed.
        let e = typed(&mut s, "sk-12345").unwrap_err();
        assert!(!e.contains("sk-1"), "{e}");
        assert_eq!(shown(&s), "•••••••• ");
        // Without a key there is no secret to write: it gets to the source.
        s.key(&Key::DeleteToStart, nowhere).unwrap();
        let e = s.key(&Key::Enter, nowhere).unwrap_err();
        assert!(e.contains("/nonexistent") && s.typing(), "{e}");
        // Another one starts from its name.
        s.key(&Key::Escape, nowhere).unwrap();
        s.key(&Key::Enter, nowhere).unwrap();
        assert_eq!(s.keys()[0].1, "its URL");
    }

    #[test]
    fn the_permissions_are_chosen_and_not_typed() {
        let mut s = settings(&[]);
        let nowhere = Path::new("/nonexistent");
        s.enter(2);
        s.key(&Key::Enter, nowhere).unwrap();
        assert!(!s.typing());
        for (key, now) in [
            (Key::Left, Allow::Ask),
            (Key::Char('a'), Allow::Ask),
            (Key::Right, Allow::Edits),
            (Key::Right, Allow::All),
            (Key::Right, Allow::All),
            (Key::Left, Allow::Edits),
        ] {
            assert_eq!(s.key(&key, nowhere), Ok(Pressed::Here));
            assert!(matches!(s.doing, Doing::Permitting(is) if is == now));
        }
        // What can't be saved stays chosen, and Escape leaves it as it was.
        assert!(s.key(&Key::Enter, nowhere).is_err() && matches!(s.doing, Doing::Permitting(_)));
        assert_eq!(s.key(&Key::Escape, nowhere), Ok(Pressed::Here));
        assert!(matches!(s.doing, Doing::Rows) && s.rows[s.chosen].1 == "ask");
    }

    #[test]
    fn the_skills_are_read_once_their_window_opens_and_only_go_on_or_off() {
        let nowhere = Path::new("/nonexistent");
        let mut s = settings(&["openai"]);
        assert!(!s.wants_skills());
        s.enter(3);
        assert!(s.wants_skills());
        with_skills(&mut s, 3);
        assert!(!s.wants_skills() && s.shown().len() == 4);
        // A skill has nothing to change: it is shown.
        s.key(&Key::Down, nowhere).unwrap();
        s.key(&Key::Enter, nowhere).unwrap();
        assert_eq!(s.reading(), Some("skill-1"));
        s.key(&Key::Escape, nowhere).unwrap();
        assert!(s.on() == What::Skill && matches!(s.doing, Doing::Rows));
        s.key(&Key::Home, nowhere).unwrap();
        s.key(&Key::Enter, nowhere).unwrap();
        s.key(&Key::Right, nowhere).unwrap();
        assert!(matches!(s.doing, Doing::Switching(true)));
        // What can't be saved stays chosen.
        assert!(s.key(&Key::Enter, nowhere).is_err() && matches!(s.doing, Doing::Switching(true)));
        s.key(&Key::Escape, nowhere).unwrap();
        assert_eq!(s.rows[s.chosen], (What::Skills, "off".into()));
        // The windows after it have their rows still.
        s.key(&Key::Escape, nowhere).unwrap();
        s.key(&Key::End, nowhere).unwrap();
        s.key(&Key::Enter, nowhere).unwrap();
        assert_eq!(s.on(), What::Secret);
    }

    #[test]
    fn what_is_shown_is_read_as_the_same_value() {
        let s = settings(&["openai"]);
        let m: Manifest = toml::from_str(TOML).unwrap();
        let typed = |of: Window| !matches!(of, Window::Skills | Window::Servers | Window::Secrets);
        for (what, value) in s.rows.iter().filter(|(what, _)| typed(what.window())) {
            let to = what.read(value, &s.keys).unwrap();
            let n = |n: u64| Setting::Number(n as u32);
            let is = match what {
                What::Reply => n(m.model.max_tokens.into()),
                What::Context => n(m.model.context_tokens.into()),
                What::Calls => n(m.budget.model_calls),
                What::Tokens => n(m.budget.tokens.unwrap()),
                What::Time => n(m.budget.wall_ms.unwrap()),
                What::Wait => n(harness::ASK_MS),
                _ => Setting::Text(value.clone()),
            };
            assert_eq!(to, is, "{what:?}");
        }
    }
}
