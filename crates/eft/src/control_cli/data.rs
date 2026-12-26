//! The page of data: a column for each kind, made from the one before it.

use std::path::Path;

use tui::buffer::look;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::{Constraint, Layout, Rect};
use tui::{Spans, Style};

use super::archive::{place, task};
use super::list::{Item, List, command, count, field, short, title};
use super::{Control, Page};
use crate::overview::Talk;
use crate::text::{clean_line, home_short};

/// From this width on the page of data has its columns side by side, and how
/// much is between two.
const COLUMNS: u16 = 78;
const BETWEEN: u16 = 3;

/// The columns of the page of data. Each is made from the one before it.
pub(super) const DATA: [&str; 3] = ["Trajectories", "Envs", "RL envs"];
pub(super) const TRAJECTORIES: usize = 0;
pub(super) const ENVS: usize = 1;
pub(super) const RL_ENVS: usize = 2;

impl Control {
    /// The conversations in a column of the page of data, the latest first.
    pub(super) fn column(&self, column: usize) -> Vec<&Talk> {
        let all = self.seen.conversations.iter();
        let trajectories = all.filter(|t| !t.said.is_empty());
        match column {
            TRAJECTORIES => trajectories.collect(),
            ENVS => trajectories.filter(|t| t.files().is_ok()).collect(),
            // It needs a check, and nothing can name one yet.
            _ => Vec::new(),
        }
    }

    /// Where the chosen conversation is in another column, if it is there.
    fn related(&self, column: usize) -> Option<usize> {
        let of = self.column(self.column);
        let id = &of.get(self.chosen[Page::Data as usize])?.id;
        self.column(column).iter().position(|t| t.id == *id)
    }

    /// The keys go to `column`, to the same conversation if it is there.
    pub(super) fn go_to_column(&mut self, column: usize) {
        if column != self.column {
            self.chosen[Page::Data as usize] = self.related(column).unwrap_or(0);
            self.column = column;
            self.open = None;
        }
    }

    /// What a column of the page of data shows.
    pub(super) fn data(&self, column: usize) -> List {
        let talks = self.column(column);
        let mut note = String::from(match column {
            TRAJECTORIES => "What the agent did, step by step.",
            ENVS => "The files a conversation started from.",
            _ => "An env with a task and a check.\n\nNone yet: eft can't add a check.",
        });
        if column == ENVS && talks.is_empty() {
            note.push_str("\n\nNone yet.");
            // Why, the most common first.
            let mut whys: Vec<(usize, &str)> = Vec::new();
            for why in self
                .column(TRAJECTORIES)
                .iter()
                .filter_map(|t| t.files().err())
            {
                match whys.iter_mut().find(|(_, w)| *w == why) {
                    Some((n, _)) => *n += 1,
                    None => whys.push((1, why)),
                }
            }
            whys.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
            for (n, why) in whys {
                note.push_str(&format!("\n{n}: {}", clean_line(why)));
            }
        }
        let item = |t: &Talk| {
            let about = match column {
                TRAJECTORIES => format!(
                    "{} · {}",
                    count(t.calls, "call"),
                    count(t.allowed + t.denied, "answer")
                ),
                _ => place(t),
            };
            Item::new(task(t), vec![(Style::Dim, about)])
        };
        List {
            title: format!("{} {}", DATA[column], talks.len()),
            note: Some((Style::Dim, note)),
            items: talks.into_iter().map(item).collect(),
        }
    }

    /// The columns of the page of data, each with an arrow to the next, or
    /// only the one that the keys go to if there is no room.
    pub(super) fn draw_columns(&mut self, area: Rect, buffer: &mut Buffer) {
        let mut at = [Rect::ZERO; 3];
        if area.width >= COLUMNS {
            at = Layout::horizontal([Constraint::Fill(1); 3])
                .spacing(BETWEEN)
                .areas(area);
            for column in &at[1..] {
                let y = area.y + area.height / 2;
                buffer.set_string(column.x - 2, y, "→", look(Style::Dim));
            }
        } else {
            at[self.column] = area;
        }
        self.frames = at;
        for (k, area) in at.into_iter().enumerate() {
            let on = k == self.column;
            let (list, chosen) = if on {
                (self.items(), Some(self.chosen[self.at()]))
            } else {
                (self.data(k), self.related(k))
            };
            self.columns[k] = self.draw_list(list, chosen, on, self.columns[k].1, area, buffer);
        }
    }
}

/// What an env opens on: its files and how to get them, and what there is
/// of a task and a check, which an RL env has too.
pub(super) fn env(t: &Talk, store: &Path) -> Vec<Spans> {
    let mut out = vec![field("conversation", &t.id), field("workspace", &place(t))];
    if let Ok(commit) = t.files() {
        let left = match t.snapshot.as_ref().map_or(0, |s| s.left_out) {
            0 => String::new(),
            n => format!(", with {n} left out"),
        };
        out.push(field("files", &format!("{}{left}", commit.0)));
    }
    out.push(field("check", "none: there is no way to name one yet"));
    out.push(Vec::new());
    out.push(title("Task"));
    let task = t.said.iter().take(1).flat_map(|said| said.lines());
    out.extend(task.map(|l| vec![(Style::You, clean_line(l))]));
    if let Ok(commit) = t.files() {
        let repo = home_short(&store.join("snapshots.git").display().to_string());
        out.push(Vec::new());
        out.push(title("To put its files in a new directory"));
        out.push(command(&format!(
            "mkdir env && git --git-dir {repo} archive {} | tar -x -C env",
            short(commit)
        )));
    }
    out
}
