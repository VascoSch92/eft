//! The box of `eft` alone that starts a conversation: a message, and the
//! folder it works in, which a list of the ones you used helps to pick.

use std::path::{Path, PathBuf};

use tui::buffer::{look, spans};
use tui::draw::{View, one_row, text_rows};
use tui::input::{Done, Input};
use tui::keys::Key;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::{Position, Rect};
use tui::ratatui::style::Modifier;
use tui::ratatui::text::{Line, Span};
use tui::ratatui::widgets::{Block, BorderType, Clear, Widget};
use tui::{Spans, Style};

use crate::overview::Talk;
use crate::text::clean_line;
use crate::text::home_short;

/// The most rows of the message, and of folders, that are shown at once.
const MESSAGE_ROWS: usize = 6;
const FOLDERS: usize = 8;

const HOUR: u64 = 60 * 60 * 1000;
const DAY: u64 = 24 * HOUR;

/// A folder that conversations worked in, and when the last one did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub path: PathBuf,
    pub last: Option<u64>,
}

/// The box.
pub struct Start {
    message: Input,
    pub folder: PathBuf,
    folders: Vec<Folder>,
    /// The folders in the home directory.
    home: Vec<PathBuf>,
    /// What you type goes in the box.
    pub typing: bool,
    picker: Option<Picker>,
    /// Where it is, as last drawn, and the list of folders with its first
    /// row.
    area: Rect,
    list: Rect,
}

#[derive(Default)]
struct Picker {
    typed: Input,
    chosen: usize,
}

/// What a key or a click in the box asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Asked {
    Nothing,
    /// To send this in a new conversation.
    Start(String),
    /// To go to the conversations under it.
    Down,
    /// To leave: with `/exit`, or Ctrl-D in the empty box.
    Leave,
    /// This is no command, and a chat would not send it.
    NoCommand(String),
}

impl Start {
    /// In `folder` until you pick another.
    pub fn new(folder: PathBuf, folders: Vec<Folder>) -> Start {
        Start {
            message: Input::default(),
            folder,
            folders,
            home: Vec::new(),
            typing: true,
            picker: None,
            area: Rect::ZERO,
            list: Rect::ZERO,
        }
    }

    pub fn set_folders(&mut self, folders: Vec<Folder>) {
        self.folders = folders;
    }

    /// The message was sent: the box is empty again.
    pub fn sent(&mut self) {
        self.message.take();
    }

    pub fn key(&mut self, key: Key) -> Asked {
        if self.picker.is_some() {
            self.pick(key);
            return Asked::Nothing;
        }
        match key {
            // The cards are above.
            Key::Escape | Key::Up => self.typing = false,
            Key::Down => return Asked::Down,
            Key::Tab => self.open_picker(),
            Key::Enter => {
                // As in a chat.
                let message = self.message.text().trim();
                if message == "/exit" {
                    return Asked::Leave;
                }
                if message.starts_with('/') {
                    let name = message.split_whitespace().next();
                    return Asked::NoCommand(name.unwrap_or_default().into());
                }
                if !message.is_empty() {
                    return Asked::Start(message.into());
                }
            }
            key => {
                if self.message.key(key) == Some(Done::Leave) {
                    return Asked::Leave;
                }
            }
        }
        Asked::Nothing
    }

    fn open_picker(&mut self) {
        let home = on_disk(&full("~/", &self.folder)).into_iter().skip(1);
        self.home = home.map(|folder| folder.path).collect();
        self.picker = Some(Picker::default());
    }

    /// A key to the list of folders.
    fn pick(&mut self, key: Key) {
        let found = self.found();
        let Some(picker) = &mut self.picker else {
            return;
        };
        let chosen = found.get(picker.chosen).map(|f| f.path.clone());
        match key {
            Key::Escape => self.picker = None,
            Key::Up => picker.chosen = picker.chosen.saturating_sub(1),
            Key::Down => {
                picker.chosen = (picker.chosen + 1).min(found.len().saturating_sub(1));
            }
            Key::Enter => {
                if let Some(path) = chosen {
                    self.folder = path;
                    self.picker = None;
                }
            }
            // What is chosen, to type on from there.
            Key::Tab => {
                if let Some(path) = chosen {
                    let path = home_short(&path.display().to_string());
                    picker
                        .typed
                        .set(&format!("{}/", path.trim_end_matches('/')));
                    picker.chosen = 0;
                }
            }
            Key::Newline => {}
            key => {
                picker.typed.key(key);
                picker.chosen = 0;
            }
        }
    }

    /// The folders that what is typed finds: of a path, those on disk that
    /// start with it, and otherwise those you used that have it in them.
    fn found(&self) -> Vec<Folder> {
        let typed = self.picker.as_ref().map_or("", |p| p.typed.text().trim());
        if typed.starts_with(['/', '~', '.']) {
            return on_disk(&full(typed, &self.folder));
        }
        let typed = typed.to_lowercase();
        let has = |f: &&Folder| {
            let path = home_short(&f.path.display().to_string()).to_lowercase();
            typed.split_whitespace().all(|word| path.contains(word))
        };
        let mut found: Vec<Folder> = self.folders.iter().filter(has).cloned().collect();
        // The one you are in, though none worked there yet, and with a word
        // typed, those in the home directory.
        let more = match typed.is_empty() {
            true => vec![self.folder.clone()],
            false => self.home.clone(),
        };
        for path in more {
            let folder = Folder { path, last: None };
            if has(&&folder) && !found.iter().any(|f| f.path == folder.path) {
                found.push(folder);
            }
        }
        found
    }

    /// Whether a click at `at` was for the box: it types there, or picks a
    /// folder.
    pub fn click(&mut self, at: Position) -> bool {
        if self.picker.is_some() {
            if self.list.contains(at) {
                let found = self.found();
                if let Some(picker) = &mut self.picker {
                    let row = usize::from(at.y - self.list.y);
                    picker.chosen = first(picker.chosen, self.list.height) + row;
                    if picker.chosen < found.len() {
                        self.pick(Key::Enter);
                    }
                }
            } else {
                self.picker = None;
            }
            return true;
        }
        if !self.area.contains(at) {
            self.typing = false;
            return false;
        }
        self.typing = true;
        // The folder is in the box's last row.
        if at.y + 1 == self.area.bottom() {
            self.open_picker();
        }
        true
    }

    /// The rows of the message on `width` columns, those around the cursor.
    fn rows(&self, width: usize) -> Vec<Line<'static>> {
        let view = View {
            prompt: "❯ ",
            prompt_style: Style::You,
            input: &self.message,
            doing: "",
            status: "",
        };
        let mut rows = text_rows(&view, width);
        let typing = self.typing && self.picker.is_none();
        let at = rows.iter().position(|r| r.iter().any(|c| c.cursor));
        if !typing {
            // At the end the cursor is a cell of its own.
            for row in &mut rows {
                row.retain(|cell| !cell.cursor || cell.text != " ");
                row.iter_mut().for_each(|cell| cell.cursor = false);
            }
        }
        let from = (at.unwrap_or(0) + 1).saturating_sub(MESSAGE_ROWS);
        let shown = rows.iter().skip(from).take(MESSAGE_ROWS);
        let mut shown: Vec<Line> = shown.map(|row| Line::from(spans(row))).collect();
        if self.message.text().is_empty()
            && let Some(row) = shown.first_mut()
        {
            let ask = "What should eft do?";
            row.spans.push(Span::styled(ask, look(Style::Dim)));
        }
        shown
    }

    /// How high it is on `width` columns.
    pub fn height(&self, width: u16) -> u16 {
        self.rows(usize::from(width).saturating_sub(4)).len() as u16 + 2
    }

    pub fn draw(&mut self, area: Rect, buffer: &mut Buffer) {
        self.area = area;
        let edge = if self.typing {
            Style::You
        } else {
            Style::Border
        };
        let room = usize::from(area.width).saturating_sub(20);
        let folder = home_short(&self.folder.display().to_string());
        let folder = one_row(&vec![(Style::Plain, clean_line(&folder))], room);
        let mut place = vec![Span::raw(" ")];
        place.extend(spans(&folder));
        place.push(Span::raw(" "));
        let name = match self.typing {
            true => look(Style::Bold),
            false => look(Style::Dim),
        };
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(look(edge))
            .title(Span::styled(" New conversation ", name))
            .title_bottom(Line::from(place));
        if self.typing {
            let keys = vec![
                Span::styled(" tab", look(Style::Bold)),
                Span::styled(" folder ", look(Style::Dim)),
            ];
            block = block.title_bottom(Line::from(keys).right_aligned());
        }
        let inner = block.inner(area);
        block.render(area, buffer);
        let width = usize::from(inner.width).saturating_sub(2);
        for (row, y) in self.rows(width).iter().zip(inner.top()..inner.bottom()) {
            buffer.set_line(inner.x + 1, y, row, width as u16);
        }
    }

    /// The list of folders, over what is in `area`, as near to the box as
    /// there is room. `now` says how long ago each was used.
    pub fn draw_picker(&mut self, area: Rect, now: u64, buffer: &mut Buffer) {
        let found = self.found();
        let Some(picker) = &self.picker else {
            return;
        };
        let height = (found.len().clamp(1, FOLDERS) as u16 + 3).min(area.height);
        let y = self.area.y.min(area.bottom() - height).max(area.y);
        let place = Rect::new(area.x, y, area.width, height);
        Clear.render(place, buffer);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(look(Style::You))
            .title(Span::styled(" Folder ", look(Style::Bold)));
        let inner = block.inner(place);
        block.render(place, buffer);
        let width = usize::from(inner.width).saturating_sub(2);
        let view = View {
            prompt: "❯ ",
            prompt_style: Style::You,
            input: &picker.typed,
            doing: "",
            status: "",
        };
        // On one row, its end.
        if let Some(row) = text_rows(&view, width).last() {
            let mut row = Line::from(spans(row));
            if picker.typed.text().is_empty() {
                let ask = "Type to find one, or a path";
                row.spans.push(Span::styled(ask, look(Style::Dim)));
            }
            if inner.height > 0 {
                buffer.set_line(inner.x + 1, inner.y, &row, width as u16);
            }
        }
        self.list = Rect::new(
            inner.x,
            inner.y + 1,
            inner.width,
            inner.height.saturating_sub(1),
        )
        .intersection(inner);
        if found.is_empty() && self.list.height > 0 {
            let none = Span::styled("no such folder", look(Style::Dim));
            buffer.set_span(self.list.x + 3, self.list.y, &none, width as u16);
        }
        let top = first(picker.chosen, self.list.height);
        let shown = found.iter().enumerate().skip(top);
        for ((k, folder), y) in shown.zip(self.list.top()..self.list.bottom()) {
            let ago = folder.last.map_or(String::new(), |at| ago(at, now));
            let room = width.saturating_sub(ago.len() + 4);
            let path = clean_line(&home_short(&folder.path.display().to_string()));
            let path: Spans = vec![(Style::Plain, path)];
            let mut line = Line::from(spans(&one_row(&path, room)));
            if k == picker.chosen {
                buffer.set_string(self.list.x, y, "▌", look(Style::You));
                line = line.style(look(Style::Plain).add_modifier(Modifier::BOLD));
            }
            buffer.set_line(self.list.x + 2, y, &line, room as u16);
            let x = self.list.right().saturating_sub(ago.len() as u16 + 1);
            if x > self.list.x {
                buffer.set_string(x, y, ago, look(Style::Dim));
            }
        }
    }

    /// The row under it.
    pub fn bottom(&self) -> u16 {
        self.area.bottom()
    }

    /// Whether the list of folders is open.
    pub fn picking(&self) -> bool {
        self.picker.is_some()
    }
}

/// The first folder shown in `rows` rows, so that the one `chosen` is.
fn first(chosen: usize, rows: u16) -> usize {
    (chosen + 1).saturating_sub(rows.into())
}

/// The folders `talks` worked in and that are still there, those used most
/// and last first. Not eft's own, as a candidate's.
pub fn folders(talks: &[Talk], now: u64) -> Vec<Folder> {
    let own = std::env::var_os("HOME").map(|home| Path::new(&home).join(".eft"));
    let mut all: Vec<(Folder, f64)> = Vec::new();
    for talk in talks {
        let Some(path) = talk.workspace.as_deref().map(PathBuf::from) else {
            continue;
        };
        let last = talk.last.as_ms();
        // As zoxide weighs a visit by how long ago it was.
        let weight = match now.saturating_sub(last) {
            0..HOUR => 4.0,
            HOUR..DAY => 2.0,
            age if age < 7 * DAY => 0.5,
            _ => 0.25,
        };
        match all.iter_mut().find(|(f, _)| f.path == path) {
            Some((folder, score)) => {
                folder.last = folder.last.max(Some(last));
                *score += weight;
            }
            None => {
                let last = Some(last);
                all.push((Folder { path, last }, weight));
            }
        }
    }
    all.retain(|(f, _)| own.as_ref().is_none_or(|own| !f.path.starts_with(own)) && f.path.is_dir());
    all.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.last.cmp(&a.0.last)));
    all.into_iter().map(|(folder, _)| folder).collect()
}

/// `typed` as a whole path: from the home directory after a `~`, and from
/// `folder` if it is relative.
fn full(typed: &str, folder: &Path) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match typed.strip_prefix('~') {
        Some("") => format!("{home}/"),
        Some(rest) if rest.starts_with('/') => format!("{home}{rest}"),
        _ if typed.starts_with('/') => typed.into(),
        _ => {
            // Without its dots, but for a hidden name's.
            let (dir, start) = typed.rsplit_once('/').unwrap_or(("", typed));
            let dir = folder.join(dir);
            let dir = dir.canonicalize().unwrap_or(dir);
            format!("{}/{start}", dir.display())
        }
    }
}

/// The folder at `path`, if there is one, and those that start with it.
fn on_disk(path: &str) -> Vec<Folder> {
    let folder = |path: PathBuf| Folder { path, last: None };
    let (dir, start) = path.rsplit_once('/').unwrap_or(("", path));
    let whole = Path::new(path);
    let mut all = Vec::new();
    if whole.is_dir()
        && let Ok(whole) = whole.canonicalize()
    {
        all.push(folder(whole));
    }
    let dir = Path::new(if dir.is_empty() { "/" } else { dir });
    let lower = start.to_lowercase();
    let mut under: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            // A hidden one only if a dot was typed.
            name.starts_with(&lower) && (!name.starts_with('.') || start.starts_with('.'))
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path != whole)
        .collect();
    under.sort();
    all.extend(under.into_iter().map(folder));
    all
}

/// How long before `now` it was `at`.
fn ago(at: u64, now: u64) -> String {
    let past = now.saturating_sub(at);
    let (n, what) = match past {
        0..60_000 => return "now".into(),
        60_000..HOUR => (past / 60_000, "minute"),
        HOUR..DAY => (past / HOUR, "hour"),
        _ => (past / DAY, "day"),
    };
    format!("{n} {what}{} ago", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(start: &mut Start, text: &str) {
        for c in text.chars() {
            assert_eq!(start.key(Key::Char(c)), Asked::Nothing);
        }
    }

    fn used(path: &str) -> Folder {
        Folder {
            path: path.into(),
            last: Some(1),
        }
    }

    fn paths(start: &Start) -> Vec<String> {
        let found = start.found().into_iter();
        found.map(|f| f.path.display().to_string()).collect()
    }

    #[test]
    fn enter_starts_with_the_message_and_not_with_nothing() {
        let mut s = Start::new("/w".into(), Vec::new());
        s.typing = true;
        assert_eq!(s.key(Key::Enter), Asked::Nothing);
        typed(&mut s, " q1 ");
        s.key(Key::Newline);
        typed(&mut s, "two");
        let asked = s.key(Key::Enter);
        assert_eq!(asked, Asked::Start("q1 \ntwo".into()));
        // It is there until it was sent, and Escape keeps it too.
        s.key(Key::Escape);
        assert!(!s.typing && s.message.text() == " q1 \ntwo");
        s.sent();
        assert_eq!(s.message.text(), "");
        s.typing = true;
        // The commands of a chat: one works here too, and none is sent.
        typed(&mut s, "/clear now");
        assert_eq!(s.key(Key::Enter), Asked::NoCommand("/clear".into()));
        assert_eq!(s.key(Key::CtrlD), Asked::Nothing);
        s.key(Key::DeleteToStart);
        assert_eq!(s.key(Key::CtrlD), Asked::Leave);
        typed(&mut s, "/exit ");
        assert_eq!(s.key(Key::Enter), Asked::Leave);
    }

    #[test]
    fn a_word_finds_a_folder_you_used_and_a_path_one_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for dir in ["app/src", "apple", ".app", "other"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("apps.txt"), "").unwrap();
        let mut s = Start::new(root.clone(), vec![used("/x/Parser"), used("/x/web app")]);
        s.typing = true;
        s.key(Key::Tab);
        // Those you used, then the one you are in.
        let here = root.display().to_string();
        assert_eq!(paths(&s), ["/x/Parser", "/x/web app", here.as_str()]);
        s.home = vec!["/h/parsers".into(), "/x/Parser".into()];
        typed(&mut s, "pars");
        assert_eq!(paths(&s), ["/x/Parser", "/h/parsers"]);
        for (text, finds) in [
            ("./ap", vec!["app", "apple"]),
            ("./.a", vec![".app"]),
            ("./app/", vec!["app", "app/src"]),
            ("./none", vec![]),
        ] {
            s.key(Key::DeleteToStart);
            typed(&mut s, text);
            let finds: Vec<String> = finds.iter().map(|f| format!("{here}/{f}")).collect();
            assert_eq!(paths(&s), finds, "{text}");
        }
        // Nothing found, nothing taken.
        s.key(Key::Enter);
        assert!(s.picking() && s.folder == root);
        // Tab goes in the one chosen, and Enter takes it.
        s.key(Key::DeleteToStart);
        typed(&mut s, &format!("{here}/ap"));
        s.key(Key::Tab);
        s.key(Key::Down);
        s.key(Key::Enter);
        assert_eq!(s.folder, root.join("app/src"));
        assert!(!s.picking() && s.typing);
    }

    #[test]
    fn the_folder_chosen_is_in_sight_and_a_click_takes_the_one_under_it() {
        let used = (0..20).map(|n| used(&format!("/w/f{n}"))).collect();
        let mut s = Start::new("/w".into(), used);
        s.typing = true;
        s.key(Key::Tab);
        for _ in 0..12 {
            s.key(Key::Down);
        }
        for height in [6, 30] {
            let mut buffer = Buffer::empty(Rect::new(0, 0, 60, height));
            s.draw(Rect::new(0, 0, 60, 3), &mut buffer);
            s.draw_picker(buffer.area, 1, &mut buffer);
            let shown = tui::buffer::snapshot(&buffer, false);
            assert!(shown.contains("▌ /w/f12"), "{shown}");
        }
        let y = s.list.bottom() - 2;
        assert!(s.click(Position::new(5, y)));
        assert_eq!(s.folder, Path::new("/w/f11"));
    }

    #[test]
    fn folders_used_more_and_lately_are_first_and_those_gone_are_not_there() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let dir = tmp.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir.display().to_string()
        };
        let now = 100 * DAY;
        let talk = |workspace: String, age: u64| Talk {
            name: None,
            id: "c".into(),
            state: types::ConversationState::Idle,
            last: types::Timestamp::from_ms(now - age),
            workspace: Some(workspace),
            snapshot: None,
            versions: Vec::new(),
            said: Vec::new(),
            allowed: 0,
            denied: 0,
            calls: 0,
            tokens: 0,
            did: Default::default(),
            live: false,
            size: 0,
        };
        let mut talks = vec![
            talk(dir("once"), HOUR / 2),
            talk(tmp.path().join("gone").display().to_string(), 0),
        ];
        talks.extend((1..4).map(|n| talk(dir("often"), n * 2 * HOUR)));
        talks.extend((1..4).map(|n| talk(dir("old"), n * 9 * DAY)));
        let all = folders(&talks, now);
        let names: Vec<_> = all.iter().map(|f| f.path.file_name().unwrap()).collect();
        assert_eq!(names, ["often", "once", "old"]);
        assert_eq!(all[0].last, Some(now - 2 * HOUR));
    }

    #[test]
    fn how_long_ago_it_was() {
        let shown = [0, 60_000, 2 * HOUR, DAY, 9 * DAY].map(|past| ago(DAY * 9 - past, DAY * 9));
        assert_eq!(
            shown,
            [
                "now",
                "1 minute ago",
                "2 hours ago",
                "1 day ago",
                "9 days ago"
            ]
        );
        assert_eq!(ago(5, 0), "now");
    }
}
