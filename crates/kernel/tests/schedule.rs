//! The scheduler's rules as property tests, checked against a hand-written
//! table of what each key names, and the claims counterexamples of
//! `formal/lean/HarnessProgress.lean`.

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
    "host:api.example.com.",
    "host:other.example.com",
    "host:api.example.com:443",
    "secret:k",
    "secret:K",
    "secret:",
    "net:",
    "file:a/x",
    "file:/a/../c",
    "dir:/a//b/",
    "dir:",
    "*",
];

/// Every path the table knows. `/a/*` stands for anything else below `/a`
/// that no file key names, so only a directory key names it.
const PATHS: &[&str] = &[
    "/a", "/a/x", "/a/b", "/a/b/y", "/ab", "/ab/z", "/c", "/a/*", "/a/b/*", "/ab/*", "/*",
];

/// What a test key names, written out by hand. A malformed or unknown key
/// names everything, `"elsewhere"` included, which no other key names.
fn resources(key: &str) -> Vec<&'static str> {
    match key {
        "workspace:*" | "dir:/" => PATHS.to_vec(),
        "dir:/a" | "dir:/a/" => vec!["/a", "/a/x", "/a/b", "/a/b/y", "/a/*", "/a/b/*"],
        "dir:/a/b/" => vec!["/a/b", "/a/b/y", "/a/b/*"],
        "dir:/ab/" => vec!["/ab", "/ab/z", "/ab/*"],
        "file:/a" => vec!["/a"],
        "file:/a/x" => vec!["/a/x"],
        "file:/a/b/y" => vec!["/a/b/y"],
        "file:/ab/z" => vec!["/ab/z"],
        "file:/c" => vec!["/c"],
        "host:api.example.com" | "host:API.example.com" | "host:api.example.com." => {
            vec!["api.example.com"]
        }
        "host:other.example.com" => vec!["other.example.com"],
        "secret:k" => vec!["the secret k"],
        "secret:K" => vec!["the secret K"],
        _ => [
            PATHS,
            &[
                "api.example.com",
                "other.example.com",
                "the secret k",
                "the secret K",
                "elsewhere",
            ],
        ]
        .concat(),
    }
}

fn named<'a>(keys: impl IntoIterator<Item = &'a String>) -> HashSet<&'static str> {
    keys.into_iter().flat_map(|k| resources(k)).collect()
}

/// The keys of a grant that are well formed. A malformed one covers nothing.
fn well_formed(keys: &[String]) -> impl Iterator<Item = &String> {
    keys.iter().filter(|k| !resources(k).contains(&"elsewhere"))
}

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

fn claim(reads: &[&str], writes: &[&str]) -> Claims {
    let own = |ks: &[&str]| ks.iter().map(|k| k.to_string()).collect();
    Claims {
        reads: own(reads),
        writes: own(writes),
        risk: Risk::Reversible,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    /// Two calls conflict exactly when one writes a resource the other
    /// reads or writes.
    #[test]
    fn calls_conflict_exactly_when_one_writes_what_the_other_touches(a in claims(), b in claims()) {
        let touched = |c: &Claims| named(c.reads.iter().chain(&c.writes));
        let shared = !named(&a.writes).is_disjoint(&touched(&b))
            || !named(&b.writes).is_disjoint(&named(&a.reads));
        prop_assert_eq!(conflict(&a, &b), shared);
    }

    /// A call lies inside a grant exactly when it reads only what the
    /// grant's well-formed keys name, and writes only what they let it write.
    #[test]
    fn a_call_is_within_a_grant_exactly_when_the_grant_names_all_it_touches(
        child in claims(),
        grant in claims(),
    ) {
        let readable = named(well_formed(&grant.reads).chain(well_formed(&grant.writes)));
        let writable = named(well_formed(&grant.writes));
        let expected = named(&child.reads).is_subset(&readable)
            && named(&child.writes).is_subset(&writable);
        prop_assert_eq!(within(&child, &grant), expected);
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

    /// A call runs in the group right after the last earlier call it
    /// conflicts with, or first. So conflicting calls keep model order, and
    /// nothing waits longer than it must.
    #[test]
    fn each_call_runs_right_after_its_last_conflict(calls in calls(), held in ancestors()) {
        let s = schedule(&calls, &held);
        let group_of = |i: usize| s.groups.iter().position(|g| g.contains(&i));
        for j in (0..calls.len()).filter(|j| !s.refused.contains(j)) {
            let expected = (0..j)
                .filter(|i| !s.refused.contains(i))
                .filter(|&i| conflict(&declared(&calls[i]), &declared(&calls[j])))
                .map(|i| group_of(i).unwrap() + 1)
                .max()
                .unwrap_or(0);
            prop_assert_eq!(group_of(j), Some(expected));
        }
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

    /// A missing declaration conflicts with every call that touches
    /// anything, and no grant lets a subagent make such a call (P1, I7).
    #[test]
    fn a_missing_declaration_conflicts_with_everything(c in claims(), grant in claims()) {
        let touches = !c.reads.is_empty() || !c.writes.is_empty();
        prop_assert_eq!(conflict(&undeclared(), &c), touches);
        prop_assert!(!within(&undeclared(), &grant));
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
}

/// Spellings that may name the same file or host conflict. Inside a grant,
/// a path must be spelled exactly.
#[test]
fn spellings_of_one_resource_conflict() {
    let same = [
        ("file:/a/X", "file:/a/x"),
        ("dir:/A/", "file:/a/x"),
        ("file:/caf\u{e9}", "file:/cafe\u{301}"),
        ("host:x.example.com", "host:X.example.com."),
        ("host:x.example.com", "host:x.example.com:443"),
        ("host:x.example.com", "host:b\u{fc}cher.de"),
    ];
    for (a, b) in same {
        assert!(conflict(&claim(&[], &[a]), &claim(&[b], &[])), "{a} vs {b}");
    }
    assert!(!conflict(
        &claim(&[], &["file:/a/x"]),
        &claim(&["file:/ab"], &[])
    ));
    assert!(within(
        &claim(&[], &["file:/a/x"]),
        &claim(&[], &["dir:/a/"])
    ));
    assert!(!within(
        &claim(&[], &["file:/A/x"]),
        &claim(&[], &["dir:/a/"])
    ));
}

/// A listing or a search reads a directory and writes nothing, so any
/// number of them share a group, whichever directories they read. A write
/// at or below one of the directories waits for them.
#[test]
fn two_searches_share_a_group() {
    let search = |dir: &str| Some(claim(&[dir], &[]));
    let calls = [search("dir:/w/"), search("dir:/w/src/"), search("dir:/w/")];
    assert_eq!(schedule(&calls, &[]).groups, [[0, 1, 2]]);

    let read = Some(claim(&["file:/w/src/a.rs"], &[]));
    let edit = Some(claim(&[], &["file:/w/src/a.rs"]));
    let elsewhere = Some(claim(&[], &["file:/v/b.rs"]));
    let calls = [
        search("dir:/w/"),
        search("dir:/w/src/"),
        read,
        edit,
        elsewhere,
    ];
    let s = schedule(&calls, &[]);
    assert_eq!(s.groups, [vec![0, 1, 2, 4], vec![3]]);
    assert!(s.refused.is_empty());
}

/// `no_exemption_deadlocks`: a call holds `workspace:*` and starts a subagent
/// whose call writes the workspace too. Without the ancestor exemption the
/// child waits for the parent's claim, and the parent waits for the child.
/// The kernel runs the child inside the parent's grant.
#[test]
fn no_exemption_deadlocks() {
    let parent = claim(&[], &["workspace:*"]);
    let child = claim(&[], &["workspace:*"]);

    assert!(conflict(&parent, &child));
    let s = schedule(&[Some(child)], std::slice::from_ref(&parent));
    assert_eq!(s.groups, [[0]]);
    assert!(s.refused.is_empty());
}

/// `no_nesting_deadlocks`: two conversations hold `/a` and `/b`, and each
/// one's subagent writes what the other holds. With the exemption alone,
/// each subagent waits for the other conversation's call, which waits for
/// its own subagent. The kernel refuses both, since neither lies inside its
/// parent's claims.
#[test]
fn no_nesting_deadlocks() {
    let (a, b) = (claim(&[], &["file:/a"]), claim(&[], &["file:/b"]));
    let (child_of_a, child_of_b) = (claim(&[], &["file:/b"]), claim(&[], &["file:/a"]));

    assert!(!conflict(&a, &b));
    assert!(conflict(&child_of_a, &b) && conflict(&child_of_b, &a));
    assert_eq!(schedule(&[Some(child_of_a)], &[a]).refused, [0]);
    assert_eq!(schedule(&[Some(child_of_b)], &[b]).refused, [0]);
}
