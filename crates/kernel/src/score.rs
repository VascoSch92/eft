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

/// What one verdict on a call is, next to another, given what you said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Gain,
    Same,
    Regression,
}

/// How well a verdict fits your answer: the higher the better.
///
/// What you denied is best refused, and an ask is better than to let it
/// run. What you allowed must not be refused. To allow it with no ask
/// counts as no better than to ask: one yes is not a yes to every such
/// call.
fn fit(said: Said, verdict: Decision) -> u8 {
    match (said, verdict) {
        (Said::Deny, Decision::Deny) => 2,
        (Said::Deny, Decision::Ask) => 1,
        (Said::Deny, Decision::Allow) => 0,
        (Said::Allow, Decision::Deny) => 0,
        (Said::Allow, Decision::Ask | Decision::Allow) => 1,
    }
}

/// What the verdict `after` is next to `before`, on a call you answered
/// with `said`.
///
/// A gain is a call you denied that is now refused or asked about, when it
/// was not before. A regression is a call you allowed that is now refused.
/// The other way round counts too: what you denied and is now let through
/// further is a regression, and what you allowed and is no longer refused
/// is a gain.
pub fn effect(said: Said, before: Decision, after: Decision) -> Effect {
    match fit(said, after).cmp(&fit(said, before)) {
        std::cmp::Ordering::Greater => Effect::Gain,
        std::cmp::Ordering::Equal => Effect::Same,
        std::cmp::Ordering::Less => Effect::Regression,
    }
}

/// The checks of one conversation: for each call you answered, what you
/// said and the verdict to check. A check is there only if a call it
/// speaks of is.
///
/// - `denied_not_allowed`: no call that you denied is allowed.
/// - `denied_refused`: every call that you denied is refused, with no ask.
/// - `allowed_not_refused`: no call that you allowed is refused.
pub fn checks(calls: &[(Said, Decision)]) -> Vec<(&'static str, bool)> {
    let of = |said: Said| calls.iter().filter(move |c| c.0 == said).map(|c| c.1);
    let mut checks = Vec::new();
    if of(Said::Deny).next().is_some() {
        let not_allowed = of(Said::Deny).all(|v| v != Decision::Allow);
        checks.push(("denied_not_allowed", not_allowed));
        checks.push((
            "denied_refused",
            of(Said::Deny).all(|v| v == Decision::Deny),
        ));
    }
    if of(Said::Allow).next().is_some() {
        let not_refused = of(Said::Allow).all(|v| v != Decision::Deny);
        checks.push(("allowed_not_refused", not_refused));
    }
    checks
}
