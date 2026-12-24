//! A generator: shows the model a task or an environment that is there, and
//! makes a task of each line of its reply.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/generator" });

use harness::api::artifact_read::get;
use harness::api::proposer_model::{Request, complete};
use serde_json::json;

struct Asks;

impl Guest for Asks {
    fn kinds() -> GeneratorKinds {
        GeneratorKinds {
            takes: vec![ArtifactKind::Task, ArtifactKind::Environment],
            makes: vec![ArtifactKind::Task],
        }
    }

    fn generate(inputs: Vec<ArtifactRef>, seed: u64) -> Result<Vec<ArtifactDraft>, String> {
        let mut drafts = Vec::new();
        for input in &inputs {
            let from = get(input).ok_or("an input is not there")?.body;
            let ask = format!("Write tasks like this, one on each line (seed {seed}): {from}");
            let reply = complete(&Request {
                messages: json!([{"role": "user", "content": ask}]).to_string(),
                max_tokens: 1000,
            })?;
            drafts.extend(reply.lines().map(|prompt| ArtifactDraft {
                kind: ArtifactKind::Task,
                schema: 1,
                body: json!({"prompt": prompt, "needs": []}).to_string(),
                files: vec![],
            }));
        }
        Ok(drafts)
    }
}

export!(Asks);
