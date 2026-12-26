//! The home page: a card for each page, and the conversations under the box.

use tui::buffer::{look, spans};
use tui::draw::one_row;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::{Constraint, Layout, Rect};
use tui::ratatui::style::{Modifier, Style as Look};
use tui::ratatui::text::{Line, Span};
use tui::ratatui::widgets::Widget;
use tui::{Spans, Style};

use super::archive::task;
use super::data::{ENVS, RL_ENVS, TRAJECTORIES};
use super::list::{count, framed, short};
use super::{Control, Focus, PAGES, Page};
use crate::overview::Talk;
use crate::text::clean_line;
use crate::{axolotl, recent};

/// The widest the cards and the box under them are: on a larger screen they
/// are in the middle of it.
pub(super) const HOME: u16 = 88;

/// From this width on the cards are two by two. How high one is.
const TWO_BY_TWO: u16 = 56;
const CARD: u16 = 5;

/// The most rows each of the lists under the box has.
pub(super) const LISTED: usize = 5;

/// What opens the settings, above the card of the data.
pub(super) const GEAR: &str = "[⚙]";

const WEEK_MS: u64 = 7 * 24 * 60 * 60 * 1000;

impl Control {
    /// The conversations under the box.
    pub(super) fn sections(&self) -> [Vec<&Talk>; 3] {
        recent::sections(&self.seen.conversations, &self.pins, self.now)
    }

    /// In which list the chosen one is, and where in it.
    pub(super) fn place(&self) -> Option<(usize, usize)> {
        let Focus::Listed(id) = &self.focus else {
            return None;
        };
        let all = self.sections();
        let at = |list: &Vec<&Talk>| list.iter().position(|t| t.id == *id);
        (0..all.len()).find_map(|k| Some((k, at(&all[k])?)))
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

    /// The name, the cards and the box, in the middle of the screen, and the
    /// keys in its last row.
    pub(super) fn draw_home(&mut self, buffer: &mut Buffer) {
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
}
