# Plugins

A plugin does one job for the agent. It is a small Rust crate, compiled to
WebAssembly, and its source is in `~/.eft/source/plugins/`, where you and the
agent can read it.

## The kinds

The kind says what a plugin is *allowed* to do. eft checks it when it loads the
plugin: a policy that tries to reach a file does not load at all.

| Kind | Its job | Shipped with eft |
|---|---|---|
| `messages` | builds what the model sees from the log | `context-basic` |
| `projection` | adds text to the system prompt | `context-agents-md`, for the `AGENTS.md` of the folder |
| `policy` | says yes, ask or no to each call | `policy-base` |
| `tool` | gives the agent something it can do | `tool-fs`, `tool-shell`, `tool-fetch` |
| `model-adapter` | talks to a model's server | `model-responses` or `model-http` |

Only a tool can touch files, run commands or use the network, and only through
the gateway. The others can read the log at most.

Every call to a plugin has a limit on its time, its memory and its work, and
starts afresh: a plugin remembers nothing that is not in the log.

## Who may change one

`plugin.toml` says who may change the plugin:

| Tier | Who changes it |
|---|---|
| `kernel` | only you, with a commit on `main`; no candidate can |
| `gated` | a candidate, once you say yes in `eft cand review` |
| `free` | a candidate that passes the checks |

A candidate can never take a policy out. A tool is always
`free`; what talks to the model or builds its messages is always `gated`.

## Write a plugin

All that a plugin can call is in [the plugin API](plugin-api.md).

As an example, this is a policy that refuses each command that starts with
`rm`.

**1. Make a candidate.** It is a branch of the agent, in a folder of its own:

```sh
eft cand new
```

It prints the candidate's id and its folder. Go to that folder.

**2. Write the plugin.** It needs three files.

`plugins/no-rm/Cargo.toml`:

```toml
[package]
name = "no-rm"
description = "Refuses commands that remove files."
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[dependencies]
serde_json = "1"
wit-bindgen = "0.64.1"

[workspace]
```

`plugins/no-rm/plugin.toml`:

```toml
kind = "policy"
tier = "free"
```

`plugins/no-rm/src/lib.rs`:

```rust
wit_bindgen::generate!({ path: "../../wit", world: "harness:api/policy" });

use harness::api::types::Decision;

struct NoRm;

impl Guest for NoRm {
    fn vote_on(p: Proposal) -> Vote {
        let args: serde_json::Value = serde_json::from_str(&p.args).unwrap_or_default();
        let command = args["command"].as_str().unwrap_or_default();
        if command.starts_with("rm ") {
            return Vote::Cast((Decision::Deny, "no rm".into()));
        }
        Vote::Abstain
    }
}

export!(NoRm);
```

This shows how a policy works; it is not a real protection, since a command
can remove files in many other ways.

**3. Turn it on** in `eft.toml`:

```toml
policies = ["policy-base", "no-rm"]
```

**4. Lock, commit and submit it**, with the id from step 1:

```sh
cargo generate-lockfile --manifest-path plugins/no-rm/Cargo.toml
git add .
git commit -m "Refuse rm"
eft cand submit 3f9a1c2e
```

eft builds the candidate and checks it. If it passes, it becomes the new
[version](versions.md). An open chat uses it from its next turn.
