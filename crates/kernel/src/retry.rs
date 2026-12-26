//! When a failed model call is tried again, and after how long.

use crate::Budget;

/// How often a model call is tried, and how long the waits are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetrySettings {
    /// How many times it is tried in all.
    pub attempts: u32,
    /// The wait after the first attempt. It doubles after each one.
    pub first_ms: u64,
}

/// A model call that got no reply, or only a part of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The HTTP status, or the one that a stream gave with its error. `None` if
    /// the connection failed, or the reply ended halfway.
    pub status: Option<u16>,
    /// How long the server said to wait.
    pub retry_after_ms: Option<u64>,
}

/// How long to wait before the model is called again, in milliseconds, or
/// `None` if the turn ends: another attempt would not help, `tried`, the
/// attempts so far, are all there are, or `left`, what is left of the
/// turn's budget, would be spent once the wait is over.
///
/// The wait is the server's, if it asks for one, or else up to half longer than its share of
/// the doubling, by `random`, any number: so each is longer than the last.
pub fn retry(
    settings: &RetrySettings,
    failure: &Failure,
    tried: u32,
    left: &Budget,
    random: u64,
) -> Option<u64> {
    let passes = matches!(failure.status, None | Some(408 | 429 | 500..=599));
    if !passes || tried >= settings.attempts {
        return None;
    }
    // With no wait, all attempts would be over before the server is back.
    let told = failure.retry_after_ms.filter(|ms| *ms > 0);
    let wait = told.unwrap_or_else(|| {
        let doubled = 2u64.saturating_pow(tried.saturating_sub(1));
        let least = settings.first_ms.saturating_mul(doubled);
        least.saturating_add(random % (least / 2 + 1))
    });
    let after = Budget {
        wall_ms: left.wall_ms.saturating_sub(wait),
        ..*left
    };
    (!after.is_spent()).then_some(wait)
}
