//! The kernel's one entry point: `Turn::on(input) -> actions`. No I/O: time
//! comes in as `Tick`, and every transition goes out as an event to append.
//!
//! For now it runs the calls of a turn, one at a time in model order.

use std::collections::VecDeque;

use types::{
    Allow, BlobRef, Body, CallDeclared, CallId, CallProposed, CallResult, CallState,
    CallStateChange, Claims, ConversationId, Decision, Retention, Seq, Timestamp, Vote,
};

use crate::allow::covers;
use crate::call::{AnswerKind, Ev, State, next};
use crate::decide::decide;
use crate::schedule::{covered, undeclared};
use crate::score::DENIED_BY_YOU;

/// The kernel's settings for a turn.
#[derive(Clone, Copy, Debug)]
pub struct GateSettings {
    /// The kernel's base decision, an operand of every verdict (A1).
    pub base: Decision,
    /// How long an ask waits for your answer (V2).
    pub ask_ms: u64,
}

/// A call the model emitted, with the claims its tool declared.
#[derive(Clone, Debug)]
pub struct Proposal {
    pub call: CallId,
    pub tool: String,
    pub args: BlobRef,
    /// `None` if the tool declared nothing: then it touches everything (P1).
    pub claims: Option<Claims>,
}

/// Your answer to a call in Asking.
#[derive(Clone, Debug)]
pub enum Answer {
    Allow,
    Deny,
    /// Run it with these arguments and the claims the tool declared for
    /// them. The call is decided again (V3).
    Edit {
        args: BlobRef,
        claims: Option<Claims>,
    },
}

/// What a tool returned.
#[derive(Clone, Debug)]
pub struct ToolOutput {
    pub output: BlobRef,
    pub retention: Retention,
}

#[derive(Clone, Debug)]
pub enum TurnInput {
    /// The model's calls, in model order.
    Propose(Vec<Proposal>),
    /// The policies' votes on a call in Deciding. A crashed, timed-out or
    /// malformed vote is `Vote::Failed` (A2).
    Voted(CallId, Vec<Vote>),
    Answered(CallId, Answer),
    /// The oldest `Append` not yet confirmed is durable, at this seq.
    Durable(Seq),
    /// The gateway finished a call: its output, or why the enforcer
    /// stopped it.
    Finished(CallId, Result<ToolOutput, String>),
    Tick {
        now_ms: u64,
    },
    Stop,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    /// Append this event. The loop appends them in order and confirms each
    /// with `Durable`, in the same order.
    Append {
        call: CallId,
        body: Body,
    },
    CollectVotes(CallId),
    AskUser(CallId),
    /// Run the call. Sent only once its Granted event is durable (L2).
    Run(Grant),
}

/// The kernel's approval to run one call within its claims. Only the
/// kernel makes one, once per call, when its Granted event is durable. It
/// can't be copied, and it dies when its call is final: check
/// [`Turn::live`] as well as the claims before every effect.
#[derive(Debug, PartialEq)]
pub struct Grant {
    turn: TurnId,
    call: CallId,
    claims: Claims,
}

impl Grant {
    pub fn call(&self) -> &CallId {
        &self.call
    }

    pub fn claims(&self) -> &Claims {
        &self.claims
    }

    /// Whether the call may read `key`: a claim to read or write it covers it.
    pub fn allows_read(&self, key: &str) -> bool {
        covered(key, &self.claims.reads) || covered(key, &self.claims.writes)
    }

    /// Whether the call may write `key`: a claim to write it covers it.
    pub fn allows_write(&self, key: &str) -> bool {
        covered(key, &self.claims.writes)
    }
}

/// A turn: its conversation, and the seq of the event that started it.
type TurnId = (ConversationId, Seq);

/// Why `on` refused an input. Nothing changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rejected {
    UnknownCall(CallId),
    DuplicateCall(CallId),
    /// The call does not accept this input in its state: for example an
    /// answer to a call that is not Asking (V1).
    NotAccepted {
        call: CallId,
        state: State,
    },
    /// An answer at or after the call's deadline: the next Tick refuses
    /// the call (V2).
    Expired(CallId),
    /// `Durable` with no `Append` waiting for it.
    NothingToConfirm,
    /// `Durable` with a seq no higher than the one before.
    StaleSeq(Seq),
    /// New calls after `Stop`.
    Stopped,
}

struct Call {
    id: CallId,
    tool: String,
    args: BlobRef,
    claims: Claims,
    state: State,
    /// Cancelled while it ran: the gateway still owes its `Finished`.
    owes_finish: bool,
}

/// One turn's calls.
pub struct Turn {
    id: TurnId,
    gate: GateSettings,
    now_ms: u64,
    calls: Vec<Call>,
    /// One entry per `Append` not yet durable: the call it grants, if any.
    unconfirmed: VecDeque<Option<usize>>,
    /// The seq of the last `Durable`.
    confirmed: Option<Seq>,
    stopped: bool,
    /// What you allow without asking, and the workspace it is about.
    allow: Allow,
    workspace: String,
}

impl Turn {
    /// The turn of `conversation` that the event at `start` began, at
    /// `now_ms` milliseconds since 1970. Its grants work only in it.
    pub fn new(conversation: ConversationId, start: Seq, gate: GateSettings, now_ms: u64) -> Turn {
        Turn {
            id: (conversation, start),
            gate,
            now_ms,
            calls: Vec::new(),
            unconfirmed: VecDeque::new(),
            confirmed: None,
            stopped: false,
            allow: Allow::Ask,
            workspace: String::new(),
        }
    }

    /// From now on, an ask about a call that `allow` covers in `workspace`
    /// is answered yes at once, and is logged as granted, with the reason.
    pub fn allow(&mut self, allow: Allow, workspace: &str) {
        self.allow = allow;
        self.workspace = workspace.into();
    }

    /// Whether `grant` lets its call act now: this turn made it, and the
    /// call is running. False once the call is final.
    pub fn live(&self, grant: &Grant) -> bool {
        grant.turn == self.id && self.state(&grant.call) == Some(State::Enforcing)
    }

    /// The state of a call, if the turn has it.
    pub fn state(&self, call: &CallId) -> Option<State> {
        self.calls.iter().find(|c| &c.id == call).map(|c| c.state)
    }

    /// Takes one input and returns what to do next. On `Err` nothing
    /// changed: each input is checked before the turn changes, and a step
    /// taken after that can't fail.
    pub fn on(&mut self, input: TurnInput) -> Result<Vec<Action>, Rejected> {
        let mut out = Vec::new();
        match input {
            TurnInput::Propose(proposals) => self.on_propose(&mut out, proposals)?,
            TurnInput::Voted(id, votes) => self.on_voted(&mut out, id, votes)?,
            TurnInput::Answered(id, answer) => self.on_answered(&mut out, id, answer)?,
            TurnInput::Durable(seq) => self.on_durable(&mut out, seq)?,
            TurnInput::Finished(id, result) => self.on_finished(&mut out, id, result)?,
            TurnInput::Tick { now_ms } => self.on_tick(&mut out, now_ms),
            TurnInput::Stop => self.on_stop(&mut out),
        }
        self.advance(&mut out);
        Ok(out)
    }

    fn on_propose(
        &mut self,
        out: &mut Vec<Action>,
        proposals: Vec<Proposal>,
    ) -> Result<(), Rejected> {
        if self.stopped {
            return Err(Rejected::Stopped);
        }
        for (k, p) in proposals.iter().enumerate() {
            if self.state(&p.call).is_some() || proposals[..k].iter().any(|q| q.call == p.call) {
                return Err(Rejected::DuplicateCall(p.call.clone()));
            }
        }
        for p in proposals {
            let i = self.calls.len();
            let body = Body::CallProposed(CallProposed {
                tool: p.tool.clone(),
                args: p.args.clone(),
            });
            self.calls.push(Call {
                id: p.call,
                tool: p.tool,
                args: p.args,
                claims: p.claims.unwrap_or_else(undeclared),
                state: State::Proposed,
                owes_finish: false,
            });
            self.append(out, i, body, false);
            self.step(i, Ev::Declare)
                .expect("a proposed call can be declared");
            self.declare(out, i);
        }
        Ok(())
    }

    fn on_voted(
        &mut self,
        out: &mut Vec<Action>,
        id: CallId,
        votes: Vec<Vote>,
    ) -> Result<(), Rejected> {
        let i = self.index(&id)?;
        let verdict = decide(self.gate.base, &votes);
        let deadline = Timestamp::from_ms(self.now_ms.saturating_add(self.gate.ask_ms));
        let to = self.step(i, Ev::Verdict(verdict, deadline.as_ms()))?;
        if matches!(to, State::Asking { .. })
            && covers(self.allow, &self.calls[i].claims, &self.workspace)
        {
            // Your answer, given in advance (A6).
            self.step(i, Ev::Answer(AnswerKind::Allow))
                .expect("an asking call takes a yes");
            let reason = format!("you allow {}", self.allow.name());
            self.record(out, i, Some(verdict), Some(reason), None);
            return Ok(());
        }
        let deadline = matches!(to, State::Asking { .. }).then_some(deadline);
        let reason = (to == State::Refused).then(|| "denied by policy".to_string());
        self.record(out, i, Some(verdict), reason, deadline);
        if matches!(to, State::Asking { .. }) {
            out.push(Action::AskUser(id));
        }
        Ok(())
    }

    fn on_answered(
        &mut self,
        out: &mut Vec<Action>,
        id: CallId,
        answer: Answer,
    ) -> Result<(), Rejected> {
        let i = self.index(&id)?;
        if let State::Asking { deadline_ms } = self.calls[i].state
            && self.now_ms >= deadline_ms
        {
            return Err(Rejected::Expired(id));
        }
        match answer {
            Answer::Allow => {
                self.step(i, Ev::Answer(AnswerKind::Allow))?;
                self.record(out, i, None, None, None);
            }
            Answer::Deny => {
                self.step(i, Ev::Answer(AnswerKind::Deny))?;
                self.record(out, i, None, Some(DENIED_BY_YOU.into()), None);
            }
            Answer::Edit { args, claims } => {
                self.step(i, Ev::Answer(AnswerKind::Edit))?;
                self.calls[i].args = args;
                self.calls[i].claims = claims.unwrap_or_else(undeclared);
                self.declare(out, i);
            }
        }
        Ok(())
    }

    fn on_durable(&mut self, out: &mut Vec<Action>, seq: Seq) -> Result<(), Rejected> {
        if self.confirmed.is_some_and(|last| seq <= last) {
            return Err(Rejected::StaleSeq(seq));
        }
        let granted = self
            .unconfirmed
            .pop_front()
            .ok_or(Rejected::NothingToConfirm)?;
        self.confirmed = Some(seq);
        if let Some(i) = granted.filter(|&i| self.calls[i].state == State::Granted) {
            self.step(i, Ev::Durable)
                .expect("a granted call can be made durable");
            self.record(out, i, None, None, None);
            let c = &self.calls[i];
            out.push(Action::Run(Grant {
                turn: self.id.clone(),
                call: c.id.clone(),
                claims: c.claims.clone(),
            }));
        }
        Ok(())
    }

    fn on_finished(
        &mut self,
        out: &mut Vec<Action>,
        id: CallId,
        result: Result<ToolOutput, String>,
    ) -> Result<(), Rejected> {
        let i = self.index(&id)?;
        if self.calls[i].owes_finish {
            // Stopped while it ran: its final state is already logged.
            self.calls[i].owes_finish = false;
            return Ok(());
        }
        match result {
            Ok(o) => {
                self.step(i, Ev::Finished(true))?;
                let body = Body::CallResult(CallResult {
                    state: CallState::Done,
                    output: o.output,
                    retention: o.retention,
                });
                self.append(out, i, body, false);
            }
            Err(reason) => {
                self.step(i, Ev::Finished(false))?;
                self.record(out, i, None, Some(reason), None);
            }
        }
        Ok(())
    }

    fn on_tick(&mut self, out: &mut Vec<Action>, now_ms: u64) {
        self.now_ms = self.now_ms.max(now_ms);
        for i in 0..self.calls.len() {
            let tick = Ev::Tick(self.now_ms);
            if next(self.calls[i].state, tick) == Some(State::Refused) {
                self.step(i, tick).expect("checked just above");
                self.record(out, i, None, Some("the ask expired".into()), None);
            }
        }
    }

    fn on_stop(&mut self, out: &mut Vec<Action>) {
        self.stopped = true;
        for i in 0..self.calls.len() {
            if !self.calls[i].state.is_final() {
                self.calls[i].owes_finish = self.calls[i].state == State::Enforcing;
                self.step(i, Ev::Stop)
                    .expect("stop cancels every call that is not final");
                self.record(out, i, None, None, None);
            }
        }
    }

    fn index(&self, call: &CallId) -> Result<usize, Rejected> {
        self.calls
            .iter()
            .position(|c| &c.id == call)
            .ok_or_else(|| Rejected::UnknownCall(call.clone()))
    }

    /// Moves call `i` by `ev`, or refuses without changing anything.
    fn step(&mut self, i: usize, ev: Ev) -> Result<State, Rejected> {
        let c = &mut self.calls[i];
        let to = next(c.state, ev).ok_or_else(|| Rejected::NotAccepted {
            call: c.id.clone(),
            state: c.state,
        })?;
        c.state = to;
        Ok(to)
    }

    fn append(&mut self, out: &mut Vec<Action>, i: usize, body: Body, grants: bool) {
        out.push(Action::Append {
            call: self.calls[i].id.clone(),
            body,
        });
        self.unconfirmed.push_back(grants.then_some(i));
    }

    /// Logs the claims of call `i`, just Declared, and schedules it.
    fn declare(&mut self, out: &mut Vec<Action>, i: usize) {
        let c = &self.calls[i];
        let body = Body::CallDeclared(CallDeclared {
            tool: c.tool.clone(),
            claims: c.claims.clone(),
            args: c.args.clone(),
        });
        self.append(out, i, body, false);
        self.step(i, Ev::Schedule)
            .expect("a declared call can be scheduled");
        self.record(out, i, None, None, None);
    }

    /// Logs the state call `i` just entered as a `call.state` event.
    fn record(
        &mut self,
        out: &mut Vec<Action>,
        i: usize,
        verdict: Option<Decision>,
        reason: Option<String>,
        deadline: Option<Timestamp>,
    ) {
        let state = match self.calls[i].state {
            State::Scheduled => CallState::Scheduled,
            State::Deciding => CallState::Deciding,
            State::Asking { .. } => CallState::Asking,
            State::Granted => CallState::Granted,
            State::Enforcing => CallState::Enforcing,
            State::Done => CallState::Done,
            State::Refused => CallState::Refused,
            State::Failed => CallState::Failed,
            State::Cancelled => CallState::Cancelled,
            State::Proposed | State::Declared => unreachable!("logged by their own kinds"),
        };
        let body = Body::CallState(CallStateChange {
            state,
            verdict,
            reason,
            deadline,
        });
        self.append(out, i, body, state == CallState::Granted);
    }

    /// Calls run one at a time in model order: when none is in progress, the
    /// first scheduled one starts deciding.
    fn advance(&mut self, out: &mut Vec<Action>) {
        let busy = self.calls.iter().any(|c| {
            matches!(
                c.state,
                State::Deciding | State::Asking { .. } | State::Granted | State::Enforcing
            )
        });
        if busy {
            return;
        }
        if let Some(i) = self.calls.iter().position(|c| c.state == State::Scheduled) {
            self.step(i, Ev::Decide)
                .expect("a scheduled call can decide");
            self.record(out, i, None, None, None);
            out.push(Action::CollectVotes(self.calls[i].id.clone()));
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;
    use crate::call::proofs::any_state;

    fn any_call(id: &str) -> Call {
        Call {
            id: CallId(id.into()),
            tool: String::new(),
            args: BlobRef {
                blob: types::Digest(String::new()),
                size: 0,
            },
            claims: undeclared(),
            state: any_state(),
            owes_finish: false,
        }
    }

    /// In a turn with two calls in any states, a grant made by this turn
    /// or another, for either call, lets its call act only if this turn
    /// made it and the call is Enforcing. Final states never change
    /// (`final_states_are_absorbing`), so a grant is dead once its call is
    /// final.
    #[kani::proof]
    #[kani::unwind(4)]
    fn a_grant_acts_only_in_its_turn_for_its_call_while_it_runs() {
        let gate = GateSettings {
            base: Decision::Allow,
            ask_ms: 0,
        };
        let mut t = Turn::new(ConversationId("c".into()), 1, gate, 0);
        t.calls = vec![any_call("a"), any_call("b")];
        let g = Grant {
            turn: (ConversationId("c".into()), if kani::any() { 1 } else { 2 }),
            call: CallId(if kani::any() { "a" } else { "b" }.into()),
            claims: undeclared(),
        };
        if t.live(&g) {
            let c = t.calls.iter().find(|c| c.id == g.call).unwrap();
            assert!(g.turn.1 == 1 && c.state == State::Enforcing);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use types::Risk;

    /// Keys, and which of them each one covers, written out by hand: a
    /// directory covers what is at or below it, the root covers the
    /// workspace, hosts match without case or a trailing dot, `*` covers
    /// nothing and is covered by nothing.
    const KEYS: [&str; 9] = [
        "workspace:*",
        "dir:/a",
        "file:/a/x",
        "file:/b",
        "host:example.com",
        "*",
        "dir:/",
        "dir:/a/b",
        "host:Example.com.",
    ];
    const COVERS: [[bool; 9]; 9] = [
        [true, true, true, true, false, false, true, true, false],
        [false, true, true, false, false, false, false, true, false],
        [false, false, true, false, false, false, false, false, false],
        [false, false, false, true, false, false, false, false, false],
        [false, false, false, false, true, false, false, false, true],
        [
            false, false, false, false, false, false, false, false, false,
        ],
        [true, true, true, true, false, false, true, true, false],
        [false, false, false, false, false, false, false, true, false],
        [false, false, false, false, true, false, false, false, true],
    ];

    /// For every read set and write set of the table's keys, and every key:
    /// an effect is allowed exactly when a claim of the right kind covers
    /// its key, a read by a read or write claim, a write by a write claim.
    #[test]
    fn a_grant_allows_exactly_what_its_claims_cover() {
        let subset = |m: u16| -> Vec<String> {
            (0..9)
                .filter(|i| m & (1 << i) != 0)
                .map(|i| KEYS[i].into())
                .collect()
        };
        let any_covers = |m: u16, k: usize| (0..9).any(|g| m & (1 << g) != 0 && COVERS[g][k]);
        for reads in 0..512u16 {
            for writes in 0..512u16 {
                let g = Grant {
                    turn: (ConversationId(String::new()), 0),
                    call: CallId(String::new()),
                    claims: Claims {
                        reads: subset(reads),
                        writes: subset(writes),
                        risk: Risk::Destructive,
                    },
                };
                for (k, key) in KEYS.iter().enumerate() {
                    let read = any_covers(reads, k) || any_covers(writes, k);
                    assert_eq!(g.allows_read(key), read, "{reads:09b} {writes:09b} {key}");
                    assert_eq!(
                        g.allows_write(key),
                        any_covers(writes, k),
                        "{writes:09b} {key}"
                    );
                }
            }
        }
    }
}
