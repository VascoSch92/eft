//! A conversation's new name, typed in its place in a list of `eft` alone,
//! or the new value of a setting.

use tui::Style;
use tui::buffer::spans;
use tui::draw::{View, text_rows};
use tui::input::{Done, Input};
use tui::keys::Key;
use tui::ratatui::text::Line;

pub struct Rename {
    /// The conversation it names, or the setting.
    pub id: String,
    /// Empty at first: what it was called is gone from the list meanwhile.
    name: Input,
}

/// What a key in it did.
#[derive(Debug, PartialEq, Eq)]
pub enum Named {
    NotYet,
    /// It is over, and the name stays as it was.
    Never,
    /// This is the name now.
    As(String),
}

impl Rename {
    pub fn new(id: String) -> Rename {
        Rename {
            id,
            name: Input::default(),
        }
    }

    /// From what it was, to change a part of it.
    pub fn from(id: String, was: &str) -> Rename {
        let mut rename = Rename::new(id);
        rename.name.set(was);
        rename
    }

    pub fn key(&mut self, key: Key) -> Named {
        match key {
            Key::Escape => return Named::Never,
            // A name is one line.
            Key::Newline | Key::Up | Key::Down => {}
            Key::Paste(text) => {
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                self.name.key(Key::Paste(text));
            }
            key => match self.name.key(key) {
                Some(Done::Line(name)) if name.trim().is_empty() => return Named::Never,
                Some(Done::Line(name)) => return Named::As(name),
                Some(Done::Leave) => return Named::Never,
                _ => {}
            },
        }
        Named::NotYet
    }

    /// What is typed, on one row `width` wide: of a long name, the part
    /// with the cursor.
    pub fn row(&self, width: usize) -> Line<'static> {
        let view = View {
            prompt: "",
            prompt_style: Style::Plain,
            input: &self.name,
            doing: "",
            status: "",
        };
        let rows = text_rows(&view, width);
        let at = rows.iter().find(|r| r.iter().any(|c| c.cursor));
        at.map_or_else(Line::default, |row| Line::from(spans(row)))
    }
}
