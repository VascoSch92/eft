//! A generator: the first message of a trajectory is the task. It asks no
//! model.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/generator" });

use harness::api::artifact_read::events;
use serde_json::{Value, json};

struct First;

impl Guest for First {
    fn kinds() -> GeneratorKinds {
        GeneratorKinds {
            takes: vec![ArtifactKind::Trajectory],
            makes: vec![ArtifactKind::Task],
        }
    }

    fn generate(inputs: Vec<ArtifactRef>, _seed: u64) -> Result<Vec<ArtifactDraft>, String> {
        let input = inputs.first().ok_or("no trajectory")?;
        let mut next = 1;
        loop {
            let page = events(input, next, 10).ok_or("the trajectory is not there")?;
            next = page.last().ok_or("it has no message")?.seq + 1;
            let Some(event) = page.iter().find(|e| e.kind == "input.user") else {
                continue;
            };
            let body: Value = serde_json::from_str(&event.body).map_err(|e| e.to_string())?;
            let prompt = &body["message"]["text"];
            return Ok(vec![ArtifactDraft {
                kind: ArtifactKind::Task,
                schema: 1,
                body: json!({"prompt": prompt, "needs": []}).to_string(),
                files: vec![],
            }]);
        }
    }
}

export!(First);
