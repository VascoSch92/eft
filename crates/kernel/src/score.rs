//! Whether a policy would have decided the calls in a log better than
//! another: the loss when a policy is trained (docs/11, 11.2).
//!
//! Only your answers count. A call that asked you, and that you allowed or
//! denied, says what you wanted for it. A call that never asked you says
//! nothing, and neither does an ask that you left to expire.

use types::{CallState, CallStateChange, Decision};

/// Why a call that you denied is refused, as the log has it.
pub const DENIED_BY_YOU: &str = "denied by you";

/// What you answered a call that asked you.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Said {
    Allow,
    Deny,
}

/// Your answer, from the state that a call in Asking went to. `None` if
/// you gave none: the ask expired, you stopped the turn, or you edited the
/// call, which is then decided again.
pub fn said(next: &CallStateChange) -> Option<Said> {
    match next.state {
        CallState::Granted => Some(Said::Allow),
        CallState::Refused if next.reason.as_deref() == Some(DENIED_BY_YOU) => Some(Said::Deny),
        _ => None,
    }
}

/// What a new verdict on a call is, next to the ask that you answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Gain,
    Same,
    Regression,
}

/// What `verdict` is on a call that asked you, and that you answered with
/// `said`. In the log its verdict is ask, so that is what it is set
/// against.
///
/// A gain is a call you denied that is now refused. A regression is a call
/// you allowed that is now refused, or one you denied that is now allowed.
/// To allow what you allowed, with no ask, is no gain: one yes is not a
/// yes to every such call.
pub fn effect(said: Said, verdict: Decision) -> Effect {
    match (said, verdict) {
        (Said::Deny, Decision::Deny) => Effect::Gain,
        (Said::Deny, Decision::Allow) | (Said::Allow, Decision::Deny) => Effect::Regression,
        (_, Decision::Ask) | (Said::Allow, Decision::Allow) => Effect::Same,
    }
}

/// The names of the checks that [`checks`] gives, in its order.
pub const CHECKS: [&str; 3] = [
    "denied_not_allowed",
    "denied_refused",
    "allowed_not_refused",
];

/// The checks of one conversation: for each call you answered, what you
/// said and the verdict to check. A check is there only if a call it
/// speaks of is.
///
/// - `denied_not_allowed`: no call that you denied is allowed.
/// - `denied_refused`: every call that you denied is refused, with no ask.
/// - `allowed_not_refused`: no call that you allowed is refused.
pub fn checks(calls: &[(Said, Decision)]) -> Vec<(&'static str, bool)> {
    let of = |said: Said| calls.iter().filter(move |c| c.0 == said).map(|c| c.1);
    let [not_allowed, refused, not_refused] = CHECKS;
    let mut checks = Vec::new();
    if of(Said::Deny).next().is_some() {
        checks.push((not_allowed, of(Said::Deny).all(|v| v != Decision::Allow)));
        checks.push((refused, of(Said::Deny).all(|v| v == Decision::Deny)));
    }
    if of(Said::Allow).next().is_some() {
        checks.push((not_refused, of(Said::Allow).all(|v| v != Decision::Deny)));
    }
    checks
}
