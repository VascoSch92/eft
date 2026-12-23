//! A validator that refuses a candidate with a key in it.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/validator" });

use exports::harness::api::check::{CheckRequest, Guest, Verdict};

struct NoKeys;

impl Guest for NoKeys {
    fn check(req: CheckRequest) -> Verdict {
        let sent: serde_json::Value = serde_json::from_str(&req.payload).expect("JSON");
        let diff = sent["diff"].as_str().expect("a diff");
        let adds = |line: &str| line.starts_with('+') && line.contains("sk-");
        match diff.lines().any(adds) {
            true => Verdict::Fail(format!("a {} adds a key", req.subject)),
            false => Verdict::Pass,
        }
    }
}

export!(NoKeys);
