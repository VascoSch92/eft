//! The conversations: opened, pinned, named and deleted.

use std::path::Path;

use tui::ratatui::text::Line;
use types::ConversationId;

use super::list::field;
use super::{Chat, Control, Open, Over, Page, Then};
use crate::names;
use crate::overview::Talk;
use crate::recent::Pins;
use crate::story::Story;
use crate::text::{clean_line, home_short};

impl Control {
    /// The new name of the conversation `id`, on `width` columns, while you
    /// type it.
    pub(super) fn renaming(&self, id: &str, width: usize) -> Option<Line<'static>> {
        match &self.over {
            Some(Over::Rename(rename)) if rename.id == id => Some(rename.row(width)),
            _ => None,
        }
    }

    /// Opens the chat of the conversation `id`. While an eft in another
    /// terminal runs it, only its page: one at a time writes to it.
    pub(super) fn open_listed(&mut self, id: &str) -> Then {
        let is = |t: &Talk| t.id == id;
        match self.seen.conversations.iter().position(is) {
            Some(k) => self.go_on(k),
            None => Then::Stay,
        }
    }

    /// Opens the chat of the `k`th conversation, or its page.
    pub(super) fn go_on(&mut self, k: usize) -> Then {
        let Some(talk) = self.seen.conversations.get(k) else {
            return Then::Stay;
        };
        if !talk.live || self.runs(&talk.id) {
            return Then::Chat(Chat::Resume(talk.id.clone()));
        }
        self.go(Page::Archive as usize);
        self.chosen[Page::Archive as usize] = k;
        self.enter();
        self.failed = Some("It runs in another terminal: here you can read it".into());
        Then::Stay
    }

    /// Pins the conversation `id`, or takes the pin off.
    pub(super) fn pin(&mut self, id: &str) {
        if let Err(e) = self.pins.toggle(id) {
            self.failed = Some(format!("the pins can't be written: {e}"));
        }
    }

    /// How a conversation went, or why its log can't be read.
    pub(super) fn story(&self, t: &Talk) -> Open {
        match Story::read(&self.store, t) {
            Ok(story) => Open::Story(story),
            Err(e) => Open::Lines(vec![field("conversation", &t.id), field("log", &e)], 0),
        }
    }
}

/// Deletes the conversation `id` for good, with its name and its pin.
pub(super) fn delete(store: &Path, id: &str) -> Result<(), String> {
    let left = match harness::delete(store, &ConversationId(id.into())) {
        Ok(()) => Ok(()),
        Err(e @ harness::Error::Left(_)) => Err(format!("it is deleted, but {e}")),
        Err(harness::Error::Leased) => {
            return Err("It is still running, so it was not deleted".into());
        }
        Err(e) => return Err(format!("it can't be deleted: {e}")),
    };
    let mut pins = Pins::read(store);
    let unpinned = if pins.has(id) {
        pins.toggle(id)
    } else {
        Ok(())
    };
    unpinned
        .and_then(|()| names::forget(store, id))
        .map_err(|e| format!("it is deleted, but not its pin or its name: {e}"))
        .and(left)
}

pub(super) fn place(t: &Talk) -> String {
    clean_line(&home_short(t.workspace.as_deref().unwrap_or("-")))
}

/// What a conversation is called: its name, or the first line you sent.
pub(super) fn task(t: &Talk) -> String {
    if let Some(name) = &t.name {
        return clean_line(name);
    }
    let first = t
        .said
        .first()
        .and_then(|s| s.lines().find(|l| !l.trim().is_empty()));
    clean_line(first.unwrap_or("(nothing sent)"))
}
