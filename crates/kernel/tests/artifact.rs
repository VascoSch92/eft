//! Who may read what is made to train on: every case there is.

use kernel::{Reader, Window, may_enter, may_name, may_read};

use Reader::{Host, Search};
use Window::{Dev, Gate, Test, Train};

#[test]
fn a_search_reads_train_and_dev_and_no_verifier() {
    let windows = [None, Some(Train), Some(Dev), Some(Gate), Some(Test)];
    let named = |reader| windows.map(|w| may_name(reader, w));
    assert_eq!(named(Search), [false, true, true, false, false]);
    assert_eq!(named(Host), [false, true, true, true, true]);
    for window in windows {
        for reader in [Search, Host] {
            assert_eq!(may_read(reader, window, false), may_name(reader, window));
        }
        assert!(!may_read(Search, window, true));
        assert_eq!(may_read(Host, window, true), window.is_some());
    }
}

#[test]
fn what_a_search_has_seen_enters_no_window_that_is_held_back() {
    let enters = |seen| [Train, Dev, Gate, Test].map(|w| may_enter(w, seen));
    assert_eq!(enters(false), [true; 4]);
    assert_eq!(enters(true), [true, true, false, false]);
}
