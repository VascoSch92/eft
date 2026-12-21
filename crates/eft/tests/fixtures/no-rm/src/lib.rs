//! A policy that denies a command that removes files, and says how far it
//! read the log. It leaves every other call to the other policies, and
//! fails on the command `true`.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/policy" });

use harness::api::log_read;
use harness::api::types::Decision;

struct NoRm;

impl Guest for NoRm {
    fn vote_on(p: Proposal) -> Vote {
        // The kernel proposes no call whose arguments are not JSON.
        let args: serde_json::Value = serde_json::from_str(&p.args).expect("JSON arguments");
        let command = args["command"].as_str().unwrap_or_default();
        assert_ne!(command, "true", "no-rm fails on this command");
        if !command.starts_with("rm ") {
            return Vote::Abstain;
        }
        let head = log_read::head();
        let after = log_read::read(head + 1, 100).len();
        let reason = format!("no rm: the log is read to {head}, and {after} events after it");
        Vote::Cast((Decision::Deny, reason))
    }
}

export!(NoRm);
