//! The candidate state machine, level 2 of `docs/15-validation-states.md`
//! (V1–V6). A candidate is a change to the agent that goes to the gate.

use types::CandState;

/// What can happen to a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandStep {
    /// It is handed to the gate.
    Submit,
    /// The kernel takes it up, and builds it.
    Build,
    /// The check that it is at passed: the build, what was built, your
    /// validators, the gate, or the test window once it is live.
    Pass,
    /// That check failed.
    Fail,
    /// The gate passed it, and it needs your review.
    Ask,
    /// Your answers to that review.
    Allow,
    Deny,
    /// Change it first: it is a draft again, and is decided again (V3).
    Edit,
    /// The time for your answer is over (V2).
    Expire,
    /// The gate window is spent.
    Defer,
    /// A new gate window is open.
    Resume,
    /// `main` moved under it.
    Supersede,
    /// It starts at `main` again.
    Rebase,
    /// It landed, and waits for the next turn to begin.
    Wait,
    /// A turn begins with it.
    Run,
    /// It no longer works with what a new eft ships.
    Unbind,
    /// You stop it.
    Stop,
}

/// The next state, or `None` if a candidate in `state` does not take
/// `step`.
pub fn cand_next(state: CandState, step: CandStep) -> Option<CandState> {
    use CandState::*;
    use CandStep as S;
    Some(match (state, step) {
        // A stop ends whatever is not final (V5). What is on `main` is
        // rolled back; what is not was never accepted.
        (Accepted | Pending | Live, S::Stop) => RolledBack,
        (s, S::Stop) if !s.is_final() => Cancelled,
        (Draft, S::Submit) => Submitted,
        (Submitted, S::Build) => Building,
        (Building, S::Pass) => Mechanical,
        (Mechanical, S::Pass) => Validating,
        (Validating, S::Pass) => Gating,
        (Gating, S::Pass) => Accepted,
        (Building | Mechanical | Validating | Gating, S::Fail) => Rejected,
        (Gating, S::Ask) => Asking,
        (Gating, S::Defer) => Deferred,
        (Deferred, S::Resume) => Gating,
        (Asking, S::Allow) => Accepted,
        (Asking, S::Deny | S::Expire) => Rejected,
        (Asking, S::Edit) => Draft,
        // Until it is accepted, and again while it waits for a rebase.
        (
            Submitted | Building | Mechanical | Validating | Gating | Asking | Deferred
            | Superseded,
            S::Supersede,
        ) => Superseded,
        (Superseded, S::Rebase) => Building,
        (Accepted, S::Wait) => Pending,
        (Pending, S::Run) => Live,
        // The verdict of the test window.
        (Live, S::Pass) => Kept,
        (Live, S::Fail) => RolledBack,
        (Pending | Live, S::Unbind) => Unbound,
        _ => return None,
    })
}

/// Whether the search is told why a candidate failed the check of
/// `state`. Before the gate it is, in full: those checks read only what
/// the search may see. At the gate it learns one bit (V6, T3).
pub fn tells_why(state: CandState) -> bool {
    use CandState::*;
    matches!(state, Building | Mechanical | Validating)
}

#[cfg(kani)]
mod proofs {
    use super::*;

    fn any_state() -> CandState {
        use CandState::*;
        match kani::any::<u8>() % 17 {
            0 => Draft,
            1 => Submitted,
            2 => Building,
            3 => Mechanical,
            4 => Validating,
            5 => Gating,
            6 => Asking,
            7 => Accepted,
            8 => Pending,
            9 => Live,
            10 => Kept,
            11 => RolledBack,
            12 => Rejected,
            13 => Superseded,
            14 => Unbound,
            15 => Deferred,
            _ => Cancelled,
        }
    }

    fn any_step() -> CandStep {
        use CandStep::*;
        match kani::any::<u8>() % 17 {
            0 => Submit,
            1 => Build,
            2 => Pass,
            3 => Fail,
            4 => Ask,
            5 => Allow,
            6 => Deny,
            7 => Edit,
            8 => Expire,
            9 => Defer,
            10 => Resume,
            11 => Supersede,
            12 => Rebase,
            13 => Wait,
            14 => Run,
            15 => Unbind,
            _ => Stop,
        }
    }

    /// V1: only Asking takes an answer.
    #[kani::proof]
    fn only_asking_takes_an_answer() {
        let (s, step) = (any_state(), any_step());
        let answer = matches!(step, CandStep::Allow | CandStep::Deny | CandStep::Edit);
        if answer && cand_next(s, step).is_some() {
            assert_eq!(s, CandState::Asking);
        }
    }

    /// V2: time never accepts, and an ask that expires is rejected.
    #[kani::proof]
    fn expiry_never_accepts() {
        let s = any_state();
        let t = cand_next(s, CandStep::Expire);
        assert!(t != Some(CandState::Accepted));
        if s == CandState::Asking {
            assert_eq!(t, Some(CandState::Rejected));
        }
    }

    /// V4: a final state takes nothing.
    #[kani::proof]
    fn final_states_are_absorbing() {
        let s = any_state();
        if s.is_final() {
            assert_eq!(cand_next(s, any_step()), None);
        }
    }

    /// V5: a stop ends every state that is not final.
    #[kani::proof]
    fn stop_ends_every_state_that_is_not_final() {
        let s = any_state();
        if !s.is_final() {
            let t = cand_next(s, CandStep::Stop);
            assert!(t.is_some_and(CandState::is_final));
        }
    }

    /// A candidate is accepted only by a pass at the gate or your yes.
    #[kani::proof]
    fn only_the_gate_or_you_accept() {
        let (s, step) = (any_state(), any_step());
        if cand_next(s, step) == Some(CandState::Accepted) {
            assert!(matches!(
                (s, step),
                (CandState::Gating, CandStep::Pass) | (CandState::Asking, CandStep::Allow)
            ));
        }
    }

    /// V6: a check that rejects tells why before the gate, and only
    /// there.
    #[kani::proof]
    fn only_a_check_before_the_gate_tells_why() {
        let s = any_state();
        let rejects = cand_next(s, CandStep::Fail) == Some(CandState::Rejected);
        assert_eq!(tells_why(s), rejects && s != CandState::Gating);
    }
}
