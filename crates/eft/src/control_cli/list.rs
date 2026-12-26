//! What the pages are drawn of: a list, and a frame with what is chosen.

use tui::Print;
use tui::buffer::{look, spans};
use tui::draw::one_row;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::{Constraint, Layout, Rect};
use tui::ratatui::style::{Modifier, Style as Look};
use tui::ratatui::text::{Line, Span};
use tui::ratatui::widgets::StatefulWidget;
use tui::ratatui::widgets::Widget;
use tui::ratatui::widgets::{
    Block, BorderType, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use tui::{Printed, Selection, Spans, Style};
use types::{Commit, Timestamp};

use super::{Control, Open, Page};
use crate::copy;
use crate::text::clean_line;

/// The rows of one in the list: its name, what it says of it, and an empty
/// one.
pub(super) const TALL: usize = 3;

/// The list of a page.
pub(super) struct List {
    pub(super) title: String,
    /// What it says above the list.
    pub(super) note: Option<(Style, String)>,
    pub(super) items: Vec<Item>,
}

/// One of a list: its name, and what it says of it.
pub(super) struct Item {
    pub(super) name: String,
    pub(super) about: Spans,
    /// What is drawn before it, in each of its rows.
    pub(super) before: [Spans; TALL],
}

impl Control {
    /// A list, with the chosen one in sight. The keys go to it if it is
    /// `lit`, and `top` is the first one it showed. Says where its rows are,
    /// and the first one it shows now.
    pub(super) fn draw_list(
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
    pub(super) fn draw_pane(&mut self, area: Rect, buffer: &mut Buffer) {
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
pub(super) fn in_the_middle(line: Vec<Span>, area: Rect, buffer: &mut Buffer) {
    let line = Line::from(line);
    let before = area.width.saturating_sub(line.width() as u16) / 2;
    buffer.set_line(area.x + before, area.y, &line, area.width - before);
}

/// Draws a frame in `area`, lit if the keys go to what is in it, and
/// returns the room in it.
pub(super) fn framed(title: &str, lit: bool, area: Rect, buffer: &mut Buffer) -> Rect {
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
    pub(super) fn new(name: String, about: Spans) -> Item {
        let before = Default::default();
        Item {
            name,
            about,
            before,
        }
    }
}

pub(super) fn field(name: &str, value: &str) -> Spans {
    vec![
        (Style::Dim, format!("{name:<15} ")),
        (Style::Plain, clean_line(value)),
    ]
}

pub(super) fn title(text: &str) -> Spans {
    vec![(Style::Bold, text.into())]
}

pub(super) fn command(text: &str) -> Spans {
    vec![(Style::Code, clean_line(text))]
}

/// `text` in rows as wide as there is room.
pub(super) fn wrapped(text: &Spans, width: u16) -> Vec<Line<'static>> {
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

pub(super) fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

pub(super) fn some(text: String) -> String {
    if text.is_empty() { "-".into() } else { text }
}

pub(super) fn short(commit: &Commit) -> String {
    commit.0.get(..8).unwrap_or(&commit.0).into()
}

/// As `2026-12-21 17:11`, in UTC, as `eft list` has it.
pub(crate) fn day(at: Timestamp) -> String {
    let at = at.to_string();
    at.get(..16).unwrap_or(&at).replace('T', " ")
}
