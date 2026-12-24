//! A transformer: makes one trajectory for each message of yours but the
//! first, with all that came before it.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/transformer" });

use harness::api::artifact_read::events;
use harness::api::task_types::ArtifactKind;
use serde_json::{Value, json};

struct Prefixes;

impl Guest for Prefixes {
    fn transform(input: ArtifactRef, _seed: u64) -> Result<Vec<ArtifactDraft>, String> {
        let (mut before, mut drafts) = (Vec::<Value>::new(), Vec::new());
        let mut next = 1;
        loop {
            let page = events(&input, next, 100).ok_or("the trajectory is not there")?;
            let Some(last) = page.last() else {
                return Ok(drafts);
            };
            next = last.seq + 1;
            for event in page {
                if event.kind == "input.user" && before.len() > 1 {
                    let body = json!({"source": "derived", "events": before});
                    drafts.push(ArtifactDraft {
                        kind: ArtifactKind::Trajectory,
                        schema: 1,
                        body: body.to_string(),
                        files: vec![],
                    });
                }
                // The number alone: the event stays as it is.
                before.push(json!({"seq": event.seq}));
            }
        }
    }
}

export!(Prefixes);
