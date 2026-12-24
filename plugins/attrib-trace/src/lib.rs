//! Default attributor: finds the calls that you denied in the conversations
//! that failed. It asks no model. Each critique is about the policies, and
//! its text is JSON: `{"conversation", "tool", "args"}`, with the call's
//! arguments as the text that the model wrote.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/attributor" });

use std::collections::HashMap;

use harness::api::train_data;
use harness::api::types::Event;
use serde_json::{Value, json};

/// The most conversations that it reads, the newest.
const READS: usize = 100;

struct AttribTrace;

impl Guest for AttribTrace {
    fn blame(failures: Vec<String>) -> Vec<Critique> {
        let newest = failures.len().saturating_sub(READS);
        failures[newest..]
            .iter()
            .flat_map(|c| denied(c, &train_data::trace(c)))
            .collect()
    }
}

/// A critique for each call of the conversation `c` that you denied.
fn denied(c: &str, trace: &[Event]) -> Vec<Critique> {
    let mut declared = HashMap::new();
    let mut all = Vec::new();
    for event in trace {
        let Some(call) = &event.call else { continue };
        let body: Value = serde_json::from_str(&event.body).unwrap_or_default();
        if event.kind == "call.declared" {
            declared.insert(call, (event.seq, body));
        } else if event.kind == "call.state"
            && body["state"] == "Refused"
            && body["reason"] == "denied by you"
            && let Some((seq, was)) = declared.get(call)
        {
            let text = json!({
                "conversation": c,
                "tool": was["tool"],
                "args": was["args"]["text"],
            });
            all.push(Critique {
                param: "policy".into(),
                text: text.to_string(),
                evidence: vec![*seq, event.seq],
            });
        }
    }
    all
}

export!(AttribTrace);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_call_that_you_denied_is_blamed() {
        let event = |seq, call: &str, kind: &str, body: Value| Event {
            seq,
            at_ms: 0,
            kind: kind.into(),
            call: Some(call.into()),
            body: body.to_string(),
        };
        let declared = |seq, call, command: &str| {
            let args = json!({"command": command}).to_string();
            let body = json!({"tool": "shell", "args": {"blob": "sha256:0", "text": args}});
            event(seq, call, "call.declared", body)
        };
        let refused = |seq, call, reason: &str| {
            let body = json!({"state": "Refused", "reason": reason});
            event(seq, call, "call.state", body)
        };
        let trace = [
            declared(1, "a", "rm x"),
            declared(2, "b", "rm y"),
            declared(3, "c", "ls"),
            refused(4, "b", "a policy said no"),
            refused(5, "a", "denied by you"),
            event(6, "c", "call.state", json!({"state": "Granted"})),
        ];
        let all = denied("conv", &trace);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].evidence, [1, 5]);
        let text: Value = serde_json::from_str(&all[0].text).unwrap();
        let args = r#"{"command":"rm x"}"#;
        let says = json!({"conversation": "conv", "tool": "shell", "args": args});
        assert_eq!(text, says);
    }
}
