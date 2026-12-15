//! The scheduler's rules as property tests, and the claims part of
//! `formal/lean/HarnessProgress.lean` checked on the kernel's `conflict` and
//! `within`.

use std::collections::HashSet;

use kernel::{conflict, schedule, undeclared, within};
use proptest::prelude::*;
use types::{Claims, Risk};

/// Keys that overlap and nest in many ways, including malformed ones.
const KEYS: &[&str] = &[
    "workspace:*",
    "dir:/",
    "dir:/a",
    "dir:/a/",
    "dir:/a/b/",
    "dir:/ab/",
    "file:/a",
    "file:/a/x",
    "file:/a/b/y",
    "file:/ab/z",
    "file:/c",
    "host:api.example.com",
    "host:API.example.com",
    "host:other.example.com",
    "net:",
    "file:a/x",
    "file:/a/../c",
    "dir:/a//b/",
    "dir:",
];

fn key() -> impl Strategy<Value = String> {
    prop::sample::select(KEYS).prop_map(String::from)
}

fn claims() -> impl Strategy<Value = Claims> {
    (
        prop::collection::vec(key(), 0..3),
        prop::collection::vec(key(), 0..3),
    )
        .prop_map(|(reads, writes)| Claims {
            reads,
            writes,
            risk: Risk::Reversible,
        })
}

fn call() -> impl Strategy<Value = Option<Claims>> {
    prop::option::weighted(0.85, claims())
}

fn calls() -> impl Strategy<Value = Vec<Option<Claims>>> {
    prop::collection::vec(call(), 0..8)
}

/// The grants of a subagent's ancestors; empty for a top-level call.
fn ancestors() -> impl Strategy<Value = Vec<Claims>> {
    prop::collection::vec(claims(), 0..3)
}

fn declared(c: &Option<Claims>) -> Claims {
    c.clone().unwrap_or_else(undeclared)
}

fn writes(keys: &[&str]) -> Claims {
    Claims {
        reads: vec![],
        writes: keys.iter().map(|k| k.to_string()).collect(),
        risk: Risk::Reversible,
    }
}

/// What a test key names, written out by hand: paths, hosts, and
/// `"elsewhere"`, which only a malformed or unknown key names. Such a key
/// names everything, so the kernel must treat it as touching everything (P1).
fn resources(key: &str) -> Vec<&'static str> {
    const PATHS: &[&str] = &["/a", "/a/x", "/a/b", "/a/b/y", "/ab", "/ab/z", "/c"];
    match key {
        "workspace:*" | "dir:/" => PATHS.to_vec(),
        "dir:/a" | "dir:/a/" => vec!["/a", "/a/x", "/a/b", "/a/b/y"],
        "dir:/a/b/" => vec!["/a/b", "/a/b/y"],
        "dir:/ab/" => vec!["/ab", "/ab/z"],
        "file:/a" => vec!["/a"],
        "file:/a/x" => vec!["/a/x"],
        "file:/a/b/y" => vec!["/a/b/y"],
        "file:/ab/z" => vec!["/ab/z"],
        "file:/c" => vec!["/c"],
        "host:api.example.com" | "host:API.example.com" => vec!["api.example.com"],
        "host:other.example.com" => vec!["other.example.com"],
        _ => [
            PATHS,
            &["api.example.com", "other.example.com", "elsewhere"],
        ]
        .concat(),
    }
}

fn named<'a>(keys: impl IntoIterator<Item = &'a String>) -> HashSet<&'static str> {
    keys.into_iter().flat_map(|k| resources(k)).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    /// Two calls that touch a common resource, one of them writing it,
    /// conflict.
    #[test]
    fn calls_that_share_a_written_resource_conflict(a in claims(), b in claims()) {
        let touched = |c: &Claims| named(c.reads.iter().chain(&c.writes));
        let shared = !named(&a.writes).is_disjoint(&touched(&b))
            || !named(&b.writes).is_disjoint(&named(&a.reads));
        if shared {
            prop_assert!(conflict(&a, &b));
        }
    }

    #[test]
    fn conflict_is_symmetric(a in claims(), b in claims()) {
        prop_assert_eq!(conflict(&a, &b), conflict(&b, &a));
    }

    /// A call inside a grant reads and writes only what the grant names.
    #[test]
    fn within_names_only_what_the_grant_names(child in claims(), grant in claims()) {
        if within(&child, &grant) {
            prop_assert!(named(&child.reads).is_subset(&named(grant.reads.iter().chain(&grant.writes))));
            prop_assert!(named(&child.writes).is_subset(&named(&grant.writes)));
        }
    }

    /// Two calls placed in the same group never conflict.
    #[test]
    fn same_group_calls_never_conflict(calls in calls(), held in ancestors()) {
        let s = schedule(&calls, &held);
        for g in &s.groups {
            for (n, &i) in g.iter().enumerate() {
                for &j in &g[n + 1..] {
                    prop_assert!(!conflict(&declared(&calls[i]), &declared(&calls[j])));
                }
            }
        }
    }

    /// A call that conflicts with an earlier one runs in a later group, so
    /// the result is the same as running them one by one in model order.
    #[test]
    fn conflicting_calls_keep_model_order(calls in calls()) {
        let s = schedule(&calls, &[]);
        let group_of = |i: usize| s.groups.iter().position(|g| g.contains(&i)).unwrap();
        for j in 0..calls.len() {
            for i in 0..j {
                if conflict(&declared(&calls[i]), &declared(&calls[j])) {
                    prop_assert!(group_of(i) < group_of(j));
                }
            }
        }
    }

    /// The commit order is always model order (L3).
    #[test]
    fn commit_order_is_model_order(calls in calls(), held in ancestors()) {
        let s = schedule(&calls, &held);
        prop_assert_eq!(s.commit, (0..calls.len()).collect::<Vec<_>>());
    }

    /// Every call starts once, with all its claims, or is refused (W2).
    #[test]
    fn every_call_starts_once_or_is_refused(calls in calls(), held in ancestors()) {
        let s = schedule(&calls, &held);
        let mut seen: Vec<usize> = s.groups.iter().flatten().chain(&s.refused).copied().collect();
        seen.sort();
        prop_assert_eq!(seen, (0..calls.len()).collect::<Vec<_>>());
    }

    /// A subagent's call runs only inside its ancestors' grants, and they
    /// never delay it: it is scheduled as if the ancestors held nothing (W3).
    #[test]
    fn subagent_calls_are_checked_against_the_grant_never_queued_behind_it(
        calls in calls(),
        held in ancestors(),
    ) {
        let s = schedule(&calls, &held);
        let inside: Vec<usize> = (0..calls.len())
            .filter(|&i| held.iter().all(|g| within(&declared(&calls[i]), g)))
            .collect();
        let outside: Vec<usize> = (0..calls.len()).filter(|i| !inside.contains(i)).collect();
        prop_assert_eq!(&s.refused, &outside);

        let kept: Vec<Option<Claims>> = inside.iter().map(|&i| calls[i].clone()).collect();
        let alone = schedule(&kept, &[]);
        let mapped: Vec<Vec<usize>> = alone.groups.iter().map(|g| g.iter().map(|&k| inside[k]).collect()).collect();
        prop_assert_eq!(s.groups, mapped);
    }

    /// A missing declaration conflicts with every call that touches a file.
    #[test]
    fn a_missing_declaration_conflicts_with_any_file_access(c in claims()) {
        let touches_files = c.reads.iter().chain(&c.writes).any(|k| !k.starts_with("host:"));
        prop_assert_eq!(conflict(&undeclared(), &c), touches_files);
    }

    /// The premise `World.Nested` of HarnessProgress.lean holds for the
    /// kernel's keys: whatever conflicts with a child inside its parent's
    /// claims conflicts with the parent.
    #[test]
    fn nested_claims_inherit_conflicts(child in claims(), parent in claims(), x in claims()) {
        if within(&child, &parent) && conflict(&x, &child) {
            prop_assert!(conflict(&x, &parent));
        }
    }

    /// `progress` of HarnessProgress.lean on random forests of calls, with
    /// the kernel's `conflict` and `within`: every reachable state with an
    /// unfinished call can take a step.
    #[test]
    fn no_reachable_state_is_stuck(forest in forest()) {
        prop_assert_eq!(stuck_state(&forest), None);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Phase {
    Idle,
    Held,
    Done,
}

/// Calls `0 … n-1`; `parent[c] < c`. Roots may come from different
/// conversations on one kernel.
#[derive(Clone, Debug)]
struct Forest {
    parent: Vec<Option<usize>>,
    claims: Vec<Claims>,
}

fn forest() -> impl Strategy<Value = Forest> {
    prop::collection::vec((any::<prop::sample::Index>(), any::<bool>(), call()), 1..7).prop_map(
        |nodes| {
            let parent = nodes
                .iter()
                .enumerate()
                .map(|(c, (p, root, _))| (c > 0 && !root).then(|| p.index(c)))
                .collect();
            let claims = nodes.iter().map(|(_, _, c)| declared(c)).collect();
            Forest { parent, claims }
        },
    )
}

impl Forest {
    fn is_ancestor(&self, a: usize, mut c: usize) -> bool {
        while let Some(p) = self.parent[c] {
            if p == a {
                return true;
            }
            c = p;
        }
        false
    }

    /// A call outside its parent's claims is refused, and so are the calls
    /// its subagent would have made.
    fn refused(&self, c: usize) -> bool {
        self.parent[c].is_some_and(|p| self.refused(p) || !within(&self.claims[c], &self.claims[p]))
    }

    fn can_start(&self, s: &[Phase], c: usize) -> bool {
        s[c] == Phase::Idle
            && self.parent[c].is_none_or(|p| s[p] == Phase::Held)
            && (0..s.len()).all(|x| {
                s[x] != Phase::Held
                    || !conflict(&self.claims[x], &self.claims[c])
                    || self.is_ancestor(x, c)
            })
    }

    fn can_finish(&self, s: &[Phase], c: usize) -> bool {
        s[c] == Phase::Held
            && (0..s.len()).all(|d| self.parent[d] != Some(c) || s[d] == Phase::Done)
    }

    fn steps(&self, s: &[Phase]) -> Vec<Vec<Phase>> {
        let mut next = Vec::new();
        for c in 0..s.len() {
            let to = if self.can_start(s, c) {
                Phase::Held
            } else if self.can_finish(s, c) {
                Phase::Done
            } else {
                continue;
            };
            let mut t = s.to_vec();
            t[c] = to;
            next.push(t);
        }
        next
    }
}

/// Searches every reachable state for one that has an unfinished call and
/// no step. Refused calls start as done.
fn stuck_state(f: &Forest) -> Option<Vec<Phase>> {
    let init: Vec<Phase> = (0..f.parent.len())
        .map(|c| {
            if f.refused(c) {
                Phase::Done
            } else {
                Phase::Idle
            }
        })
        .collect();
    let mut seen = HashSet::from([init.clone()]);
    let mut todo = vec![init];
    while let Some(s) = todo.pop() {
        let next = f.steps(&s);
        if next.is_empty() && s.iter().any(|&p| p != Phase::Done) {
            return Some(s);
        }
        for t in next {
            if seen.insert(t.clone()) {
                todo.push(t);
            }
        }
    }
    None
}

/// `no_exemption_deadlocks`: a call holds `workspace:*` and starts a subagent
/// whose call writes the workspace too. Without the ancestor exemption the
/// child waits for the parent's claim, and the parent waits for the child.
/// The kernel runs the child inside the parent's grant.
#[test]
fn no_exemption_deadlocks() {
    let parent = writes(&["workspace:*"]);
    let child = writes(&["workspace:*"]);

    assert!(conflict(&parent, &child));
    let s = schedule(&[Some(child.clone())], std::slice::from_ref(&parent));
    assert_eq!(s.groups, [[0]]);
    assert!(s.refused.is_empty());

    let forest = Forest {
        parent: vec![None, Some(0)],
        claims: vec![parent, child],
    };
    assert_eq!(stuck_state(&forest), None);
}

/// `no_nesting_deadlocks`: two conversations hold `/a` and `/b`, and each
/// one's subagent writes what the other holds. With the exemption alone both
/// subagents wait forever. The kernel refuses them, since neither lies
/// inside its parent's claims.
#[test]
fn no_nesting_deadlocks() {
    let (a, b) = (writes(&["file:/a"]), writes(&["file:/b"]));
    let (child_of_a, child_of_b) = (writes(&["file:/b"]), writes(&["file:/a"]));

    assert!(!conflict(&a, &b));
    assert!(conflict(&child_of_a, &b) && conflict(&child_of_b, &a));
    assert_eq!(
        schedule(&[Some(child_of_a.clone())], std::slice::from_ref(&a)).refused,
        [0]
    );
    assert_eq!(
        schedule(&[Some(child_of_b.clone())], std::slice::from_ref(&b)).refused,
        [0]
    );

    let forest = Forest {
        parent: vec![None, None, Some(0), Some(1)],
        claims: vec![a, b, child_of_a, child_of_b],
    };
    assert_eq!(stuck_state(&forest), None);
    let without_nesting = vec![Phase::Held, Phase::Held, Phase::Idle, Phase::Idle];
    assert!(forest.steps(&without_nesting).is_empty());
}
