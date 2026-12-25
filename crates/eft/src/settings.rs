//! The settings of the agent, on a page of `eft` alone: the values of its
//! `eft.toml` that you may want to change, each typed in its place and
//! saved as a commit. The plugins are not among them: one that is wrong
//! can stop the agent, or let it do more than you want.

use std::path::Path;

use harness::FileSecrets;
use tui::buffer::look;
use tui::keys::Key;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::{Position, Rect};
use tui::ratatui::style::{Modifier, Style as Look};
use tui::ratatui::text::{Line, Span};
use tui::{Style, draw::one_row};
use types::Allow;
use versions::{Manifest, Setting, Versions};

use crate::log_cli::clean;
use crate::rename::{Named, Rename};
use crate::run_cli::allowed;

/// The room for the names, before the values.
const NAMES: usize = 18;

const MINUTE: u64 = 60_000;
const NO_LIMIT: &str = "no limit";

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
        }
    }

    fn unit(self) -> &'static str {
        match self {
            What::Model | What::Url | What::Key => "",
            What::Calls | What::Tokens | What::Permissions => "",
            What::Reply | What::Context => " tokens",
            What::Time | What::Wait => " min",
        }
    }

    /// Whether an empty row is before it.
    fn starts_a_group(self) -> bool {
        matches!(self, What::Calls | What::Permissions)
    }

    /// What was typed for it, as `eft.toml` has it.
    fn read(self, typed: &str, keys: &[String]) -> Result<Setting, String> {
        let typed = typed.trim();
        let text = || Ok(Setting::Text(typed.into()));
        match self {
            What::Model => text(),
            What::Url if gateway::encrypted_or_local(typed) => text(),
            What::Url => Err("The URL starts with https://, or http:// on this machine".into()),
            What::Key if keys.iter().any(|k| k == typed) => text(),
            // Not said again: it may be the key itself.
            What::Key => Err("No secret has that name: `eft secret set NAME` adds one".into()),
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
    /// The names of your secrets.
    keys: Vec<String>,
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
        let secrets = harness::default_secrets().ok_or("HOME is not set")?;
        let secrets = FileSecrets::open(&secrets).map_err(|e| e.to_string())?;
        let keys = secrets.names().map(Into::into).collect();
        Ok(Settings::new(&manifest, keys))
    }

    fn new(m: &Manifest, keys: Vec<String>) -> Settings {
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
        Settings {
            rows,
            chosen: 0,
            typing: None,
            choosing: None,
            keys,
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

    /// A key while no value is typed or chosen. Returns whether it was for the page.
    pub fn key(&mut self, key: &Key) -> bool {
        match key {
            Key::Up => self.chosen = self.chosen.saturating_sub(1),
            Key::Down => self.chosen = (self.chosen + 1).min(self.rows.len() - 1),
            Key::Home => self.chosen = 0,
            Key::End => self.chosen = self.rows.len() - 1,
            Key::Enter => self.edit(),
            _ => return false,
        }
        true
    }

    /// The chosen value is typed now, from what it is. The permissions are
    /// one of three.
    fn edit(&mut self) {
        let (what, value) = &self.rows[self.chosen];
        match what {
            What::Permissions => self.choosing = allowed(value).ok(),
            _ => self.typing = Some(Rename::from(what.name().into(), value)),
        }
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
        let named = match &mut self.typing {
            Some(typing) => typing.key(key),
            None => return Ok(false),
        };
        let typed = match named {
            Named::NotYet => return Ok(false),
            Named::Never => {
                self.typing = None;
                return Ok(false);
            }
            Named::As(typed) => typed,
        };
        self.typing = None;
        let saved = self.save(&typed, source);
        if saved.is_err() {
            let name = self.rows[self.chosen].0.name();
            self.typing = Some(Rename::from(name.into(), &typed));
        }
        saved
    }

    /// Saves what was typed for the chosen one. Returns whether that is
    /// another value than it had.
    fn save(&mut self, typed: &str, source: &Path) -> Result<bool, String> {
        let (what, was) = &self.rows[self.chosen];
        if typed.trim() == was {
            return Ok(false);
        }
        let to = what.read(typed, &self.keys)?;
        let message = format!("Set {} to {}", what.path().join("."), said(*what, &to));
        let set = Versions::open(source).and_then(|v| v.set(what.path(), &to, &message));
        let set = set.map_err(|e| e.to_string())?;
        // As the file has it now, whatever else changed there.
        let now = Settings::open(source)?;
        (self.rows, self.keys) = (now.rows, now.keys);
        self.chosen = self.chosen.min(self.rows.len() - 1);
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
        if let Some(k) = on {
            self.chosen = k;
            self.edit();
        }
    }

    /// How many rows it needs.
    pub fn height(&self) -> u16 {
        let groups = self.rows.iter().filter(|(what, _)| what.starts_a_group());
        (self.rows.len() + groups.count()) as u16
    }

    pub fn draw(&mut self, area: Rect, buffer: &mut Buffer) {
        self.drawn.clear();
        // `None` is an empty row.
        let mut all: Vec<Option<usize>> = Vec::new();
        for (k, (what, _)) in self.rows.iter().enumerate() {
            if what.starts_a_group() {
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
            let name = Line::from(Span::styled(what.name(), look(Style::Dim)));
            buffer.set_line(area.x + 2, y, &name, area.width.saturating_sub(2));
            if width == 0 {
                continue;
            }
            let value = match &self.typing {
                Some(typing) if on => typing.row(width),
                _ => {
                    let mut shown = vec![(Style::Plain, clean(&with_unit(*what, value)))];
                    if *what == What::Permissions {
                        shown = permissions(value, self.choosing.filter(|_| on));
                    }
                    if *what == What::Key && !self.keys.contains(value) {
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
        [budget]\nmodel_calls = 50\ntokens = 4000000\nwall_ms = 90000\n";

    /// The settings of an agent, with these secrets.
    pub(crate) fn settings(keys: &[&str]) -> Settings {
        let manifest = toml::from_str(TOML).unwrap();
        Settings::new(&manifest, keys.iter().map(|k| k.to_string()).collect())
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
        let keys = ["openai".to_string()];
        assert!(What::Key.read("openai", &keys).is_ok());
        let e = What::Key.read("sk-12345", &keys).unwrap_err();
        assert!(!e.contains("sk-12345"), "{e}");
    }

    #[test]
    fn the_permissions_are_chosen_and_not_typed() {
        let mut s = settings(&[]);
        let nowhere = Path::new("/nonexistent");
        s.chosen = s.rows.len() - 2;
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
        for (what, value) in &s.rows {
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
