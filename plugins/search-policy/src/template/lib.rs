//! A learned policy: refuses each call that the rule in `rule.json` is
//! about, and leaves every other call to the other policies.

// The generated glue for `vote-on` passes a flattened proposal.
#![allow(clippy::too_many_arguments)]

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/policy" });

mod rule;

use harness::api::types::Decision;
use rule::Rule;

struct Learned;

impl Guest for Learned {
    fn vote_on(p: Proposal) -> Vote {
        let rule = Rule::parse(include_str!("rule.json")).expect("a rule");
        if rule.is_about(&p.tool, &p.args) {
            let why = format!("you denied `{}` before", rule.text);
            return Vote::Cast((Decision::Deny, why));
        }
        Vote::Abstain
    }
}

export!(Learned);
