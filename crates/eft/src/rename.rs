//! The box of `eft` alone that names a conversation.

use tui::Style;
use tui::buffer::{look, spans};
use tui::draw::{View, text_rows};
use tui::input::{Done, Input};
use tui::keys::Key;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::Rect;
use tui::ratatui::text::{Line, Span};
use tui::ratatui::widgets::{Block, BorderType, Clear, Widget};

/// The widest it is.
const WIDE: u16 = 60;

pub struct Rename {
    /// The conversation it names.
    pub id: String,
    name: Input,
    /// What it is called without a name.
    first: String,
}

/// What a key in it did.
#[derive(Debug, PartialEq, Eq)]
pub enum Named {
    NotYet,
    /// It closes, and the name stays.
    Never,
    /// This is the name now: none, if it is empty.
    As(String),
}

impl Rename {
    /// For the conversation `id`, called `name`, or `first` without one.
    pub fn new(id: &str, name: Option<&str>, first: &str) -> Rename {
        let mut input = Input::default();
        input.set(name.unwrap_or_default());
        Rename {
            id: id.into(),
            name: input,
            first: first.into(),
        }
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
                Some(Done::Line(name)) => return Named::As(name),
                Some(Done::Leave) => return Named::Never,
                _ => {}
            },
        }
        Named::NotYet
    }

    /// In the middle of the screen, over what is there.
    pub fn draw(&self, buffer: &mut Buffer) {
        let all = buffer.area;
        let (width, height) = (all.width.min(WIDE), all.height.min(3));
        let place = Rect::new(
            all.x + (all.width - width) / 2,
            all.y + (all.height - height) / 2,
            width,
            height,
        );
        Clear.render(place, buffer);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(look(Style::You))
            .title(Span::styled(" Rename ", look(Style::Bold)));
        let inner = block.inner(place);
        block.render(place, buffer);
        let width = usize::from(inner.width).saturating_sub(2);
        let view = View {
            prompt: "",
            prompt_style: Style::Plain,
            input: &self.name,
            status: "",
        };
        let rows = text_rows(&view, width);
        // Of a long one, the row with the cursor.
        let at = rows.iter().position(|r| r.iter().any(|c| c.cursor));
        if let Some(row) = rows.get(at.unwrap_or(0))
            && inner.height > 0
        {
            let mut row = Line::from(spans(row));
            if self.name.text().is_empty() {
                row.spans
                    .push(Span::styled(self.first.clone(), look(Style::Dim)));
            }
            buffer.set_line(inner.x + 1, inner.y, &row, width as u16);
        }
    }
}
