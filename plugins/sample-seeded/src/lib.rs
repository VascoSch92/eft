//! A sampler that goes by its seed alone: the same seed on the same examples
//! gives the same answer, and another seed others. No outcome counts. An
//! example is the replay of a recorded trajectory or a fresh run of an
//! admitted case.
//!
//! eft does not ship it: it is the baseline for `sample-failures`.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/sampler" });

use harness::api::artifact_index::{cases, find};
use harness::api::artifact_read::get;
use harness::api::task_types::{ArtifactKind, ArtifactRef};
use serde_json::Value;

struct SampleSeeded;

impl Guest for SampleSeeded {
    fn sample(w: Window, want: u32, seed: u64) -> Result<Vec<Example>, String> {
        let mut found = find(w, ArtifactKind::Trajectory);
        found.retain(|r| recorded(r) == Some(true));
        let replays = found.into_iter();
        let replays = replays.map(|r| (r.digest.clone(), Example::Replay(r)));
        let runs = cases(w).into_iter().map(|case| {
            let digests = [&case.task, &case.environment, &case.verifier].map(|r| &*r.digest);
            (digests.concat(), Example::Fresh(case))
        });
        Ok(chosen(replays.chain(runs).collect(), want as usize, seed))
    }
}

export!(SampleSeeded);

/// Whether the trajectory `r` is a record of a conversation: any other has no
/// answers of yours to replay.
fn recorded(r: &ArtifactRef) -> Option<bool> {
    let body: Value = serde_json::from_str(&get(r)?.body).ok()?;
    Some(body["source"] == "recorded")
}

/// `want` of these at most. Each has a name of its own.
fn chosen<T>(mut all: Vec<(String, T)>, want: usize, seed: u64) -> Vec<T> {
    all.sort_by_cached_key(|(name, _)| (place(name, seed), name.clone()));
    all.into_iter().take(want).map(|(_, x)| x).collect()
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
    fn the_seed_alone_chooses() {
        let all = || -> Vec<_> { (0..20).map(|n| (format!("{n}"), n)).collect() };
        let mut other = all();
        other.reverse();
        assert_eq!(chosen(all(), 6, 1), chosen(other, 6, 1));
        assert_ne!(chosen(all(), 6, 1), chosen(all(), 6, 2));
        assert_eq!(chosen(all(), 6, 1).len(), 6);
        assert_eq!(chosen(all(), 99, 1).len(), 20);
    }
}
