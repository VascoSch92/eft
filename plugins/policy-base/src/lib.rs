//! Default policy: allows a call that touches nothing, or that only reads
//! files inside the workspace, and asks about everything else: a write, a
//! command, the network, a secret, a read anywhere else.
//!
//! The workspace's root is in the log, in the `conversation.started` event.
//! A log that doesn't start with one has no known root, so every read asks
//! (P1). The gateway keeps a read to the files it claims, whatever the
//! sandbox, and follows no symlink, so an allowed read can't leave the
//! workspace. What a read returns goes to the model's provider, so a file
//! that often holds secrets, such as `.env`, asks too.

// The generated glue for `vote-on` passes a flattened proposal.
#![allow(clippy::too_many_arguments)]

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/policy" });

use harness::api::log_read;
use harness::api::types::{Decision, Risk};

struct PolicyBase;

impl Guest for PolicyBase {
    fn vote_on(p: Proposal) -> Vote {
        let c = &p.claims;
        let only_reads = c.writes.is_empty() && matches!(c.risk, Risk::ReadOnly);
        if only_reads && c.reads.is_empty() {
            return Vote::Cast((Decision::Allow, "touches nothing".into()));
        }
        if only_reads && workspace().is_some_and(|w| c.reads.iter().all(|k| may_read(k, &w))) {
            return Vote::Cast((Decision::Allow, "reads inside the workspace".into()));
        }
        Vote::Cast((Decision::Ask, "reads, writes or runs something".into()))
    }
}

/// The workspace's root, from the conversation's first event.
fn workspace() -> Option<String> {
    let first = log_read::read(1, 1).pop()?;
    if first.kind != "conversation.started" {
        return None;
    }
    let body: serde_json::Value = serde_json::from_str(&first.body).ok()?;
    Some(body["workspace"].as_str()?.into())
}

/// Whether `key` is one file below `root` that is not likely to hold a
/// secret. A root of `/` has no file below it here, so the whole disk asks.
fn may_read(key: &str, root: &str) -> bool {
    let path = key
        .strip_prefix("file:")
        .and_then(|p| p.strip_prefix(root))
        .and_then(|p| p.strip_prefix('/'));
    path.is_some_and(|p| {
        p.split('/')
            .all(|name| !matches!(name, "" | "." | "..") && !may_hold_secret(name))
    })
}

/// Whether a file or directory with this name often holds secrets.
fn may_hold_secret(name: &str) -> bool {
    const NAMES: [&str; 7] = [
        ".aws",
        ".git",
        ".git-credentials",
        ".gnupg",
        ".netrc",
        ".npmrc",
        ".ssh",
    ];
    const STARTS: [&str; 6] = [
        ".env",
        "credentials",
        "id_ecdsa",
        "id_ed25519",
        "id_rsa",
        "secrets",
    ];
    const ENDS: [&str; 4] = [".key", ".p12", ".pem", ".pfx"];
    let name = name.to_lowercase();
    NAMES.contains(&name.as_str())
        || STARTS.iter().any(|s| name.starts_with(s))
        || ENDS.iter().any(|e| name.ends_with(e))
}

export!(PolicyBase);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_files_below_the_root_may_be_read() {
        for key in ["file:/w/a.rs", "file:/w/src/main.rs", "file:/w/.gitignore"] {
            assert!(may_read(key, "/w"), "{key}");
        }
        for key in [
            "file:/w",
            "file:/w/",
            "file:/w2/a",
            "file:/etc/passwd",
            "file:/w/../etc/passwd",
            "file:/w/./a",
            "file:/w//a",
            "dir:/w/",
            "workspace:*",
            "host:example.com",
            "secret:api",
            "*",
        ] {
            assert!(!may_read(key, "/w"), "{key}");
        }
        assert!(!may_read("file:/etc/passwd", "/"));
    }

    #[test]
    fn a_file_that_often_holds_secrets_may_not() {
        for path in [
            ".env",
            ".env.local",
            ".ENV",
            "app/.envrc",
            ".git/config",
            ".aws/credentials",
            ".ssh/config",
            "secrets.toml",
            "credentials.json",
            "tls/server.pem",
            "tls/server.key",
            "id_ed25519",
        ] {
            assert!(!may_read(&format!("file:/w/{path}"), "/w"), "{path}");
        }
    }
}
