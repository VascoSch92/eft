//! The comparison of two versions in fresh runs: whatever the runs show and
//! wherever they stop, one that is not complete accepts nothing.

use std::num::NonZeroU32;

use kernel::{
    Compared, Comparison, CostCap, Failure, FamilyCases, Measured, Missing, Paired, Rule,
    RunLimits, Shown, Side, Spent, Unfit, Verdict, WindowBudget, broken, family_broken,
    family_fixed, fixed, gate, outage, shown,
};
use proptest::prelude::*;
use types::RunEnd;

const ANY: RunLimits = RunLimits {
    runs: u64::MAX,
    tokens: u64::MAX,
};

/// The rule that is the easiest to meet: it fixes as many as it breaks.
const LAX: Rule = Rule {
    net_gain: 0,
    regressions: u32::MAX,
};

const MISSING: [Missing; 4] = [
    Missing::Setup,
    Missing::Outage,
    Missing::Ungraded,
    Missing::Tokens,
];

fn n(repeats: u32) -> NonZeroU32 {
    NonZeroU32::new(repeats).unwrap()
}

type Showed = Result<Shown, Missing>;

fn families(fresh: &[usize]) -> Vec<FamilyCases> {
    let one = |fresh: &usize| FamilyCases {
        fresh: *fresh,
        replayed: vec![],
    };
    fresh.iter().map(one).collect()
}

fn ok(passed: bool, tokens: u64) -> Showed {
    Ok(Shown { passed, tokens })
}

/// Runs all that `c` asks for, and says which those were.
fn go(c: &mut Comparison, mut run: impl FnMut(Paired) -> Showed) -> Vec<Paired> {
    let mut asked = Vec::new();
    while let Some((next, _)) = c.next() {
        asked.push(next);
        c.ran(run(next));
    }
    asked
}

fn accepted(c: &Compared, rule: Rule, cost: Option<CostCap>) -> bool {
    let budget = WindowBudget { cap: 1, queries: 1 };
    gate(false, Spent::default(), budget, c.holds(rule, cost)) == Verdict::Accept
}

/// What a run may show, most often a result.
fn any_showed() -> impl Strategy<Value = Showed> {
    let good = (any::<bool>(), 0..50u64).prop_map(|(passed, tokens)| ok(passed, tokens));
    let bad = prop::sample::select(&MISSING[..]).prop_map(Err);
    prop_oneof![6 => good, 1 => bad]
}

/// A result for each case, repeat and version.
type Table = Vec<Vec<[(bool, u64); 2]>>;

/// The cases of each family, and a table for them.
fn any_table() -> impl Strategy<Value = (Vec<usize>, u32, Table)> {
    let fresh = prop::collection::vec(0..4usize, 1..5);
    let fresh = fresh.prop_filter("it has a case", |fresh| fresh.iter().sum::<usize>() > 0);
    (fresh, 1..4u32).prop_flat_map(|(fresh, repeats)| {
        let one = || (any::<bool>(), 0..50u64);
        let runs = prop::collection::vec([one(), one()], repeats as usize);
        let table = prop::collection::vec(runs, fresh.iter().sum::<usize>());
        (Just(fresh), Just(repeats), table)
    })
}

fn at(table: &Table, run: Paired) -> (bool, u64) {
    table[run.case][run.repeat as usize][(run.side == Side::Candidate) as usize]
}

proptest! {
    /// Whatever the runs show, and wherever they stop: an accept has a
    /// result of each version, for each case, each time.
    #[test]
    fn what_is_not_complete_is_never_accepted(
        fresh in prop::collection::vec(0..3usize, 1..4),
        repeats in 1..4u32,
        tokens in prop_oneof![Just(u64::MAX), 0..400u64],
        shows in prop::collection::vec(any_showed(), 0..60),
    ) {
        prop_assume!(fresh.iter().sum::<usize>() > 0);
        let limits = RunLimits { tokens, ..ANY };
        let mut c = Comparison::new(families(&fresh), n(repeats), limits).unwrap();
        let (mut results, mut setups) = (Vec::new(), 0);
        let mut over = false;
        for showed in shows {
            let next = c.next();
            // What comes after the end changes nothing.
            let before = c.compared();
            c.ran(showed);
            let Some((run, _)) = next else {
                prop_assert_eq!(c.compared(), before);
                continue;
            };
            prop_assert!(!over);
            match showed {
                Ok(_) => {
                    prop_assert!(!results.contains(&run));
                    results.push(run);
                    setups = 0;
                }
                Err(Missing::Setup) => {
                    setups += 1;
                    over = setups == 3;
                }
                Err(_) => over = true,
            }
            // A set-up that failed is tried again, and nothing else is.
            if let (Err(Missing::Setup), Some((again, _))) = (showed, c.next()) {
                prop_assert_eq!(again, run);
            }
        }
        let all = fresh.iter().sum::<usize>() * repeats as usize * 2;
        let complete = matches!(c.compared(), Compared::Complete { .. });
        prop_assert_eq!(complete, results.len() == all);
        let accepts = accepted(&c.compared(), LAX, None);
        prop_assert!(complete || !accepts);
        // And one that is complete goes by the rule.
        if let Compared::Complete { fixed, broken, .. } = c.compared() {
            prop_assert_eq!(accepts, fixed.len() >= broken.len());
        }
    }

    /// A run that shows nothing, at any place and for any reason, turns
    /// every comparison into one that is not accepted.
    #[test]
    fn one_run_that_shows_nothing_is_enough(
        (fresh, repeats, table) in any_table(),
        at_run in any::<prop::sample::Index>(),
        why in prop::sample::select(&MISSING[..]),
    ) {
        let mut c = Comparison::new(families(&fresh), n(repeats), ANY).unwrap();
        let runs = table.len() * repeats as usize * 2;
        let bad = at_run.index(runs);
        let mut done = 0;
        go(&mut c, |run| {
            if done == bad {
                return Err(why);
            }
            done += 1;
            let (passed, tokens) = at(&table, run);
            ok(passed, tokens)
        });
        prop_assert_eq!(c.compared(), Compared::Incomplete(why));
        prop_assert!(!accepted(&c.compared(), LAX, None));
    }

    /// Every run is asked for once, each pair together, and neither version
    /// is first more often than the other but for one odd pair.
    #[test]
    fn the_order_favours_neither(cases in 1..8usize, repeats in 1..6u32) {
        let mut c = Comparison::new(families(&[cases]), n(repeats), ANY).unwrap();
        let asked = go(&mut c, |_| ok(true, 0));
        prop_assert_eq!(asked.len(), cases * repeats as usize * 2);
        let mut first = [0i32; 2];
        for (i, pair) in asked.chunks(2).enumerate() {
            prop_assert_eq!((pair[0].case, pair[0].repeat), (pair[1].case, pair[1].repeat));
            prop_assert!(pair[0].side != pair[1].side);
            prop_assert_eq!(pair[0].case + pair[0].repeat as usize * cases, i);
            first[(pair[0].side == Side::Main) as usize] += 1;
        }
        prop_assert!((first[0] - first[1]).abs() <= 1);
        // Nor for one case.
        for case in 0..cases {
            let main = |p: &&[Paired]| p[0].case == case && p[0].side == Side::Main;
            let main = asked.chunks(2).filter(main).count() as i32;
            prop_assert!((2 * main - repeats as i32).abs() <= 1);
        }
    }

    /// The families are the ones of docs/11, whatever the order of the runs.
    #[test]
    fn a_family_is_judged_by_all_its_cases((fresh, repeats, table) in any_table()) {
        let mut c = Comparison::new(families(&fresh), n(repeats), ANY).unwrap();
        go(&mut c, |run| {
            let (passed, tokens) = at(&table, run);
            ok(passed, tokens)
        });
        let (mut fixes, mut breaks, mut from) = (vec![], vec![], 0);
        for (family, count) in fresh.iter().enumerate() {
            let cases = &table[from..from + count];
            from += count;
            let each = |r: usize, side: usize| cases.iter().all(|case| case[r][side].0);
            let repeats = 0..repeats as usize;
            let broke = cases.iter().flatten().any(|[main, cand]| main.0 && !cand.0);
            if broke {
                breaks.push(family);
            }
            if *count > 0 && !broke && repeats.clone().all(|r| each(r, 1) && !each(r, 0)) {
                fixes.push(family);
            }
        }
        let sum = |side: usize| table.iter().flatten().map(|run| run[side].1).sum::<u64>();
        let tokens = [sum(0), sum(1)];
        let want = Compared::Complete { fixed: fixes, broken: breaks, tokens };
        prop_assert_eq!(c.compared(), want);
    }

    /// With one case, a family is what a conversation of a replay is.
    #[test]
    fn one_case_is_the_rule_of_a_replay(
        measured in prop::collection::vec((any::<bool>(), any::<bool>()), 0..5),
    ) {
        let m = |(before, after)| Measured { before, after };
        let case: Vec<_> = measured.into_iter().map(m).collect();
        let family = [case.clone()];
        prop_assert_eq!(family_fixed(&family), fixed(&case));
        prop_assert_eq!(family_broken(&family), broken(&case));
    }

    /// A candidate that spends more in any of its runs is accepted nowhere
    /// where it was not before.
    #[test]
    fn to_spend_more_never_helps(
        (fresh, repeats, table) in any_table(),
        more in prop::collection::vec(0..60u64, 36),
        limit in prop_oneof![Just(u64::MAX), 0..3000u64],
        (net_gain, regressions, cap) in (0..3u32, 0..3u32, prop::option::of(0..60u32)),
    ) {
        let rule = Rule { net_gain, regressions };
        let limits = RunLimits { tokens: limit, ..ANY };
        let says = |extra: &dyn Fn(Paired) -> u64| {
            let mut c = Comparison::new(families(&fresh), n(repeats), limits).unwrap();
            go(&mut c, |run| {
                let (passed, tokens) = at(&table, run);
                ok(passed, tokens + extra(run))
            });
            accepted(&c.compared(), rule, cap.map(CostCap))
        };
        let extra = |run: Paired| match run.side {
            Side::Main => 0,
            Side::Candidate => more[(run.case * 3 + run.repeat as usize) % more.len()],
        };
        prop_assert!(says(&|_| 0) || !says(&extra));
    }
}

/// The runs are counted before the first, and the number that fits does.
#[test]
fn a_decision_with_too_many_runs_does_not_begin() {
    let limit = |runs| RunLimits { runs, ..ANY };
    let new = |max| Comparison::new(families(&[2, 3]), n(2), limit(max));
    assert!(new(20).is_ok());
    let too_many = Unfit::TooMany { runs: 20, max: 19 };
    assert_eq!(new(19).unwrap_err(), too_many);
}

/// Each run may take what the ones before it left. The last can go over: it
/// has a result then, and with that all have.
#[test]
fn no_run_starts_once_the_tokens_are_spent() {
    let limits = RunLimits { tokens: 100, ..ANY };
    let new = || Comparison::new(families(&[1]), n(1), limits).unwrap();
    let mut c = new();
    c.ran(ok(false, 99));
    assert_eq!(c.next().unwrap().1, 1);
    c.ran(ok(true, 30));
    assert!(matches!(c.compared(), Compared::Complete { .. }));

    let mut c = new();
    c.ran(ok(false, 100));
    assert_eq!(c.next(), None);
    assert_eq!(c.compared(), Compared::Incomplete(Missing::Tokens));
    // One that was not over yet is not complete either.
    assert_eq!(new().compared(), Compared::Incomplete(Missing::NotRun));
}

/// A comparison of nothing would hold of every rule that asks for no gain.
#[test]
fn a_comparison_has_a_case_and_as_many_replays_as_runs() {
    let new = |families| Comparison::new(families, n(2), ANY).map(drop);
    assert_eq!(new(vec![]), Err(Unfit::NoCase));
    assert_eq!(new(families(&[0, 0])), Err(Unfit::NoCase));
    let same = Measured {
        before: true,
        after: true,
    };
    let replays = |fresh, n| FamilyCases {
        fresh,
        replayed: vec![same; n],
    };
    assert_eq!(new(vec![replays(0, 2)]), Ok(()));
    assert_eq!(new(vec![replays(1, 0), replays(1, 2)]), Ok(()));
    for n in [1, 3] {
        let bad = vec![replays(1, 2), replays(1, n)];
        assert_eq!(new(bad), Err(Unfit::Replayed), "{n}");
    }
}

/// Two set-ups may fail for each run, and the third ends it.
#[test]
fn a_set_up_that_failed_is_tried_again_twice() {
    let new = || Comparison::new(families(&[1]), n(1), ANY).unwrap();
    let mut c = new();
    for _ in 0..2 {
        let next = c.next();
        c.ran(Err(Missing::Setup));
        c.ran(Err(Missing::Setup));
        assert_eq!(c.next(), next);
        c.ran(ok(true, 1));
    }
    assert!(matches!(c.compared(), Compared::Complete { .. }));

    let mut c = new();
    for tries in 1..=3 {
        assert!(c.next().is_some(), "{tries}");
        c.ran(Err(Missing::Setup));
    }
    assert_eq!(c.next(), None);
    assert_eq!(c.compared(), Compared::Incomplete(Missing::Setup));
}

#[test]
fn the_replay_is_one_more_case_of_its_family() {
    let m = |before, after| Measured { before, after };
    let with = |replayed: &[Measured]| {
        let replayed = replayed.to_vec();
        let family = FamilyCases { fresh: 1, replayed };
        let mut c = Comparison::new(vec![family], n(2), ANY).unwrap();
        // The run is fixed.
        go(&mut c, |run| ok(run.side == Side::Candidate, 1));
        match c.compared() {
            Compared::Complete { fixed, broken, .. } => (fixed.len(), broken.len()),
            said => panic!("{said:?}"),
        }
    };
    let (same, fix, worse, bad) = (
        m(true, true),
        m(false, true),
        m(true, false),
        m(false, false),
    );
    assert_eq!(with(&[]), (1, 0));
    assert_eq!(with(&[same, same]), (1, 0));
    assert_eq!(with(&[fix, fix]), (1, 0));
    assert_eq!(with(&[same, worse]), (0, 1));
    assert_eq!(with(&[same, bad]), (0, 0));
}

#[test]
fn a_run_shows_something_only_if_it_was_graded_and_the_provider_answered() {
    use RunEnd::*;
    let showed = |end, outage, passed| shown(end, outage, passed, 7);
    for end in [Finished, Limit] {
        for passed in [true, false] {
            assert_eq!(showed(end, false, Some(passed)), ok(passed, 7));
            // Also one that left a good result, or a bad one.
            assert_eq!(showed(end, true, Some(passed)), Err(Missing::Outage));
        }
        assert_eq!(showed(end, false, None), Err(Missing::Ungraded));
    }
    for (end, why) in [
        (SetupFailed, Missing::Setup),
        (CutShort, Missing::Tokens),
        (Ungraded, Missing::Ungraded),
    ] {
        assert_eq!(showed(end, false, None), Err(why));
        assert_eq!(showed(end, false, Some(true)), Err(why));
    }
    // The first that went wrong.
    assert_eq!(showed(Ungraded, true, None), Err(Missing::Outage));
}

/// What a candidate can cause by what it sends is no outage.
#[test]
fn an_outage_is_the_providers() {
    // In a run that then failed its task, of either version.
    let is = |status| {
        let failure = Failure {
            status,
            retry_after_ms: None,
        };
        let outage = outage(&failure);
        for side in [Side::Main, Side::Candidate] {
            let mut c = Comparison::new(families(&[1]), n(1), ANY).unwrap();
            go(&mut c, |run| match run.side == side {
                true => shown(RunEnd::Finished, outage, Some(false), 1),
                false => ok(true, 1),
            });
            let incomplete = c.compared() == Compared::Incomplete(Missing::Outage);
            assert_eq!(incomplete, outage, "{status:?}");
        }
        outage
    };
    // None at all, and one whose reply could not be used.
    for status in [None, Some(200)] {
        assert!(is(status), "{status:?}");
    }
    for status in [401, 402, 403, 408, 409, 429, 500, 502, 503, 529, 599] {
        assert!(is(Some(status)), "{status}");
    }
    for status in [400, 404, 413, 422] {
        assert!(!is(Some(status)), "{status}");
    }
}

#[test]
fn the_cost_cap_is_a_share_of_what_main_took() {
    let ten = CostCap(10);
    assert!(ten.holds([100, 110]) && !ten.holds([100, 111]));
    assert!(ten.holds([0, 0]) && !ten.holds([0, 1]));
    assert!(CostCap(0).holds([5, 5]) && !CostCap(0).holds([5, 6]));
    assert!(ten.holds([u64::MAX, u64::MAX]) && ten.holds([100, 3]));
    // It is asked besides the rule.
    let dear = Compared::Complete {
        fixed: vec![0],
        broken: vec![],
        tokens: [100, 111],
    };
    assert!(dear.holds(LAX, None) && dear.holds(LAX, Some(CostCap(11))));
    assert!(!dear.holds(LAX, Some(ten)));
}
