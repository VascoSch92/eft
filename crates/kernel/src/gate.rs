//! The gate of training (docs/11): whether a candidate lands. It is one
//! decision of three parts, as `gate` in
//! `formal/lean/HarnessTrainingGeneral.lean`: the candidate changes
//! nothing frozen (T1), the gate window has an accept left (T4), and your
//! rule holds on what was measured there.
//!
//! The search learns one bit of it, accept or reject (T3). The rule is
//! yours. The cap is the kernel's, since a rule alone bounds nothing: one
//! that asks for no gain accepts every candidate.

use types::Commit;

/// One conversation of the gate window, measured once: whether it passes
/// with `main`, and whether it passes with the candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measured {
    pub before: bool,
    pub after: bool,
}

/// Whether a conversation with these checks passes by `outcomes`, the
/// checks that the recipe names: each of them that is there holds. `None`
/// if none is there: the conversation is not scored.
pub fn passes(checks: &[(&str, bool)], outcomes: &[String]) -> Option<bool> {
    let named = |check: &&(&str, bool)| outcomes.iter().any(|o| o == check.0);
    let mut named = checks.iter().filter(named).peekable();
    named.peek()?;
    Some(named.all(|check| check.1))
}

/// Whether the candidate fixed a conversation, by every measurement of
/// it: it fails with `main` and passes with the candidate. A fix that one
/// measurement does not have is none (T6).
pub fn fixed(measured: &[Measured]) -> bool {
    !measured.is_empty() && measured.iter().all(|m| !m.before && m.after)
}

/// Whether the candidate broke a conversation: in one measurement of it,
/// it passes with `main` and fails with the candidate.
pub fn broken(measured: &[Measured]) -> bool {
    measured.iter().any(|m| m.before && !m.after)
}

/// Your rule for a candidate (T4), in conversations of the gate window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    /// How many more it must fix than it breaks.
    pub net_gain: u32,
    /// How many it may break.
    pub regressions: u32,
}

impl Rule {
    /// Whether the rule holds of a candidate that fixed `fixed`
    /// conversations and broke `broken`.
    pub fn holds(&self, fixed: u32, broken: u32) -> bool {
        let net = i64::from(fixed) - i64::from(broken);
        broken <= self.regressions && net >= i64::from(self.net_gain)
    }
}

/// What a gate window has spent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spent {
    /// The candidates that it accepted.
    pub accepts: u32,
    /// The candidates that were measured on it.
    pub queries: u32,
}

/// What a gate window may spend (T4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowBudget {
    pub cap: u32,
    pub queries: u32,
}

impl WindowBudget {
    /// Whether a window that spent `spent` has an accept left, and a
    /// query. One that has not is spent: it is asked nothing more.
    pub fn left(&self, spent: Spent) -> bool {
        spent.accepts < self.cap && spent.queries < self.queries
    }
}

/// What the gate says of a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// It lands.
    Accept,
    Reject,
    /// The gate window is spent: the candidate waits for the next one.
    Defer,
}

/// A verdict, and the two commits that were compared for it: it says
/// nothing of any other.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Judged {
    pub verdict: Verdict,
    /// The candidate's commit.
    pub commit: Commit,
    /// The commit of `main`.
    pub main: Commit,
}

/// The gate's decision on a candidate. `frozen` is whether it changes
/// what only you change, `spent` and `budget` are the gate window's, and
/// `holds` is whether your rule holds of what was measured.
///
/// A window that is spent is not read: `holds` does not matter then.
pub fn gate(frozen: bool, spent: Spent, budget: WindowBudget, holds: bool) -> Verdict {
    if frozen {
        return Verdict::Reject;
    }
    if !budget.left(spent) {
        return Verdict::Defer;
    }
    match holds {
        true => Verdict::Accept,
        false => Verdict::Reject,
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    fn any_spent() -> Spent {
        Spent {
            accepts: kani::any(),
            queries: kani::any(),
        }
    }

    fn any_budget() -> WindowBudget {
        WindowBudget {
            cap: kani::any(),
            queries: kani::any(),
        }
    }

    /// The gate accepts only what is not frozen, in a window with an
    /// accept and a query left, when the rule holds.
    #[kani::proof]
    fn an_accept_needs_all_three() {
        let (frozen, holds): (bool, bool) = (kani::any(), kani::any());
        let (spent, budget) = (any_spent(), any_budget());
        let accepted = gate(frozen, spent, budget, holds) == Verdict::Accept;
        let all = !frozen && holds && spent.accepts < budget.cap && spent.queries < budget.queries;
        assert!(accepted == all);
    }

    /// A window never accepts more than its cap, nor answers more
    /// queries than it has: after an answer, what it spent is within both.
    #[kani::proof]
    fn a_window_stays_within_its_budget() {
        let (frozen, holds): (bool, bool) = (kani::any(), kani::any());
        let (spent, budget) = (any_spent(), any_budget());
        kani::assume(spent.accepts <= budget.cap && spent.queries <= budget.queries);
        let verdict = gate(frozen, spent, budget, holds);
        // A candidate that is deferred was not measured: no query.
        let asked = u32::from(!frozen && verdict != Verdict::Defer);
        let accepted = u32::from(verdict == Verdict::Accept);
        assert!(spent.accepts + accepted <= budget.cap);
        assert!(spent.queries + asked <= budget.queries);
    }

    /// What the rule says is not read of a window that is spent.
    #[kani::proof]
    fn a_spent_window_gives_no_bit() {
        let frozen: bool = kani::any();
        let (spent, budget) = (any_spent(), any_budget());
        kani::assume(!budget.left(spent));
        assert!(gate(frozen, spent, budget, true) == gate(frozen, spent, budget, false));
    }
}
