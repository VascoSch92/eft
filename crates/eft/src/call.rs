//! A tool call as its events tell it, for all that show calls.

use std::collections::HashMap;

use serde_json::Value;
use types::{BlobRef, Body, By, CallId, CallState, Claims, Event, Timestamp, Vote};

use crate::text::{clean, cut};

/// What a line about a call shows of a command or arguments, at most.
pub(crate) const SUMMARY_CHARS: usize = 100;

pub(crate) type Calls = HashMap<CallId, Call>;

/// One tool call. `eft run` doesn't show the votes, your answer or the
/// times, and `eft control` doesn't show the claims.
#[derive(Default)]
pub(crate) struct Call {
    pub tool: String,
    /// Its arguments, as JSON: the last ones, if you edited them.
    pub args: String,
    pub claims: Option<Claims>,
    /// Each policy's vote that said something, with who cast it.
    pub votes: Vec<(String, String)>,
    /// Whether it asked you, and what came of it.
    pub asked: bool,
    pub answer: Option<&'static str>,
    /// Between Enforcing and its final state.
    pub running: bool,
    /// Its final state, why, and what it gave.
    pub state: Option<CallState>,
    pub reason: Option<String>,
    pub output: Option<BlobRef>,
    pub began: Option<Timestamp>,
    pub ended: Option<Timestamp>,
}

/// Takes `e` into the call of `calls` it is of. `args` reads a tool's
/// arguments.
pub(crate) fn take(calls: &mut Calls, e: &Event, args: impl Fn(&str, &BlobRef) -> String) {
    let Some(id) = &e.call else { return };
    if let Body::CallProposed(p) = &e.body {
        let call = Call {
            tool: p.tool.clone(),
            args: args(&p.tool, &p.args),
            ..Call::default()
        };
        calls.insert(id.clone(), call);
        return;
    }
    if let Some(call) = calls.get_mut(id) {
        call.take(e, args);
    }
}

impl Call {
    /// Takes an event of the call, after the one that proposed it.
    fn take(&mut self, e: &Event, args: impl Fn(&str, &BlobRef) -> String) {
        match &e.body {
            // Declared again if you edited it.
            Body::CallDeclared(d) => {
                self.args = args(&self.tool, &d.args);
                self.claims = Some(d.claims.clone());
            }
            Body::CallVote(v) => {
                let by = match &e.by {
                    By::Plugin { plugin, .. } => plugin.clone(),
                    By::Kernel => "eft".into(),
                };
                let vote = match v.vote {
                    Vote::Allow => "allow",
                    Vote::Ask => "ask you",
                    Vote::Deny => "deny",
                    Vote::Failed => "failed, so deny",
                    Vote::Abstain => return,
                };
                let why = v.reason.as_ref().map(|r| format!(": {r}"));
                self.votes
                    .push((by, vote.to_string() + &why.unwrap_or_default()));
            }
            Body::CallState(s) => {
                match s.state {
                    CallState::Asking => self.asked = true,
                    CallState::Enforcing => (self.running, self.began) = (true, Some(e.ts)),
                    CallState::Deciding if self.asked => self.answer = Some("you edited it"),
                    _ => {}
                }
                if self.asked && self.answer.is_none() {
                    self.answer = match kernel::said(s) {
                        Some(kernel::Said::Allow) => Some("you allowed it"),
                        Some(kernel::Said::Deny) => Some("you denied it"),
                        None => None,
                    };
                }
                if s.state.is_final() {
                    self.end(s.state, e.ts);
                    self.reason.clone_from(&s.reason);
                }
            }
            Body::CallResult(r) => {
                self.end(r.state, e.ts);
                self.output = Some(r.output.clone());
            }
            _ => {}
        }
    }

    fn end(&mut self, state: CallState, at: Timestamp) {
        (self.running, self.state, self.ended) = (false, Some(state), Some(at));
    }

    /// What it printed or gave, of its `output`, and the exit code if it
    /// is a command's.
    pub fn gave(&self, output: &str) -> (String, Option<i64>) {
        let shell: Option<Value> = (self.tool == "shell")
            .then(|| serde_json::from_str(output).ok())
            .flatten();
        let Some(v) = shell else {
            return (output.to_string(), None);
        };
        let s = |key: &str| v[key].as_str().unwrap_or("");
        (
            s("stdout").to_string() + s("stderr"),
            v["exit_code"].as_i64(),
        )
    }
}

/// One line about a call: the tool and what it touches.
pub(crate) fn summary(tool: &str, args: &str) -> String {
    let v: Value = serde_json::from_str(args).unwrap_or(Value::Null);
    let s = |key: &str| v[key].as_str().map(clean);
    // A path or a search text stays on this line, whatever is in it.
    let line = |key: &str| s(key).map(|text| text.replace('\n', "\\n"));
    match (
        tool,
        v["op"].as_str(),
        line("path"),
        s("command"),
        line("cwd"),
    ) {
        ("fs", Some("read_file"), Some(path), ..) => format!("fs read {path}"),
        ("fs", Some("edit_file"), Some(path), ..) => format!("fs edit {path}"),
        ("fs", Some("write_file"), Some(path), ..) => format!("fs write {path}"),
        ("fs", Some("list_dir"), Some(path), ..) => format!("fs list {path}"),
        ("fs", Some("search_text"), Some(path), ..) => {
            let text = line("text").unwrap_or_default();
            format!("fs search {path} for {}", cut(&text, SUMMARY_CHARS))
        }
        ("shell", _, _, Some(command), Some(cwd)) => {
            let first = command.lines().next().unwrap_or("");
            let more = if first.len() < command.len() {
                " ..."
            } else {
                ""
            };
            format!("shell {}{more} (in {cwd})", cut(first, SUMMARY_CHARS))
        }
        _ => format!("{} {}", clean(tool), cut(&clean(args), SUMMARY_CHARS)),
    }
}
