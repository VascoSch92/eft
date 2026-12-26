//! A generator that does what a task among its inputs tells it to, in a
//! field `do`, as JSON: one function of its world for each step. So a test says what
//! a plugin tries. What each step returned is in a task that it proposes
//! after all others.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/generator" });

use harness::api::artifact_read::{events, files, get, read_file};
use harness::api::generator_settings;
use harness::api::proposer_model::{Request, complete};
use harness::api::task_types::NewFile;
use serde_json::{Value, json};

struct Told;

fn kind(name: &str) -> ArtifactKind {
    match name {
        "trajectory" => ArtifactKind::Trajectory,
        "task" => ArtifactKind::Task,
        "environment" => ArtifactKind::Environment,
        _ => ArtifactKind::Verifier,
    }
}

fn name(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Trajectory => "trajectory",
        ArtifactKind::Task => "task",
        ArtifactKind::Environment => "environment",
        ArtifactKind::Verifier => "verifier",
    }
}

/// What `step` returned, or a draft that it made.
fn call(step: &Value, drafts: &mut Vec<ArtifactDraft>) -> Value {
    let s = |key: &str| step[key].as_str().unwrap_or_default();
    let n = |key: &str| step[key].as_u64().unwrap_or_default();
    let r = ArtifactRef {
        kind: kind(s("kind")),
        digest: s("digest").into(),
    };
    match s("do") {
        "get" => match get(&r) {
            Some(a) => {
                let parents = a.parents.iter().map(|p| json!([name(p.kind), p.digest]));
                json!({"body": a.body, "parents": parents.collect::<Vec<_>>()})
            }
            None => Value::Null,
        },
        "events" => match events(&r, n("start"), n("limit") as u32) {
            Some(all) => all
                .iter()
                .map(|e| json!({"seq": e.seq, "kind": e.kind, "call": e.call, "body": e.body}))
                .collect(),
            None => Value::Null,
        },
        "files" => match files(&r) {
            Some(all) => all.iter().map(|f| json!([f.path, f.size])).collect(),
            None => Value::Null,
        },
        "read" => match read_file(&r, s("path"), n("start"), n("max") as u32) {
            Some(bytes) if bytes.len() > 1000 => json!(bytes.len()),
            Some(bytes) => json!(String::from_utf8_lossy(&bytes)),
            None => Value::Null,
        },
        "settings" => json!(generator_settings::get()),
        "ask" => {
            let reply = complete(&Request {
                messages: json!([{"role": "user", "content": "x"}]).to_string(),
                max_tokens: 10,
            });
            json!(reply.unwrap_or_else(|why| format!("no: {why}")))
        }
        // `times` the same, each with its number in the body.
        "draft" => {
            for i in 0..n("times").max(1) {
                let mut body = step["body"].clone();
                body["i"] = json!(i);
                let bytes = vec![b'x'; n("bytes") as usize];
                let file = |f: u64| NewFile {
                    path: format!("{}{f}", s("path")),
                    data: bytes.clone(),
                    executable: false,
                };
                drafts.push(ArtifactDraft {
                    kind: kind(s("kind")),
                    schema: 1,
                    body: body.to_string(),
                    files: (0..n("files")).map(file).collect(),
                });
            }
            Value::Null
        }
        "fail" => Value::Null,
        "loop" => loop {
            std::hint::black_box(0);
        },
        other => panic!("no step `{other}`"),
    }
}

impl Guest for Told {
    fn kinds() -> GeneratorKinds {
        use harness::api::task_types::ArtifactKind::*;
        GeneratorKinds {
            takes: vec![Trajectory, Task, Environment, Verifier],
            // An environment too, but it does not say so.
            makes: vec![Trajectory, Task, Verifier],
        }
    }

    fn generate(inputs: Vec<ArtifactRef>, _seed: u64) -> Result<Vec<ArtifactDraft>, String> {
        let bodies = inputs.iter().filter(|r| r.kind == ArtifactKind::Task);
        let mut told = bodies.filter_map(|r| {
            let body: Value = serde_json::from_str(&get(r)?.body).ok()?;
            serde_json::from_str::<Vec<Value>>(body["do"].as_str()?).ok()
        });
        let steps = told.next().ok_or("nothing tells it what to do")?;
        let mut drafts = Vec::new();
        let said: Vec<Value> = steps.iter().map(|step| call(step, &mut drafts)).collect();
        if steps.iter().any(|step| step["do"] == "fail") {
            return Err(json!(said).to_string());
        }
        drafts.push(ArtifactDraft {
            kind: ArtifactKind::Task,
            schema: 1,
            body: json!({"said": said}).to_string(),
            files: vec![],
        });
        Ok(drafts)
    }
}

export!(Told);
