//! The page of plugins: each in the step of a turn, or of training, that
//! it has a part in.

use std::path::Path;

use tui::buffer::{look, spans};
use tui::draw::one_row;
use tui::keys::Key;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::{Constraint, Layout, Rect};
use tui::ratatui::style::{Modifier, Style as Look};
use tui::ratatui::text::Line;
use tui::{Spans, Style};

use super::home::{HOME, LISTED};
use super::list::{count, framed};
use super::{Control, Page};
use crate::overview::{Did, Plugin, Talk};
use crate::text::{clean_line, home_short};

/// The steps on the page of plugins: those of a turn in the first row, those
/// of training in the second, under it. Each has what its plugins are named
/// for, and what happens in it. The last has those that are off.
pub(super) const STEPS: [(&str, &[&str], &str); 8] = [
    (
        "context",
        &["messages", "context"],
        "What the model gets to read.",
    ),
    ("model", &["model"], "Answers you, or calls a tool."),
    (
        "policies",
        &["policy"],
        "Allow the call, ask you, or deny it: the strictest vote wins.",
    ),
    ("tools", &["tool"], "Run the call. Then the model goes on."),
    (
        "attributor",
        &["attributor"],
        "Finds what is to blame in your conversations.",
    ),
    ("search", &["search"], "Tries a change that does better."),
    (
        "checks",
        &["resolver", "validator"],
        "Run a task again, and check the change before it can land.",
    ),
    ("off", &[], "eft uses these for nothing now."),
];
pub(super) const ROW: usize = 4;
pub(super) const OFF: usize = 7;

/// How high what is chosen under them is.
const ABOUT: u16 = 8;

impl Control {
    /// The plugins of a step, in the order of `eft.toml`.
    pub(super) fn step(&self, step: usize) -> Vec<&Plugin> {
        let all = self.plugins().unwrap_or_default().iter();
        let uses = STEPS[step].1;
        let is = |p: &&Plugin| match step {
            OFF => p.on.is_empty(),
            _ => p.on.iter().any(|on| uses.contains(on)),
        };
        all.filter(is).collect()
    }

    /// The keys go to the `k`th plugin of `step`, or its last one.
    pub(super) fn choose_in(&mut self, step: usize, k: usize) {
        let last = self.step(step).len().saturating_sub(1);
        self.chosen[Page::Plugins as usize] = k.min(last);
        self.step = step;
        self.open = None;
    }

    /// An arrow on the page of plugins. Up and down go on in the other row.
    pub(super) fn go_step(&mut self, key: &Key) {
        let (step, k) = (self.step, self.chosen[Page::Plugins as usize]);
        // With none off, there is no such step.
        let end = OFF - usize::from(self.step(OFF).is_empty());
        match key {
            Key::Left if step == 0 => self.go_home(),
            Key::Left => self.choose_in(step - 1, k),
            Key::Right => self.choose_in((step + 1).min(end), k),
            Key::Up if k > 0 => self.choose_in(step, k - 1),
            Key::Up if step >= ROW => self.choose_in(step - ROW, usize::MAX),
            Key::Down if k + 1 < self.step(step).len() => self.choose_in(step, k + 1),
            Key::Down if step < ROW => self.choose_in((step + ROW).min(end), 0),
            _ => {}
        }
    }

    /// What `plugin` did in all the conversations, in a line, or nothing if
    /// the log says nothing of it.
    pub(super) fn did(&self, plugin: &str) -> String {
        let of = |t: &Talk| t.did.get(plugin).cloned();
        let all: Vec<Did> = self.seen.conversations.iter().filter_map(of).collect();
        let sum = |what: &str, of: fn(&Did) -> usize| match all.iter().map(of).sum() {
            0 => None,
            n => Some(format!("{what} {n}")),
        };
        let did = [
            sum("replied", |d| d.replies),
            sum("ran", |d| d.calls),
            sum("allowed", |d| d.allowed),
            sum("asked you", |d| d.asked),
            sum("denied", |d| d.denied),
        ];
        let did: Vec<String> = did.into_iter().flatten().collect();
        if did.is_empty() {
            return String::new();
        }
        let talks = count(all.len(), "conversation");
        format!("{}, in {talks}", did.join(" · "))
    }

    /// The steps of a turn and of training, and what is chosen, in the middle
    /// of the screen, and the keys in its last row.
    pub(super) fn draw_plugins(&mut self, buffer: &mut Buffer) {
        // There may be fewer since they were read again.
        if self.step == OFF && self.step(OFF).is_empty() {
            self.choose_in(0, 0);
        }
        self.choose(|n| n);
        self.load();
        let all = buffer.area;
        let width = all.width.min(HOME);
        let x = all.x + (all.width - width) / 2;
        let [body, keys] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)])
            .areas(Rect::new(x, all.y, width, all.height));
        // A frame, the names of the steps, and a row for each plugin. If there
        // is no room, those of a turn scroll.
        let most = |steps: std::ops::Range<usize>| {
            let most = steps.map(|k| self.step(k).len()).max().unwrap_or(0);
            3 + most.max(1) as u16
        };
        let training = most(ROW..STEPS.len()).min(3 + LISTED as u16);
        let rest = 2 + training + ABOUT;
        let turn = most(0..ROW).min(body.height.saturating_sub(rest)).max(4);
        let above = body.height.saturating_sub(rest + turn) / 2;
        let mut y = body.y + above;
        let mut row = |high: u16| {
            let row = Rect::new(body.x, y, body.width, high).intersection(body);
            y += high;
            row
        };
        let (name, _) = (row(1), row(1));
        self.bar(name, buffer);
        self.draw_row("Chat", 0, row(turn), buffer);
        self.draw_row("Training", ROW, row(training), buffer);
        self.draw_pane(row(ABOUT), buffer);
        self.keys(Rect::new(all.x, keys.y, all.width, keys.height), buffer);
    }

    /// The steps from `first` on, side by side in a frame, each with its
    /// plugins under its name and an arrow to the next.
    fn draw_row(&mut self, title: &str, first: usize, area: Rect, buffer: &mut Buffer) {
        let lit = (first..first + ROW).contains(&self.step);
        let inner = framed(title, lit, area, buffer);
        let at: [Rect; ROW] = Layout::horizontal([Constraint::Fill(1); ROW]).areas(inner);
        for (k, at) in (first..).zip(at) {
            let plugins = self.step(k);
            if at.height == 0 || (k == OFF && plugins.is_empty()) {
                continue;
            }
            let room = usize::from(at.width).saturating_sub(3);
            let here = k == self.step;
            let style = if here { Style::Bold } else { Style::Dim };
            buffer.set_stringn(at.x + 2, at.y, STEPS[k].0, room, look(style));
            // The last of a turn, and what is off, are at the end.
            if k + 1 < first + ROW && k + 1 != OFF {
                buffer.set_string(at.right() - 1, at.y, "→", look(Style::Dim));
            }
            let list = Rect::new(at.x, at.y + 1, at.width, at.height - 1);
            let chosen = here.then_some(self.chosen[Page::Plugins as usize]);
            let top = chosen.map_or(0, |c| (c + 1).saturating_sub(list.height.into()));
            if plugins.is_empty() {
                let bar = if here { "▌ " } else { "  " };
                buffer.set_stringn(list.x, list.y, bar, 2, look(Style::You));
                buffer.set_stringn(list.x + 2, list.y, "none", room, look(Style::Border));
            }
            for (n, (p, y)) in plugins.iter().skip(top).zip(list.rows()).enumerate() {
                let style = match p.is {
                    Some(_) => Style::Plain,
                    None => Style::Error,
                };
                let mut name =
                    Line::from(spans(&one_row(&vec![(style, clean_line(&p.name))], room)));
                if chosen == Some(top + n) {
                    buffer.set_string(y.x, y.y, "▌", look(Style::You));
                    name = name.style(Look::new().add_modifier(Modifier::BOLD));
                }
                buffer.set_line(y.x + 2, y.y, &name, room as u16);
            }
            self.steps[k] = (list, top);
        }
    }

    /// The plugins of the version that runs.
    pub(super) fn plugins(&self) -> Result<&[Plugin], &str> {
        let agent = self.seen.agent.as_ref().map_err(String::as_str)?;
        let plugins = agent.plugins.as_ref();
        plugins.map(Vec::as_slice).map_err(String::as_str)
    }
}

/// What a plugin is, what it `did`, and where it is in `source`.
pub(super) fn about_plugin(p: &Plugin, did: &str, source: &Path) -> Vec<Spans> {
    let Some(is) = &p.is else {
        let why = match p.on.first() {
            Some(&"attributor" | &"search" | &"resolver" | &"validator") => {
                "train.toml names it, but it is not in the source."
            }
            _ => "eft.toml names it, but it is not in plugins/: eft can't start.",
        };
        return vec![vec![(Style::Error, why.into())]];
    };
    let source = source.join(&is.path).display().to_string();
    let rows = [
        (Style::Plain, clean_line(&is.description)),
        (Style::Plain, did.into()),
        (Style::Dim, clean_line(&home_short(&source))),
    ];
    let rows = rows.into_iter().filter(|(_, text)| !text.is_empty());
    rows.map(|row| vec![row]).collect()
}
