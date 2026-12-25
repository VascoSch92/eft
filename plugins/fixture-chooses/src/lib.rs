//! A sampler that does what the source of the parameter `does` says, as
//! JSON: a list of functions of its world. So a test says what a plugin
//! tries. If the last step is `choose` it chooses that, and else its error is
//! what each step returned, as JSON.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/sampler" });

use harness::api::artifact_index::{cases, find};
use harness::api::artifact_read::{events, files, get, read_file};
use harness::api::task_types::{ArtifactKind, ArtifactRef, RunCase};
use harness::api::train_data::source;
use serde_json::{Value, json};

struct Chooses;

fn kind(name: &str) -> ArtifactKind {
    match name {
        "trajectory" => ArtifactKind::Trajectory,
        "task" => ArtifactKind::Task,
        "environment" => ArtifactKind::Environment,
        "verifier" => ArtifactKind::Verifier,
        other => panic!("no kind `{other}`"),
    }
}

fn window(step: &Value) -> Window {
    match step["window"].as_str() {
        Some("train") => Window::Train,
        Some("dev") => Window::Dev,
        other => panic!("no window {other:?}"),
    }
}

/// `["task", "sha256:…"]`
fn named(r: &Value) -> ArtifactRef {
    ArtifactRef {
        kind: kind(r[0].as_str().unwrap_or_default()),
        digest: r[1].as_str().unwrap_or_default().into(),
    }
}

/// One of them is a replay, and three are a case.
fn example(refs: &Value) -> Example {
    match refs.as_array().map(Vec::as_slice) {
        Some([one]) => Example::Replay(named(one)),
        Some([task, environment, verifier]) => Example::Fresh(RunCase {
            task: named(task),
            environment: named(environment),
            verifier: named(verifier),
        }),
        _ => panic!("no example {refs}"),
    }
}

fn call(step: &Value) -> Value {
    let r = || named(&step["of"]);
    match step["do"].as_str().unwrap_or_default() {
        "find" => {
            let found = find(
                window(step),
                kind(step["kind"].as_str().unwrap_or_default()),
            );
            found.into_iter().map(|r| json!(r.digest)).collect()
        }
        "cases" => {
            let case = |c: RunCase| json!([c.task.digest, c.environment.digest, c.verifier.digest]);
            cases(window(step)).into_iter().map(case).collect()
        }
        "get" => json!(get(&r()).map(|a| a.body)),
        "events" => {
            let all = events(&r(), 1, 100);
            json!(all.map(|all| all.into_iter().map(|e| e.body).collect::<Vec<_>>()))
        }
        "files" => {
            let all = files(&r());
            json!(all.map(|all| all.into_iter().map(|f| f.path).collect::<Vec<_>>()))
        }
        "read" => {
            let path = step["path"].as_str().unwrap_or_default();
            let bytes = read_file(&r(), path, 0, 1000);
            json!(bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
        }
        other => panic!("no step `{other}`"),
    }
}

impl Guest for Chooses {
    fn sample(_w: Window, _want: u32, _seed: u64) -> Result<Vec<Example>, String> {
        let steps: Vec<Value> = serde_json::from_str(&source("does")).map_err(|e| e.to_string())?;
        let mut said = Vec::new();
        for step in &steps {
            if step["do"] == "choose" {
                let all = step["all"].as_array().ok_or("no list `all`")?;
                return Ok(all.iter().map(example).collect());
            }
            said.push(call(step));
        }
        Err(Value::from(said).to_string())
    }
}

export!(Chooses);
