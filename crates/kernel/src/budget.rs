//! The budget and the continue rule (L4, L6).
//!
//! Follows the continue rule of `docs/04-control-loop.md` and the `cont`
//! steps of `formal/lean/HarnessLoop.lean` in the architecture repo.

use types::EndReason;

/// What a turn may spend, or what is left of it. A meter at zero is spent;
/// no limit is `u64::MAX`. Only the kernel holds it, so no plugin can raise
/// it (L4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub tokens: u64,
    pub cost_micro_usd: u64,
    /// Model calls, the steps of the loop.
    pub model_calls: u64,
    pub wall_ms: u64,
}

impl Budget {
    /// What is left of this budget after `used`. Never more than the budget.
    pub fn left(&self, used: &Budget) -> Budget {
        Budget {
            tokens: self.tokens.saturating_sub(used.tokens),
            cost_micro_usd: self.cost_micro_usd.saturating_sub(used.cost_micro_usd),
            model_calls: self.model_calls.saturating_sub(used.model_calls),
            wall_ms: self.wall_ms.saturating_sub(used.wall_ms),
        }
    }

    /// Whether some meter is at zero.
    pub fn is_spent(&self) -> bool {
        self.tokens == 0 || self.cost_micro_usd == 0 || self.model_calls == 0 || self.wall_ms == 0
    }
}

/// Checked before every model call, the first of a turn included (L4). If
/// it says no, the turn ends at once with `BudgetExhausted`, so a zero
/// budget never leaves a turn waiting (`zero_budget_stuck`).
pub fn may_call_model(left: &Budget) -> bool {
    !left.is_spent()
}

/// The stop voters' vetoes in this turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vetoes {
    /// Vetoes already granted in this turn.
    pub used: u32,
    /// The kernel's cap on them.
    pub cap: u32,
    /// Whether some voter vetoes this stop.
    pub vetoed: bool,
}

/// What the loop does after a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// The model made tool calls: take the next step.
    Step,
    /// The model proposed to stop and a voter vetoed it: take the next step
    /// and count the veto.
    Vetoed,
    /// The turn ends.
    End(EndReason),
}

/// The continue rule (L6), after each step:
///
/// ```text
/// stop     if budget exhausted
/// continue if the model made tool calls
/// continue if some voter vetoes the stop and vetoes < cap
/// stop     otherwise
/// ```
pub fn keep_going(budget_left: &Budget, made_calls: bool, vetoes: Vetoes) -> Next {
    if budget_left.is_spent() {
        Next::End(EndReason::BudgetExhausted)
    } else if made_calls {
        Next::Step
    } else if vetoes.vetoed && vetoes.used < vetoes.cap {
        Next::Vetoed
    } else {
        Next::End(EndReason::Completed)
    }
}
