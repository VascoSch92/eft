//! The budget and the continue rule (L4, L6) as property tests. A turn is
//! driven as in `HarnessLoop.lean`: check the budget, call the model, apply
//! the continue rule.

use kernel::{Budget, Next, Vetoes, keep_going, may_call_model};
use proptest::prelude::*;
use types::EndReason;

const ZERO: Budget = Budget {
    tokens: 0,
    cost_micro_usd: 0,
    model_calls: 0,
    wall_ms: 0,
};

const UNLIMITED: Budget = Budget {
    tokens: u64::MAX,
    cost_micro_usd: u64::MAX,
    model_calls: u64::MAX,
    wall_ms: u64::MAX,
};

fn every_meter_left(b: &Budget) -> bool {
    b.tokens > 0 && b.cost_micro_usd > 0 && b.model_calls > 0 && b.wall_ms > 0
}

fn add(a: &Budget, b: &Budget) -> Budget {
    Budget {
        tokens: a.tokens.saturating_add(b.tokens),
        cost_micro_usd: a.cost_micro_usd.saturating_add(b.cost_micro_usd),
        model_calls: a.model_calls.saturating_add(b.model_calls),
        wall_ms: a.wall_ms.saturating_add(b.wall_ms),
    }
}

/// A meter: small, zero, or no limit.
fn meter(small: u64) -> impl Strategy<Value = u64> {
    prop_oneof![4 => 0..small, 1 => Just(0), 1 => Just(u64::MAX)]
}

/// A limit. Model calls are always limited, so every turn ends.
fn limit() -> impl Strategy<Value = Budget> {
    (meter(2_000), meter(500), 0..20u64, meter(2_000)).prop_map(
        |(tokens, cost_micro_usd, model_calls, wall_ms)| Budget {
            tokens,
            cost_micro_usd,
            model_calls,
            wall_ms,
        },
    )
}

fn budget() -> impl Strategy<Value = Budget> {
    (0..4u64, 0..4u64, 0..4u64, 0..4u64).prop_map(|(t, c, m, w)| Budget {
        tokens: t,
        cost_micro_usd: c,
        model_calls: m,
        wall_ms: w,
    })
}

/// What one model call spends.
fn per_call() -> impl Strategy<Value = Budget> {
    (0..300u64, 0..50u64, 0..100u64).prop_map(|(tokens, cost_micro_usd, wall_ms)| Budget {
        tokens,
        cost_micro_usd,
        model_calls: 1,
        wall_ms,
    })
}

#[derive(Debug)]
struct Turn {
    limit: Budget,
    per_call: Budget,
    /// Whether the model makes tool calls, step by step, repeated.
    made_calls: Vec<bool>,
    /// Whether some voter vetoes a stop, step by step, repeated.
    vetoed: Vec<bool>,
    cap: u32,
}

fn turn() -> impl Strategy<Value = Turn> {
    (
        limit(),
        per_call(),
        prop::collection::vec(any::<bool>(), 1..8),
        prop::collection::vec(any::<bool>(), 1..8),
        0..6u32,
    )
        .prop_map(|(limit, per_call, made_calls, vetoed, cap)| Turn {
            limit,
            per_call,
            made_calls,
            vetoed,
            cap,
        })
}

struct Outcome {
    reason: EndReason,
    model_calls: u64,
    vetoes: u32,
}

/// Runs a turn. Panics if a model call starts with a meter at zero, or if
/// the turn takes more model calls than `max_calls`.
fn run(t: &Turn, max_calls: u64) -> Outcome {
    let (mut used, mut vetoes) = (ZERO, 0);
    for step in 0.. {
        let left = t.limit.left(&used);
        if !may_call_model(&left) {
            return Outcome {
                reason: EndReason::BudgetExhausted,
                model_calls: used.model_calls,
                vetoes,
            };
        }
        assert!(every_meter_left(&left), "a model call past the budget");
        assert!(used.model_calls < max_calls, "the turn does not end");
        used = add(&used, &t.per_call);
        let v = Vetoes {
            used: vetoes,
            cap: t.cap,
            vetoed: t.vetoed[step % t.vetoed.len()],
        };
        match keep_going(
            &t.limit.left(&used),
            t.made_calls[step % t.made_calls.len()],
            v,
        ) {
            Next::Step => {}
            Next::Vetoed => vetoes += 1,
            Next::End(reason) => {
                return Outcome {
                    reason,
                    model_calls: used.model_calls,
                    vetoes,
                };
            }
        }
    }
    unreachable!()
}

proptest! {
    /// No model call starts with a meter at zero, and every turn ends within
    /// its model calls (L4).
    #[test]
    fn no_model_call_past_the_budget(t in turn()) {
        let out = run(&t, t.limit.model_calls);
        prop_assert!(out.model_calls <= t.limit.model_calls);
        prop_assert!(out.vetoes <= t.cap);
    }

    /// With no budget limit, a model that never calls tools and voters that
    /// always veto, the cap still ends the turn (L6).
    #[test]
    fn the_veto_cap_ends_the_turn(cap in 0..50u32, per_call in per_call()) {
        let t = Turn { limit: UNLIMITED, per_call, made_calls: vec![false], vetoed: vec![true], cap };
        let out = run(&t, u64::from(cap) + 1);
        prop_assert_eq!(out.reason, EndReason::Completed);
        prop_assert_eq!(out.vetoes, cap);
        prop_assert_eq!(out.model_calls, u64::from(cap) + 1);
    }

    /// A budget with a meter at zero ends the turn at once, before any model
    /// call (`zero_budget_stuck`).
    #[test]
    fn a_zero_budget_ends_the_turn_at_once(mut t in turn(), meter in 0..4usize) {
        match meter {
            0 => t.limit.tokens = 0,
            1 => t.limit.cost_micro_usd = 0,
            2 => t.limit.model_calls = 0,
            _ => t.limit.wall_ms = 0,
        }
        let out = run(&t, 0);
        prop_assert_eq!(out.reason, EndReason::BudgetExhausted);
        prop_assert_eq!(out.model_calls, 0);
    }

    /// The model may be called exactly when every meter has some left.
    #[test]
    fn the_model_is_called_only_with_every_meter_left(left in budget()) {
        prop_assert_eq!(may_call_model(&left), every_meter_left(&left));
    }

    /// The continue rule of docs/04: an exhausted budget ends the turn; tool
    /// calls continue; a veto continues only below the cap.
    #[test]
    fn keep_going_follows_the_continue_rule(
        left in budget(),
        made_calls in any::<bool>(),
        used in 0..4u32,
        cap in 0..4u32,
        vetoed in any::<bool>(),
    ) {
        let next = keep_going(&left, made_calls, Vetoes { used, cap, vetoed });
        let expected = if !every_meter_left(&left) {
            Next::End(EndReason::BudgetExhausted)
        } else if made_calls {
            Next::Step
        } else if vetoed && used < cap {
            Next::Vetoed
        } else {
            Next::End(EndReason::Completed)
        };
        prop_assert_eq!(next, expected);
    }

    /// What is left is never more than the budget, on every meter.
    #[test]
    fn what_is_left_never_exceeds_the_budget(limit in limit(), used in limit()) {
        let left = limit.left(&used);
        prop_assert!(left.tokens <= limit.tokens);
        prop_assert!(left.cost_micro_usd <= limit.cost_micro_usd);
        prop_assert!(left.model_calls <= limit.model_calls);
        prop_assert!(left.wall_ms <= limit.wall_ms);
    }
}
