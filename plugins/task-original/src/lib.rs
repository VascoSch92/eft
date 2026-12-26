//! Default generator of tasks: the first message of a conversation, as you
//! wrote it. Nothing that came later is in it: no correction, no answer and
//! no output.
//!
//! What the task needs is yours to say, in `train.toml`:
//!
//! ```toml
//! [settings.task-original]
//! needs = ["python-3.13", "pytest-8"]
//! ```

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/generator" });

use harness::api::artifact_read::{events, get};
use harness::api::generator_settings;
use serde::Deserialize;
use serde_json::{Value, json};

struct TaskOriginal;

impl Guest for TaskOriginal {
    fn kinds() -> GeneratorKinds {
        GeneratorKinds {
            takes: vec![ArtifactKind::Trajectory],
            makes: vec![ArtifactKind::Task],
        }
    }

    fn generate(inputs: Vec<ArtifactRef>, _seed: u64) -> Result<Vec<ArtifactDraft>, String> {
        let settings = Settings::parse(&generator_settings::get())?;
        // All inputs are of one source, so the first will do.
        let whole = |r: &&ArtifactRef| get(r).is_some_and(|input| from_the_start(&input.body));
        let input = inputs.iter().find(whole).ok_or(NOT_WHOLE)?;
        let mut next = 1;
        loop {
            let page = events(input, next, 10).ok_or("the trajectory can't be read")?;
            next = page.last().ok_or("the conversation has no message")?.seq + 1;
            if let Some(message) = page.iter().find(|e| e.kind == "input.user") {
                return Ok(vec![ArtifactDraft {
                    kind: ArtifactKind::Task,
                    schema: 1,
                    body: json!({"prompt": prompt(&message.body)?, "needs": settings.needs})
                        .to_string(),
                    files: vec![],
                }]);
            }
        }
    }
}

export!(TaskOriginal);

const NOT_WHOLE: &str = "no recorded trajectory has the start of its conversation. A later message may \
                         correct what came before, so no task is made of it: record the \
                         conversation from its first event";

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    needs: Vec<String>,
}

impl Settings {
    fn parse(text: &str) -> Result<Settings, String> {
        serde_json::from_str(text)
            .map_err(|e| format!("[settings.task-original] in train.toml: {e}"))
    }
}

/// Whether a trajectory with this body is as it was recorded, from the first
/// event on. A transformer may have left the first message out of its own.
fn from_the_start(body: &str) -> bool {
    let body: Value = serde_json::from_str(body).unwrap_or_default();
    body["source"] == "recorded" && body["first"] == 1
}

/// The text of a message, if it is all there.
fn prompt(body: &str) -> Result<String, String> {
    let body: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let message = &body["message"];
    if message["text"].is_null() {
        return Err(
            "the first message can't be read, so no task is made of it: use another conversation"
                .into(),
        );
    }
    let text = message["text"].as_str().unwrap_or_default();
    if message["size"] != text.len() {
        return Err("the first message is too long to be read whole".into());
    }
    if text.trim().is_empty() {
        return Err("the first message is empty".into());
    }
    Ok(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_taken_whole_or_not_at_all() {
        let of = |text: &str, size: usize| {
            prompt(
                &json!({"message": {"blob": "sha256:…", "size": size, "text": text}}).to_string(),
            )
        };
        assert_eq!(of("fix é", 6).unwrap(), "fix é");
        assert!(of("fix", 6).unwrap_err().contains("too long"));
        assert!(of(" \n", 2).unwrap_err().contains("empty"));
        assert!(prompt("{}").is_err());
        let kept_back = r#"{"message": {"blob": "sha256:…", "size": 3, "text": null}}"#;
        assert!(prompt(kept_back).unwrap_err().contains("can't be read"));
    }

    #[test]
    fn what_the_task_needs_has_to_be_said() {
        let e = Settings::parse("{}").unwrap_err();
        assert!(
            e.contains("[settings.task-original]") && e.contains("`needs`"),
            "{e}"
        );
        assert!(Settings::parse(r#"{"needs": [], "need": []}"#).is_err());
        assert_eq!(Settings::parse(r#"{"needs": []}"#).unwrap().needs, [""; 0]);
    }
}
