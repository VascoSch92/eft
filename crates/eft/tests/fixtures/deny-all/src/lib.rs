//! A policy that denies every call.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/policy" });

use harness::api::types::Decision;

struct DenyAll;

impl Guest for DenyAll {
    fn vote_on(p: Proposal) -> Vote {
        // The kernel proposes no call whose arguments are not JSON.
        let args: serde_json::Value = serde_json::from_str(&p.args).expect("JSON arguments");
        let reason = match args.get("op") {
            Some(_) => "deny-all denies every call",
            None => "deny-all denies every call, also one with no `op`",
        };
        Vote::Cast((Decision::Deny, reason.into()))
    }
}

export!(DenyAll);
