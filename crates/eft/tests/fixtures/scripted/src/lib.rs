//! A search that does what the model tells it to: one function of its
//! world for each reply. It sends the model what the last one returned.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/search" });

use harness::api::candidates::{self, Rejection};
use harness::api::proposer_model::{Request, complete};
use harness::api::train_data::{self, Outcome, Window};
use harness::api::ledger;
use serde_json::{Value, json};

struct Scripted;

fn window(name: &str) -> Window {
    match name {
        "train" => Window::Train,
        _ => Window::Dev,
    }
}

fn outcome(o: Outcome) -> Value {
    json!({"checks": o.checks, "tokens": o.tokens})
}

fn done(r: Result<Value, String>) -> Value {
    match r {
        Ok(ok) => json!({"ok": ok}),
        Err(e) => json!({"err": e}),
    }
}

/// Calls the function that `op` names.
fn call(op: &Value) -> Value {
    let s = |key: &str| op[key].as_str().unwrap_or_default().to_string();
    match &*s("do") {
        "conversations" => json!(train_data::conversations(window(&s("window")))),
        "trace" => train_data::trace(&s("c"))
            .into_iter()
            .map(|e| json!({"kind": e.kind, "body": e.body}))
            .collect(),
        "score" => outcome(train_data::score(&s("c"), &s("at"))),
        "params" => train_data::params()
            .into_iter()
            .map(|p| json!([p.name, p.tier, p.trainable, p.crate_path]))
            .collect(),
        "source" => json!(train_data::source(&s("param"))),
        "attempts" => ledger::attempts()
            .into_iter()
            .map(|a| json!([a.id, a.param, a.state, a.reason, a.accepted]))
            .collect(),
        "new" => json!(candidates::new_candidate(&s("base"))),
        "write" => {
            let r = candidates::write(&s("cand"), &s("param"), &s("path"), &s("data"));
            done(r.map(|()| json!(null)))
        }
        "build" => done(candidates::build(&s("cand")).map(|b| json!(b.artifact_hash))),
        "eval" => candidates::eval_dev(&s("cand"), &[s("c")])
            .into_iter()
            .map(outcome)
            .collect(),
        "submit" => match candidates::submit(&s("cand"), &s("param")) {
            Ok(bit) => json!({"ok": bit}),
            Err(Rejection::BuildFailed(why)) => json!({"build": why}),
            Err(Rejection::Mechanical(why)) => json!({"mechanical": why}),
            Err(Rejection::Validator(why)) => json!({"validator": why}),
            Err(Rejection::Deferred) => json!("deferred"),
        },
        other => panic!("no function `{other}`"),
    }
}

impl Guest for Scripted {
    fn step(critiques: Vec<Critique>) -> SearchOutcome {
        let mut last: Value = critiques.iter().map(|c| c.text.clone()).collect();
        loop {
            let messages = json!([{"role": "user", "content": last.to_string()}]).to_string();
            let reply = complete(&Request {
                messages,
                max_tokens: 1000,
            });
            // With no more calls there is no more to do.
            let Ok(reply) = reply else {
                return SearchOutcome::NothingToTry;
            };
            let op: Value = serde_json::from_str(&reply).expect("JSON");
            if op["do"] == "end" {
                return SearchOutcome::NothingToTry;
            }
            last = call(&op);
        }
    }
}

export!(Scripted);
