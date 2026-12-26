//! The settings of the agent, on a page of `eft` alone: the values of its
//! `eft.toml` that you may want to change, each typed in its place and
//! saved as a commit. The plugins are not among them: one that is wrong
//! can stop the agent, or let it do more than you want.
//!
//! Below them are your MCP servers, which are in `eft.toml` too, and then
//! your secrets, by their names. A value is never shown, nor is it in a
//! commit: it goes from what you type to `secrets.toml`, with what you say
//! that it is for.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use harness::FileSecrets;
use tui::buffer::look;
use tui::keys::Key;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::{Position, Rect};
use tui::ratatui::style::{Modifier, Style as Look};
use tui::ratatui::text::Line;
use tui::{Style, draw::one_row};
use types::Allow;
use versions::{KeyEntry, Manifest, McpServer, Setting, Versions, check_server};

use crate::rename::{Named, Rename};
use crate::run_cli::allowed;
use crate::text::clean_line;

/// The room for the names, before the values.
const NAMES: usize = 18;

const MINUTE: u64 = 60_000;
const NO_LIMIT: &str = "no limit";

/// What is shown for the value of a secret, however long it is.
const HIDDEN: &str = "••••••••";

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
            What::Mcp | What::NewMcp | What::Secret | What::NewSecret => &[],
        }
    }

    fn unit(self) -> &'static str {
        match self {
            What::Model | What::Url | What::Key => "",
            What::Calls | What::Tokens | What::Permissions => "",
            What::Mcp | What::NewMcp | What::Secret | What::NewSecret => "",
            What::Reply | What::Context => " tokens",
            What::Time | What::Wait => " min",
        }
    }

    /// Which of the groups it is in: an empty row is between two.
    fn group(self) -> u8 {
        match self {
            What::Model | What::Url | What::Key | What::Reply | What::Context => 0,
            What::Calls | What::Tokens | What::Time => 1,
            What::Permissions | What::Wait => 2,
            What::Mcp | What::NewMcp => 3,
            What::Secret | What::NewSecret => 4,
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
            What::Key => Err("No secret has that name: New secret, below, adds one".into()),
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

pub struct Settings {
    /// Each with its value as it is shown, but for the unit.
    rows: Vec<(What, String)>,
    chosen: usize,
    /// The new value of the chosen one, while you type it.
    typing: Option<Rename>,
    /// The new permissions, while you choose them.
    choosing: Option<Allow>,
    /// Whether you are asked if the chosen secret goes for good.
    pub deleting: bool,
    /// Your MCP servers.
    servers: BTreeMap<String, McpServer>,
    /// The name of the new server, and then its URL, once each is typed.
    adding: Vec<String>,
    /// The names of your secrets, each with what it is for.
    keys: Vec<(String, String)>,
    /// The file they are in.
    secrets: PathBuf,
    /// The last one was saved just now.
    pub saved: bool,
    /// Where the rows are, as last drawn: each with its place in `rows`.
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
        rows.extend(m.mcp.keys().map(|name| (What::Mcp, name.clone())));
        rows.push((What::NewMcp, String::new()));
        rows.extend(keys.iter().map(|(name, _)| (What::Secret, name.clone())));
        rows.push((What::NewSecret, String::new()));
        Settings {
            rows,
            chosen: 0,
            typing: None,
            choosing: None,
            deleting: false,
            servers: m.mcp.clone(),
            adding: Vec::new(),
            keys,
            secrets,
            saved: false,
            drawn: Vec::new(),
        }
    }

    pub fn typing(&self) -> bool {
        self.typing.is_some()
    }

    pub fn choosing(&self) -> bool {
        self.choosing.is_some()
    }

    /// Whether the name of a new secret is typed: its value is next.
    pub fn naming(&self) -> bool {
        self.typing.as_ref().is_some_and(|t| !t.hidden) && self.on() == What::NewSecret
    }

    /// What Enter does with what is typed for a new MCP server.
    pub fn adding(&self) -> Option<&'static str> {
        let typed = self.typing() && self.on() == What::NewMcp;
        typed.then_some(match self.adding.len() {
            0 => "its URL",
            1 => "its key",
            _ => "save, or leave it empty if it needs none",
        })
    }

    /// Whether the chosen one is something that `D` deletes.
    pub fn deletes(&self) -> bool {
        matches!(self.on(), What::Mcp | What::Secret)
    }

    /// Whether what a secret is for is typed.
    pub fn describing(&self) -> bool {
        self.typing
            .as_ref()
            .is_some_and(|t| t.optional && !t.hidden)
    }

    pub fn on_a_secret(&self) -> bool {
        self.on() == What::Secret
    }

    fn on(&self) -> What {
        self.rows[self.chosen].0
    }

    /// A key while no value is typed or chosen. Returns whether it was for the page.
    pub fn key(&mut self, key: &Key) -> bool {
        match key {
            Key::Up => self.chosen = self.chosen.saturating_sub(1),
            Key::Down => self.chosen = (self.chosen + 1).min(self.rows.len() - 1),
            Key::Home => self.chosen = 0,
            Key::End => self.chosen = self.rows.len() - 1,
            Key::Enter => self.edit(),
            Key::Char('D') if self.deletes() => self.deleting = true,
            Key::Char('e') if self.on_a_secret() => self.describe(),
            _ => return false,
        }
        true
    }

    /// The chosen value is typed now, from what it is. The permissions are
    /// one of three, and the value of a secret starts empty.
    fn edit(&mut self) {
        self.adding.clear();
        let (what, value) = &self.rows[self.chosen];
        match what {
            What::Permissions => self.choosing = allowed(value).ok(),
            What::Secret => self.typing = Some(hidden(value.clone())),
            What::Mcp => {
                let url = &self.servers[value].url;
                self.typing = Some(Rename::from(value.clone(), url));
            }
            _ => self.typing = Some(Rename::from(what.name().into(), value)),
        }
    }

    /// What the chosen secret is for is typed now, from what it is.
    fn describe(&mut self) {
        let name = &self.rows[self.chosen].1;
        let mut typing = Rename::from(name.clone(), self.about(name));
        typing.optional = true;
        self.typing = Some(typing);
    }

    fn about(&self, name: &str) -> &str {
        let of = self.keys.iter().find(|(key, _)| key == name);
        of.map_or("", |(_, about)| about)
    }

    /// A key while the permissions are chosen. Returns whether they were
    /// saved in `source`.
    pub fn choose(&mut self, key: Key, source: &Path) -> Result<bool, String> {
        let Some(now) = self.choosing else {
            return Ok(false);
        };
        match key {
            Key::Left => self.choosing = Some(beside(now).0),
            Key::Right => self.choosing = Some(beside(now).1),
            Key::Enter => {
                self.save(now.name(), source)?;
                self.choosing = None;
                return Ok(self.saved);
            }
            Key::Escape | Key::CtrlD => self.choosing = None,
            _ => {}
        }
        Ok(false)
    }

    /// A key while a value is typed. Returns whether it was saved in
    /// `source`. If it can't be, it stays as you typed it.
    pub fn typed(&mut self, key: Key, source: &Path) -> Result<bool, String> {
        let Some(typing) = &mut self.typing else {
            return Ok(false);
        };
        if typing.hidden && matches!(&key, Key::Paste(text) if text.trim().contains('\n')) {
            let why = "That is more than one line: `eft secret set NAME < FILE` takes it";
            return Err(why.into());
        }
        let named = typing.key(key);
        let typed = match named {
            Named::NotYet => return Ok(false),
            Named::Never => {
                self.typing = None;
                return Ok(false);
            }
            Named::As(typed) => typed,
        };
        if self.on() == What::NewMcp {
            return self.server(typed.trim(), source);
        }
        if matches!(self.on(), What::Secret | What::NewSecret) {
            return self.secret(typed.trim(), source).map(|()| false);
        }
        self.typing = None;
        let saved = self.save(&typed, source);
        if saved.is_err() {
            let name = match &self.rows[self.chosen] {
                (What::Mcp, name) => name.clone(),
                (what, _) => what.name().into(),
            };
            self.typing = Some(Rename::from(name, &typed));
        }
        saved
    }

    /// Takes what was typed for a secret: the name of a new one, whose value
    /// is typed next, or the value, or what it is for, which it saves. What
    /// a new one is for is typed last. If it can't, it stays as you typed it.
    fn secret(&mut self, typed: &str, source: &Path) -> Result<(), String> {
        let id = match self.typing.take() {
            Some(mut typing) if typing.optional => {
                if let Err(e) = FileSecrets::describe(&self.secrets, &typing.id, typed) {
                    typing.set(typed);
                    self.typing = Some(typing);
                    return Err(e.to_string());
                }
                self.read(source)?;
                self.saved = true;
                return Ok(());
            }
            Some(typing) if typing.hidden => typing.id,
            _ => {
                let why = match typed {
                    name if self.keys.iter().any(|(k, _)| k == name) => {
                        "A secret has that name: choose it to change it"
                    }
                    name if FileSecrets::is_name(name) => {
                        self.typing = Some(hidden(name.into()));
                        return Ok(());
                    }
                    _ => "A name has only letters, digits, `-`, `_` and `.`",
                };
                let name = What::NewSecret.name().into();
                self.typing = Some(Rename::from(name, typed));
                return Err(why.into());
            }
        };
        if let Err(e) = FileSecrets::set(&self.secrets, &id, typed) {
            let mut typing = Rename::from(id, typed);
            typing.hidden = true;
            self.typing = Some(typing);
            return Err(e.to_string());
        }
        let new = self.on() == What::NewSecret;
        self.read(source)?;
        let on = |(what, name): &(What, String)| *what == What::Secret && *name == id;
        self.chosen = self.rows.iter().position(on).unwrap_or(self.chosen);
        self.saved = true;
        if new && self.on_a_secret() {
            self.describe();
        }
        Ok(())
    }

    /// Takes what was typed for a new MCP server: its name, its URL, and
    /// then its key, which saves it. The key goes to your secrets, as
    /// `mcp-<name>`, and only that name to `eft.toml`. Returns whether it
    /// was saved. If it can't be, what was typed stays.
    fn server(&mut self, typed: &str, source: &Path) -> Result<bool, String> {
        let result = self.server_step(typed, source);
        if result.is_err() {
            self.typing = Some(match self.adding.len() {
                0 => Rename::from(What::NewMcp.name().into(), typed),
                1 => Rename::from("Its URL".into(), typed),
                _ => {
                    let mut key = its_key();
                    key.key(Key::Paste(typed.into()));
                    key
                }
            });
        }
        result
    }

    fn server_step(&mut self, typed: &str, source: &Path) -> Result<bool, String> {
        let [name, rest @ ..] = &self.adding[..] else {
            // Any safe URL: only the name is there to check.
            check_server(typed, "https://localhost").map_err(|e| sentence(&e))?;
            if self.servers.contains_key(typed) {
                return Err("A server has that name: choose it to change it".into());
            }
            self.adding.push(typed.into());
            self.typing = Some(Rename::new("Its URL".into()));
            return Ok(false);
        };
        let [url, ..] = rest else {
            check_server(name, typed).map_err(|e| sentence(&e))?;
            self.adding.push(typed.into());
            self.typing = Some(its_key());
            return Ok(false);
        };
        let secret = (!typed.is_empty()).then(|| format!("mcp-{name}"));
        if let Some(secret) = &secret {
            FileSecrets::set(&self.secrets, secret, typed).map_err(|e| e.to_string())?;
        }
        let server = McpServer {
            url: url.clone(),
            about: None,
            key: secret.map(KeyEntry::bearer),
        };
        let name = name.clone();
        let added = Versions::open(source).and_then(|v| v.add_mcp(&name, &server));
        added.map_err(|e| e.to_string())?;
        self.adding.clear();
        self.typing = None;
        self.read(source)?;
        let on = |row: &(What, String)| *row == (What::Mcp, name.clone());
        self.chosen = self.rows.iter().position(on).unwrap_or(self.chosen);
        self.saved = true;
        Ok(true)
    }

    /// Your answer to whether the chosen secret or MCP server goes: only a
    /// yes deletes it. Returns whether `eft.toml` changed.
    pub fn delete(&mut self, key: Key, source: &Path) -> Result<bool, String> {
        self.deleting = false;
        if key != Key::Char('y') {
            return Ok(false);
        }
        let (what, name) = &self.rows[self.chosen];
        let server = *what == What::Mcp;
        if server {
            let removed = Versions::open(source).and_then(|v| v.remove_mcp(name));
            removed.map_err(|e| e.to_string())?;
        } else {
            FileSecrets::remove(&self.secrets, name).map_err(|e| e.to_string())?;
        }
        self.read(source)?;
        Ok(server)
    }

    /// The settings and the secrets as they are now, whatever else changed
    /// there.
    fn read(&mut self, source: &Path) -> Result<(), String> {
        let now = Settings::open(source)?;
        (self.rows, self.keys, self.servers) = (now.rows, now.keys, now.servers);
        self.chosen = self.chosen.min(self.rows.len() - 1);
        Ok(())
    }

    /// Saves what was typed for the chosen one. Returns whether that is
    /// another value than it had.
    fn save(&mut self, typed: &str, source: &Path) -> Result<bool, String> {
        let (what, was) = &self.rows[self.chosen];
        let server = (*what == What::Mcp).then_some(was);
        let was = server.map_or(was, |name| &self.servers[name].url);
        if typed.trim() == was {
            return Ok(false);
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
        self.read(source)?;
        self.saved = set.is_some();
        Ok(self.saved)
    }

    /// A click: on a value it changes that one, and anywhere else it
    /// leaves the one that was typed as it is.
    pub fn click(&mut self, at: Position) {
        let on = self.drawn.iter().find(|(row, _)| row.contains(at));
        let on = on.map(|(_, k)| *k);
        if (self.typing() || self.choosing()) && on == Some(self.chosen) {
            return;
        }
        (self.typing, self.choosing) = (None, None);
        self.adding.clear();
        if let Some(k) = on {
            self.chosen = k;
            self.edit();
        }
    }

    /// How many rows it needs.
    pub fn height(&self) -> u16 {
        let groups = self.rows.chunk_by(|a, b| a.0.group() == b.0.group());
        (self.rows.len() + groups.count() - 1) as u16
    }

    pub fn draw(&mut self, area: Rect, buffer: &mut Buffer) {
        self.drawn.clear();
        // `None` is an empty row.
        let mut all: Vec<Option<usize>> = Vec::new();
        for (k, (what, _)) in self.rows.iter().enumerate() {
            if k > 0 && self.rows[k - 1].0.group() != what.group() {
                all.push(None);
            }
            all.push(Some(k));
        }
        // The chosen one stays in sight.
        let at = all.iter().position(|k| *k == Some(self.chosen));
        let top = (at.unwrap_or(0) + 1).saturating_sub(area.height.into());
        let width = usize::from(area.width).saturating_sub(NAMES + 3);
        for (k, y) in all.into_iter().skip(top).zip(area.top()..area.bottom()) {
            let Some(k) = k else { continue };
            let row = Rect::new(area.x, y, area.width, 1);
            self.drawn.push((row, k));
            let (what, value) = &self.rows[k];
            let on = k == self.chosen;
            let name = match (&self.typing, what) {
                (Some(typing), _) if on => clean_line(&typing.id),
                (_, What::Secret | What::Mcp) => clean_line(value),
                _ => what.name().into(),
            };
            let name = one_row(&vec![(Style::Dim, name)], NAMES - 1);
            let name = Line::from(tui::buffer::spans(&name));
            buffer.set_line(area.x + 2, y, &name, area.width.saturating_sub(2));
            if width == 0 {
                continue;
            }
            let value = match &self.typing {
                Some(typing) if on => typing.row(width),
                _ => {
                    let mut shown = vec![(Style::Plain, clean_line(&with_unit(*what, value)))];
                    if *what == What::Permissions {
                        shown = permissions(value, self.choosing.filter(|_| on));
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
                            let missing = !self.keys.iter().any(|(k, _)| *k == key.secret);
                            shown.push(match missing {
                                true => (Style::Error, " · its key is not set".into()),
                                false => (Style::Dim, " · with a key".into()),
                            });
                        }
                    }
                    if *what == What::Key && !self.keys.iter().any(|(k, _)| k == value) {
                        shown.push((Style::Error, " · not set".into()));
                    }
                    Line::from(tui::buffer::spans(&one_row(&shown, width)))
                }
            };
            buffer.set_line(area.x + 2 + NAMES as u16, y, &value, width as u16);
            if on {
                buffer.set_string(area.x, y, "▌", look(Style::You));
                buffer.set_style(row, Look::new().add_modifier(Modifier::BOLD));
            }
        }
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
        s.key(&Key::End);
        s.key(&Key::Enter);
        let typed = |s: &mut Settings, text: &str| {
            s.typed(Key::DeleteToStart, nowhere).unwrap();
            s.typed(Key::Paste(text.into()), nowhere)?;
            s.typed(Key::Enter, nowhere)
        };
        // Neither one that is there, which would be lost, nor a bad one.
        for name in ["openai", "my key", "a/b"] {
            assert!(typed(&mut s, name).is_err() && s.naming(), "{name}");
        }
        assert_eq!(typed(&mut s, "github"), Ok(false));
        assert!(s.typing() && !s.naming());
        // Neither the screen nor an error has the value.
        assert!(typed(&mut s, "sk-one\nsk-two").is_err());
        let e = typed(&mut s, " sk-12345\n").unwrap_err();
        assert!(!e.contains("sk-1"), "{e}");
        let typing = s.typing.as_ref().unwrap();
        assert_eq!(typing.row(40).to_string(), "•••••••• ");
    }

    #[test]
    fn a_new_server_has_a_name_a_safe_url_and_a_key_that_is_not_shown() {
        let nowhere = Path::new("/nonexistent");
        let mut s = settings(&["openai"]);
        for key in [Key::End, Key::Up, Key::Up, Key::Enter] {
            s.key(&key);
        }
        let typed = |s: &mut Settings, text: &str| {
            s.typed(Key::DeleteToStart, nowhere).unwrap();
            s.typed(Key::Paste(text.into()), nowhere)?;
            s.typed(Key::Enter, nowhere)
        };
        for name in ["docs", "a b", "a.b"] {
            assert!(typed(&mut s, name).is_err(), "{name}");
            assert_eq!(s.adding(), Some("its URL"));
        }
        assert_eq!(typed(&mut s, "issues"), Ok(false));
        for url in ["b.example", "http://b.example/mcp"] {
            assert!(typed(&mut s, url).is_err(), "{url}");
            assert_eq!(s.adding(), Some("its key"));
        }
        assert_eq!(typed(&mut s, "https://b.example/mcp"), Ok(false));
        // Neither the screen nor an error has the key, and it stays typed.
        let e = typed(&mut s, "sk-12345").unwrap_err();
        assert!(!e.contains("sk-1"), "{e}");
        assert_eq!(s.typing.as_ref().unwrap().row(40).to_string(), "•••••••• ");
        // Without a key there is no secret to write: it gets to the source.
        s.typed(Key::DeleteToStart, nowhere).unwrap();
        let e = s.typed(Key::Enter, nowhere).unwrap_err();
        assert!(e.contains("/nonexistent") && s.adding().is_some(), "{e}");
        // Another one starts from its name.
        s.typed(Key::Escape, nowhere).unwrap();
        s.key(&Key::Enter);
        assert_eq!(s.adding(), Some("its URL"));
    }

    #[test]
    fn the_permissions_are_chosen_and_not_typed() {
        let mut s = settings(&[]);
        let nowhere = Path::new("/nonexistent");
        s.chosen = s.rows.len() - 5;
        s.key(&Key::Enter);
        assert!(!s.typing());
        for (key, now) in [
            (Key::Left, Allow::Ask),
            (Key::Char('a'), Allow::Ask),
            (Key::Right, Allow::Edits),
            (Key::Right, Allow::All),
            (Key::Right, Allow::All),
            (Key::Left, Allow::Edits),
        ] {
            assert_eq!(s.choose(key, nowhere), Ok(false));
            assert_eq!(s.choosing, Some(now));
        }
        // What can't be saved stays chosen, and Escape leaves it as it was.
        assert!(s.choose(Key::Enter, nowhere).is_err() && s.choosing());
        assert_eq!(s.choose(Key::Escape, nowhere), Ok(false));
        assert!(!s.choosing() && s.rows[s.chosen].1 == "ask");
    }

    #[test]
    fn what_is_shown_is_read_as_the_same_value() {
        let s = settings(&["openai"]);
        let m: Manifest = toml::from_str(TOML).unwrap();
        let typed = |what: What| what.group() < 3;
        for (what, value) in s.rows.iter().filter(|(what, _)| typed(*what)) {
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
