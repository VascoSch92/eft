//! The kernel's one entry point: `Turn::on(input) -> actions`. No I/O: time
//! comes in as `Tick`, and every transition goes out as an event to append.
//!
//! For now it runs the calls of a turn, one at a time in model order.

use std::collections::VecDeque;

use types::{
    BlobRef, Body, CallDeclared, CallId, CallProposed, CallResult, CallState, CallStateChange,
    Claims, ConversationId, Decision, Retention, Seq, Vote,
};

use crate::call::{Ev, Reply, State, next};
use crate::decide::decide;
use crate::schedule::{covered, undeclared};

/// The kernel's settings for a turn.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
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
pub enum Input {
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
    limits: Limits,
    now_ms: u64,
    calls: Vec<Call>,
    /// One entry per `Append` not yet durable: the call it grants, if any.
    unconfirmed: VecDeque<Option<usize>>,
    /// The seq of the last `Durable`.
    confirmed: Option<Seq>,
    stopped: bool,
}

impl Turn {
    /// The turn of `conversation` that the event at `start` began, at
    /// `now_ms` milliseconds since 1970. Its grants work only in it.
    pub fn new(conversation: ConversationId, start: Seq, limits: Limits, now_ms: u64) -> Turn {
        Turn {
            id: (conversation, start),
            limits,
            now_ms,
            calls: Vec::new(),
            unconfirmed: VecDeque::new(),
            confirmed: None,
            stopped: false,
        }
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
    pub fn on(&mut self, input: Input) -> Result<Vec<Action>, Rejected> {
        let mut out = Vec::new();
        match input {
            Input::Propose(proposals) => self.on_propose(&mut out, proposals)?,
            Input::Voted(id, votes) => self.on_voted(&mut out, id, votes)?,
            Input::Answered(id, answer) => self.on_answered(&mut out, id, answer)?,
            Input::Durable(seq) => self.on_durable(&mut out, seq)?,
            Input::Finished(id, result) => self.on_finished(&mut out, id, result)?,
            Input::Tick { now_ms } => self.on_tick(&mut out, now_ms),
            Input::Stop => self.on_stop(&mut out),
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
        let verdict = decide(self.limits.base, &votes);
        let deadline_ms = self.now_ms.saturating_add(self.limits.ask_ms).min(LAST_MS);
        let to = self.step(i, Ev::Verdict(verdict, deadline_ms))?;
        let deadline = matches!(to, State::Asking { .. }).then(|| rfc3339(deadline_ms));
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
            // Too late: the next Tick refuses it (V2).
            let state = self.calls[i].state;
            return Err(Rejected::NotAccepted { call: id, state });
        }
        match answer {
            Answer::Allow => {
                self.step(i, Ev::Answer(Reply::Allow))?;
                self.record(out, i, None, None, None);
            }
            Answer::Deny => {
                self.step(i, Ev::Answer(Reply::Deny))?;
                self.record(out, i, None, Some("denied by you".into()), None);
            }
            Answer::Edit { args, claims } => {
                self.step(i, Ev::Answer(Reply::Edit))?;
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
        deadline: Option<String>,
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

/// The last millisecond of year 9999, the latest instant RFC 3339 can write.
const LAST_MS: u64 = 253_402_300_799_999;

/// Milliseconds since 1970 as RFC 3339 UTC with milliseconds, the format of
/// timestamps in the log.
pub fn rfc3339(ms: u64) -> String {
    let (days, rem) = (ms / 86_400_000, ms % 86_400_000);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1_000 % 60,
        rem % 1_000
    )
}

/// Milliseconds since 1970 of a log timestamp, `2026-12-03T10:15:02.123Z`.
/// `None` unless `ts` is exactly what [`rfc3339`] writes for that instant,
/// so no out-of-range field rolls over into the next day or month.
pub fn epoch_ms(ts: &str) -> Option<u64> {
    let b = ts.as_bytes();
    if !ts.is_ascii() || b.len() != 24 || &ts[4..5] != "-" || &ts[7..8] != "-" || &ts[10..11] != "T"
    {
        return None;
    }
    if &ts[13..14] != ":" || &ts[16..17] != ":" || &ts[19..20] != "." || &ts[23..] != "Z" {
        return None;
    }
    let n = |r: std::ops::Range<usize>| -> Option<u64> {
        let s = &ts[r];
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse().ok())?
    };
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    // Keeps the arithmetic below from underflowing; the round trip checks the rest.
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || y < 1970 {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y / 400, y % 400);
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = n(11..13)? * 3_600 + n(14..16)? * 60 + n(17..19)?;
    Some((days * 86_400 + secs) * 1_000 + n(20..23)?).filter(|&ms| rfc3339(ms) == ts)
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
        let limits = Limits {
            base: Decision::Allow,
            ask_ms: 0,
        };
        let mut t = Turn::new(ConversationId("c".into()), 1, limits, 0);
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

    #[test]
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(rfc3339(1_796_000_102_123), "2026-11-30T00:55:02.123Z");
        assert_eq!(rfc3339(super::LAST_MS), "9999-12-31T23:59:59.999Z");
    }

    #[test]
    fn epoch_ms_reads_known_instants() {
        assert_eq!(epoch_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(epoch_ms("2000-02-29T00:00:00.000Z"), Some(951_782_400_000));
        assert_eq!(
            epoch_ms("2024-02-29T23:59:59.999Z"),
            Some(1_709_251_199_999)
        );
        assert_eq!(
            epoch_ms("2026-11-30T00:55:02.123Z"),
            Some(1_796_000_102_123)
        );
        assert_eq!(epoch_ms("9999-12-31T23:59:59.999Z"), Some(super::LAST_MS));
    }

    /// A field out of its range is refused, not rolled over into the next
    /// minute, hour, day or month.
    #[test]
    fn epoch_ms_refuses_out_of_range_fields() {
        for ts in [
            "2026-02-31T99:99:99.999Z",
            "2026-02-29T00:00:00.000Z",
            "1900-02-29T00:00:00.000Z",
            "2026-04-31T00:00:00.000Z",
            "2026-00-10T00:00:00.000Z",
            "2026-13-10T00:00:00.000Z",
            "2026-01-00T00:00:00.000Z",
            "2026-01-32T00:00:00.000Z",
            "2026-01-01T24:00:00.000Z",
            "2026-01-01T00:60:00.000Z",
            "2026-01-01T00:00:60.000Z",
            "1969-12-31T23:59:59.999Z",
        ] {
            assert_eq!(epoch_ms(ts), None, "{ts}");
        }
    }

    #[test]
    fn epoch_ms_refuses_other_formats() {
        for ts in [
            "",
            "2026-11-30 00:55:02.123Z",
            "2026-11-30T00:55:02.123",
            "2026-11-30T00:55:02.123+00:00",
            "2026-11-30T00:55:02.12Z",
            "2026-11-30T00:55:02Z",
            "2026-11-30t00:55:02.123Z",
            "+026-11-30T00:55:02.123Z",
            "2026-1a-30T00:55:02.123Z",
            "2026-11-30T00:55:02.1 3Z",
            "2026é12-03T10:15:02.12Z",
        ] {
            assert_eq!(epoch_ms(ts), None, "{ts:?}");
        }
    }

    proptest::proptest! {
        /// Every instant RFC 3339 can write reads back as itself.
        #[test]
        fn epoch_ms_reads_what_rfc3339_writes(ms in 0..=super::LAST_MS) {
            proptest::prop_assert_eq!(epoch_ms(&rfc3339(ms)), Some(ms));
        }
    }
}
