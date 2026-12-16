//! Default context: the system prompt, then the most recent events that
//! fit in the token budget, oldest first, one per line. A token counts as
//! four bytes.
//!
//! Each line shows an event's seq, kind, `call=<id>` if it has one, and
//! body. Event bodies hold payloads by reference (F1): each reference is
//! replaced by the payload's text, cut to `BLOB_BYTES`, or by `null` if it
//! is gone.
//!
//! The model calls' own requests and replies are left out: a request holds
//! an earlier view, and a reply is in `model.response` already.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/projection" });

use std::collections::HashSet;

use harness::api::log_read;
use serde_json::Value;

const SYSTEM: &str = "You are eft, a coding agent working in the user's workspace. \
Use the tools to read and change files and to run commands. \
Each call says what it will touch, and some calls wait for the user's approval.";

/// Events read at a time, going back from the newest.
const PAGE: u64 = 64;

/// The most of one payload a line shows.
const BLOB_BYTES: u32 = 4096;

/// The tool a model call is logged under.
const MODEL_TOOL: &str = "model";

/// `body` with each blob reference, `{"blob": "sha256:…", "size": n}`,
/// replaced by the blob's text. A body without one is left as it is.
fn inline(body: &str) -> String {
    fn walk(v: &mut Value) -> bool {
        match v {
            Value::Object(o) => {
                if let (2, Some(Value::String(digest)), true) =
                    (o.len(), o.get("blob"), o.contains_key("size"))
                {
                    let text = log_read::blob(digest, BLOB_BYTES);
                    *v = text.map_or(Value::Null, Value::String);
                    return true;
                }
                o.values_mut().fold(false, |found, v| walk(v) | found)
            }
            Value::Array(a) => a.iter_mut().fold(false, |found, v| walk(v) | found),
            _ => false,
        }
    }
    let Ok(mut v) = serde_json::from_str::<Value>(body) else {
        return body.to_string();
    };
    if walk(&mut v) {
        v.to_string()
    } else {
        body.to_string()
    }
}

struct ContextBasic;

impl Guest for ContextBasic {
    fn view(at: Seqno, budget_tokens: u32) -> String {
        // `usize` is 32 bits on wasm32.
        let budget = (budget_tokens as usize).saturating_mul(4);
        if SYSTEM.len() >= budget {
            return SYSTEM[..budget].to_string();
        }
        let mut left = budget - SYSTEM.len();
        let mut lines = Vec::new();
        // The replies already shown, newest first: a model call's result
        // comes before its `model.response` and holds the same blob.
        let mut replies = HashSet::new();
        let mut end = log_read::head().min(at);
        'pages: while end > 0 {
            let start = end.saturating_sub(PAGE - 1).max(1);
            for e in log_read::read(start, (end - start + 1) as u32).iter().rev() {
                let body: Value = serde_json::from_str(&e.body).unwrap_or(Value::Null);
                match e.kind.as_str() {
                    "call.proposed" | "call.declared" if body["tool"] == MODEL_TOOL => continue,
                    "model.response" => {
                        if let Some(blob) = body["response"]["blob"].as_str() {
                            replies.insert(blob.to_owned());
                        }
                    }
                    "call.result"
                        if body["output"]["blob"]
                            .as_str()
                            .is_some_and(|b| replies.contains(b)) =>
                    {
                        continue;
                    }
                    _ => {}
                }
                let call = e
                    .call
                    .as_ref()
                    .map_or(String::new(), |c| format!("call={c} "));
                let line = format!("\n{} {} {call}{}", e.seq, e.kind, inline(&e.body));
                if line.len() > left {
                    break 'pages;
                }
                left -= line.len();
                lines.push(line);
            }
            end = start - 1;
        }
        let mut out = SYSTEM.to_string();
        out.extend(lines.into_iter().rev());
        out
    }
}

export!(ContextBasic);
