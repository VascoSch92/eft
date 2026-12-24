//! The conversations under the box of `eft` alone: those you pinned, those
//! that need you, and the recent ones. Each is in one of the three.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tui::Style;
use types::{ConversationState, EndReason};

use crate::overview::Talk;

const MINUTE: u64 = 60 * 1000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// How many recent ones there are at most.
const RECENT: usize = 10;

/// The names of the three, from the left.
pub const NAMES: [&str; 3] = ["Pinned", "Needs you", "Recent"];
/// The place of those that need you.
pub const NEEDS: usize = 1;

/// The conversations you pinned, in a file of the store.
pub struct Pins {
    path: PathBuf,
    ids: Vec<String>,
}

impl Pins {
    pub fn read(store: &Path) -> Pins {
        let path = store.join("pins.json");
        // One that can't be read is said when you pin.
        let ids = ids(&path).unwrap_or_default();
        Pins { path, ids }
    }

    pub fn has(&self, id: &str) -> bool {
        self.ids.iter().any(|pinned| pinned == id)
    }

    /// Pins `id`, or takes the pin off. The file is read again first:
    /// another eft may have changed it.
    pub fn toggle(&mut self, id: &str) -> io::Result<()> {
        let pin = !self.has(id);
        let mut all = ids(&self.path)?;
        all.retain(|pinned| pinned != id);
        if pin {
            all.push(id.into());
        }
        write_json(&self.path, &serde_json::to_string(&all)?)?;
        self.ids = all;
        Ok(())
    }
}

fn ids(path: &Path) -> io::Result<Vec<String>> {
    Ok(serde_json::from_slice(&read_json(path, "[]")?)?)
}

/// The JSON in the file at `path`, or `none` if there is no file.
pub fn read_json(path: &Path, none: &str) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(none.into()),
        read => read,
    }
}

/// Writes `json` to the file at `path`: whole or not at all, if eft ends
/// meanwhile.
pub fn write_json(path: &Path, json: &str) -> io::Result<()> {
    let new = path.with_extension(format!("json.{}", std::process::id()));
    fs::write(&new, json)?;
    fs::rename(&new, path)
}

/// Why a conversation needs you, if it does. That a turn failed or was cut
/// off is said for a day: after that you have seen it.
pub fn needs(t: &Talk, now: u64) -> Option<(Style, &'static str)> {
    use ConversationState::{AwaitingAnswer, Ended, Recovering, Running};
    let late = now.saturating_sub(t.last.as_ms()) < DAY;
    match &t.state {
        AwaitingAnswer if t.live => Some((Style::Ask, "asks")),
        // No eft runs it any more: it crashed, or was killed.
        AwaitingAnswer | Running { .. } | Recovering if !t.live && late => {
            Some((Style::Error, "cut off"))
        }
        Ended {
            reason: EndReason::Failed,
        } if late => Some((Style::Error, "failed")),
        Ended {
            reason: EndReason::BudgetExhausted,
        } if late => Some((Style::Error, "budget")),
        _ => None,
    }
}

/// What is said of a conversation at the right of its name.
pub fn when(t: &Talk, now: u64) -> (Style, String) {
    if let Some((style, why)) = needs(t, now) {
        return (style, why.into());
    }
    if t.live {
        return (Style::Math, "works".into());
    }
    let past = now.saturating_sub(t.last.as_ms());
    let past = match past {
        0..MINUTE => "now".into(),
        MINUTE..HOUR => format!("{}m", past / MINUTE),
        HOUR..DAY => format!("{}h", past / HOUR),
        _ => format!("{}d", past / DAY),
    };
    (Style::Dim, past)
}

/// The three, of `talks`, the latest first. One where nothing was sent is
/// in none.
pub fn sections<'a>(talks: &'a [Talk], pins: &Pins, now: u64) -> [Vec<&'a Talk>; 3] {
    let (mut pinned, mut need, mut recent) = (Vec::new(), Vec::new(), Vec::new());
    for t in talks.iter().filter(|t| !t.said.is_empty()) {
        if needs(t, now).is_some() {
            need.push(t);
        } else if pins.has(&t.id) {
            pinned.push(t);
        } else if recent.len() < RECENT {
            recent.push(t);
        }
    }
    // As you pinned them, and what waits for an answer before the rest.
    pinned.sort_by_key(|t| pins.ids.iter().position(|id| *id == t.id));
    need.sort_by_key(|t| !(t.live && t.state == ConversationState::AwaitingAnswer));
    [pinned, need, recent]
}

#[cfg(test)]
mod tests {
    use super::*;
    use types::Timestamp;

    const NOW: u64 = 100 * DAY;

    fn talk(id: &str, state: ConversationState, live: bool, age: u64) -> Talk {
        Talk {
            name: None,
            id: id.into(),
            state,
            last: Timestamp::from_ms(NOW - age),
            workspace: None,
            snapshot: None,
            versions: Vec::new(),
            said: vec!["x".into()],
            allowed: 0,
            denied: 0,
            calls: 0,
            tokens: 0,
            did: Default::default(),
            live,
            size: 0,
        }
    }

    fn ended(reason: EndReason) -> ConversationState {
        ConversationState::Ended { reason }
    }

    #[test]
    fn each_conversation_is_in_one_place() {
        use ConversationState::{AwaitingAnswer, Idle, Running};
        let tmp = tempfile::tempdir().unwrap();
        let mut pins = Pins::read(tmp.path());
        for id in ["pin2", "gone", "pin1", "asks"] {
            pins.toggle(id).unwrap();
        }
        let done = || ended(EndReason::Completed);
        let mut talks = vec![
            talk("failed", ended(EndReason::Failed), false, HOUR),
            talk("asks", AwaitingAnswer, true, 3 * DAY),
            talk("works", Running { step: 1 }, true, MINUTE),
            talk("cut", Running { step: 1 }, false, HOUR),
            talk("pin1", done(), false, HOUR),
            talk("stopped", ended(EndReason::StoppedByYou), false, HOUR),
            talk("old failed", ended(EndReason::Failed), false, 2 * DAY),
            talk("pin2", done(), false, 9 * DAY),
        ];
        talks.push(Talk {
            said: Vec::new(),
            ..talk("empty", Idle, false, 0)
        });
        let names = |pins: &Pins| {
            sections(&talks, pins, NOW).map(|s| s.iter().map(|t| t.id.clone()).collect::<Vec<_>>())
        };
        let [pinned, need, recent] = names(&pins);
        assert_eq!(pinned, ["pin2", "pin1"]);
        // One you pinned too, while it needs you.
        assert_eq!(need, ["asks", "failed", "cut"]);
        assert_eq!(recent, ["works", "stopped", "old failed"]);
        // The pin off, it is with the recent ones.
        pins.toggle("pin1").unwrap();
        assert_eq!(names(&pins)[2], ["works", "pin1", "stopped", "old failed"]);
    }

    #[test]
    fn what_is_said_of_each() {
        use ConversationState::{AwaitingAnswer, Idle, Running};
        let said = [
            talk("", AwaitingAnswer, true, DAY),
            talk("", Running { step: 2 }, true, 0),
            talk("", Running { step: 2 }, false, 0),
            talk("", Idle, false, 0),
            talk("", Idle, false, 5 * MINUTE),
            talk("", Idle, false, 5 * HOUR),
            talk("", ended(EndReason::Failed), false, 5 * DAY),
        ]
        .map(|t| when(&t, NOW).1);
        assert_eq!(said, ["asks", "works", "cut off", "now", "5m", "5h", "5d"]);
    }

    #[test]
    fn pins_are_kept_and_a_file_that_is_no_list_is_not_written_over() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut one, mut two) = (Pins::read(tmp.path()), Pins::read(tmp.path()));
        one.toggle("a").unwrap();
        // Another eft pins one more, and does not lose the first.
        two.toggle("b").unwrap();
        assert_eq!(Pins::read(tmp.path()).ids, ["a", "b"]);
        two.toggle("b").unwrap();
        assert_eq!(Pins::read(tmp.path()).ids, ["a"]);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        fs::write(tmp.path().join("pins.json"), "not a list").unwrap();
        assert!(Pins::read(tmp.path()).toggle("a").is_err());
        let left = fs::read_to_string(tmp.path().join("pins.json")).unwrap();
        assert_eq!(left, "not a list");
    }
}
