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
//! - A streamed reply comes as chunks. `piece` joins the chunks it gets
//!   into one that says the same, and `decode` joins those: texts end to
//!   end, a call's pieces by its `index`, and reasoning details as
//!   OpenRouter's own client does (ai-sdk-provider, main at 7a235a4): a
//!   text or a summary goes on the one before it, and a signed text ends
//!   its block. The usage is asked for, since OpenAI leaves it out of a
//!   stream otherwise.
//! - A stream says that it is whole with a `finish_reason`, with `[DONE]`, or
//!   with both: some servers send only one. Without either it broke off.
//! - The effort goes as `reasoning_effort`. From GPT-5.4 on, OpenAI refuses
//!   tools with any but `none` here: `model-responses` is for that.
//! - The tools are `[{"name", "description", "parameters"}]`, with the
//!   parameters as a JSON schema, as an object or a string. Each becomes a
//!   `function` tool.
//! - The proposed calls come back as `[{"id", "tool", "args"}]`, with the
//!   arguments as a JSON string. A call without a string `id`, `name` or
//!   `arguments`, or content that is not a string, is an error.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/model-adapter" });

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

const URL: &str = "https://api.openai.com/v1/chat/completions";

/// The fields of a reply that hold the model's reasoning.
const REASONING: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_details"];

/// The event that ends a stream. It is no chunk: of it `join` keeps `done`.
const DONE: &str = "[DONE]";

/// The loop reads the start of it, and then asks the model again.
const NOT_WHOLE: &str = "the reply broke off halfway: its stream ended before it was whole. If this \
    server never marks the end of a stream, set `stream = false` in [model]";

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

/// The reasoning `message` has as text.
fn thought(message: &Value) -> String {
    if let Some(text) = REASONING[..2].iter().find_map(|k| message[*k].as_str()) {
        return text.into();
    }
    let details = message[REASONING[2]].as_array().into_iter().flatten();
    details
        .filter_map(|d| d["text"].as_str().or(d["summary"].as_str()))
        .collect()
}

/// Whether `resp` came as an event stream: its body is then what `piece`
/// kept of it.
fn streamed(resp: &HttpResponse) -> bool {
    let is = |(n, v): &(String, String)| {
        n.eq_ignore_ascii_case("content-type") && v.starts_with("text/event-stream")
    };
    resp.headers.iter().any(is)
}

fn unset(v: &Value) -> bool {
    v.as_str().is_none_or(str::is_empty)
}

fn append(to: &mut Value, more: &str) {
    match to {
        Value::String(text) => text.push_str(more),
        _ => *to = more.into(),
    }
}

/// Adds a piece of a reasoning detail to `details`: to the last one, if
/// it goes on from it.
fn detail(details: &mut Vec<Value>, d: &Value) {
    let field = match d["type"].as_str() {
        Some("reasoning.text") => "text",
        Some("reasoning.summary") => "summary",
        _ => return details.push(d.clone()),
    };
    match details.last_mut() {
        Some(last) if last["type"] == d["type"] && unset(&last["signature"]) => {
            append(&mut last[field], d[field].as_str().unwrap_or(""));
            for k in ["signature", "format"] {
                if unset(&last[k]) && !unset(&d[k]) {
                    last[k] = d[k].clone();
                }
            }
        }
        _ => details.push(d.clone()),
    }
}

/// One chunk that says what `chunks` of a streamed reply say, in order.
/// It keeps the last usage, the first error, and whether the stream said
/// that it is whole. Each chunk is read and
/// dropped before the next, so a long reply needs no more room than it
/// has text.
fn join(chunks: impl IntoIterator<Item = Result<Value, String>>) -> Result<Value, String> {
    let mut delta = Map::new();
    let mut calls: BTreeMap<u64, Value> = BTreeMap::new();
    let mut details = Vec::new();
    let (mut usage, mut error) = (Value::Null, Value::Null);
    let mut done = false;
    for chunk in chunks {
        let chunk = chunk?;
        if !chunk["usage"].is_null() {
            usage = chunk["usage"].clone();
        }
        if error.is_null() {
            error = chunk["error"].clone();
        }
        // Some servers have an empty one in every chunk.
        let reason = chunk["choices"][0]["finish_reason"].as_str();
        done |= chunk["done"] == true || reason.is_some_and(|r| !r.is_empty());
        let d = &chunk["choices"][0]["delta"];
        for k in ["content", REASONING[0], REASONING[1]] {
            if let Some(more) = d[k].as_str() {
                append(delta.entry(k).or_insert(Value::Null), more);
            }
        }
        for (i, c) in d["tool_calls"].as_array().into_iter().flatten().enumerate() {
            let index = c["index"].as_u64().unwrap_or(i as u64);
            let call = calls
                .entry(index)
                .or_insert_with(|| json!({"index": index, "function": {}}));
            for k in ["id", "type"] {
                if call[k].is_null() {
                    call[k] = c[k].clone();
                }
            }
            if call["function"]["name"].is_null() {
                call["function"]["name"] = c["function"]["name"].clone();
            }
            if let Some(more) = c["function"]["arguments"].as_str() {
                append(&mut call["function"]["arguments"], more);
            }
        }
        for d in d[REASONING[2]].as_array().into_iter().flatten() {
            detail(&mut details, d);
        }
    }
    if !calls.is_empty() {
        delta.insert("tool_calls".into(), calls.into_values().collect());
    }
    if !details.is_empty() {
        delta.insert(REASONING[2].into(), details.into());
    }
    let mut sum = json!({"choices": [{"delta": delta}]});
    for (k, v) in [("usage", usage), ("error", error)] {
        if !v.is_null() {
            sum[k] = v;
        }
    }
    if done {
        sum["done"] = true.into();
    }
    Ok(sum)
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
        if req.streaming {
            body["stream"] = true.into();
            body["stream_options"] = json!({"include_usage": true});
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
        let v = if streamed(&resp) {
            let whole = json!({"done": true}).to_string();
            if !text.is_empty() && text.lines().all(|line| line == whole) {
                return Err("response: the stream was empty".into());
            }
            let mut sum = join(text.lines().map(|line| parse("response", line)))?;
            if !sum["error"].is_null() {
                let status = sum["error"]["code"].as_u64();
                let status = status.map_or(String::new(), |s| format!(" with status {s}"));
                return Err(format!("the reply broke off{status}: {}", sum["error"]));
            }
            if sum["done"] != true {
                return Err(NOT_WHOLE.into());
            }
            json!({"choices": [{"message": sum["choices"][0]["delta"].take()}],
                   "usage": sum["usage"].take()})
        } else {
            parse("response", &text)?
        };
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
            reasoning: thought(message),
            echo: if reasoning.is_empty() {
                String::new()
            } else {
                Value::Object(reasoning).to_string()
            },
        })
    }

    fn piece(events: Vec<String>) -> Result<ModelPiece, String> {
        let chunks: Vec<Value> = events
            .iter()
            .filter(|e| *e != DONE)
            .map(|e| parse("stream", e))
            .collect::<Result<_, _>>()?;
        let done = events.iter().any(|e| e == DONE);
        if chunks.is_empty() {
            return Ok(ModelPiece {
                content: String::new(),
                reasoning: String::new(),
                keep: match done {
                    true => json!({"done": true}).to_string(),
                    false => String::new(),
                },
            });
        }
        // Chunk by chunk, so that what is shown does not depend on how the
        // events came together.
        let reasoning = chunks
            .iter()
            .map(|c| thought(&c["choices"][0]["delta"]))
            .collect();
        let mut sum = join(chunks.into_iter().map(Ok))?;
        if done {
            sum["done"] = true.into();
        }
        Ok(ModelPiece {
            content: sum["choices"][0]["delta"]["content"]
                .as_str()
                .unwrap_or("")
                .into(),
            reasoning,
            keep: sum.to_string(),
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
            streaming: false,
        };
        let http = ModelHttp::encode(req).unwrap();
        let body: Value = serde_json::from_slice(&http.body).unwrap();
        assert_eq!(body["max_completion_tokens"], 64);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["reasoning_effort"], "low");
    }

    /// The reply a stream of `events` makes, read in batches cut at
    /// `cuts`, and what was shown of it meanwhile: its text and reasoning.
    fn streamed(
        events: &[String],
        cuts: &[usize],
    ) -> (Result<ModelResponse, String>, String, String) {
        let (mut body, mut content, mut reasoning) = (String::new(), String::new(), String::new());
        let ends = cuts.iter().copied().chain([events.len()]);
        let mut start = 0;
        for end in ends {
            let piece = ModelHttp::piece(events[start..end].to_vec()).unwrap();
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
            headers: vec![(
                "Content-Type".into(),
                "text/event-stream; charset=utf-8".into(),
            )],
            body: body.into_bytes(),
        };
        (ModelHttp::decode(resp), content, reasoning)
    }

    fn fields(m: &ModelResponse) -> (&str, Value, Value, &str, [u32; 3]) {
        let json = |s: &str| serde_json::from_str(s).unwrap_or(Value::Null);
        let tokens = [m.input_tokens, m.output_tokens, m.reasoning_tokens];
        (
            &m.content,
            json(&m.tool_calls),
            json(&m.echo),
            &m.reasoning,
            tokens,
        )
    }

    #[test]
    fn a_stream_and_its_usage_are_asked_for_only_when_told() {
        let sent = |streaming| {
            let req = ModelRequest {
                model: "m".into(),
                messages: "[]".into(),
                tools: "[]".into(),
                max_tokens: 64,
                effort: None,
                streaming,
            };
            serde_json::from_slice::<Value>(&ModelHttp::encode(req).unwrap().body).unwrap()
        };
        let body = sent(true);
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        let body = sent(false);
        assert!(body.get("stream").is_none() && body.get("stream_options").is_none());
    }

    #[test]
    fn a_streamed_reply_is_the_reply_it_would_be_whole_however_its_events_are_cut() {
        let usage = json!({"prompt_tokens": 11, "completion_tokens": 9,
                           "completion_tokens_details": {"reasoning_tokens": 4}});
        let whole = json!({"choices": [{"message": {
            "role": "assistant",
            "content": "I'll read both.",
            "reasoning_content": "Two files.\nRead them.\nFiles.",
            "reasoning_details": [
                {"type": "reasoning.text", "text": "Two files.", "signature": "sig1",
                 "format": "f", "index": 0},
                {"type": "reasoning.text", "text": "Read them.", "index": 0},
                {"type": "reasoning.summary", "summary": "Files."},
                {"type": "reasoning.encrypted", "data": "e1", "id": "r1"},
                {"type": "reasoning.encrypted", "data": "e2", "id": "r2"}],
            "tool_calls": [
                {"index": 0, "id": "c1", "type": "function",
                 "function": {"name": "fs", "arguments": "{\"path\":\"a.txt\"}"}},
                {"index": 1, "id": "c2", "type": "function",
                 "function": {"name": "fs", "arguments": "{}"}}]}}],
            "usage": usage});
        let whole = ModelHttp::decode(HttpResponse {
            status: 200,
            headers: vec![],
            body: whole.to_string().into_bytes(),
        })
        .unwrap();

        let delta = |d: Value| json!({"choices": [{"index": 0, "delta": d}], "usage": null});
        let text = |t: &str| json!({"type": "reasoning.text", "text": t, "index": 0});
        let call = |index: u32, f: Value| json!({"tool_calls": [{"index": index, "function": f}]});
        let events: Vec<String> = [
            delta(json!({"role": "assistant", "content": ""})),
            delta(json!({"reasoning_content": "Two ", "reasoning_details": [text("Two ")]})),
            delta(json!({"reasoning_content": "files.", "reasoning_details": [
                {"type": "reasoning.text", "text": "files.", "format": "f", "index": 0}]})),
            // A signed text ends its block: the next one is a new block.
            delta(json!({"reasoning_details": [
                {"type": "reasoning.text", "text": "", "signature": "sig1", "index": 0}]})),
            delta(json!({"reasoning_content": "\nRead ", "reasoning_details": [text("Read ")]})),
            delta(json!({"reasoning_content": "them.", "reasoning_details": [text("them.")]})),
            delta(json!({"reasoning_content": "\nFil", "reasoning_details": [
                {"type": "reasoning.summary", "summary": "Fil"}]})),
            delta(json!({"reasoning_content": "es.", "reasoning_details": [
                {"type": "reasoning.summary", "summary": "es."},
                {"type": "reasoning.encrypted", "data": "e1", "id": "r1"}]})),
            delta(json!({"reasoning_details": [
                {"type": "reasoning.encrypted", "data": "e2", "id": "r2"}]})),
            delta(json!({"content": "I'll "})),
            delta(json!({"content": "read both."})),
            delta(
                json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                "function": {"name": "fs", "arguments": ""}}]}),
            ),
            delta(call(0, json!({"arguments": "{\"path\":"}))),
            delta(json!({"tool_calls": [
                {"index": 0, "function": {"arguments": "\"a.txt\"}"}},
                {"index": 1, "id": "c2", "type": "function",
                 "function": {"name": "fs", "arguments": "{"}}]})),
            delta(call(1, json!({"arguments": "}"}))),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
            json!({"choices": [], "usage": usage}),
        ]
        .iter()
        .map(Value::to_string)
        .chain(["[DONE]".to_string()])
        .collect();

        let n = events.len();
        let each: Vec<usize> = (1..n).collect();
        let mut cuts: Vec<Vec<usize>> = vec![vec![], each];
        cuts.extend((1..n).flat_map(|a| (a..n).map(move |b| vec![a, b])));
        for cuts in cuts {
            let (reply, content, reasoning) = streamed(&events, &cuts);
            let reply = reply.unwrap();
            assert_eq!(fields(&reply), fields(&whole), "cut at {cuts:?}");
            // What was shown meanwhile is the reply's text and reasoning.
            assert_eq!((&content, &reasoning), (&whole.content, &whole.reasoning));
        }
        assert_eq!(whole.reasoning_tokens, 4);
    }

    #[test]
    fn reasoning_that_comes_only_as_details_is_shown() {
        let mut events: Vec<String> = ["Think", "ing."]
            .iter()
            .map(|t| {
                json!({"choices": [{"delta": {"reasoning_details": [
                    {"type": "reasoning.text", "text": t}]}}]})
                .to_string()
            })
            .collect();
        events.push(DONE.into());
        let (reply, _, reasoning) = streamed(&events, &[1]);
        assert_eq!(reasoning, "Thinking.");
        assert_eq!(reply.unwrap().reasoning, "Thinking.");
    }

    /// One of the two marks is enough, wherever the events are cut. Without
    /// one the reply is none, also if all that came could be read.
    #[test]
    fn a_stream_is_whole_only_if_it_says_so() {
        let chunk = |delta: Value, reason: Value| {
            json!({"choices": [{"delta": delta, "finish_reason": reason}]}).to_string()
        };
        let text = |reason| chunk(json!({"content": "Half"}), reason);
        let call = json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                          "function": {"name": "fs", "arguments": "{}"}}]});
        let stop = |reason: &str| chunk(json!({}), reason.into());
        let usage = json!({"choices": [], "usage": {"completion_tokens": 1}}).to_string();
        let done = DONE.to_string();
        for (events, whole) in [
            (vec![text(Value::Null), done.clone()], true),
            (vec![text(Value::Null), stop("stop")], true),
            (vec![text(Value::Null), stop("stop"), usage.clone()], true),
            (vec![text(Value::Null), stop("stop"), done.clone()], true),
            (vec![text("length".into())], true),
            (vec![], false),
            (vec![text(Value::Null), text(Value::Null)], false),
            (vec![text("".into()), text("".into())], false),
            (vec![text(Value::Null), usage], false),
            (
                vec![text(Value::Null), chunk(call.clone(), Value::Null)],
                false,
            ),
            (vec![chunk(call, Value::Null), stop("tool_calls")], true),
        ] {
            let each: Vec<usize> = (1..events.len()).collect();
            for cuts in [vec![], each] {
                let (reply, ..) = streamed(&events, &cuts);
                match whole {
                    true => assert!(reply.is_ok(), "{events:?}: {:?}", reply.err()),
                    false => assert_eq!(
                        reply.unwrap_err(),
                        "the reply broke off halfway: its stream ended before it was whole. If this \
                         server never marks the end of a stream, set `stream = false` in [model]",
                        "{events:?}"
                    ),
                }
            }
        }
    }

    #[test]
    fn a_stream_that_breaks_off_or_holds_nothing_is_an_error() {
        let events = [
            json!({"choices": [{"delta": {"content": "Half"}}]}).to_string(),
            json!({"error": {"code": 502, "message": "Provider disconnected"},
                   "choices": [{"delta": {"content": ""}, "finish_reason": "error"}]})
            .to_string(),
        ];
        // One that names no status says none.
        let other = json!({"error": {"code": "overloaded"}}).to_string();
        let e = streamed(&[events[0].clone(), other], &[]).0.unwrap_err();
        assert!(e.starts_with("the reply broke off: {"), "{e}");
        for cuts in [vec![], vec![1]] {
            let (reply, content, _) = streamed(&events, &cuts);
            let e = reply.unwrap_err();
            assert!(
                e.starts_with("the reply broke off with status 502: ")
                    && e.contains("Provider disconnected"),
                "{e}"
            );
            assert_eq!(content, "Half");
        }
        // Nothing is kept of the mark that ends a stream.
        let (reply, ..) = streamed(&["[DONE]".to_string()], &[]);
        assert_eq!(reply.unwrap_err(), "response: the stream was empty");
        let e = ModelHttp::piece(vec!["not json".into()]).unwrap_err();
        assert!(e.starts_with("stream: "), "{e}");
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
                streaming: false,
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
                streaming: false,
            };
            let http = ModelHttp::encode(req).unwrap();
            let body: Value = serde_json::from_slice(&http.body).unwrap();
            assert_eq!(body["messages"][0], message);
        }
    }
}
