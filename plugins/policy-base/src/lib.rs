//! Default policy: allows a call that only reads files and directories,
//! and asks about anything else: a write, a command, the network.
//!
//! No plugin knows the workspace's root, and in the kernel's claim keys
//! `workspace:*` covers every file and directory. So a read of a `file:`
//! or `dir:` key counts as a read inside the workspace.

// The generated glue for `vote-on` passes a flattened proposal.
#![allow(clippy::too_many_arguments)]

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/policy" });

use harness::api::types::{Decision, Risk};

struct PolicyBase;

impl Guest for PolicyBase {
    fn vote_on(p: Proposal) -> Vote {
        let c = &p.claims;
        let file_reads = c
            .reads
            .iter()
            .all(|k| k.starts_with("file:/") || k.starts_with("dir:/"));
        if c.writes.is_empty() && matches!(c.risk, Risk::ReadOnly) && file_reads {
            Vote::Cast((Decision::Allow, "only reads files".into()))
        } else {
            Vote::Cast((
                Decision::Ask,
                "writes, runs a command or reads more than files".into(),
            ))
        }
    }
}

export!(PolicyBase);
