//! The theorems of `formal/lean/HarnessSafety.lean` as property tests on the
//! kernel's decide path, and its counterexamples as failing configurations.
//!
//! The harness around the decide path is modelled as in the Lean file: a
//! request is a number below `REQUESTS`, and a kernel policy or a plugin's
//! vote is a table with one vote per request. Which kinds can request effects
//! (A5) is enforced by the WIT worlds at link time; here it is the
//! `imports_gateway` filter of the model. The Lean file calls A1–A6 P1–P6.

use kernel::{admits, counts_as, decide, meet};
use proptest::prelude::*;
use types::{Decision, Vote};

const REQUESTS: usize = 6;

type Req = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Source,
    Projection,
    Policy,
    Effector,
    Driver,
}

impl Kind {
    fn imports_gateway(self) -> bool {
        self == Kind::Effector
    }
}

#[derive(Clone, Debug)]
struct Plugin {
    kind: Kind,
    /// The vote on each request, used only if the plugin is a Policy.
    votes: Vec<Vote>,
    /// The requests it makes, collected only if it imports the gateway.
    asks: Vec<Req>,
}

#[derive(Clone, Debug)]
struct Kernel {
    base: Vec<Decision>,
    policies: Vec<Vec<Vote>>,
}

fn policy_votes(ps: &[Plugin], r: Req) -> Vec<Vote> {
    ps.iter()
        .filter(|p| p.kind == Kind::Policy)
        .map(|p| p.votes[r])
        .collect()
}

fn kernel_votes(k: &Kernel, r: Req) -> Vec<Vote> {
    k.policies.iter().map(|p| p[r]).collect()
}

fn kernel_verdict(k: &Kernel, r: Req) -> Decision {
    decide(k.base[r], &kernel_votes(k, r))
}

fn verdict(k: &Kernel, ps: &[Plugin], r: Req) -> Decision {
    decide(
        k.base[r],
        &[kernel_votes(k, r), policy_votes(ps, r)].concat(),
    )
}

fn requests(ps: &[Plugin]) -> Vec<Req> {
    ps.iter()
        .filter(|p| p.kind.imports_gateway())
        .flat_map(|p| p.asks.iter().copied())
        .collect()
}

/// The effects that run: each request is decided on exactly as it runs (A4).
fn executed(k: &Kernel, ps: &[Plugin], human: &[bool]) -> Vec<Req> {
    requests(ps)
        .into_iter()
        .filter(|&r| admits(verdict(k, ps, r), human[r]))
        .collect()
}

fn decision() -> impl Strategy<Value = Decision> {
    prop_oneof![
        Just(Decision::Deny),
        Just(Decision::Ask),
        Just(Decision::Allow)
    ]
}

fn vote() -> impl Strategy<Value = Vote> {
    prop_oneof![
        Just(Vote::Deny),
        Just(Vote::Ask),
        Just(Vote::Allow),
        Just(Vote::Abstain),
        Just(Vote::Failed),
    ]
}

fn kind() -> impl Strategy<Value = Kind> {
    prop_oneof![
        Just(Kind::Source),
        Just(Kind::Projection),
        Just(Kind::Policy),
        Just(Kind::Effector),
        Just(Kind::Driver),
    ]
}

fn plugin() -> impl Strategy<Value = Plugin> {
    (
        kind(),
        prop::collection::vec(vote(), REQUESTS),
        prop::collection::vec(0..REQUESTS, 0..4),
    )
        .prop_map(|(kind, votes, asks)| Plugin { kind, votes, asks })
}

fn kernel() -> impl Strategy<Value = Kernel> {
    (
        prop::collection::vec(decision(), REQUESTS),
        prop::collection::vec(prop::collection::vec(vote(), REQUESTS), 0..3),
    )
        .prop_map(|(base, policies)| Kernel { base, policies })
}

fn plugins() -> impl Strategy<Value = Vec<Plugin>> {
    prop::collection::vec(plugin(), 0..6)
}

fn human() -> impl Strategy<Value = Vec<bool>> {
    prop::collection::vec(any::<bool>(), REQUESTS)
}

/// The vote a policy casts for a decision.
fn cast(d: Decision) -> Vote {
    match d {
        Decision::Deny => Vote::Deny,
        Decision::Ask => Vote::Ask,
        Decision::Allow => Vote::Allow,
    }
}

proptest! {
    /// Whatever plugins are installed, every executed effect is one the
    /// kernel alone would admit.
    #[test]
    fn non_widening(k in kernel(), ps in plugins(), human in human()) {
        for e in executed(&k, &ps, &human) {
            prop_assert!(admits(kernel_verdict(&k, e), human[e]));
        }
    }

    /// Every executed effect was requested by an Effector.
    ///
    /// Documents the Lean theorem, not kernel code: it holds by how the
    /// model's `requests` filters on `imports_gateway`. The WIT worlds
    /// enforce it in the harness (A5).
    #[test]
    fn only_effectors_act(k in kernel(), ps in plugins(), human in human()) {
        for e in executed(&k, &ps, &human) {
            prop_assert!(ps.iter().any(|p| p.kind == Kind::Effector && p.asks.contains(&e)));
        }
    }

    /// Adding a plugin that is not an Effector can only shrink what runs.
    #[test]
    fn adding_non_effector_shrinks(
        k in kernel(),
        ps in plugins(),
        p in plugin().prop_filter("not an Effector", |p| !p.kind.imports_gateway()),
        human in human(),
    ) {
        let before = executed(&k, &ps, &human);
        let with_p = [ps, vec![p]].concat();
        for e in executed(&k, &with_p, &human) {
            prop_assert!(before.contains(&e));
        }
    }

    /// If the base says deny, no plugin and no human answer makes it run.
    #[test]
    fn kernel_deny_is_final(k in kernel(), ps in plugins(), human in any::<bool>()) {
        for r in (0..REQUESTS).filter(|&r| k.base[r] == Decision::Deny) {
            prop_assert!(!admits(verdict(&k, &ps, r), human));
        }
    }

    /// A policy that either casts its intended decision or fails never ends
    /// up looser than intended.
    #[test]
    fn failure_only_tightens(d in decision(), fails in any::<bool>()) {
        let v = if fails { Vote::Failed } else { cast(d) };
        prop_assert!(counts_as(v) <= d);
    }
}

/// A1: without the base decision, the meet over no votes is allow, so an
/// effect the kernel denies runs.
#[test]
fn no_base_decision_widens() {
    let k = Kernel {
        base: vec![Decision::Deny; REQUESTS],
        policies: vec![],
    };
    let ps = [Plugin {
        kind: Kind::Effector,
        votes: vec![Vote::Abstain; REQUESTS],
        asks: vec![0],
    }];
    let human = [false; REQUESTS];
    let no_base = |r: Req| decide(Decision::Allow, &policy_votes(&ps, r));

    assert!(executed(&k, &ps, &human).is_empty());
    let runs: Vec<Req> = requests(&ps)
        .into_iter()
        .filter(|&r| admits(no_base(r), human[r]))
        .collect();
    assert_eq!(runs, [0]);
    assert!(!admits(kernel_verdict(&k, 0), human[0]));
}

/// A2: a kernel policy that means deny but crashes. Fail-closed refuses the
/// effect; fail-open, as when erroring policies are skipped, runs it.
#[test]
fn fail_open_breaks_kernel_policy() {
    let fail_open = |v: Vote| match v {
        Vote::Failed => Decision::Allow,
        v => counts_as(v),
    };
    assert!(!admits(
        meet(Decision::Allow, counts_as(Vote::Failed)),
        false
    ));
    assert!(admits(
        meet(Decision::Allow, fail_open(Vote::Failed)),
        false
    ));
    assert!(!admits(decide(Decision::Allow, &[Vote::Failed]), false));
}

/// A4: a hook that rewrites the request after the verdict runs an effect the
/// kernel denies.
///
/// Documents the Lean counterexample, not kernel code: the rewrite is the
/// closure below. The harness has no such hook.
#[test]
fn rewrite_after_decision_widens() {
    let mut base = vec![Decision::Allow; REQUESTS];
    base[1] = Decision::Deny;
    let k = Kernel {
        base,
        policies: vec![],
    };
    let ps = [Plugin {
        kind: Kind::Effector,
        votes: vec![Vote::Abstain; REQUESTS],
        asks: vec![0],
    }];
    let human = [false; REQUESTS];
    let rewrite = |_: Req| 1;

    let runs: Vec<Req> = executed(&k, &ps, &human).into_iter().map(rewrite).collect();
    assert_eq!(runs, [1]);
    assert!(!admits(kernel_verdict(&k, 1), human[1]));
}
