//! A search that does what the model tells it to: one function of its
//! world for each reply. It sends the model what the last one returned.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/task-search" });

use harness::api::candidates::{self, Rejection};
use harness::api::examples::{self, Evaluation};
use harness::api::task_types::{
    ArtifactKind, ArtifactRef, Example, RequestError, RunCase, Version,
};
use harness::api::{artifact_index, artifact_read};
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

const KINDS: [(&str, ArtifactKind); 4] = [
    ("trajectory", ArtifactKind::Trajectory),
    ("task", ArtifactKind::Task),
    ("environment", ArtifactKind::Environment),
    ("verifier", ArtifactKind::Verifier),
];

/// An artifact, as `[kind, digest]`.
fn artifact(r: &Value) -> ArtifactRef {
    let kind = KINDS.iter().find(|(name, _)| r[0] == *name);
    ArtifactRef {
        kind: kind.expect("a kind").1,
        digest: r[1].as_str().expect("a digest").into(),
    }
}

fn named(r: &ArtifactRef) -> Value {
    let kind = KINDS.iter().find(|(_, kind)| r.kind == *kind).unwrap();
    json!([kind.0, r.digest])
}

fn artifacts(all: &Value) -> Vec<ArtifactRef> {
    all.as_array().into_iter().flatten().map(artifact).collect()
}

/// An example: `[artifact]` to be replayed, or the three of a case to be run.
fn example(of: &Value) -> Example {
    match &artifacts(of)[..] {
        [one] => Example::Replay(one.clone()),
        [task, environment, verifier] => Example::Fresh(RunCase {
            task: task.clone(),
            environment: environment.clone(),
            verifier: verifier.clone(),
        }),
        _ => panic!("no example"),
    }
}

fn case(c: &RunCase) -> Value {
    json!([named(&c.task), named(&c.environment), named(&c.verifier)])
}

fn told<T>(r: Result<Vec<T>, RequestError>, show: impl Fn(T) -> Value) -> Value {
    match r {
        Ok(all) => json!({"ok": all.into_iter().map(show).collect::<Value>()}),
        Err(RequestError::Unavailable) => json!("unavailable"),
        Err(RequestError::BudgetSpent) => json!("budget-spent"),
        Err(RequestError::Refused(why)) => json!({"refused": why}),
        Err(RequestError::Failed(why)) => json!({"failed": why}),
    }
}

/// Calls the function that `op` names.
fn call(op: &Value) -> Value {
    let s = |key: &str| op[key].as_str().unwrap_or_default().to_string();
    match &*s("do") {
        // More than one for a single call of the model.
        "all" => op["ops"].as_array().unwrap().iter().map(call).collect(),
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
        "find" => {
            let kind = artifact(&json!([op["kind"], ""])).kind;
            let found = artifact_index::find(window(&s("window")), kind);
            found.iter().map(named).collect()
        }
        "cases" => {
            let cases = artifact_index::cases(window(&s("window")));
            cases.iter().map(case).collect()
        }
        "get" => json!(artifact_read::get(&artifact(&op["of"])).map(|a| a.body)),
        "events" => {
            let events = artifact_read::events(&artifact(&op["of"]), 1, 1000);
            json!(events.map(|all| all.into_iter().map(|e| e.body).collect::<Vec<_>>()))
        }
        "sample" => {
            let chosen = examples::sample(window(&s("window")), 9, 1);
            told(chosen, |e| match e {
                Example::Replay(r) => json!([named(&r)]),
                Example::Fresh(c) => case(&c),
            })
        }
        "generate" => {
            let inputs = artifacts(&op["inputs"]);
            told(examples::generate(&s("name"), &inputs, 1), |r| named(&r))
        }
        "evaluate" => {
            let version = match &*s("cand") {
                "" => Version::Main,
                cand => Version::Candidate(cand.into()),
            };
            let on: Vec<_> = op["on"].as_array().unwrap().iter().map(example).collect();
            told(examples::evaluate(&version, &on, 5), |e| match e {
                Evaluation::Replayed(o) => outcome(o),
                Evaluation::Ran(r) => json!({
                    "end": format!("{:?}", r.end),
                    "grade": r.grade.map(|g| json!([g.passed, g.checks])),
                    "trajectory": r.trajectory.as_ref().map(named),
                    "tokens": r.tokens,
                }),
            })
        }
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
