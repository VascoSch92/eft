//! The windows of training (T5): every conversation is in one, in the order
//! of time, and a gate window that closed is no longer held back.

use kernel::{Fixed, Sizes, Window};

use Window::{Dev, Gate, Test, Train};

/// The windows where what has an outcome counts for the gate window too.
fn windows(counts: &[bool], sizes: Sizes, closed: &[usize], fixed: Fixed) -> Vec<Window> {
    kernel::windows(counts, counts, sizes, closed, fixed)
}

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
    let of = |n: usize, closed: &[usize]| windows(&vec![true; n], sizes, closed, Fixed::default());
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
    assert_eq!(windows(&counts, sizes, &[], Fixed::default()), want);
    // None counts: all are held back.
    assert_eq!(windows(&[x; 4], sizes, &[], Fixed::default()), [Test; 4]);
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
                let w = windows(&counts, sizes, &closed, Fixed::default());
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
            let before = windows(&counts[..n], sizes, &[], Fixed::default());
            // At once, and with every conversation that comes after.
            for len in n..=counts.len() {
                let after = windows(&counts[..len], sizes, &[n], Fixed::default());
                for i in 0..n {
                    let shown = after[i] < Gate;
                    let why = format!("{counts:?} closed at {n}, {i} of {len}");
                    assert!(before[i] != Gate || shown, "{why}");
                    // What was older than the gate window stays so.
                    assert!(before[i] >= Gate || shown, "{why}");
                }
                // The closing takes nothing out of the test window.
                let open = windows(&counts[..len], sizes, &[], Fixed::default());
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
                let now = windows(&counts[..len], sizes, &so_far, Fixed::default());
                let moved = last.iter().zip(&now).all(|(was, is)| is <= was);
                assert!(moved, "{counts:?} {closed:?} at {len}");
                last = now;
            }
        }
    }
}

#[test]
fn what_the_gate_showed_is_not_held_back_whatever_the_sizes_are_now() {
    for counts in all(7) {
        let sizes = [(1, 1, 1), (1, 2, 2), (2, 1, 3), (1, 1, 7)];
        for (dev, gate, test) in sizes {
            let sizes = Sizes { dev, gate, test };
            for shown in 0..=counts.len() + 1 {
                let fixed = Fixed { shown, open: None };
                let w = windows(&counts, sizes, &[], fixed);
                let why = format!("{counts:?} {sizes:?} shown {shown}");
                assert!(w.is_sorted(), "{why}");
                let back = w.iter().take(shown).any(|w| *w >= Gate);
                assert!(!back, "{why}");
                // The test window fills with what comes after.
                let after = &counts[shown.min(counts.len())..];
                let newer = after.iter().filter(|c| **c).count();
                assert_eq!(held(&counts, &w, Test), test.min(newer), "{why}");
                // With nothing shown, the record changes nothing.
                if shown == 0 {
                    assert_eq!(w, windows(&counts, sizes, &[], Fixed::default()));
                }
            }
        }
    }
    // A larger test window takes back what a change of the recipe showed,
    // and not what the gate did.
    let ten = vec![true; 10];
    let small = Sizes {
        dev: 2,
        gate: 3,
        test: 2,
    };
    let large = Sizes { test: 5, ..small };
    assert_eq!(
        windows(&ten, small, &[10], Fixed::default())[5..8],
        [Train, Dev, Dev]
    );
    assert_eq!(
        windows(&ten, large, &[10], Fixed::default())[5..8],
        [Test; 3]
    );
    let fixed = Fixed {
        shown: 8,
        open: None,
    };
    assert_eq!(
        windows(&ten, large, &[10], fixed)[5..],
        [Train, Dev, Dev, Test, Test]
    );
}

#[test]
fn the_window_that_the_gate_reads_stays_as_it_is() {
    let sizes = Sizes {
        dev: 1,
        gate: 2,
        test: 1,
    };
    for counts in all(7) {
        let len = counts.len();
        for from in 0..=len {
            for to in from..=len {
                let fixed = Fixed {
                    shown: from,
                    open: Some((from, to)),
                };
                // With every conversation that comes after.
                for more in 0..4 {
                    let grown = [&counts[..], &vec![true; more]].concat();
                    let w = windows(&grown, sizes, &[], fixed);
                    let why = format!("{counts:?} {from}..{to} and {more}");
                    assert!(w.is_sorted(), "{why}");
                    assert!(w[from..to].iter().all(|w| *w == Gate), "{why}");
                    // What is older was shown when it was first read.
                    assert!(w[..from].iter().all(|w| *w < Gate), "{why}");
                    // What leaves the test window waits behind it.
                    assert!(w[to..].iter().all(|w| *w >= Gate), "{why}");
                    assert!(held(&grown, &w, Test) <= 1, "{why}");
                }
            }
        }
    }
    // It holds more than its size rather than show what is being read.
    let fixed = Fixed {
        shown: 0,
        open: Some((0, 2)),
    };
    assert_eq!(
        windows(&[true; 5], sizes, &[], fixed),
        [Gate, Gate, Gate, Gate, Test]
    );
}

/// With fresh runs the gate window counts something else, and the others count
/// as before.
#[test]
fn only_the_size_of_the_gate_window_goes_by_what_counts_for_it() {
    let sizes = Sizes {
        dev: 1,
        gate: 2,
        test: 1,
    };
    for counts in all(6) {
        for gated in all(6).filter(|g| g.len() == counts.len()) {
            let w = kernel::windows(&counts, &gated, sizes, &[], Fixed::default());
            let plain = windows(&counts, sizes, &[], Fixed::default());
            let why = format!("{counts:?} {gated:?}");
            assert!(w.is_sorted(), "{why}");
            let test = |w: &[Window]| w.iter().filter(|w| **w == Test).count();
            assert_eq!(test(&w), test(&plain), "{why}");
            let n = held(&gated, &w, Gate);
            assert!(n <= 2, "{why}");
            // If it is not full, all that is older is held back.
            assert!(n == 2 || w.iter().all(|w| *w >= Gate), "{why}");
        }
    }
}
