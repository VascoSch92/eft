//! Default policy: allows a call that touches nothing, and asks about
//! everything else: a read, a write, a command, the network, a secret.
//!
//! The workspace's root is in the log, in the `conversation.started`
//! event, so a read inside it could be told apart from a read of `/` or of
//! `~/.ssh`. But the `none` sandbox confines nothing, and with it every
//! effect asks (docs/14), so every read asks too (P1).

// The generated glue for `vote-on` passes a flattened proposal.
#![allow(clippy::too_many_arguments)]

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/policy" });

use harness::api::types::{Decision, Risk};

struct PolicyBase;

impl Guest for PolicyBase {
    fn vote_on(p: Proposal) -> Vote {
        let c = &p.claims;
        if c.reads.is_empty() && c.writes.is_empty() && matches!(c.risk, Risk::ReadOnly) {
            Vote::Cast((Decision::Allow, "touches nothing".into()))
        } else {
            Vote::Cast((Decision::Ask, "reads, writes or runs something".into()))
        }
    }
}

export!(PolicyBase);
