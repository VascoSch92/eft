//! The windows of training (docs/11, T5): what the search may learn from,
//! what only scores for it, and what it never sees.
//!
//! The conversations are in the order of time. From the newest back they
//! are the test window, the gate window and the dev window, and the rest
//! is train. A size counts only the conversations that have an outcome to
//! check. One that has none is in the window of its time.

/// One of the four windows, oldest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Window {
    /// The search reads its traces.
    Train,
    /// The search sees its scores.
    Dev,
    /// The gate decides on it, and the search learns one bit (T3).
    Gate,
    /// The newest. Nothing of it is shown while the agent trains.
    Test,
}

/// How many conversations with an outcome a window holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sizes {
    pub dev: usize,
    pub gate: usize,
    pub test: usize,
}

/// Where the newest `n` of the conversations that count begin, or 0 if
/// fewer count.
fn newest(counts: &[bool], n: usize) -> usize {
    let Some(last) = n.checked_sub(1) else {
        return counts.len();
    };
    let counting = counts.iter().enumerate().rev().filter(|c| *c.1);
    counting.map(|c| c.0).nth(last).unwrap_or(0)
}

/// The window of each conversation. `counts` says of each, in the order of
/// time, whether it has an outcome.
///
/// The test window fills first, then the gate window, then the dev window.
/// So with few conversations, all are held back.
///
/// Each of `closed` is how many conversations there were when a gate
/// window closed: its cap or its queries were spent, or the recipe
/// changed. What it held then is shown: it goes to the dev window, and
/// what does not fit there to train. The gate window starts again with
/// what leaves the test window after that.
///
/// Where a closed window ended is worked out with `sizes` and `counts` as
/// they are now, and nothing records what was shown. So a larger test
/// window, or fewer conversations that count, can hold back again what was
/// shown before.
pub fn windows(counts: &[bool], sizes: Sizes, closed: &[usize]) -> Vec<Window> {
    // A closed gate window ended where the test window began then.
    let then = |n: &usize| newest(&counts[..(*n).min(counts.len())], sizes.test);
    let shown = closed.iter().map(then).max().unwrap_or(0);
    let test = newest(counts, sizes.test);
    let gate = newest(&counts[..test], sizes.gate).max(shown);
    let dev = newest(&counts[..gate], sizes.dev);
    let window = |i| {
        let starts = [
            (test, Window::Test),
            (gate, Window::Gate),
            (dev, Window::Dev),
        ];
        let at = starts.into_iter().find(|(start, _)| i >= *start);
        at.map_or(Window::Train, |(_, window)| window)
    };
    (0..counts.len()).map(window).collect()
}
