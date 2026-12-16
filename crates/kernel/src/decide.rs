//! The decide path: votes, meet and the base decision (A1–A3, A6, I4).
//!
//! Mirrors `formal/lean/HarnessSafety.lean` in the architecture repo.

use types::{Decision, Vote};

/// The most restrictive of two decisions (I4).
pub fn meet(a: Decision, b: Decision) -> Decision {
    a.min(b)
}

/// What a vote counts as in the meet: a failed vote is deny (A2) and an
/// abstention is allow, the top, so it can't loosen anything (A3).
pub fn counts_as(vote: Vote) -> Decision {
    match vote {
        Vote::Deny | Vote::Failed => Decision::Deny,
        Vote::Ask => Decision::Ask,
        Vote::Allow | Vote::Abstain => Decision::Allow,
    }
}

/// The verdict on a call: the meet of the kernel's base decision with every
/// vote, the kernel policies' and the plugins' (A1, I4).
///
/// The base is always an operand, so the verdict is never above it, and with
/// no votes it is the base, not allow.
pub fn decide(base: Decision, votes: &[Vote]) -> Decision {
    votes
        .iter()
        .fold(base, |verdict, &vote| meet(verdict, counts_as(vote)))
}

/// Whether a call with this verdict runs: allow runs, ask runs only on a
/// human yes, deny never runs. So a human answer only matters on ask (A6).
///
/// Mirrors the Lean model for the tests and proofs; the harness gates calls
/// through the call state machine of [`Turn`](crate::Turn) instead.
pub fn admits(verdict: Decision, human_yes: bool) -> bool {
    match verdict {
        Decision::Allow => true,
        Decision::Ask => human_yes,
        Decision::Deny => false,
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    const DECISIONS: [Decision; 3] = [Decision::Deny, Decision::Ask, Decision::Allow];
    const VOTES: [Vote; 5] = [
        Vote::Deny,
        Vote::Ask,
        Vote::Allow,
        Vote::Abstain,
        Vote::Failed,
    ];
    /// The longest vote list the proofs try.
    const MAX_VOTES: usize = 4;

    fn any_decision() -> Decision {
        DECISIONS[kani::any_where(|i: &usize| *i < DECISIONS.len())]
    }

    fn any_vote() -> Vote {
        VOTES[kani::any_where(|i: &usize| *i < VOTES.len())]
    }

    fn any_votes() -> ([Vote; MAX_VOTES], usize) {
        let votes = core::array::from_fn(|_| any_vote());
        (votes, kani::any_where(|n: &usize| *n <= MAX_VOTES))
    }

    /// `meet` is the greatest lower bound of its operands.
    #[kani::proof]
    fn meet_is_the_greatest_lower_bound() {
        let (a, b, c) = (any_decision(), any_decision(), any_decision());
        let m = meet(a, b);
        assert!(m <= a && m <= b);
        assert!(m == a || m == b);
        if c <= a && c <= b {
            assert!(c <= m);
        }
    }

    /// A cast vote counts as itself, failed as deny and abstain as the top.
    #[kani::proof]
    fn how_each_vote_counts() {
        assert_eq!(counts_as(Vote::Deny), Decision::Deny);
        assert_eq!(counts_as(Vote::Ask), Decision::Ask);
        assert_eq!(counts_as(Vote::Allow), Decision::Allow);
        assert_eq!(counts_as(Vote::Failed), Decision::Deny);
        assert_eq!(counts_as(Vote::Abstain), Decision::Allow);
    }

    /// The verdict is the meet of the base and every vote: below each of
    /// them, and equal to one of them.
    #[kani::proof]
    #[kani::unwind(5)]
    fn the_verdict_is_the_meet_of_the_base_and_every_vote() {
        let base = any_decision();
        let (votes, n) = any_votes();
        let verdict = decide(base, &votes[..n]);
        assert!(verdict <= base);
        for vote in &votes[..n] {
            assert!(verdict <= counts_as(*vote));
        }
        assert!(verdict == base || votes[..n].iter().any(|v| counts_as(*v) == verdict));
    }

    /// Votes added after the kernel's own never raise the kernel's verdict.
    #[kani::proof]
    #[kani::unwind(5)]
    fn the_verdict_is_never_above_the_kernels() {
        let base = any_decision();
        let (votes, n) = any_votes();
        let kernel = kani::any_where(|k: &usize| *k <= n);
        let kernel_verdict = decide(base, &votes[..kernel]);
        let verdict = decide(base, &votes[..n]);
        assert!(verdict <= kernel_verdict);
    }

    /// Allow runs, ask runs only on a yes, deny never runs (A6).
    #[kani::proof]
    fn a_human_answer_only_matters_on_ask() {
        let yes: bool = kani::any();
        assert!(admits(Decision::Allow, yes));
        assert_eq!(admits(Decision::Ask, yes), yes);
        assert!(!admits(Decision::Deny, yes));
    }
}
