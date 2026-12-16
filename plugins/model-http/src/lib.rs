//! Model adapter for OpenAI-compatible chat completions. It only
//! translates: the gateway sends the request and adds the key.
//!
//! - The normalized messages are chat-completion messages, so they pass
//!   through as they are.
//! - The token cap goes as `max_completion_tokens`: OpenAI's reasoning
//!   models reject the older `max_tokens`.
//! - The tools are `[{"name", "description", "parameters"}]`, with the
//!   parameters as a JSON schema, as an object or a string. Each becomes a
//!   `function` tool.
//! - The proposed calls come back as `[{"id", "tool", "args"}]`, with the
//!   arguments as a JSON string. A call without a string `id`, `name` or
//!   `arguments`, or content that is not a string, is an error.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/model-adapter" });

use serde_json::{Value, json};

const URL: &str = "https://api.openai.com/v1/chat/completions";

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

fn tokens(v: &Value) -> u32 {
    v.as_u64().map_or(0, |n| n.min(u32::MAX as u64) as u32)
}

struct ModelHttp;

impl Guest for ModelHttp {
    fn encode(req: ModelRequest) -> Result<HttpRequest, String> {
        let mut body = json!({
            "model": req.model,
            "messages": parse("messages", &req.messages)?,
            "max_completion_tokens": req.max_tokens,
        });
        let specs = parse("tools", &req.tools)?;
        let specs = specs.as_array().ok_or("tools: not an array")?;
        if !specs.is_empty() {
            body["tools"] = specs.iter().map(tool).collect::<Result<_, _>>()?;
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
        Ok(ModelResponse {
            content: content.into(),
            tool_calls: Value::from(calls).to_string(),
            input_tokens: tokens(&v["usage"]["prompt_tokens"]),
            output_tokens: tokens(&v["usage"]["completion_tokens"]),
        })
    }
}

export!(ModelHttp);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_cap_goes_as_max_completion_tokens() {
        let req = ModelRequest {
            model: "gpt-x".into(),
            messages: "[]".into(),
            tools: "[]".into(),
            max_tokens: 64,
        };
        let http = ModelHttp::encode(req).unwrap();
        let body: Value = serde_json::from_slice(&http.body).unwrap();
        assert_eq!(body["max_completion_tokens"], 64);
        assert!(body.get("max_tokens").is_none());
    }
}
