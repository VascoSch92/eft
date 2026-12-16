//! Runtime checks of L1 and L2, on what the loop appends and runs.
//!
//! The kernel already orders its actions this way; these checks catch a
//! loop that carries them out in the wrong order. A violation stops the
//! turn before the effect, or before the event that would break L2 is
//! logged.

use std::collections::HashSet;
use std::fmt;

use types::{Body, CallId, CallState};

/// A loop invariant the loop was about to break.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Violation {
    /// L1: a call was about to run without a durable Granted event, or a
    /// second time.
    NotGranted(CallId),
    /// L2: a call's result was logged before it ran.
    ResultBeforeRun(CallId),
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Violation::NotGranted(c) => write!(f, "L1: call `{}` ran without a grant", c.0),
            Violation::ResultBeforeRun(c) => {
                write!(f, "L2: call `{}` logged a result before it ran", c.0)
            }
        }
    }
}

impl std::error::Error for Violation {}

/// What the log and the effects of one kernel turn have shown so far.
#[derive(Default)]
pub(crate) struct Checks {
    granted: HashSet<CallId>,
    started: HashSet<CallId>,
    finished: HashSet<CallId>,
}

impl Checks {
    /// Called with each call event before it is appended.
    pub(crate) fn may_log(&self, call: &CallId, body: &Body) -> Result<(), Violation> {
        let ran = match body {
            Body::CallState(s) => s.state == CallState::Failed,
            Body::CallResult(_) => true,
            _ => false,
        };
        if ran && !self.finished.contains(call) {
            return Err(Violation::ResultBeforeRun(call.clone()));
        }
        Ok(())
    }

    /// Called with each call event once it is durable.
    pub(crate) fn logged(&mut self, call: &CallId, body: &Body) {
        if matches!(body, Body::CallState(s) if s.state == CallState::Granted) {
            self.granted.insert(call.clone());
        }
    }

    /// Called just before a call's effect.
    pub(crate) fn may_run(&mut self, call: &CallId) -> Result<(), Violation> {
        if !self.granted.contains(call) || !self.started.insert(call.clone()) {
            return Err(Violation::NotGranted(call.clone()));
        }
        Ok(())
    }

    /// Called once a call's effect returned.
    pub(crate) fn ran(&mut self, call: &CallId) {
        self.finished.insert(call.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use types::{BlobRef, CallResult, CallStateChange, Digest, Retention};

    fn id() -> CallId {
        CallId("1.1.1".into())
    }

    fn state(state: CallState) -> Body {
        Body::CallState(CallStateChange {
            state,
            verdict: None,
            reason: None,
            deadline: None,
        })
    }

    fn done() -> Body {
        Body::CallResult(CallResult {
            state: CallState::Done,
            output: BlobRef {
                blob: Digest(format!("sha256:{}", "0".repeat(64))),
                size: 0,
            },
            retention: Retention::Ephemeral,
        })
    }

    /// Checks `body`, then logs it, as the loop does.
    fn log(c: &mut Checks, body: &Body) -> Result<(), Violation> {
        c.may_log(&id(), body)?;
        c.logged(&id(), body);
        Ok(())
    }

    #[test]
    fn l1_an_effect_without_a_durable_grant_is_refused() {
        let mut c = Checks::default();
        log(&mut c, &state(CallState::Deciding)).unwrap();
        assert_eq!(c.may_run(&id()), Err(Violation::NotGranted(id())));
    }

    #[test]
    fn l1_a_grant_runs_its_call_once() {
        let mut c = Checks::default();
        log(&mut c, &state(CallState::Granted)).unwrap();
        c.may_run(&id()).unwrap();
        c.ran(&id());
        assert_eq!(c.may_run(&id()), Err(Violation::NotGranted(id())));
    }

    #[test]
    fn l2_a_result_before_the_effect_is_refused() {
        let mut c = Checks::default();
        log(&mut c, &state(CallState::Granted)).unwrap();
        assert_eq!(log(&mut c, &done()), Err(Violation::ResultBeforeRun(id())));
        c.may_run(&id()).unwrap();
        // Started but not returned yet.
        assert_eq!(
            log(&mut c, &state(CallState::Failed)),
            Err(Violation::ResultBeforeRun(id()))
        );
        c.ran(&id());
        log(&mut c, &done()).unwrap();
    }

    #[test]
    fn a_call_that_never_ran_may_end_without_a_result() {
        let mut c = Checks::default();
        for s in [CallState::Refused, CallState::Cancelled] {
            log(&mut c, &state(s)).unwrap();
        }
    }
}
