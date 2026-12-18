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
        let mut v = parse("response", &body)?;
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
