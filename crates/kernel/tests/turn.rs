//! The call state machine driven through `Turn::on` by a simulated loop that
//! answers its actions in random order (V1–V5, L2).

use std::collections::{HashMap, HashSet};

use kernel::{
    Action, Answer, GateSettings, Grant, Proposal, Rejected, State, ToolOutput, Turn, TurnInput,
};
use proptest::prelude::*;
use types::{
    Allow, BlobRef, Body, CallId, CallState, Claims, ConversationId, Decision, Digest, Retention,
    Risk, Vote,
};

fn blob(n: u64) -> BlobRef {
    BlobRef {
        blob: Digest(format!("sha256:{n:064x}")),
        size: n,
    }
}

fn claims() -> Claims {
    Claims {
        reads: vec!["file:/w/a".into()],
        writes: vec![],
        risk: Risk::ReadOnly,
    }
}

/// The claims of an edit: not the ones first declared.
fn edited() -> Claims {
    Claims {
        reads: vec!["file:/w/b".into()],
        writes: vec!["file:/w/b".into()],
        risk: Risk::Reversible,
    }
}

/// 2026-11-30, so deadlines are logged in the right year.
const START: u64 = 1_796_000_000_000;

fn id(i: usize) -> CallId {
    CallId(format!("c{i}"))
}

fn proposal(i: usize, declared: bool) -> Proposal {
    Proposal {
        call: id(i),
        tool: "read".into(),
        args: blob(i as u64),
        claims: declared.then(claims),
    }
}

fn output() -> ToolOutput {
    ToolOutput {
        output: blob(99),
        retention: Retention::Refetchable,
    }
}

fn final_event(body: &Body) -> bool {
    match body {
        Body::CallResult(_) => true,
        Body::CallState(s) => matches!(
            s.state,
            CallState::Refused | CallState::Failed | CallState::Cancelled
        ),
        _ => false,
    }
}

fn is_state(body: &Body, state: CallState) -> bool {
    matches!(body, Body::CallState(s) if s.state == state)
}

/// The loop around the kernel: it appends, confirms, collects votes, asks
/// you and runs calls, and checks L2 and V2 as it goes.
struct Loop {
    turn: Turn,
    /// What you allow without asking.
    allow: Allow,
    calls: usize,
    now: u64,
    ask_ms: u64,
    /// Every appended event, in order.
    log: Vec<(CallId, Body)>,
    /// How many of them are durable.
    durable: usize,
    voting: Vec<CallId>,
    asking: Vec<CallId>,
    running: Vec<CallId>,
    /// Calls sent `Run` whose `Finished` the gateway still owes.
    owed: HashSet<CallId>,
    /// Every grant the kernel made, kept after its call ends.
    grants: Vec<Grant>,
    deadline: HashMap<CallId, u64>,
}

impl Loop {
    fn new(base: Decision, ask_ms: u64, proposals: Vec<Proposal>) -> Loop {
        Loop::starting_at(0, base, ask_ms, proposals)
    }

    /// The turn that the event at `start` began.
    fn starting_at(start: u64, base: Decision, ask_ms: u64, proposals: Vec<Proposal>) -> Loop {
        Loop::allowing(start, Allow::Ask, base, ask_ms, proposals)
    }

    /// The turn that the event at `start` began, in workspace `/w`, where
    /// you allow `allow`.
    fn allowing(
        start: u64,
        allow: Allow,
        base: Decision,
        ask_ms: u64,
        proposals: Vec<Proposal>,
    ) -> Loop {
        let conversation = ConversationId("conv".into());
        let mut turn = Turn::new(conversation, start, GateSettings { base, ask_ms }, START);
        turn.allow(allow, "/w");
        let mut l = Loop {
            turn,
            allow,
            calls: proposals.len(),
            now: START,
            ask_ms,
            log: Vec::new(),
            durable: 0,
            voting: Vec::new(),
            asking: Vec::new(),
            running: Vec::new(),
            owed: HashSet::new(),
            grants: Vec::new(),
            deadline: HashMap::new(),
        };
        l.feed(TurnInput::Propose(proposals)).unwrap();
        l
    }

    fn state(&self, call: &CallId) -> State {
        self.turn.state(call).unwrap()
    }

    fn feed(&mut self, input: TurnInput) -> Result<(), Rejected> {
        let finished = match &input {
            TurnInput::Finished(c, _) => Some(c.clone()),
            _ => None,
        };
        let actions = self.turn.on(input)?;
        if let Some(c) = finished {
            assert!(
                self.owed.remove(&c),
                "Finished accepted for {c:?}, which isn't running"
            );
        }
        // Calls run one at a time, in model order: a call is in progress
        // only when every earlier call is final.
        for j in 0..self.calls {
            if matches!(
                self.state(&id(j)),
                State::Deciding | State::Asking { .. } | State::Granted | State::Enforcing
            ) {
                assert!(
                    (0..j).all(|i| self.state(&id(i)).is_final()),
                    "{j} runs early"
                );
            }
        }
        for a in actions {
            match a {
                Action::Append { call, body } => self.log.push((call, body)),
                Action::CollectVotes(c) => self.voting.push(c),
                Action::AskUser(c) => {
                    self.deadline.insert(c.clone(), self.now + self.ask_ms);
                    self.asking.push(c);
                }
                Action::Run(g) => {
                    let granted = self
                        .log
                        .iter()
                        .rposition(|(c, b)| c == g.call() && is_state(b, CallState::Granted));
                    assert!(
                        granted.is_some_and(|k| k < self.durable),
                        "Run before its Granted event is durable"
                    );
                    let declared = self.log.iter().rev().find_map(|(c, b)| match b {
                        Body::CallDeclared(d) if c == g.call() => Some(&d.claims),
                        _ => None,
                    });
                    assert_eq!(Some(g.claims()), declared, "granted other claims");
                    self.owed.insert(g.call().clone());
                    self.running.push(g.call().clone());
                    self.grants.push(g);
                }
            }
        }
        // A grant never acts after its call's final event.
        for g in &self.grants {
            if self.turn.live(g) {
                let ended = self
                    .log
                    .iter()
                    .any(|(c, b)| c == g.call() && final_event(b));
                assert!(!ended, "a grant acts after its call ended");
            }
        }
        Ok(())
    }

    /// The first call in `queue` that is still in a state `ok` accepts.
    fn take(queue: &mut Vec<CallId>, turn: &Turn, ok: fn(State) -> bool) -> Option<CallId> {
        queue.retain(|c| ok(turn.state(c).unwrap()));
        (!queue.is_empty()).then(|| queue.remove(0))
    }

    fn answer(&mut self, call: CallId, a: Ans) -> Result<(), Rejected> {
        let was_asking = matches!(self.state(&call), State::Asking { .. });
        let input = match a {
            Ans::Allow => Answer::Allow,
            Ans::Deny => Answer::Deny,
            Ans::Edit(declared) => Answer::Edit {
                args: blob(7),
                claims: declared.then(edited),
            },
        };
        let before = self.log.len();
        let r = self.feed(TurnInput::Answered(call.clone(), input));
        if was_asking && self.state(&call) == State::Granted {
            assert!(
                self.now < self.deadline[&call],
                "granted after its deadline"
            );
        }
        if r.is_ok() && matches!(a, Ans::Edit(_)) {
            // V3: declared and decided again.
            let kinds: Vec<&str> = self.log[before..].iter().map(|(_, b)| b.kind()).collect();
            assert_eq!(kinds[0], "call.declared");
            let Body::CallDeclared(d) = &self.log[before].1 else {
                unreachable!()
            };
            let want = if matches!(a, Ans::Edit(true)) {
                edited()
            } else {
                kernel::undeclared()
            };
            assert_eq!((&d.args, &d.claims), (&blob(7), &want));
            assert!(is_state(&self.log[before + 1].1, CallState::Scheduled));
            assert!(is_state(&self.log[before + 2].1, CallState::Deciding));
        }
        r
    }

    fn play(&mut self, m: Move) {
        match m {
            Move::Confirm => {
                if self.durable < self.log.len() {
                    self.durable += 1;
                    self.feed(TurnInput::Durable(self.durable as u64)).unwrap();
                }
            }
            Move::Vote(votes) => {
                if let Some(c) = Self::take(&mut self.voting, &self.turn, |s| s == State::Deciding)
                {
                    self.feed(TurnInput::Voted(c, votes)).unwrap();
                }
            }
            Move::Answer(a) => {
                let asking = |s| matches!(s, State::Asking { .. });
                if let Some(c) = Self::take(&mut self.asking, &self.turn, asking) {
                    if self.now < self.deadline[&c] {
                        self.answer(c, a).unwrap();
                    } else {
                        let r = self.answer(c.clone(), a);
                        assert_eq!(r, Err(Rejected::Expired(c)), "answered past the deadline");
                    }
                }
            }
            Move::Finish(ok) => {
                if let Some(c) =
                    Self::take(&mut self.running, &self.turn, |s| s == State::Enforcing)
                {
                    let r = if ok {
                        Ok(output())
                    } else {
                        Err("stale write".into())
                    };
                    self.feed(TurnInput::Finished(c, r)).unwrap();
                }
            }
            Move::Tick(dt) => {
                self.now += dt;
                self.feed(TurnInput::Tick { now_ms: self.now }).unwrap();
            }
            Move::Stray(k, stray) => self.stray(id(k % self.calls), stray),
        }
    }

    /// An input sent to any call at any time: accepted exactly when the
    /// call's state allows it, and otherwise refused with nothing changed.
    fn stray(&mut self, call: CallId, stray: Stray) {
        let before = (self.state(&call), self.log.len());
        let (r, accepts) = match stray {
            Stray::Answer(a) => (
                self.answer(call.clone(), a),
                matches!(before.0, State::Asking { .. }) && self.now < self.deadline[&call],
            ),
            Stray::Vote => (
                self.feed(TurnInput::Voted(call.clone(), vec![])),
                before.0 == State::Deciding,
            ),
            Stray::Finish(ok) => {
                let r = if ok {
                    Ok(output())
                } else {
                    Err("stale write".into())
                };
                let accepts = self.owed.contains(&call);
                (self.feed(TurnInput::Finished(call.clone(), r)), accepts)
            }
        };
        assert_eq!(r.is_ok(), accepts, "{stray:?} in {:?}", before.0);
        if r.is_err() {
            assert_eq!((self.state(&call), self.log.len()), before);
        }
    }

    /// Stops the turn, confirms every append, and checks that each call
    /// reached exactly one final state, logged last (V4, V5).
    fn finish(mut self) {
        self.feed(TurnInput::Stop).unwrap();
        while self.durable < self.log.len() {
            self.durable += 1;
            self.feed(TurnInput::Durable(self.durable as u64)).unwrap();
        }
        assert_eq!(
            self.turn.on(TurnInput::Durable(self.durable as u64 + 1)),
            Err(Rejected::NothingToConfirm)
        );
        assert_eq!(
            self.turn
                .on(TurnInput::Propose(vec![proposal(self.calls, true)])),
            Err(Rejected::Stopped)
        );
        for i in 0..self.calls {
            let c = id(i);
            assert!(self.state(&c).is_final(), "{c:?} is {:?}", self.state(&c));
            let events: Vec<&Body> = self
                .log
                .iter()
                .filter(|(x, _)| x == &c)
                .map(|(_, b)| b)
                .collect();
            assert_eq!(events.iter().filter(|b| final_event(b)).count(), 1, "{c:?}");
            assert!(final_event(events.last().unwrap()));
            // A deny is never granted. What you allow answers only an
            // ask, and only one that it covers; then it says so.
            for (k, b) in events.iter().enumerate() {
                let Body::CallState(s) = b else { continue };
                if s.state != CallState::Granted {
                    continue;
                }
                let asked = k > 0 && is_state(events[k - 1], CallState::Asking);
                let verdict = events[..=k].iter().rev().find_map(|b| match b {
                    Body::CallState(s) => s.verdict,
                    _ => None,
                });
                assert_ne!(verdict, Some(Decision::Deny), "{c:?} granted on a deny");
                if s.verdict == Some(Decision::Ask) {
                    assert!(!asked);
                    let claims = events.iter().rev().find_map(|b| match b {
                        Body::CallDeclared(d) => Some(&d.claims),
                        _ => None,
                    });
                    assert!(kernel::covers(self.allow, claims.unwrap(), "/w"), "{c:?}");
                    let why = format!("you allow {}", self.allow.name());
                    assert_eq!(s.reason.as_deref(), Some(why.as_str()));
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Ans {
    Allow,
    Deny,
    Edit(bool),
}

#[derive(Clone, Copy, Debug)]
enum Stray {
    Answer(Ans),
    Vote,
    Finish(bool),
}

#[derive(Clone, Debug)]
enum Move {
    Confirm,
    Vote(Vec<Vote>),
    Answer(Ans),
    Finish(bool),
    Tick(u64),
    Stray(usize, Stray),
}

fn decision() -> impl Strategy<Value = Decision> {
    prop_oneof![
        Just(Decision::Deny),
        Just(Decision::Ask),
        Just(Decision::Allow)
    ]
}

fn vote() -> impl Strategy<Value = Vote> {
    prop_oneof![
        1 => Just(Vote::Deny),
        2 => Just(Vote::Ask),
        4 => Just(Vote::Allow),
        2 => Just(Vote::Abstain),
        1 => Just(Vote::Failed),
    ]
}

fn ans() -> impl Strategy<Value = Ans> {
    prop_oneof![
        Just(Ans::Allow),
        Just(Ans::Deny),
        any::<bool>().prop_map(Ans::Edit)
    ]
}

fn mv() -> impl Strategy<Value = Move> {
    prop_oneof![
        6 => Just(Move::Confirm),
        3 => prop::collection::vec(vote(), 0..3).prop_map(Move::Vote),
        3 => ans().prop_map(Move::Answer),
        2 => any::<bool>().prop_map(Move::Finish),
        2 => (0..40u64).prop_map(Move::Tick),
        2 => (0..5usize, prop_oneof![
            ans().prop_map(Stray::Answer),
            Just(Stray::Vote),
            any::<bool>().prop_map(Stray::Finish),
        ])
            .prop_map(|(k, s)| Move::Stray(k, s)),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// Whatever the loop does and whenever: every call reaches exactly one
    /// final state (V4); only Asking accepts an answer (V1); no call is
    /// granted after its deadline (V2); an edit is decided again (V3); stop
    /// reaches every call (V5); and no call runs before its Granted event is
    /// durable (L2).
    #[test]
    fn the_call_machine_keeps_its_rules(
        allow in prop_oneof![Just(Allow::Ask), Just(Allow::Edits), Just(Allow::All)],
        base in decision(),
        ask_ms in 0..60u64,
        declared in prop::collection::vec(any::<bool>(), 1..5),
        moves in prop::collection::vec(mv(), 0..120),
        stop_at in prop::option::of(0..120usize),
    ) {
        let proposals = declared.iter().enumerate().map(|(i, &d)| proposal(i, d)).collect();
        let mut l = Loop::allowing(0, allow, base, ask_ms, proposals);
        for (k, m) in moves.into_iter().enumerate() {
            if stop_at == Some(k) {
                l.feed(TurnInput::Stop).unwrap();
            }
            l.play(m);
        }
        l.finish();
    }
}

fn run(l: &mut Loop, input: TurnInput) -> Vec<Action> {
    l.turn.on(input).unwrap()
}

/// An allowed call runs only after its Granted event is confirmed.
#[test]
fn run_waits_for_the_granted_event_to_be_durable() {
    let mut l = Loop::new(Decision::Allow, 10, vec![proposal(0, true)]);
    // proposed, declared, scheduled, deciding
    assert_eq!(l.log.len(), 4);
    l.feed(TurnInput::Voted(id(0), vec![Vote::Allow])).unwrap();
    assert_eq!(l.state(&id(0)), State::Granted);
    for seq in 1..=4 {
        assert!(run(&mut l, TurnInput::Durable(seq)).is_empty());
    }
    let actions = run(&mut l, TurnInput::Durable(5));
    assert!(matches!(actions.last(), Some(Action::Run(g)) if g.call() == &id(0)));
    assert_eq!(l.state(&id(0)), State::Enforcing);
}

/// An ask that is not answered in time is refused, and a late answer is
/// rejected.
#[test]
fn an_expired_ask_is_refused() {
    let mut l = Loop::new(
        Decision::Ask,
        10,
        vec![proposal(0, true), proposal(1, true)],
    );
    l.feed(TurnInput::Voted(id(0), vec![])).unwrap();
    assert_eq!(
        l.state(&id(0)),
        State::Asking {
            deadline_ms: START + 10
        }
    );
    let deadline = l.log.iter().find_map(|(_, b)| match b {
        Body::CallState(s) => s.deadline,
        _ => None,
    });
    assert_eq!(
        deadline.map(|d| d.to_string()).as_deref(),
        Some("2026-11-30T00:53:20.010Z")
    );
    l.feed(TurnInput::Tick { now_ms: START + 9 }).unwrap();
    assert!(matches!(l.state(&id(0)), State::Asking { .. }));
    l.feed(TurnInput::Tick { now_ms: START + 10 }).unwrap();
    assert_eq!(l.state(&id(0)), State::Refused);
    assert!(matches!(
        l.turn.on(TurnInput::Answered(id(0), Answer::Allow)),
        Err(Rejected::NotAccepted {
            state: State::Refused,
            ..
        })
    ));
    // The next call starts deciding.
    assert_eq!(l.state(&id(1)), State::Deciding);
}

/// What you allow answers an ask that it covers at once: one Granted
/// event, with the verdict ask and why, and no ask. A deny stays a deny.
#[test]
fn what_you_allow_answers_the_asks_it_covers_and_no_deny() {
    let granted = |allow, declared, votes: Vec<Vote>| {
        let mut l = Loop::allowing(0, allow, Decision::Allow, 10, vec![proposal(0, declared)]);
        let actions = run(&mut l, TurnInput::Voted(id(0), votes));
        assert!(!actions.iter().any(|a| matches!(a, Action::AskUser(_))));
        let state = l.state(&id(0));
        let last = actions.iter().rev().find_map(|a| match a {
            Action::Append {
                body: Body::CallState(s),
                ..
            } => Some(s.clone()),
            _ => None,
        });
        (state, last.unwrap())
    };
    // `file:/w/a` is inside `/w`: edits covers it, and so does all.
    for allow in [Allow::Edits, Allow::All] {
        let (state, s) = granted(allow, true, vec![Vote::Ask]);
        assert_eq!(state, State::Granted);
        assert_eq!(s.state, CallState::Granted);
        assert_eq!(s.verdict, Some(Decision::Ask));
        assert_eq!(s.reason, Some(format!("you allow {}", allow.name())));
        assert_eq!(s.deadline, None);
        // A deny stays a deny.
        let (state, s) = granted(allow, true, vec![Vote::Ask, Vote::Deny]);
        assert_eq!((state, s.verdict), (State::Refused, Some(Decision::Deny)));
    }
    // A call that declared nothing touches everything: only all covers it.
    let (state, _) = granted(Allow::All, false, vec![Vote::Ask]);
    assert_eq!(state, State::Granted);
    let mut l = Loop::allowing(
        0,
        Allow::Edits,
        Decision::Allow,
        10,
        vec![proposal(0, false)],
    );
    let actions = run(&mut l, TurnInput::Voted(id(0), vec![Vote::Ask]));
    assert!(matches!(actions.last(), Some(Action::AskUser(_))));
    // Ask is what there was before: every ask waits for you.
    let mut l = Loop::allowing(0, Allow::Ask, Decision::Allow, 10, vec![proposal(0, true)]);
    let actions = run(&mut l, TurnInput::Voted(id(0), vec![Vote::Ask]));
    assert!(matches!(actions.last(), Some(Action::AskUser(_))));
}

/// A missing declaration is logged as touching everything (P1).
#[test]
fn a_missing_declaration_is_logged_as_touching_everything() {
    let l = Loop::new(Decision::Allow, 10, vec![proposal(0, false)]);
    let declared = l.log.iter().find_map(|(_, b)| match b {
        Body::CallDeclared(d) => Some(d.claims.clone()),
        _ => None,
    });
    assert_eq!(declared, Some(kernel::undeclared()));
}

/// Stop ends the turn: no new calls, and no `Finished` for a call that
/// never ran.
#[test]
fn stop_ends_the_turn() {
    let mut l = Loop::new(
        Decision::Allow,
        10,
        vec![proposal(0, true), proposal(1, true)],
    );
    l.feed(TurnInput::Stop).unwrap();
    assert_eq!(
        l.turn.on(TurnInput::Propose(vec![proposal(2, true)])),
        Err(Rejected::Stopped)
    );
    assert!(matches!(
        l.turn.on(TurnInput::Finished(id(1), Ok(output()))),
        Err(Rejected::NotAccepted {
            state: State::Cancelled,
            ..
        })
    ));
}

/// An ask with no time to answer can't be granted, even before a Tick
/// refuses it (V2).
#[test]
fn an_answer_at_the_deadline_is_too_late() {
    let mut l = Loop::new(Decision::Ask, 0, vec![proposal(0, true)]);
    l.feed(TurnInput::Voted(id(0), vec![])).unwrap();
    assert_eq!(
        l.turn.on(TurnInput::Answered(id(0), Answer::Allow)),
        Err(Rejected::Expired(id(0)))
    );
}

/// Confirmations carry increasing seqs.
#[test]
fn a_stale_seq_is_rejected() {
    let mut l = Loop::new(Decision::Allow, 10, vec![proposal(0, true)]);
    run(&mut l, TurnInput::Durable(5));
    assert_eq!(l.turn.on(TurnInput::Durable(5)), Err(Rejected::StaleSeq(5)));
}

/// The run of `call`'s grant: vote allow and confirm every append.
fn grant(l: &mut Loop, call: usize) -> Grant {
    l.feed(TurnInput::Voted(id(call), vec![Vote::Allow]))
        .unwrap();
    while l.durable < l.log.len() {
        l.durable += 1;
        l.feed(TurnInput::Durable(l.durable as u64)).unwrap();
    }
    let g = l.grants.pop().unwrap();
    assert_eq!(g.call(), &id(call));
    g
}

/// An effect outside the claims, or after the call ended, is refused, even
/// while another call runs.
#[test]
fn a_grant_covers_its_call_its_claims_and_only_while_it_runs() {
    let mut l = Loop::new(
        Decision::Allow,
        10,
        vec![proposal(0, true), proposal(1, true)],
    );
    let g = grant(&mut l, 0);
    assert!(l.turn.live(&g));
    assert!(g.allows_read("file:/w/a"));
    assert!(!g.allows_read("file:/w/b"), "outside the claims");
    assert!(
        !g.allows_write("file:/w/a"),
        "a read claim doesn't cover a write"
    );
    l.feed(TurnInput::Finished(id(0), Ok(output()))).unwrap();
    assert!(!l.turn.live(&g), "after the call ended");

    let g1 = grant(&mut l, 1);
    assert!(l.turn.live(&g1));
    assert!(!l.turn.live(&g), "an ended call's grant while another runs");
    l.feed(TurnInput::Stop).unwrap();
    assert!(!l.turn.live(&g1), "after the call was stopped");
}

/// A grant works only in the turn that made it, even for a call with the
/// same id.
#[test]
fn a_grant_from_another_turn_is_refused() {
    let mut earlier = Loop::starting_at(3, Decision::Allow, 10, vec![proposal(0, true)]);
    let mut now = Loop::starting_at(9, Decision::Allow, 10, vec![proposal(0, true)]);
    let old = grant(&mut earlier, 0);
    let g = grant(&mut now, 0);
    assert!(now.turn.live(&g));
    assert!(!now.turn.live(&old));
}

/// A call that declared nothing may touch nothing: its grant covers no key.
#[test]
fn an_undeclared_call_gets_a_grant_that_covers_nothing() {
    let mut l = Loop::new(Decision::Allow, 10, vec![proposal(0, false)]);
    let g = grant(&mut l, 0);
    for key in ["*", "workspace:*", "file:/a", "dir:/", "host:example.com"] {
        assert!(!g.allows_read(key) && !g.allows_write(key), "{key}");
    }
}
