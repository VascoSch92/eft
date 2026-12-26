//! One of your skills, as the settings show it once you press it: where its
//! file is, what the agent is told that it is for, and what it says.

use harness::Skill;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::Rect;
use tui::ratatui::text::Line;
use tui::{Print, Printed, Style, buffer::spans};

use crate::story::{say, thousands};
use crate::text::{clean, clean_line};

/// What one step of the wheel moves.
const FAR: usize = 3;

pub struct Reading {
    pub name: String,
    out: Printed,
    /// `out` on the columns of `area`.
    rows: Vec<Line<'static>>,
    area: Rect,
    /// The first row that is shown.
    top: usize,
}

impl Reading {
    pub fn new(skill: &Skill) -> Reading {
        let mut out = Printed::default();
        out.print(Style::Dim, &format!("{}\n", clean_line(&skill.path)));
        let (style, about) = match &skill.about {
            Ok(about) => (Style::Bold, about),
            Err(why) => (Style::Error, why),
        };
        out.print(style, &format!("{}\n", clean_line(about)));
        let text = clean(skill.text.trim());
        if !text.is_empty() {
            out.print(Style::Plain, "\n");
            say(&mut out, &text);
        }
        if skill.left_out > 0 {
            let more = format!("\n… {} more bytes in the file\n", thousands(skill.left_out));
            out.print(Style::Dim, &more);
        }
        Reading {
            name: clean_line(&skill.name),
            out,
            rows: Vec::new(),
            area: Rect::default(),
            top: 0,
        }
    }

    /// Moves what is shown. `draw` holds it to the end.
    pub fn scroll(&mut self, to: impl Fn(usize) -> usize) {
        self.top = to(self.top);
    }

    pub fn wheel(&mut self, down: bool) {
        self.by(FAR, down);
    }

    pub fn page(&mut self, down: bool) {
        self.by(usize::from(self.area.height).saturating_sub(2).max(1), down);
    }

    fn by(&mut self, rows: usize, down: bool) {
        self.scroll(|top| match down {
            true => top.saturating_add(rows),
            false => top.saturating_sub(rows),
        });
    }

    pub fn draw(&mut self, area: Rect, buffer: &mut Buffer) {
        // A column on each side, as the rows of the settings have.
        let area = Rect::new(
            area.x + 1.min(area.width),
            area.y,
            area.width.saturating_sub(2),
            area.height,
        );
        if self.rows.is_empty() || area.width != self.area.width {
            let rows = self.out.rows(area.width.into());
            self.rows = rows.iter().map(|row| Line::from(spans(row))).collect();
        }
        self.area = area;
        let last = self.rows.len().saturating_sub(area.height.into());
        self.top = self.top.min(last);
        for (line, y) in self.rows[self.top..].iter().zip(area.y..area.bottom()) {
            buffer.set_line(area.x, y, line, area.width);
        }
    }
}
