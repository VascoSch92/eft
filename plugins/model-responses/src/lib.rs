//! Model adapter for OpenAI's Responses API. It only translates: the
//! gateway sends the request and adds the key.
//!
//! - OpenAI keeps nothing: each request has `store: false` and carries the
//!   whole conversation.
//! - A reply is a list of items: reasoning, which is encrypted, text and
//!   calls. They go into its `echo`, and back in the same order, so the
//!   model keeps its reasoning between steps. Only the model that wrote
//!   them gets them; another gets the text and the calls.
//! - The `call_id`, name and arguments of a call stay out of the `echo`:
//!   the message has them, with the id its result answers.
//! - What a reasoning item has as text, its summary or its content, is
//!   also returned for you to read. OpenAI sends none unless asked.
//! - A streamed reply ends with an event that holds the whole response:
//!   `piece` keeps that one, and `decode` reads it as a reply that was
//!   not streamed. The text and reasoning deltas are only shown.
//! - A reply that was cut, as at the token cap, is an error: its last call
//!   may be half written.
//! - The tools are `[{"name", "description", "parameters"}]`, with the
//!   parameters as a JSON schema, as an object or a string.
//! - The proposed calls come back as `[{"id", "tool", "args"}]`, with the
//!   arguments as a JSON string.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/model-adapter" });

use serde_json::{Value, json};

const URL: &str = "https://api.openai.com/v1/responses";

fn parse(what: &str, s: &str) -> Result<Value, String> {
    serde_json::from_str(s).map_err(|e| format!("{what}: {e}"))
}

fn tool(spec: &Value) -> Result<Value, String> {
    let parameters = match &spec["parameters"] {
        Value::String(s) => parse("tool parameters", s)?,
        other => other.clone(),
    };
    Ok(json!({
        "type": "function",
        "name": spec["name"],
        "description": spec["description"],
        "parameters": parameters,
        // Left out, OpenAI may make every optional parameter required.
        "strict": false,
    }))
}

/// The input items of the message `m`, in a request to `model`.
fn items(m: &Value, model: &str) -> Vec<Value> {
    if m["role"] == "tool" {
        return vec![json!({
            "type": "function_call_output",
            "call_id": m["tool_call_id"],
            "output": m["content"],
        })];
    }
    let calls = m["tool_calls"].as_array().into_iter().flatten();
    let mut calls = calls.map(|c| {
        json!({
            "type": "function_call",
            "call_id": c["id"],
            "name": c["function"]["name"],
            "arguments": c["function"]["arguments"],
        })
    });
    if m["echo"]["model"] == model
        && let Value::Array(echo) = &m["echo"]["value"]
    {
        let item = |i: &Value| {
            let mut i = i.clone();
            if i["type"] == "function_call" {
                let Value::Object(call) = calls.next()? else {
                    return None;
                };
                i.as_object_mut()?.extend(call);
            }
            Some(i)
        };
        return echo.iter().filter_map(item).collect();
    }
    let text =
        (!m["content"].is_null()).then(|| json!({"role": m["role"], "content": m["content"]}));
    text.into_iter().chain(calls).collect()
}

/// The text of a message item.
fn text(item: &Value) -> Result<String, String> {
    let parts = item["content"].as_array().into_iter().flatten();
    parts
        .map(|p| p["text"].as_str().or(p["refusal"].as_str()))
        .collect::<Option<_>>()
        .ok_or("response: a message part without text".into())
}

/// Whether `resp` came as an event stream: its body is then what `piece`
/// kept of it.
fn streamed(resp: &HttpResponse) -> bool {
    let is = |(n, v): &(String, String)| {
        n.eq_ignore_ascii_case("content-type") && v.starts_with("text/event-stream")
    };
    resp.headers.iter().any(is)
}

/// What a reasoning item has as text.
fn thought(item: &Value) -> Vec<String> {
    let parts = ["summary", "content"].map(|k| item[k].as_array().into_iter().flatten());
    let texts = parts
        .into_iter()
        .flatten()
        .filter_map(|p| p["text"].as_str());
    texts.map(str::to_string).collect()
}

/// One proposed call, `{"id", "tool", "args"}`, taken out of its item.
fn call(item: &mut Value) -> Result<Value, String> {
    let mut s = |field: &str| match item.as_object_mut().and_then(|o| o.remove(field)) {
        Some(Value::String(s)) => Ok(s),
        _ => Err(format!("response: a call's {field} is not a string")),
    };
    Ok(json!({"id": s("call_id")?, "tool": s("name")?, "args": s("arguments")?}))
}

fn tokens(v: &Value) -> u32 {
    v.as_u64().map_or(0, |n| n.min(u32::MAX as u64) as u32)
}

struct ModelResponses;

impl Guest for ModelResponses {
    fn encode(req: ModelRequest) -> Result<HttpRequest, String> {
        let messages = parse("messages", &req.messages)?;
        let messages = messages.as_array().ok_or("messages: not an array")?;
        let input: Vec<Value> = messages.iter().flat_map(|m| items(m, &req.model)).collect();
        let specs = parse("tools", &req.tools)?;
        let specs = specs.as_array().ok_or("tools: not an array")?;
        let mut body = json!({
            "model": req.model,
            "input": input,
            "max_output_tokens": req.max_tokens,
            "store": false,
        });
        if !specs.is_empty() {
            body["tools"] = specs.iter().map(tool).collect::<Result<_, _>>()?;
        }
        if let Some(effort) = req.effort {
            body["reasoning"] = json!({"effort": effort});
        }
        if req.streaming {
            body["stream"] = true.into();
        }
        Ok(HttpRequest {
            method: "POST".into(),
            url: URL.into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.to_string().into_bytes(),
        })
    }

    fn decode(resp: HttpResponse) -> Result<ModelResponse, String> {
        let body = String::from_utf8_lossy(&resp.body);
        if !(200..300).contains(&resp.status) {
            return Err(format!("status {}: {body}", resp.status));
        }
        let mut v = if streamed(&resp) {
            let last = body
                .lines()
                .last()
                .ok_or("the reply broke off halfway: its stream ended before it was whole")?;
            let mut event = parse("response", last)?;
            if event["type"] == "error" {
                return Err(format!("the reply broke off: {event}"));
            }
            event["response"].take()
        } else {
            parse("response", &body)?
        };
        match v["status"].as_str() {
            Some("completed") => {}
            Some("incomplete") => {
                let reason = v["incomplete_details"]["reason"].as_str().unwrap_or("");
                return Err(match reason {
                    "max_output_tokens" => "the reply, reasoning included, was cut at max_tokens: \
                                            raise it, or lower the effort"
                        .into(),
                    _ => format!("the reply was cut: {reason}"),
                });
            }
            _ => return Err(format!("response: {} {}", v["status"], v["error"])),
        }
        let output = v["output"].as_array_mut().ok_or("response: no output")?;
        let (mut texts, mut calls, mut thoughts) = (Vec::new(), Vec::new(), Vec::new());
        for item in &mut *output {
            match item["type"].as_str() {
                Some("message") => texts.push(text(item)?),
                Some("reasoning") => thoughts.extend(thought(item)),
                Some("function_call") => calls.push(call(item)?),
                _ => {}
            }
        }
        Ok(ModelResponse {
            content: texts.join("\n\n"),
            tool_calls: Value::from(calls).to_string(),
            echo: Value::from(std::mem::take(output)).to_string(),
            // These count the cached and the reasoning tokens too.
            input_tokens: tokens(&v["usage"]["input_tokens"]),
            output_tokens: tokens(&v["usage"]["output_tokens"]),
            reasoning_tokens: tokens(&v["usage"]["output_tokens_details"]["reasoning_tokens"]),
            reasoning: thoughts.join("\n\n"),
        })
    }

    fn piece(events: Vec<String>) -> Result<ModelPiece, String> {
        let (mut content, mut reasoning, mut keep) = (String::new(), String::new(), String::new());
        // Some servers end a stream with this mark, as chat completions do.
        for event in events.iter().filter(|e| *e != "[DONE]") {
            let v = parse("stream", event)?;
            let delta = v["delta"].as_str().unwrap_or("");
            match v["type"].as_str() {
                Some("response.output_text.delta" | "response.refusal.delta") => {
                    content.push_str(delta)
                }
                Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
                    reasoning.push_str(delta)
                }
                Some(
                    "response.completed" | "response.incomplete" | "response.failed" | "error",
                ) => keep = v.to_string(),
                _ => {}
            }
        }
        Ok(ModelPiece {
            content,
            reasoning,
            keep,
        })
    }
}

export!(ModelResponses);

#[cfg(test)]
mod tests {
    use super::*;

    /// The body of the request to OpenAI with `messages` to the model `m`.
    fn sent(messages: Value) -> Value {
        let req = ModelRequest {
            model: "m".into(),
            messages: messages.to_string(),
            tools: "[]".into(),
            max_tokens: 64,
            effort: None,
            streaming: false,
        };
        let http = ModelResponses::encode(req).unwrap();
        assert_eq!(http.url, "https://api.openai.com/v1/responses");
        serde_json::from_slice(&http.body).unwrap()
    }

    fn decode(status: u16, body: Value) -> Result<ModelResponse, String> {
        ModelResponses::decode(HttpResponse {
            status,
            headers: vec![],
            body: body.to_string().into_bytes(),
        })
    }

    /// The reply a stream of `events` makes, read in batches cut at
    /// `cuts`, and what was shown of it meanwhile: its text and reasoning.
    fn streamed(
        events: &[Value],
        cuts: &[usize],
    ) -> (Result<ModelResponse, String>, String, String) {
        let text = |e: &Value| e.as_str().map_or(e.to_string(), str::to_string);
        let events: Vec<String> = events.iter().map(text).collect();
        let (mut body, mut content, mut reasoning) = (String::new(), String::new(), String::new());
        let mut start = 0;
        for end in cuts.iter().copied().chain([events.len()]) {
            let piece = ModelResponses::piece(events[start..end].to_vec()).unwrap();
            start = end;
            content.push_str(&piece.content);
            reasoning.push_str(&piece.reasoning);
            assert!(!piece.keep.contains('\n'));
            // As the gateway does: what is kept, a line each.
            if !piece.keep.is_empty() {
                body.push_str(&piece.keep);
                body.push('\n');
            }
        }
        let resp = HttpResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: body.into_bytes(),
        };
        (ModelResponses::decode(resp), content, reasoning)
    }

    #[test]
    fn a_stream_is_asked_for_only_when_told() {
        let sent = |streaming| {
            let req = ModelRequest {
                model: "m".into(),
                messages: "[]".into(),
                tools: "[]".into(),
                max_tokens: 64,
                effort: None,
                streaming,
            };
            serde_json::from_slice::<Value>(&ModelResponses::encode(req).unwrap().body).unwrap()
        };
        assert_eq!(sent(true)["stream"], true);
        assert!(sent(false).get("stream").is_none());
    }

    #[test]
    fn a_streamed_reply_is_the_reply_its_last_event_holds_however_its_events_are_cut() {
        let response = json!({"id": "resp_1", "status": "completed",
            "usage": {"input_tokens": 11, "output_tokens": 9,
                      "output_tokens_details": {"reasoning_tokens": 4}},
            "output": [
                {"type": "reasoning", "id": "rs_1", "encrypted_content": "sealed",
                 "summary": [{"type": "summary_text", "text": "Two files."}]},
                {"type": "message", "id": "msg_1", "content": [
                    {"type": "output_text", "text": "I'll read both."},
                    {"type": "refusal", "text": "No."}]},
                {"type": "function_call", "id": "fc_1", "call_id": "c1", "name": "fs",
                 "arguments": "{}"}]});
        let whole = decode(200, response.clone()).unwrap();
        let delta = |kind: &str, text: &str| json!({"type": kind, "delta": text, "item_id": "x"});
        let events = [
            json!({"type": "response.created", "response": {"status": "in_progress"}}),
            json!({"type": "response.output_item.added", "item": {"type": "reasoning"}}),
            delta("response.reasoning_summary_text.delta", "Two "),
            delta("response.reasoning_summary_text.delta", "files."),
            delta("response.output_text.delta", "I'll read "),
            delta("response.output_text.delta", "both."),
            json!({"type": "response.output_text.done", "text": "I'll read both."}),
            delta("response.refusal.delta", "No."),
            delta("response.function_call_arguments.delta", "{}"),
            json!({"type": "response.completed", "response": response}),
            json!("[DONE]"),
        ];
        let n = events.len();
        let mut cuts: Vec<Vec<usize>> = vec![vec![], (1..n).collect()];
        cuts.extend((1..n).map(|a| vec![a]));
        for cuts in cuts {
            let (reply, content, reasoning) = streamed(&events, &cuts);
            let reply = reply.unwrap();
            assert_eq!(reply.content, whole.content);
            assert_eq!(
                (&reply.tool_calls, &reply.echo),
                (&whole.tool_calls, &whole.echo)
            );
            assert_eq!(reply.reasoning, "Two files.");
            assert_eq!(
                (
                    reply.input_tokens,
                    reply.output_tokens,
                    reply.reasoning_tokens
                ),
                (11, 9, 4)
            );
            // Shown meanwhile: the deltas of text and of reasoning, and no other.
            assert_eq!(
                (&*content, &*reasoning),
                ("I'll read both.No.", "Two files."),
                "{cuts:?}"
            );
        }
    }

    #[test]
    fn a_stream_that_was_cut_failed_or_never_ended_is_an_error() {
        let text = json!({"type": "response.output_text.delta", "delta": "Half"});
        let ended = |status: &str, more: Value| {
            let mut response = json!({"status": status, "output": []});
            response
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            let kind = format!("response.{status}");
            streamed(
                &[text.clone(), json!({"type": kind, "response": response})],
                &[1],
            )
        };
        let (reply, content, _) = ended(
            "incomplete",
            json!({"incomplete_details": {"reason": "max_output_tokens"}}),
        );
        assert!(reply.unwrap_err().contains("cut at max_tokens"));
        assert_eq!(content, "Half");
        let (reply, ..) = ended("failed", json!({"error": {"message": "server_error"}}));
        assert!(reply.unwrap_err().contains("server_error"));

        let error = json!({"type": "error", "code": "rate_limit", "message": "Slow down."});
        let (reply, ..) = streamed(&[text.clone(), error], &[]);
        let e = reply.unwrap_err();
        assert!(
            e.starts_with("the reply broke off: ") && e.contains("Slow down."),
            "{e}"
        );

        // The stream ended, but no event said how the reply did.
        let (reply, ..) = streamed(&[text], &[]);
        assert_eq!(
            reply.unwrap_err(),
            "the reply broke off halfway: its stream ended before it was whole"
        );
        let e = ModelResponses::piece(vec!["not json".into()]).unwrap_err();
        assert!(e.starts_with("stream: "), "{e}");
    }

    #[test]
    fn what_another_model_or_adapter_wrote_goes_as_text_and_calls() {
        let call = json!({"id": "c1", "type": "function",
                          "function": {"name": "fs", "arguments": "{}"}});
        for echo in [
            json!({"model": "other", "value": [{"type": "reasoning", "id": "rs_1"}]}),
            // As `model-http` writes it.
            json!({"model": "m", "value": {"reasoning_content": "r"}}),
        ] {
            let body = sent(json!([
                {"role": "assistant", "content": "hi", "tool_calls": [call], "echo": echo},
                {"role": "tool", "tool_call_id": "c1", "content": "out"},
                {"role": "assistant", "content": null, "tool_calls": [call]},
            ]));
            let call = json!({"type": "function_call", "call_id": "c1", "name": "fs",
                              "arguments": "{}"});
            assert_eq!(
                body["input"],
                json!([
                    {"role": "assistant", "content": "hi"},
                    call,
                    {"type": "function_call_output", "call_id": "c1", "output": "out"},
                    call,
                ])
            );
            assert!(body.get("reasoning").is_none(), "{body}");
        }
    }

    #[test]
    fn a_reply_is_its_texts_and_refusals() {
        let message = |content: Value| json!({"type": "message", "content": content});
        let m = decode(
            200,
            json!({"status": "completed", "output": [
                message(json!([{"type": "output_text", "text": "Reading"},
                               {"type": "output_text", "text": " it."}])),
                message(json!([{"type": "refusal", "refusal": "No."}])),
            ], "usage": {"input_tokens": 12, "output_tokens": 3}}),
        )
        .unwrap();
        assert_eq!(m.content, "Reading it.\n\nNo.");
        assert_eq!(m.tool_calls, "[]");
        assert_eq!((m.input_tokens, m.output_tokens), (12, 3));
    }

    #[test]
    fn the_reasoning_a_reply_shows_and_its_tokens_are_returned() {
        let usage = json!({"output_tokens": 9, "output_tokens_details": {"reasoning_tokens": 7}});
        let m = decode(
            200,
            json!({"status": "completed", "usage": usage, "output": [
                {"type": "reasoning", "encrypted_content": "sealed",
                 "summary": [{"type": "summary_text", "text": "Read it."}]},
                {"type": "reasoning",
                 "content": [{"type": "reasoning_text", "text": "Then answer."}]},
                {"type": "message", "content": [{"type": "output_text", "text": "hi"}]},
            ]}),
        )
        .unwrap();
        assert_eq!(m.reasoning, "Read it.\n\nThen answer.");
        assert_eq!((m.reasoning_tokens, m.output_tokens), (7, 9));
        assert_eq!(m.content, "hi");
        // What OpenAI sends unless asked for a summary: nothing to read.
        let m = decode(
            200,
            json!({"status": "completed", "usage": usage, "output": [
                {"type": "reasoning", "summary": [], "encrypted_content": "sealed"}]}),
        )
        .unwrap();
        assert_eq!((m.reasoning.as_str(), m.reasoning_tokens), ("", 7));
    }

    #[test]
    fn a_reply_it_cannot_read_is_an_error() {
        let refused = json!({"error": {"message": "no key"}});
        let e = decode(401, refused).unwrap_err();
        assert!(e.contains("401") && e.contains("no key"), "{e}");
        for body in [
            json!({}),
            json!({"status": "completed"}),
            json!({"status": "completed", "output": [{"type": "message", "content": [{}]}]}),
            json!({"status": "completed", "output": [
                {"type": "function_call", "call_id": "c1", "name": "fs"}]}),
            json!({"status": "completed", "output": [
                {"type": "function_call", "call_id": "c1", "name": "fs", "arguments": {}}]}),
        ] {
            assert!(decode(200, body.clone()).is_err(), "{body}");
        }
    }
}
