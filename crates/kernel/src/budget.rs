//! The budget and the continue rule (L4, L6).
//!
//! Follows the continue rule of `docs/04-control-loop.md` and the `cont`
//! steps of `formal/lean/HarnessLoop.lean` in the architecture repo.

use types::EndReason;

/// What a turn may spend, or what is left of it. A meter at zero is spent.
/// Only the kernel holds it, so no plugin can raise it (L4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    /// [`Budget::UNLIMITED`] for no limit.
    pub tokens: u64,
    /// [`Budget::UNLIMITED`] for no limit.
    pub cost_micro_usd: u64,
    /// Model calls, the steps of the loop. Every call spends one, so this
    /// meter bounds every turn; it must be a real limit.
    pub model_calls: u64,
    /// [`Budget::UNLIMITED`] for no limit.
    pub wall_ms: u64,
}

impl Budget {
    /// A meter with no limit, `u64::MAX`: no turn spends that much.
    pub const UNLIMITED: u64 = u64::MAX;

    /// Whether `limit` is a real limit, not [`Budget::UNLIMITED`]. Ask it
    /// of a limit, not of what is left: what is left of an unlimited meter
    /// after any spending is below `UNLIMITED`.
    pub fn is_limited(limit: u64) -> bool {
        limit != Budget::UNLIMITED
    }

    /// What is left of this budget after `used`. Never more than the budget.
    pub fn left(&self, used: &Budget) -> Budget {
        Budget {
            tokens: self.tokens.saturating_sub(used.tokens),
            cost_micro_usd: self.cost_micro_usd.saturating_sub(used.cost_micro_usd),
            model_calls: self.model_calls.saturating_sub(used.model_calls),
            wall_ms: self.wall_ms.saturating_sub(used.wall_ms),
        }
    }

    /// What a sub-agent may spend of this, which is what its turn has left:
    /// half of it, so that the turn can go on with the answer. A meter with
    /// no limit keeps none.
    pub fn half(&self) -> Budget {
        let half = |left: u64| match left > Budget::UNLIMITED / 2 {
            true => Budget::UNLIMITED,
            false => left / 2,
        };
        Budget {
            tokens: half(self.tokens),
            cost_micro_usd: half(self.cost_micro_usd),
            model_calls: half(self.model_calls),
            wall_ms: half(self.wall_ms),
        }
    }

    /// Whether some meter is at zero. Checked on what is left before every
    /// model call, the first of a turn included (L4): if it is spent, the
    /// turn ends at once with `BudgetExhausted`, so a zero budget never
    /// leaves a turn waiting (`zero_budget_stuck`).
    pub fn is_spent(&self) -> bool {
        self.tokens == 0 || self.cost_micro_usd == 0 || self.model_calls == 0 || self.wall_ms == 0
    }
}

/// The stop voters' vetoes in this turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Vetoes {
    /// Vetoes the kernel still allows in this turn.
    pub left: u32,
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
/// continue if the model made tool calls
/// continue if some voter vetoes the stop and vetoes are left
/// but stop if the budget is spent
/// stop     otherwise
/// ```
///
/// A turn whose work is done ends `Completed`, even on its last allowed
/// call.
pub fn keep_going(budget_left: &Budget, made_calls: bool, vetoes: Vetoes) -> Next {
    let vetoed = vetoes.vetoed && vetoes.left > 0;
    if !made_calls && !vetoed {
        Next::End(EndReason::Completed)
    } else if budget_left.is_spent() {
        Next::End(EndReason::BudgetExhausted)
    } else if made_calls {
        Next::Step
    } else {
        Next::Vetoed
    }
}
