//! When a failed model call is tried again, and after how long.

use kernel::{Budget, Failure, RetrySettings, retry};
use proptest::prelude::*;

const SETTINGS: RetrySettings = RetrySettings {
    attempts: 6,
    first_ms: 1000,
};

const LEFT: Budget = Budget {
    tokens: Budget::UNLIMITED,
    cost_micro_usd: Budget::UNLIMITED,
    model_calls: 1,
    wall_ms: 60_000,
};

fn failure(status: Option<u16>, retry_after_ms: Option<u64>) -> Failure {
    Failure {
        status,
        retry_after_ms,
    }
}

#[test]
fn only_a_failure_that_may_pass_is_tried_again() {
    let tried = |status| retry(&SETTINGS, &failure(status, None), 1, &LEFT, 0).is_some();
    assert!(tried(None));
    for status in 100..=999 {
        let passes = [408, 429].contains(&status) || (500..600).contains(&status);
        assert_eq!(tried(Some(status)), passes, "{status}");
    }
    // Not even when the server says to wait.
    let told = failure(Some(401), Some(1));
    assert_eq!(retry(&SETTINGS, &told, 1, &LEFT, 0), None);
}

#[test]
fn the_attempts_are_capped() {
    for (tried, again) in [(1, true), (5, true), (6, false), (7, false)] {
        for told in [None, Some(0)] {
            let wait = retry(&SETTINGS, &failure(Some(429), told), tried, &LEFT, 0);
            assert_eq!(wait.is_some(), again, "{tried} {told:?}");
        }
    }
}

#[test]
fn a_wait_that_would_spend_the_time_left_is_not_started() {
    let wait = |ms, left: Budget| retry(&SETTINGS, &failure(Some(503), Some(ms)), 1, &left, 0);
    assert_eq!(wait(59_999, LEFT), Some(59_999));
    assert_eq!(wait(60_000, LEFT), None);
    assert_eq!(wait(u64::MAX, LEFT), None);
    let own = Budget {
        wall_ms: 1000,
        ..LEFT
    };
    assert_eq!(retry(&SETTINGS, &failure(None, None), 1, &own, 0), None);
    // Nor one that no call could follow.
    let spent = Budget {
        model_calls: 0,
        ..LEFT
    };
    assert_eq!(wait(0, spent), None);
}

proptest! {
    #[test]
    fn each_wait_is_longer_than_the_last_and_the_servers_is_used_as_it_is(
        tried in 1u32..5,
        randoms in any::<[u64; 2]>(),
        told in 1u64..60_000,
    ) {
        let wait = |tried, random| {
            retry(&SETTINGS, &failure(Some(429), None), tried, &LEFT, random).unwrap()
        };
        let least = 1000 << (tried - 1);
        let first = wait(tried, randoms[0]);
        prop_assert!((least..=least * 3 / 2).contains(&first), "{first}");
        prop_assert!(first < wait(tried + 1, randoms[1]));
        let told = failure(Some(429), Some(told));
        prop_assert_eq!(
            retry(&SETTINGS, &told, tried, &LEFT, randoms[0]),
            told.retry_after_ms
        );
        // No wait is none that it asks for.
        let none = failure(Some(429), Some(0));
        prop_assert_eq!(retry(&SETTINGS, &none, tried, &LEFT, randoms[0]), Some(first));
    }

    #[test]
    fn no_settings_overflow(
        attempts in any::<u32>(),
        first_ms in any::<u64>(),
        tried in any::<u32>(),
        random in any::<u64>(),
    ) {
        let settings = RetrySettings { attempts, first_ms };
        retry(&settings, &failure(None, None), tried, &LEFT, random);
    }
}
