//! The call state machine, level 1 of `docs/15-validation-states.md`
//! (V1–V5).

use types::Decision;

/// The state of one tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The model emitted the call.
    Proposed,
    /// The tool's claims came back; a missing answer counts as touching
    /// everything (P1).
    Declared,
    /// Waiting for its turn: calls run one at a time, in model order.
    Scheduled,
    /// Policies are voting.
    Deciding,
    /// Waiting for your answer until the deadline (V2).
    Asking {
        deadline_ms: u64,
    },
    /// Approved; the Granted event is not durable yet.
    Granted,
    /// Running through the gateway.
    Enforcing,
    Done,
    /// Denied, answered no, or the ask expired.
    Refused,
    /// The enforcer caught a wrong declaration.
    Failed,
    /// The turn was stopped.
    Cancelled,
}

impl State {
    /// Done, Refused, Failed and Cancelled are final (V4).
    pub fn is_final(self) -> bool {
        matches!(
            self,
            State::Done | State::Refused | State::Failed | State::Cancelled
        )
    }
}

/// Your answer to a call in Asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnswerKind {
    Allow,
    Deny,
    /// Run it with other arguments: it is declared and decided again (V3).
    Edit,
}

/// What can happen to a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ev {
    Declare,
    Schedule,
    Decide,
    /// The meet of the votes, and the deadline if it is ask.
    Verdict(Decision, u64),
    Answer(AnswerKind),
    /// The time is now this.
    Tick(u64),
    /// The Granted event is durable.
    Durable,
    /// The gateway finished: `true` if it ran, `false` if the enforcer
    /// caught it.
    Finished(bool),
    Stop,
}

/// The next state, or `None` if the call does not accept `ev` in `state`.
pub(crate) fn next(state: State, ev: Ev) -> Option<State> {
    use State::*;
    Some(match (state, ev) {
        (s, Ev::Stop) if !s.is_final() => Cancelled,
        (Proposed, Ev::Declare) => Declared,
        (Declared, Ev::Schedule) => Scheduled,
        (Scheduled, Ev::Decide) => Deciding,
        (Deciding, Ev::Verdict(Decision::Deny, _)) => Refused,
        (Deciding, Ev::Verdict(Decision::Ask, deadline_ms)) => Asking { deadline_ms },
        (Deciding, Ev::Verdict(Decision::Allow, _)) => Granted,
        (Asking { .. }, Ev::Answer(AnswerKind::Allow)) => Granted,
        (Asking { .. }, Ev::Answer(AnswerKind::Deny)) => Refused,
        (Asking { .. }, Ev::Answer(AnswerKind::Edit)) => Declared,
        (Asking { deadline_ms }, Ev::Tick(now)) if now >= deadline_ms => Refused,
        (Asking { deadline_ms }, Ev::Tick(_)) => Asking { deadline_ms },
        (Granted, Ev::Durable) => Enforcing,
        (Enforcing, Ev::Finished(true)) => Done,
        (Enforcing, Ev::Finished(false)) => Failed,
        _ => return None,
    })
}

#[cfg(kani)]
pub(crate) mod proofs {
    use super::*;

    fn any_decision() -> Decision {
        match kani::any::<u8>() % 3 {
            0 => Decision::Deny,
            1 => Decision::Ask,
            _ => Decision::Allow,
        }
    }

    pub(crate) fn any_state() -> State {
        use State::*;
        match kani::any::<u8>() % 11 {
            0 => Proposed,
            1 => Declared,
            2 => Scheduled,
            3 => Deciding,
            4 => Asking {
                deadline_ms: kani::any(),
            },
            5 => Granted,
            6 => Enforcing,
            7 => Done,
            8 => Refused,
            9 => Failed,
            _ => Cancelled,
        }
    }

    fn any_answer() -> AnswerKind {
        match kani::any::<u8>() % 3 {
            0 => AnswerKind::Allow,
            1 => AnswerKind::Deny,
            _ => AnswerKind::Edit,
        }
    }

    pub(crate) fn any_ev() -> Ev {
        match kani::any::<u8>() % 9 {
            0 => Ev::Declare,
            1 => Ev::Schedule,
            2 => Ev::Decide,
            3 => Ev::Verdict(any_decision(), kani::any()),
            4 => Ev::Answer(any_answer()),
            5 => Ev::Tick(kani::any()),
            6 => Ev::Durable,
            7 => Ev::Finished(kani::any()),
            _ => Ev::Stop,
        }
    }

    /// V1: only Asking accepts an answer.
    #[kani::proof]
    fn only_asking_accepts_an_answer() {
        let s = any_state();
        if next(s, Ev::Answer(any_answer())).is_some() {
            assert!(matches!(s, State::Asking { .. }));
        }
    }

    /// V2: time never grants, and an ask past its deadline is refused.
    #[kani::proof]
    fn expiry_never_grants() {
        let s = any_state();
        let now = kani::any();
        let t = next(s, Ev::Tick(now));
        assert!(t != Some(State::Granted));
        if let State::Asking { deadline_ms } = s {
            if now >= deadline_ms {
                assert_eq!(t, Some(State::Refused));
            }
        }
    }

    /// V4: a final state accepts nothing.
    #[kani::proof]
    fn final_states_are_absorbing() {
        let s = any_state();
        if s.is_final() {
            assert_eq!(next(s, any_ev()), None);
        }
    }

    /// A call is granted only by an allow verdict or your allow.
    #[kani::proof]
    fn only_an_allow_grants() {
        let (s, ev) = (any_state(), any_ev());
        if next(s, ev) == Some(State::Granted) {
            assert!(matches!(
                (s, ev),
                (State::Deciding, Ev::Verdict(Decision::Allow, _))
                    | (State::Asking { .. }, Ev::Answer(AnswerKind::Allow))
            ));
        }
    }

    /// V5: stop reaches every state that is not final.
    #[kani::proof]
    fn stop_cancels_every_state_that_is_not_final() {
        let s = any_state();
        if !s.is_final() {
            assert_eq!(next(s, Ev::Stop), Some(State::Cancelled));
        }
    }
}
