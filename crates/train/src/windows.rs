//! Which window of training each conversation is in (T5). The kernel's
//! [`windows`](kernel::windows) decides. Here the store is read for what
//! it decides on.

use event_log::LogStore;
use kernel::{Sizes, Window};
use types::{ConversationId, Decision, Timestamp};

use crate::{Decided, Error, Recipe, decided};

/// A conversation, and the window it is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub id: ConversationId,
    /// The time of its first event, which orders the conversations. It
    /// never changes: a conversation that you take up again stays where it
    /// is, and can't get into a window that is held back.
    pub started: Timestamp,
    /// Whether it has one of the recipe's outcomes. Only then does it
    /// count for the size of a window.
    pub counts: bool,
    pub window: Window,
}

/// The conversations `ids` of `log`, each in its window by `recipe`,
/// oldest first. Each of `closed` is a time when a gate window closed.
///
/// It is a function of the store, the recipe and those times alone: the
/// same give the same windows.
pub fn windows(
    log: &dyn LogStore,
    ids: &[ConversationId],
    recipe: &Recipe,
    closed: &[Timestamp],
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
    let windows = kernel::windows(&counts, sizes, &closed);
    let placed = |((started, id, counts), window)| Placed {
        id,
        started,
        counts,
        window,
    };
    Ok(all.into_iter().zip(windows).map(placed).collect())
}
