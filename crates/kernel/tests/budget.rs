//! The budget and the continue rule (L4, L6). A turn is driven as in
//! `HarnessLoop.lean`: check the budget, call the model, apply the continue
//! rule.

use kernel::{Budget, Next, Vetoes, keep_going};
use proptest::prelude::*;
use types::EndReason;

const ZERO: Budget = Budget {
    tokens: 0,
    cost_micro_usd: 0,
    model_calls: 0,
    wall_ms: 0,
};

const PLENTY: Budget = Budget {
    tokens: Budget::UNLIMITED,
    cost_micro_usd: Budget::UNLIMITED,
    model_calls: 1_000_000,
    wall_ms: Budget::UNLIMITED,
};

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
    prop_oneof![4 => 0..small, 1 => Just(0), 1 => Just(Budget::UNLIMITED)]
}

/// A limit. Model calls are always a real limit, as `Budget` requires.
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

/// Runs a turn. Panics if a model call starts when some meter's usage has
/// reached its limit, compared on the raw counters.
fn run(t: &Turn) -> Outcome {
    let (mut used, mut vetoes) = (ZERO, 0);
    for step in 0.. {
        if t.limit.left(&used).is_spent() {
            return Outcome {
                reason: EndReason::BudgetExhausted,
                model_calls: used.model_calls,
                vetoes,
            };
        }
        assert!(
            used.tokens < t.limit.tokens
                && used.cost_micro_usd < t.limit.cost_micro_usd
                && used.model_calls < t.limit.model_calls
                && used.wall_ms < t.limit.wall_ms,
            "a model call past the budget: used {used:?} of {:?}",
            t.limit,
        );
        used = add(&used, &t.per_call);
        let v = Vetoes {
            left: t.cap - vetoes,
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
    /// No model call starts once a meter's usage has reached its limit, and
    /// every turn ends within its model calls and its veto cap (L4, L6).
    #[test]
    fn no_model_call_past_the_budget(t in turn()) {
        let out = run(&t);
        prop_assert!(out.model_calls <= t.limit.model_calls);
        prop_assert!(out.vetoes <= t.cap);
    }

    /// A model that never calls tools and voters that always veto: the cap
    /// ends the turn, long before the budget does (L6).
    #[test]
    fn the_veto_cap_ends_the_turn(cap in 0..50u32, per_call in per_call()) {
        let t = Turn { limit: PLENTY, per_call, made_calls: vec![false], vetoed: vec![true], cap };
        let out = run(&t);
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
        let out = run(&t);
        prop_assert_eq!(out.reason, EndReason::BudgetExhausted);
        prop_assert_eq!(out.model_calls, 0);
    }

    /// What is left is never more than the budget, on every meter.
    /// A sub-agent and its turn share what is left, so together they never
    /// spend more, and a meter with no limit has none in either (L4).
    #[test]
    fn half_of_what_is_left_leaves_the_turn_the_other_half(left in limit()) {
        let half = left.half();
        for (left, half) in [
            (left.tokens, half.tokens),
            (left.model_calls, half.model_calls),
            (left.wall_ms, half.wall_ms),
        ] {
            if Budget::is_limited(left) {
                prop_assert!(half <= left - half);
            } else {
                prop_assert!(!Budget::is_limited(half));
            }
        }
    }

    #[test]
    fn what_is_left_never_exceeds_the_budget(limit in limit(), used in limit()) {
        let left = limit.left(&used);
        prop_assert!(left.tokens <= limit.tokens);
        prop_assert!(left.cost_micro_usd <= limit.cost_micro_usd);
        prop_assert!(left.model_calls <= limit.model_calls);
        prop_assert!(left.wall_ms <= limit.wall_ms);
    }
}

/// The continue rule of docs/04, case by case.
#[test]
fn the_continue_rule() {
    use EndReason::*;
    use Next::*;
    let one = Budget {
        tokens: 1,
        cost_micro_usd: 1,
        model_calls: 1,
        wall_ms: 1,
    };
    let veto = |left, vetoed| Vetoes { left, vetoed };
    let spent = [
        Budget { tokens: 0, ..one },
        Budget {
            cost_micro_usd: 0,
            ..one
        },
        Budget {
            model_calls: 0,
            ..one
        },
        Budget { wall_ms: 0, ..one },
    ];

    assert!(!one.is_spent());
    assert_eq!(keep_going(&one, true, veto(0, false)), Step);
    assert_eq!(keep_going(&one, false, veto(1, true)), Vetoed);
    assert_eq!(keep_going(&one, false, veto(0, true)), End(Completed));
    assert_eq!(keep_going(&one, false, veto(1, false)), End(Completed));
    for b in &spent {
        assert!(b.is_spent());
        assert_eq!(keep_going(b, true, veto(1, true)), End(BudgetExhausted));
        assert_eq!(keep_going(b, false, veto(1, true)), End(BudgetExhausted));
        // The work is done: the turn completed, on its last allowed call.
        assert_eq!(keep_going(b, false, veto(1, false)), End(Completed));
    }
}

#[test]
fn only_unlimited_is_no_limit() {
    assert!(!Budget::is_limited(Budget::UNLIMITED));
    assert!(Budget::is_limited(Budget::UNLIMITED - 1));
    assert!(Budget::is_limited(0));
}
