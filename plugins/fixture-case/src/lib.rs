//! A generator that makes the environment and the check of a task, for the
//! provider that plays back answers: `n.txt` has to go from 0 to 1. A word in
//! the prompt says what goes wrong with it.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/generator" });

use harness::api::artifact_read::get;
use harness::api::proposer_model::{Request, complete};
use harness::api::task_types::NewFile;
use serde_json::{Value, json};

struct Case;

fn file(path: &str, text: String) -> NewFile {
    NewFile {
        path: path.into(),
        data: text.into_bytes(),
        executable: false,
    }
}

/// The check of `task` that wants `right` in `n.txt`, named `name`.
fn check(task: &ArtifactRef, name: &str, right: &str) -> ArtifactDraft {
    let to = |n: u8| format!("--- a/n.txt\n+++ b/n.txt\n@@ -1 +1 @@\n-0\n+{n}\n");
    ArtifactDraft {
        kind: ArtifactKind::Verifier,
        schema: 1,
        body: json!({
            "task": task.digest, "commands": [["cat", "n.txt"], ["echo", "old"]],
            "prints": [right, "old\n"], "names": [name, "old"],
            "reference": "reference.patch", "wrong": ["wrong.patch"],
        })
        .to_string(),
        files: vec![file("reference.patch", to(1)), file("wrong.patch", to(2))],
    }
}

impl Guest for Case {
    fn kinds() -> GeneratorKinds {
        GeneratorKinds {
            takes: vec![ArtifactKind::Trajectory, ArtifactKind::Task],
            makes: vec![ArtifactKind::Environment, ArtifactKind::Verifier],
        }
    }

    fn generate(inputs: Vec<ArtifactRef>, _seed: u64) -> Result<Vec<ArtifactDraft>, String> {
        let of = |kind| inputs.iter().find(|r| r.kind == kind);
        let Some(task) = of(ArtifactKind::Task) else {
            return Ok(vec![]);
        };
        let body = get(task).ok_or("the task can't be read")?.body;
        let body: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
        let has = |word| body["prompt"].as_str().is_some_and(|p| p.contains(word));
        if has("asks") {
            let messages = json!([{"role": "user", "content": "x"}]).to_string();
            complete(&Request {
                messages,
                max_tokens: 10,
            })?;
        }
        if has("fails") {
            return Err(format!("there is nothing to check in {}", body["prompt"]));
        }
        let mut says = json!({
            "requires": ["scripted"], "limits": {"seconds": 60, "memory_mb": 64},
        });
        let mut files = vec![file("n.txt", "0\n".into())];
        // The files that the conversation started from, and none of its own.
        if has("snapshot") {
            says["files_from"] = of(ArtifactKind::Trajectory)
                .map(|r| r.digest.as_str())
                .into();
            files.clear();
        }
        let environment = ArtifactDraft {
            kind: ArtifactKind::Environment,
            schema: 1,
            body: says.to_string(),
            files,
        };
        let mut drafts = vec![environment];
        // It passes before anything was done.
        let right = if has("passes") { "0\n" } else { "1\n" };
        drafts.push(check(task, "new", right));
        if has("two") {
            drafts.push(check(task, "again", "1\n"));
        }
        Ok(drafts)
    }
}

export!(Case);
