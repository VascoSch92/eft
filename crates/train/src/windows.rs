//! Which window of training each conversation is in (T5). The kernel's
//! [`windows`](kernel::windows) decides. Here the store is read for what
//! it decides on.

use event_log::LogStore;
use kernel::{Fixed, Sizes, Window};
use types::{ConversationId, Decision, Timestamp};

use crate::{Decided, Error, Recipe, Recorded, decided};

/// A conversation, and the window it is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub id: ConversationId,
    /// Whether it has one of the recipe's outcomes. Only then does it
    /// count for the size of a window.
    pub counts: bool,
    pub window: Window,
    /// The time of its first event.
    pub began: Timestamp,
}

/// The conversations `ids` of `log`, each in its window by `recipe`,
/// oldest first. Each of `closed` is a time when a gate window closed.
///
/// The time of its first event orders a conversation, and then its id. It
/// never changes: a conversation that you take up again stays where it is,
/// and can't get into a window that is held back.
///
/// `recorded` is what the gate has on record: what a window showed when
/// it closed, and what training read, is not held back again, and the
/// window that the gate reads stays as it is.
///
/// It is a function of the store, the recipe, those times and that record
/// alone: the same give the same windows.
pub fn windows(
    log: &dyn LogStore,
    ids: &[ConversationId],
    recipe: &Recipe,
    closed: &[Timestamp],
    recorded: &Recorded,
) -> Result<Vec<Placed>, Error> {
    let mut all = Vec::new();
    for id in ids {
        let events = log.read(id, 1, u32::MAX)?;
        // A conversation with no event never began.
        let Some(first) = events.first() else {
            continue;
        };
        // Which checks it has depends on your answers alone, and not on a
        // verdict.
        let said = |d: Decided| Some((d.said?, Decision::Ask));
        let said: Vec<_> = decided(&events).into_iter().filter_map(said).collect();
        let outcomes = &recipe.objective.outcomes;
        let named = |check: &(&str, bool)| outcomes.iter().any(|o| o == check.0);
        let counts = kernel::checks(&said).iter().any(named);
        all.push((first.ts, id.clone(), counts));
    }
    all.sort_by(|a, b| (a.0, &a.1.0).cmp(&(b.0, &b.1.0)));
    let counts: Vec<bool> = all.iter().map(|c| c.2).collect();
    // How many conversations had begun by each of those times.
    let begun = |at: &Timestamp| all.partition_point(|c| c.0 <= *at);
    let closed: Vec<usize> = closed.iter().map(begun).collect();
    let size = |n: std::num::NonZeroU32| n.get() as usize;
    let sizes = Sizes {
        dev: size(recipe.windows.dev),
        gate: size(recipe.windows.gate),
        test: size(recipe.windows.test),
    };
    // One that is no longer in the store has no place.
    let place = |id: &ConversationId| all.iter().position(|c| c.1 == *id);
    let shown = recorded.shown.iter().filter_map(place).max();
    let shown = shown.map_or(0, |last| last + 1);
    // By its time: also if that conversation is no longer in the store.
    let read = recorded.read.as_ref();
    let read = read.map_or(0, |(began, id)| {
        all.partition_point(|c| (c.0, &c.1.0) <= (*began, &id.0))
    });
    let shown = shown.max(read);
    let open = recorded.open.as_ref().map(|open| {
        let ids = open.conversations.iter().map(|c| &c.conversation);
        let places: Vec<usize> = ids.filter_map(place).collect();
        let from = places.iter().min().copied().unwrap_or(shown);
        (from, places.iter().max().map_or(shown, |last| last + 1))
    });
    let windows = kernel::windows(&counts, sizes, &closed, Fixed { shown, open });
    let placed = |((began, id, counts), window)| Placed {
        id,
        counts,
        window,
        began,
    };
    Ok(all.into_iter().zip(windows).map(placed).collect())
}
