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

/// What the gate has on record of the windows. It holds whatever the
/// sizes and the conversations are now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fixed {
    /// How many of the oldest conversations were shown, when a gate window
    /// closed or when training read them. They are never held back again.
    pub shown: usize,
    /// The gate window that the gate reads now: where it begins, and
    /// where it ends. It stays as it is until it closes.
    pub open: Option<(usize, usize)>,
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
/// Where such a window ended is worked out with `sizes` and `counts` as
/// they are now. So a larger test window, or fewer conversations that
/// count, can hold back again what it showed. Not so what is in `fixed`,
/// the record of the gate: what a window showed when the gate closed it
/// stays shown, and the test window then fills with what comes after. The
/// window that the gate reads stays the gate window, with all of it: what
/// leaves the test window meanwhile waits behind it.
pub fn windows(counts: &[bool], sizes: Sizes, closed: &[usize], fixed: Fixed) -> Vec<Window> {
    let len = counts.len();
    // A closed gate window ended where the test window began then.
    let then = |n: &usize| newest(&counts[..(*n).min(len)], sizes.test);
    let shown = closed.iter().map(then).max().unwrap_or(0);
    let shown = shown.max(fixed.shown.min(len));
    let (gate, test) = match fixed.open {
        Some((from, to)) => {
            let to = to.min(len);
            (from.min(to), newest(counts, sizes.test).max(to))
        }
        None => {
            let test = newest(counts, sizes.test).max(shown);
            (newest(&counts[..test], sizes.gate).max(shown), test)
        }
    };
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
