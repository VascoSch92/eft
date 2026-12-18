//! Model adapter for OpenAI-compatible chat completions. It only
//! translates: the gateway sends the request and adds the key.
//!
//! - The normalized messages are chat-completion messages, so they pass
//!   through as they are, but for `echo`.
//! - A reply's reasoning fields, as DeepSeek, vLLM or OpenRouter return
//!   them, go into its `echo`. They go back on its assistant message, but
//!   only to the model that wrote them: DeepSeek answers 400 if a request
//!   with tools leaves out an earlier `reasoning_content`, and another
//!   model could misread them.
//! - The token cap goes as `max_completion_tokens`: OpenAI's reasoning
//!   models reject the older `max_tokens`.
//! - The reasoning a reply has as text, in `reasoning_content` or
//!   `reasoning`, is also returned for you to read.
//! - The effort goes as `reasoning_effort`. From GPT-5.4 on, OpenAI refuses
//!   tools with any but `none` here: `model-responses` is for that.
//! - The tools are `[{"name", "description", "parameters"}]`, with the
//!   parameters as a JSON schema, as an object or a string. Each becomes a
//!   `function` tool.
//! - The proposed calls come back as `[{"id", "tool", "args"}]`, with the
//!   arguments as a JSON string. A call without a string `id`, `name` or
//!   `arguments`, or content that is not a string, is an error.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/model-adapter" });

use serde_json::{Value, json};

const URL: &str = "https://api.openai.com/v1/chat/completions";

/// The fields of a reply that hold the model's reasoning.
const REASONING: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_details"];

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
        "function": {
            "name": spec["name"],
            "description": spec["description"],
            "parameters": parameters,
        },
    }))
}

/// One proposed call, `{"id", "tool", "args"}`.
fn call(c: &Value) -> Result<Value, String> {
    let s = |v: &Value, what: &str| {
        v.as_str()
            .map(str::to_string)
            .ok_or(format!("response: a tool call's {what} is not a string"))
    };
    Ok(json!({
        "id": s(&c["id"], "id")?,
        "tool": s(&c["function"]["name"], "name")?,
        "args": s(&c["function"]["arguments"], "arguments")?,
    }))
}

/// `m` as the provider takes it: without `echo`, and with the fields it
/// holds if `model` wrote them.
fn message(mut m: Value, model: &str) -> Value {
    let Some(echo) = m.as_object_mut().and_then(|o| o.remove("echo")) else {
        return m;
    };
    if echo["model"] == model
        && let Value::Object(fields) = &echo["value"]
    {
        for (k, v) in fields {
            m[k] = v.clone();
        }
    }
    m
}

fn tokens(v: &Value) -> u32 {
    v.as_u64().map_or(0, |n| n.min(u32::MAX as u64) as u32)
}

struct ModelHttp;

impl Guest for ModelHttp {
    fn encode(req: ModelRequest) -> Result<HttpRequest, String> {
        let messages = match parse("messages", &req.messages)? {
            Value::Array(ms) => ms.into_iter().map(|m| message(m, &req.model)).collect(),
            _ => return Err("messages: not an array".into()),
        };
        let mut body = json!({
            "model": req.model,
            "messages": Value::Array(messages),
            "max_completion_tokens": req.max_tokens,
        });
        let specs = parse("tools", &req.tools)?;
        let specs = specs.as_array().ok_or("tools: not an array")?;
        if !specs.is_empty() {
            body["tools"] = specs.iter().map(tool).collect::<Result<_, _>>()?;
        }
        if let Some(effort) = req.effort {
            body["reasoning_effort"] = effort.into();
        }
        Ok(HttpRequest {
            method: "POST".into(),
            url: URL.into(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.to_string().into_bytes(),
        })
    }

    fn decode(resp: HttpResponse) -> Result<ModelResponse, String> {
        let text = String::from_utf8_lossy(&resp.body);
        if !(200..300).contains(&resp.status) {
            return Err(format!("status {}: {text}", resp.status));
        }
        let v = parse("response", &text)?;
        let message = &v["choices"][0]["message"];
        if !message.is_object() {
            return Err("response: no choices[0].message".into());
        }
        let calls = match &message["tool_calls"] {
            Value::Null => Vec::new(),
            Value::Array(calls) => calls.iter().map(call).collect::<Result<_, _>>()?,
            _ => return Err("response: tool_calls is not an array".into()),
        };
        let content = match &message["content"] {
            Value::Null => "",
            Value::String(s) => s,
            _ => return Err("response: content is not a string".into()),
        };
        let reasoning: serde_json::Map<String, Value> = REASONING
            .iter()
            .filter(|k| !message[**k].is_null())
            .map(|k| (k.to_string(), message[*k].clone()))
            .collect();
        Ok(ModelResponse {
            content: content.into(),
            tool_calls: Value::from(calls).to_string(),
            input_tokens: tokens(&v["usage"]["prompt_tokens"]),
            output_tokens: tokens(&v["usage"]["completion_tokens"]),
            reasoning_tokens: tokens(&v["usage"]["completion_tokens_details"]["reasoning_tokens"]),
            reasoning: REASONING[..2]
                .iter()
                .find_map(|k| message[*k].as_str())
                .unwrap_or("")
                .into(),
            echo: if reasoning.is_empty() {
                String::new()
            } else {
                Value::Object(reasoning).to_string()
            },
        })
    }
}

export!(ModelHttp);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_cap_and_the_effort_go_by_the_names_openai_takes() {
        let req = ModelRequest {
            model: "gpt-x".into(),
            messages: "[]".into(),
            tools: "[]".into(),
            max_tokens: 64,
            effort: Some("low".into()),
        };
        let http = ModelHttp::encode(req).unwrap();
        let body: Value = serde_json::from_slice(&http.body).unwrap();
        assert_eq!(body["max_completion_tokens"], 64);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["reasoning_effort"], "low");
    }

    #[test]
    fn reasoning_goes_back_only_to_the_model_that_wrote_it() {
        let resp = HttpResponse {
            status: 200,
            headers: vec![],
            body: br#"{"choices":[{"message":{"content":"hi","reasoning_content":"r",
                "reasoning":null,"refusal":null}}]}"#
                .to_vec(),
        };
        let echo = ModelHttp::decode(resp).unwrap().echo;
        assert_eq!(echo, r#"{"reasoning_content":"r"}"#);
        let messages = json!([
            {"role": "user", "content": "q"},
            {"role": "assistant", "content": "hi",
             "echo": {"model": "deep", "value": serde_json::from_str::<Value>(&echo).unwrap()}},
        ]);
        let sent = |model: &str| {
            let req = ModelRequest {
                model: model.into(),
                messages: messages.to_string(),
                tools: "[]".into(),
                max_tokens: 64,
                effort: None,
            };
            let http = ModelHttp::encode(req).unwrap();
            let body: Value = serde_json::from_slice(&http.body).unwrap();
            body["messages"][1].clone()
        };
        assert_eq!(
            sent("deep"),
            json!({"role": "assistant", "content": "hi", "reasoning_content": "r"})
        );
        assert_eq!(sent("other"), json!({"role": "assistant", "content": "hi"}));
        assert_eq!(
            ModelHttp::decode(HttpResponse {
                status: 200,
                headers: vec![],
                body: br#"{"choices":[{"message":{"content":"hi"}}]}"#.to_vec(),
            })
            .unwrap()
            .echo,
            ""
        );
    }

    #[test]
    fn the_reasoning_text_and_its_tokens_are_returned() {
        let decode = |message: Value, usage: Value| {
            ModelHttp::decode(HttpResponse {
                status: 200,
                headers: vec![],
                body: json!({"choices": [{"message": message}], "usage": usage})
                    .to_string()
                    .into_bytes(),
            })
            .unwrap()
        };
        let details = json!({"completion_tokens": 9,
                             "completion_tokens_details": {"reasoning_tokens": 7}});
        for field in ["reasoning_content", "reasoning"] {
            let mut message = json!({"content": "hi"});
            message[field] = "Think.".into();
            let m = decode(message, details.clone());
            assert_eq!((m.reasoning.as_str(), m.reasoning_tokens), ("Think.", 7));
            assert_eq!(m.output_tokens, 9);
        }
        // Reasoning the provider keeps to itself still shows in the count.
        let m = decode(json!({"content": "hi"}), details);
        assert_eq!((m.reasoning.as_str(), m.reasoning_tokens), ("", 7));
        let m = decode(json!({"content": "hi"}), json!({"completion_tokens": 9}));
        assert_eq!((m.reasoning.as_str(), m.reasoning_tokens), ("", 0));
    }

    #[test]
    fn every_field_that_holds_reasoning_goes_back_as_it_came() {
        for (field, value) in [
            ("reasoning_content", json!("r")),
            ("reasoning", json!("r")),
            (
                "reasoning_details",
                json!([{"type": "reasoning.text", "text": "r", "signature": "s"}]),
            ),
        ] {
            let mut message = json!({"role": "assistant", "content": "hi"});
            message[field] = value;
            let resp = HttpResponse {
                status: 200,
                headers: vec![],
                body: json!({"choices": [{"message": message}]})
                    .to_string()
                    .into_bytes(),
            };
            let echo = ModelHttp::decode(resp).unwrap().echo;
            // Empty if the field was lost: then the assert below says which.
            let echo: Value = serde_json::from_str(&echo).unwrap_or_default();
            let req = ModelRequest {
                model: "m".into(),
                messages: json!([{"role": "assistant", "content": "hi",
                    "echo": {"model": "m", "value": echo}}])
                .to_string(),
                tools: "[]".into(),
                max_tokens: 64,
                effort: None,
            };
            let http = ModelHttp::encode(req).unwrap();
            let body: Value = serde_json::from_slice(&http.body).unwrap();
            assert_eq!(body["messages"][0], message);
        }
    }
}
