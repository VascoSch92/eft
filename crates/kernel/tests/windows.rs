//! The windows of training (T5): every conversation is in one, in the order
//! of time, and a gate window that closed is no longer held back.

use kernel::{Sizes, Window, windows};

use Window::{Dev, Gate, Test, Train};

/// How many conversations that count are in `window`.
fn held(counts: &[bool], windows: &[Window], window: Window) -> usize {
    let both = counts.iter().zip(windows);
    both.filter(|(counts, w)| **counts && **w == window).count()
}

#[test]
fn from_the_newest_back_they_are_test_gate_dev_and_train() {
    let sizes = Sizes {
        dev: 2,
        gate: 3,
        test: 2,
    };
    let of = |n: usize, closed: &[usize]| windows(&vec![true; n], sizes, closed);
    // The test window fills first, then the gate window, then dev.
    assert_eq!(of(0, &[]), []);
    assert_eq!(of(1, &[]), [Test]);
    assert_eq!(of(3, &[]), [Gate, Test, Test]);
    assert_eq!(of(6, &[]), [Dev, Gate, Gate, Gate, Test, Test]);
    let ten = [Train, Train, Train, Dev, Dev, Gate, Gate, Gate, Test, Test];
    assert_eq!(of(10, &[]), ten);

    // The gate window closes with ten conversations: what it held goes to
    // dev, and it is empty until a conversation leaves the test window.
    let closed = [
        Train, Train, Train, Train, Train, Train, Dev, Dev, Test, Test,
    ];
    assert_eq!(of(10, &[10]), closed);
    let (after, before) = (of(13, &[10]), of(13, &[]));
    assert_eq!(after[6..], [Dev, Dev, Gate, Gate, Gate, Test, Test]);
    assert_eq!(before[6..], [Dev, Dev, Gate, Gate, Gate, Test, Test]);
    assert_eq!(of(11, &[10])[6..], [Dev, Dev, Gate, Test, Test]);
    // A closing that names more conversations than there are closes on all.
    assert_eq!(of(10, &[99]), closed);
}

#[test]
fn a_conversation_with_no_outcome_is_in_the_window_of_its_time() {
    let sizes = Sizes {
        dev: 1,
        gate: 1,
        test: 1,
    };
    let (o, x) = (true, false);
    // Each window has one that counts, and those with no outcome around it.
    let counts = [x, o, x, o, x, x, o, x, o, x];
    let want = [Train, Train, Train, Dev, Dev, Dev, Gate, Gate, Test, Test];
    assert_eq!(windows(&counts, sizes, &[]), want);
    // None counts: all are held back.
    assert_eq!(windows(&[x; 4], sizes, &[]), [Test; 4]);
}

/// Every `counts` of up to `len` conversations.
fn all(len: usize) -> impl Iterator<Item = Vec<bool>> {
    (0..=len)
        .flat_map(|n| (0..1u32 << n).map(move |bits| (0..n).map(|i| bits >> i & 1 == 1).collect()))
}

#[test]
fn the_windows_are_in_the_order_of_time_and_no_larger_than_their_sizes() {
    for counts in all(8) {
        let total = counts.iter().filter(|c| **c).count();
        // A window of no size holds none that counts.
        let sizes = [(1, 1, 1), (2, 1, 1), (1, 2, 1), (1, 1, 2), (2, 3, 2)];
        for (dev, gate, test) in sizes.into_iter().chain([(0, 1, 1), (1, 0, 1), (1, 1, 0)]) {
            let sizes = Sizes { dev, gate, test };
            for closed in (0..=counts.len()).map(|n| vec![n]).chain([vec![]]) {
                let w = windows(&counts, sizes, &closed);
                let why = format!("{counts:?} {sizes:?} {closed:?}");
                assert_eq!(w.len(), counts.len(), "{why}");
                assert!(w.is_sorted(), "{why}");
                // The newest that count are in test, as many as its size.
                assert_eq!(held(&counts, &w, Test), test.min(total), "{why}");
                assert!(held(&counts, &w, Gate) <= gate, "{why}");
                assert!(held(&counts, &w, Dev) <= dev, "{why}");
                if !closed.is_empty() {
                    continue;
                }
                // With no closing, a window is full before an older one
                // gets a conversation.
                let oldest = w.first().copied();
                let full = |window, size| {
                    let older = w.contains(&window) && oldest != Some(window);
                    !older || held(&counts, &w, window) == size
                };
                assert!(full(Gate, gate) && full(Dev, dev), "{why}");
            }
        }
    }
}

#[test]
fn what_a_gate_window_held_when_it_closed_is_never_held_back_again() {
    let sizes = Sizes {
        dev: 1,
        gate: 2,
        test: 1,
    };
    for counts in all(8) {
        for n in 0..=counts.len() {
            let before = windows(&counts[..n], sizes, &[]);
            // At once, and with every conversation that comes after.
            for len in n..=counts.len() {
                let after = windows(&counts[..len], sizes, &[n]);
                for i in 0..n {
                    let shown = after[i] < Gate;
                    let why = format!("{counts:?} closed at {n}, {i} of {len}");
                    assert!(before[i] != Gate || shown, "{why}");
                    // What was older than the gate window stays so.
                    assert!(before[i] >= Gate || shown, "{why}");
                }
                // The closing takes nothing out of the test window.
                let open = windows(&counts[..len], sizes, &[]);
                let test = |w: &[Window]| w.iter().filter(|w| **w == Test).count();
                assert_eq!(test(&after), test(&open));
            }
        }
    }
}

#[test]
fn a_conversation_only_moves_to_an_older_window() {
    let sizes = Sizes {
        dev: 1,
        gate: 2,
        test: 2,
    };
    for counts in all(8) {
        for closed in (0..=counts.len()).map(|n| vec![n]).chain([vec![]]) {
            let mut last: Vec<Window> = Vec::new();
            for len in 0..=counts.len() {
                // A closing is known from when it happens.
                let so_far: Vec<_> = closed.iter().copied().filter(|n| *n <= len).collect();
                let now = windows(&counts[..len], sizes, &so_far);
                let moved = last.iter().zip(&now).all(|(was, is)| is <= was);
                assert!(moved, "{counts:?} {closed:?} at {len}");
                last = now;
            }
        }
    }
}
