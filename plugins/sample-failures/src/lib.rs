//! Default sampler: prefers what comes from a conversation that fails with
//! the policies of `main`, by any check. If there is less of it than was
//! asked for, others follow. The seed orders each of the two parts, so the
//! same seed on the same examples gives the same answer.
//!
//! An example is the replay of a recorded trajectory or a fresh run of an
//! admitted case. A replay costs nothing. This sampler does not weigh that.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/sampler" });

use std::collections::HashMap;

use harness::api::artifact_index::{cases, find};
use harness::api::artifact_read::get;
use harness::api::task_types::{ArtifactKind, ArtifactRef};
use harness::api::train_data::{conversations, score};
use serde_json::Value;

struct SampleFailures;

impl Guest for SampleFailures {
    fn sample(w: Window, want: u32, seed: u64) -> Result<Vec<Example>, String> {
        let seen = conversations(w);
        let mut fails = HashMap::new();
        let mut failed = |conversation: Option<String>| {
            let Some(c) = conversation.filter(|c| seen.contains(c)) else {
                return false;
            };
            let fails = fails.entry(c);
            *fails.or_insert_with_key(|c| score(c, "main").checks.iter().any(|check| !check.1))
        };
        let mut all = Vec::new();
        for r in find(w, ArtifactKind::Trajectory) {
            // What was made from another one, or by a run, has no answers of
            // yours to replay.
            if let Some(conversation) = recorded(&r) {
                let name = r.digest.clone();
                all.push((failed(Some(conversation)), name, Example::Replay(r)));
            }
        }
        for case in cases(w) {
            let digests = [&case.task, &case.environment, &case.verifier].map(|r| &*r.digest);
            let name = digests.concat();
            let failed = failed(source(&case.task));
            all.push((failed, name, Example::Fresh(case)));
        }
        Ok(chosen(all, want as usize, seed))
    }
}

export!(SampleFailures);

/// The conversation that the trajectory `r` is a record of.
fn recorded(r: &ArtifactRef) -> Option<String> {
    let body: Value = serde_json::from_str(&get(r)?.body).ok()?;
    let recorded = body["source"] == "recorded";
    Some(body["conversation"].as_str().filter(|_| recorded)?.into())
}

/// The conversation that `r` was made from. All its parents have the same.
fn source(r: &ArtifactRef) -> Option<String> {
    let mut r = r.clone();
    loop {
        if r.kind == ArtifactKind::Trajectory
            && let Some(conversation) = recorded(&r)
        {
            return Some(conversation);
        }
        r = get(&r)?.parents.into_iter().next()?;
    }
}

/// `want` of these at most, those that failed first. Each has a name of its
/// own.
fn chosen<T>(mut all: Vec<(bool, String, T)>, want: usize, seed: u64) -> Vec<T> {
    all.sort_by_cached_key(|(failed, name, _)| (!failed, place(name, seed), name.clone()));
    all.into_iter().take(want).map(|(_, _, x)| x).collect()
}

/// Where the seed puts `name`: FNV-1a of the two.
fn place(name: &str, seed: u64) -> u64 {
    let bytes = seed.to_le_bytes().into_iter().chain(name.bytes());
    bytes.fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::chosen;

    #[test]
    fn what_failed_comes_first_and_the_seed_orders_the_rest() {
        let all = || -> Vec<(bool, String, u32)> {
            (0..20).map(|n| (n % 5 == 0, format!("{n}"), n)).collect()
        };
        for seed in 0..9 {
            let some = chosen(all(), 6, seed);
            assert_eq!(some, chosen(all(), 6, seed));
            assert_eq!(some.len(), 6);
            let mut failed = some[..4].to_vec();
            failed.sort();
            assert_eq!(failed, [0, 5, 10, 15], "{seed}");
        }
        assert_ne!(chosen(all(), 6, 1), chosen(all(), 6, 2));
        assert!(chosen(all(), 0, 1).is_empty());
        assert_eq!(chosen(all(), 99, 1).len(), 20);
    }
}
