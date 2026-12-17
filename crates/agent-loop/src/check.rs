//! Runtime checks of L1 and L2, on what the loop appends and runs, and of
//! the messages a plugin builds.
//!
//! The kernel already orders its actions this way; these checks catch a
//! loop that carries them out in the wrong order. A violation stops the
//! turn before the effect, or before the event that would break L2 is
//! logged.

use std::collections::HashSet;
use std::fmt;

use serde_json::Value;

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

/// Checks the messages of a request as a strict provider would: one
/// system message first, known roles, and each tool call answered by one
/// tool message, right after the assistant message that made it, in order.
/// A wrong builder would otherwise cause confusing provider errors.
pub(crate) fn messages(json: &str) -> Result<(), String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("not JSON: {e}"))?;
    let ms = v.as_array().ok_or("not an array")?;
    let mut ids = HashSet::new();
    // The ids of the last assistant message's calls not answered yet.
    let mut owed: Vec<&str> = Vec::new();
    for (i, m) in ms.iter().enumerate() {
        let role = m["role"].as_str().unwrap_or("");
        if let Some(id) = owed.first()
            && (role != "tool" || m["tool_call_id"] != *id)
        {
            return Err(format!(
                "call `{id}` is not answered right after its message"
            ));
        }
        match role {
            "system" if i == 0 => {}
            "system" => return Err(format!("message {i} is a system message, not the first")),
            _ if i == 0 => return Err("the first message is not a system message".into()),
            "user" => {}
            "assistant" => {
                let calls = match &m["tool_calls"] {
                    Value::Null => &[][..],
                    Value::Array(calls) => calls,
                    _ => return Err(format!("message {i}: tool_calls is not an array")),
                };
                for c in calls {
                    let (Some(id), Some(_), Some(_)) = (
                        c["id"].as_str(),
                        c["function"]["name"].as_str(),
                        c["function"]["arguments"].as_str(),
                    ) else {
                        return Err(format!(
                            "message {i}: a call without a string id, name or arguments"
                        ));
                    };
                    if !ids.insert(id) {
                        return Err(format!("two calls have the id `{id}`"));
                    }
                    owed.push(id);
                }
            }
            "tool" if !owed.is_empty() => {
                owed.remove(0);
            }
            "tool" => {
                let id = &m["tool_call_id"];
                return Err(format!(
                    "message {i} answers {id}, which is no call just before it"
                ));
            }
            role => return Err(format!("message {i} has role `{role}`")),
        }
        if role != "assistant" && !m["content"].is_string() {
            return Err(format!("message {i} has no text"));
        }
    }
    match (ms.is_empty(), owed.first()) {
        (true, _) => Err("no messages".into()),
        (_, Some(id)) => Err(format!(
            "call `{id}` is not answered right after its message"
        )),
        _ => Ok(()),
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
    fn each_call_is_answered_once_right_after_its_message() {
        let sys = r#"{"role":"system","content":"s"}"#;
        let call = |id: &str| {
            format!(
                r#"{{"id":"{id}","type":"function","function":{{"name":"fs","arguments":"{{}}"}}}}"#
            )
        };
        let asks = |ids: &[&str]| {
            let calls: Vec<String> = ids.iter().map(|id| call(id)).collect();
            format!(
                r#"{{"role":"assistant","content":null,"tool_calls":[{}]}}"#,
                calls.join(",")
            )
        };
        let tool = |id: &str| format!(r#"{{"role":"tool","tool_call_id":"{id}","content":"x"}}"#);
        let user = r#"{"role":"user","content":"u"}"#;
        let ok = [
            vec![sys.to_string(), user.into()],
            vec![
                sys.into(),
                user.into(),
                asks(&["a", "b"]),
                tool("a"),
                tool("b"),
                user.into(),
            ],
            vec![
                sys.into(),
                user.into(),
                r#"{"role":"assistant","content":"hi"}"#.into(),
            ],
        ];
        for ms in ok {
            let json = format!("[{}]", ms.join(","));
            assert_eq!(messages(&json), Ok(()), "{json}");
        }
        let bad = [
            (
                vec![user.to_string()],
                "the first message is not a system message",
            ),
            (
                vec![sys.into(), asks(&["a"])],
                "call `a` is not answered right after its message",
            ),
            (
                vec![sys.into(), asks(&["a", "b"]), tool("b"), tool("a")],
                "call `a` is not",
            ),
            (
                vec![sys.into(), asks(&["a"]), user.into(), tool("a")],
                "call `a` is not",
            ),
            (
                vec![sys.into(), asks(&["a"]), tool("a"), tool("a")],
                "which is no call just before it",
            ),
            (
                vec![sys.into(), asks(&["a"]), tool("a"), asks(&["a"]), tool("a")],
                "two calls have the id `a`",
            ),
            (
                vec![sys.into(), sys.into()],
                "message 1 is a system message, not the first",
            ),
        ];
        for (ms, why) in bad {
            let json = format!("[{}]", ms.join(","));
            let e = messages(&json).unwrap_err();
            assert!(e.contains(why), "{json}: {e}");
        }
    }

    #[test]
    fn a_call_that_never_ran_may_end_without_a_result() {
        let mut c = Checks::default();
        for s in [CallState::Refused, CallState::Cancelled] {
            log(&mut c, &state(s)).unwrap();
        }
    }
}
