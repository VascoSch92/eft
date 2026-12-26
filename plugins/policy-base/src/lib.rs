//! Default policy: allows a call that touches nothing, or that only reads
//! files and directories inside the workspace, and asks about everything
//! else: a write, a command, the network, a secret, a read anywhere else.
//!
//! The workspace's root is in the log, in the `conversation.started` event.
//! A log that doesn't start with one has no known root, so every read asks
//! (P1). The gateway keeps a read to the files it claims, whatever the
//! sandbox, and follows no symlink, so an allowed read can't leave the
//! workspace. What a read returns goes to the model's provider, so a file
//! that often holds secrets, such as `.env`, asks too. A read of a
//! directory needs no ask for the secrets below it: on a claim to a
//! directory the gateway reads no such name.

// The generated glue for `vote-on` passes a flattened proposal.
#![allow(clippy::too_many_arguments)]

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/policy" });

mod secret_names;

use harness::api::log_read;
use harness::api::types::{Decision, Risk};
use secret_names::may_hold_secret;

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

/// Whether `key` is one file below `root`, or `root` or one directory
/// below it, and no name below `root` is likely to hold a secret. A root
/// of `/` has nothing below it here, so the whole disk asks.
fn may_read(key: &str, root: &str) -> bool {
    let below = |p: &str| {
        let names = p.strip_prefix(root).and_then(|p| p.strip_prefix('/'));
        names.is_some_and(|names| {
            names
                .split('/')
                .all(|name| !matches!(name, "" | "." | "..") && !may_hold_secret(name))
        })
    };
    if let Some(p) = key.strip_prefix("file:") {
        below(p)
    } else if let Some(p) = key.strip_prefix("dir:") {
        // `dir:/w` and `dir:/w/` are one key.
        let p = p.strip_suffix('/').unwrap_or(p);
        p == root || below(p)
    } else {
        false
    }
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
    fn only_plain_directories_at_or_below_the_root_may_be_read() {
        for key in ["dir:/w/", "dir:/w", "dir:/w/src/", "dir:/w/src/deep"] {
            assert!(may_read(key, "/w"), "{key}");
        }
        for key in [
            "dir:/",
            "dir:",
            "dir:/w2/",
            "dir:/etc/",
            "dir:/w/../etc/",
            "dir:/w/./src/",
            "dir:/w//",
            "dir:/w//src/",
            "dir:w/",
        ] {
            assert!(!may_read(key, "/w"), "{key}");
        }
        assert!(!may_read("dir:/", "/"));
        assert!(!may_read("dir:/etc/", "/"));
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
            ".env.example",
            "prod.env",
            ".kube/config",
            "kubeconfig",
            "kubeconfig-prod",
            "kubeconfig.yaml",
            "kubeconfig.yml",
            "kubeconfig.conf",
            ".dockercfg",
            ".azure/accessTokens.json",
            "application_default_credentials.json",
            ".pypirc",
            ".pgpass",
            "_netrc",
            ".htpasswd",
            ".vault-token",
            ".boto",
            ".s3cfg",
            "id_dsa",
            "a.jks",
            "a.keystore",
            "a.ppk",
            "a.kdbx",
            "AuthKey.p8",
            "terraform.tfstate",
            "prod.tfvars",
            "client_secret_1.json",
            "service-account-prod.json",
            "k8s/secret.yaml",
            "secret.yml",
            "secret.json",
            "Secret.toml",
        ] {
            assert!(!may_read(&format!("file:/w/{path}"), "/w"), "{path}");
        }
        for path in [
            "secret.py",
            "kubeconfig.go",
            "kubeconfigs.md",
            "pkg/secret/store.go",
            ".docker/config.json",
            "secretary.md",
            "client_secret.rs",
            "service-account.md",
            "environment.py",
            "docker/config.json",
        ] {
            assert!(may_read(&format!("file:/w/{path}"), "/w"), "{path}");
        }
        // Nor a directory that does, or one below it.
        for path in [".git", ".ssh/", "app/secrets/", ".aws/sso/cache/"] {
            assert!(!may_read(&format!("dir:/w/{path}"), "/w"), "{path}");
        }
    }
}
