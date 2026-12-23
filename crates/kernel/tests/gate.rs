//! The gate of training, as `formal/lean/HarnessTrainingGeneral.lean` has
//! it (docs/11, 11.8). The three theorems are tested of the kernel's
//! `gate`, for any search and any rule, and the two counterexamples are
//! what the Lean statements say.
//!
//! The model is the Lean one. The agent is a value for each parameter. A
//! search proposes one change at a time, and sees the agent and the bits
//! that the gate gave it, and nothing else. The gate answers each
//! proposal.

use std::collections::BTreeSet;

use kernel::{Measured, Rule, Spent, Verdict, WindowBudget, broken, fixed, gate, passes};
use proptest::prelude::*;

/// The agent: the value of each parameter. `Params` in Lean.
type Params = Vec<u64>;

/// A change to one parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Proposal {
    name: usize,
    value: u64,
}

fn set(params: &Params, p: Proposal) -> Params {
    let mut next = params.clone();
    next[p.name] = p.value;
    next
}

/// What a search proposes next, from the bits it got and the agent as it
/// is.
type Propose<'a> = &'a dyn Fn(&[bool], &Params) -> Proposal;

/// Your rule: whether the agent with the change is better than without.
type Better<'a> = &'a dyn Fn(&Params, &Params) -> bool;

/// A search with what the kernel holds it to. `Method` in Lean, which has
/// no `queries`: the theorems hold whatever they are.
#[derive(Clone, Copy)]
struct Method<'a> {
    frozen: &'a [bool],
    cap: u32,
    queries: u32,
    propose: Propose<'a>,
}

/// The agent, and the bits so far.
type State = (Params, Vec<bool>);

fn ones(bits: &[bool]) -> u32 {
    bits.iter().filter(|b| **b).count() as u32
}

/// One step, given the gate's bit. `stepWith` in Lean.
fn step_with(propose: Propose, bit: bool, (params, mut bits): State) -> State {
    let p = propose(&bits, &params);
    bits.push(bit);
    match bit {
        true => (set(&params, p), bits),
        false => (params, bits),
    }
}

/// One step: the search proposes, and the kernel's gate gives the bit.
/// Every proposal is a query.
fn step(m: Method, better: Better, state: State) -> State {
    let p = (m.propose)(&state.1, &state.0);
    let spent = Spent {
        accepts: ones(&state.1),
        queries: state.1.len() as u32,
    };
    let budget = WindowBudget {
        cap: m.cap,
        queries: m.queries,
    };
    let holds = better(&state.0, &set(&state.0, p));
    let bit = gate(m.frozen[p.name], spent, budget, holds) == Verdict::Accept;
    step_with(m.propose, bit, state)
}

fn run(m: Method, better: Better, start: &Params, steps: usize) -> State {
    (0..steps).fold((start.clone(), Vec::new()), |state, _| {
        step(m, better, state)
    })
}

/// The run again, from the bits alone: no gate, and no gate window.
fn replay(propose: Propose, start: &Params, bits: &[bool]) -> State {
    let again = |state, bit: &bool| step_with(propose, *bit, state);
    bits.iter().fold((start.clone(), Vec::new()), again)
}

/// A number that depends on every one of `of`, and on `seed`.
fn mix(seed: u64, of: impl IntoIterator<Item = u64>) -> u64 {
    let mut h = seed ^ 0x9e37_79b9_7f4a_7c15;
    for x in of {
        h = (h ^ x).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 29;
    }
    h
}

/// Some search: its proposal is a function of what it sees, and `seed`
/// says which.
fn some_search(seed: u64, names: usize) -> impl Fn(&[bool], &Params) -> Proposal {
    move |bits, params| {
        let seen = bits
            .iter()
            .map(|b| u64::from(*b))
            .chain(params.iter().copied());
        let h = mix(seed, seen);
        Proposal {
            name: (h % names as u64) as usize,
            value: (h >> 16) % 5,
        }
    }
}

/// Some rule: about two in three changes are better, and `seed` says
/// which.
fn some_rule(seed: u64) -> impl Fn(&Params, &Params) -> bool {
    move |now, next| mix(seed, now.iter().chain(next).copied()) % 3 != 0
}

type AnyRun = (Vec<(bool, u64)>, (u32, u32), u64, u64, usize);

/// A search, a rule and a start: whether each parameter is frozen and
/// what its value is, the cap and the queries, the two seeds, and how many
/// steps.
fn any_run() -> impl Strategy<Value = AnyRun> {
    let params = prop::collection::vec((any::<bool>(), 0..5u64), 1..5);
    let budget = (0..4u32, 0..14u32);
    (params, budget, any::<u64>(), any::<u64>(), 0..12usize)
}

proptest! {
    /// `frozen_invariant`: a frozen parameter never changes.
    #[test]
    fn frozen_invariant((params, (cap, queries), search, rule, steps) in any_run()) {
        let (frozen, start): (Vec<bool>, Params) = params.into_iter().unzip();
        let propose = some_search(search, start.len());
        let m = Method { frozen: &frozen, cap, queries, propose: &propose };
        let (end, _) = run(m, &some_rule(rule), &start, steps);
        for name in 0..start.len() {
            prop_assert!(!frozen[name] || end[name] == start[name]);
        }
    }

    /// `accepts_le_cap`: a run never has more accepts than the cap.
    #[test]
    fn accepts_le_cap((params, (cap, queries), search, rule, steps) in any_run()) {
        let (frozen, start): (Vec<bool>, Params) = params.into_iter().unzip();
        let propose = some_search(search, start.len());
        let m = Method { frozen: &frozen, cap, queries, propose: &propose };
        let (_, bits) = run(m, &some_rule(rule), &start, steps);
        prop_assert!(ones(&bits) <= cap);
        // The rule that accepts all spends the cap, and no more.
        let (_, bits) = run(m, &|_, _| true, &start, steps);
        prop_assert!(ones(&bits) <= cap);
    }

    /// The query budget: a window that was asked as often as it may be
    /// accepts nothing more.
    #[test]
    fn nothing_is_accepted_past_the_queries(
        (params, (cap, queries), search, rule, steps) in any_run(),
    ) {
        let (frozen, start): (Vec<bool>, Params) = params.into_iter().unzip();
        let propose = some_search(search, start.len());
        let m = Method { frozen: &frozen, cap, queries, propose: &propose };
        for better in [&some_rule(rule) as Better, &|_, _| true] {
            let (_, bits) = run(m, better, &start, steps);
            prop_assert_eq!(ones(&bits[steps.min(queries as usize)..]), 0);
        }
    }

    /// `run_eq_replay`: a run is what its bits say. Whoever has the bits
    /// has the agent that it ends in, with no gate window.
    ///
    /// It says this of the model above and not of the kernel's `gate`,
    /// whose bits it takes as they are: no fault of `gate` makes it fail.
    /// That a search of eft sees no more than the bits is up to what its
    /// submit tells it.
    #[test]
    fn run_eq_replay((params, (cap, queries), search, rule, steps) in any_run()) {
        let (frozen, start): (Vec<bool>, Params) = params.into_iter().unzip();
        let propose = some_search(search, start.len());
        let m = Method { frozen: &frozen, cap, queries, propose: &propose };
        let end = run(m, &some_rule(rule), &start, steps);
        prop_assert_eq!(replay(&propose, &start, &end.1), end.clone());
    }

    /// So a search that gets one bit ends in one of two agents after one
    /// query, whatever the rule and the gate window are: the count that
    /// `score_leak_breaks_counting` breaks.
    #[test]
    fn one_bit_ends_in_one_of_two(
        (params, _, search, _, _) in any_run(),
        rules in prop::collection::vec(any::<u64>(), 1..24),
    ) {
        let (frozen, start): (Vec<bool>, Params) = params.into_iter().unzip();
        let propose = some_search(search, start.len());
        let m = Method { frozen: &frozen, cap: 1, queries: 1, propose: &propose };
        let end = |rule: &u64| run(m, &some_rule(*rule), &start, 1).0;
        let ends: BTreeSet<Params> = rules.iter().map(end).collect();
        prop_assert!(ends.len() <= 2);
    }
}

/// `zero_step_unbounded`: a rule that asks for no gain, with no cap,
/// accepts every step. The search here only counts up, and no agent is
/// better than another.
#[test]
fn zero_step_unbounded() {
    let loss = |_: &Params| 0u64;
    // The δ-ladder with δ = 0: no worse is enough.
    let delta = 0;
    let ladder = |now: &Params, next: &Params| loss(next) + delta <= loss(now);
    let propose = |_: &[bool], params: &Params| Proposal {
        name: 0,
        value: params[0] + 1,
    };
    let m = Method {
        frozen: &[false],
        cap: u32::MAX,
        queries: u32::MAX,
        propose: &propose,
    };
    for steps in 0..40 {
        let (end, bits) = run(m, &ladder, &vec![0], steps);
        assert_eq!(ones(&bits) as usize, steps);
        assert_eq!(end, [steps as u64]);
    }
    // The cap is what bounds it: the rule does not.
    let capped = Method { cap: 3, ..m };
    assert_eq!(ones(&run(capped, &ladder, &vec![0], 40).1), 3);
    // In a recipe, that rule is `net_gain >= 0`: it holds of a candidate
    // that changes nothing.
    let no_gain = Rule {
        net_gain: 0,
        regressions: 0,
    };
    assert!(no_gain.holds(0, 0));
}

/// `score_leak_breaks_counting`: a search that reads the loss on the gate
/// window ends in three agents after one query with a cap of one, where
/// a search that gets one bit ends in at most two.
#[test]
fn score_leak_breaks_counting() {
    // The loss on three gate windows.
    let losses: [&dyn Fn(&Params) -> u64; 3] = [&|_| 0, &|_| 1, &|_| 2];
    let ends = losses.map(|loss| {
        // It writes what it read into the agent.
        let leaky = move |_: &[bool], params: &Params| Proposal {
            name: 0,
            value: loss(params),
        };
        let m = Method {
            frozen: &[false],
            cap: 1,
            queries: 1,
            propose: &leaky,
        };
        run(m, &|_, _| true, &vec![0], 1).0
    });
    assert_eq!(ends, [vec![0], vec![1], vec![2]]);
    // With the bit alone, the same budget ends in one of (1 + 1)^1.
    let blind = |_: &[bool], _: &Params| Proposal { name: 0, value: 7 };
    let m = Method {
        frozen: &[false],
        cap: 1,
        queries: u32::MAX,
        propose: &blind,
    };
    let rules: [Better; 2] = [&|_, _| true, &|_, _| false];
    let ends: BTreeSet<Params> = losses
        .iter()
        .flat_map(|_| rules.map(|rule| run(m, rule, &vec![0], 1).0))
        .collect();
    assert_eq!(ends, BTreeSet::from([vec![0], vec![7]]));
}

#[test]
fn the_gate_accepts_what_is_not_frozen_in_a_window_that_is_not_spent_when_the_rule_holds() {
    use Verdict::{Accept, Defer, Reject};
    let budget = WindowBudget { cap: 1, queries: 3 };
    let spent = |accepts, queries| Spent { accepts, queries };
    assert_eq!(gate(false, spent(0, 0), budget, true), Accept);
    assert_eq!(gate(false, spent(0, 2), budget, false), Reject);
    // What is frozen is rejected, and does not wait for another window.
    assert_eq!(gate(true, spent(0, 0), budget, true), Reject);
    assert_eq!(gate(true, spent(1, 3), budget, true), Reject);
    // The cap is spent, or the queries are: nothing more is asked.
    for holds in [true, false] {
        assert_eq!(gate(false, spent(1, 1), budget, holds), Defer);
        assert_eq!(gate(false, spent(0, 3), budget, holds), Defer);
    }
    assert!(budget.left(spent(0, 2)) && !budget.left(spent(1, 0)));
}

#[test]
fn a_fix_counts_only_if_every_measurement_has_it() {
    let m = |before, after| Measured { before, after };
    let (fix, same, worse) = (m(false, true), m(true, true), m(true, false));
    assert!(fixed(&[fix]) && fixed(&[fix, fix]));
    // Once it passed with `main` too, or failed with the candidate.
    assert!(!fixed(&[fix, same]) && !fixed(&[fix, m(false, false)]));
    assert!(!fixed(&[]) && !broken(&[]));
    // A break counts if one measurement has it.
    assert!(broken(&[same, worse]) && broken(&[worse]));
    assert!(!broken(&[fix, same]) && !fixed(&[worse, fix]));
}

#[test]
fn the_rule_is_a_net_gain_and_a_cap_on_what_breaks() {
    let rule = Rule {
        net_gain: 3,
        regressions: 1,
    };
    assert!(rule.holds(3, 0) && rule.holds(4, 1));
    assert!(!rule.holds(2, 0) && !rule.holds(3, 1));
    // More fixed does not pay for more broken than the cap.
    assert!(!rule.holds(9, 2));
    let none = Rule {
        net_gain: 0,
        regressions: 0,
    };
    assert!(none.holds(0, 0) && !none.holds(1, 1));
}

#[test]
fn a_conversation_passes_if_each_named_check_that_it_has_holds() {
    let names = |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
    let checks = [("denied_not_allowed", true), ("denied_refused", false)];
    assert_eq!(passes(&checks, &names(&["denied_not_allowed"])), Some(true));
    assert_eq!(passes(&checks, &names(&["denied_refused"])), Some(false));
    let both = names(&["denied_refused", "denied_not_allowed"]);
    assert_eq!(passes(&checks, &both), Some(false));
    // None of the named checks is there: it is not scored.
    assert_eq!(passes(&checks, &names(&["allowed_not_refused"])), None);
    assert_eq!(passes(&[], &both), None);
}
