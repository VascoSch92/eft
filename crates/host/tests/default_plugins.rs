//! The five default plugins load in the host and do what they declare.
//! They are built by `plugins/build.sh`, which the plugins CI job runs
//! before these tests.

use std::fs;
use std::sync::Arc;

use host::{Host, HttpResponse, Limits, ModelRequest};
use log::{BlobStore, EventDraft, JsonlStore, LocalBlobStore, LogStore};
use serde_json::{Value, json};
use types::{
    BlobRef, Body, By, CallDeclared, CallId, CallProposed, CallResult, CallState, CallStateChange,
    Claims, ConversationId, ConversationStarted, ConversationState, Input, ModelResponse,
    Retention, Risk, Timestamp, Tokens, Vote,
};

fn wasm(name: &str) -> Vec<u8> {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../plugins/target/components"
    );
    fs::read(format!("{dir}/{name}.wasm")).expect("run plugins/build.sh first")
}

fn host() -> (tempfile::TempDir, Arc<JsonlStore>, Host) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(JsonlStore::new(dir.path()));
    let limits = Limits {
        fuel: 1_000_000_000,
        time_ms: 5_000,
        memory_bytes: 16 << 20,
    };
    let blobs = Arc::new(LocalBlobStore::new(dir.path()));
    let host = Host::new(store.clone(), blobs, limits).unwrap();
    (dir, store, host)
}

fn conv() -> ConversationId {
    ConversationId("c".into())
}

fn claims(reads: &[&str], writes: &[&str], risk: Risk) -> Claims {
    Claims {
        reads: reads.iter().map(|k| k.to_string()).collect(),
        writes: writes.iter().map(|k| k.to_string()).collect(),
        risk,
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn policy_base_allows_reads_inside_the_workspace_and_asks_about_the_rest() {
    let (_d, store, host) = host();
    let p = host.policy(&wasm("policy_base")).unwrap();
    let vote = |c: Claims| p.vote(&conv(), &CallId("1".into()), "t", "{}", &c).vote;
    let read_only = Risk::ReadOnly;
    assert_eq!(vote(claims(&[], &[], read_only)), Vote::Allow);
    // The log doesn't name a workspace, so every read asks (P1).
    assert_eq!(vote(claims(&["file:/w/a"], &[], read_only)), Vote::Ask);

    let fence = store.acquire(&conv()).unwrap();
    let started = EventDraft {
        ts: Timestamp::from_ms(1),
        call: None,
        cand: None,
        by: By::Kernel,
        body: Body::ConversationStarted(ConversationStarted {
            workspace: "/w".into(),
        }),
    };
    store.append(&conv(), started, fence).unwrap();
    let reads = |keys: &[&str]| vote(claims(keys, &[], read_only));
    assert_eq!(reads(&["file:/w/a", "file:/w/src/b"]), Vote::Allow);
    // Each file must be inside: one that is not makes the call ask.
    assert_eq!(reads(&["file:/w/a", "file:/etc/passwd"]), Vote::Ask);
    for key in [
        "file:/w/.env",
        "file:/home/u/.ssh/id_rsa",
        "dir:/",
        "secret:api",
    ] {
        assert_eq!(vote(claims(&[key], &[], read_only)), Vote::Ask, "{key}");
    }
    assert_eq!(
        vote(claims(&[], &["file:/w/a"], Risk::Reversible)),
        Vote::Ask
    );
    assert_eq!(
        vote(claims(&[], &["workspace:*"], Risk::Destructive)),
        Vote::Ask
    );
    assert_eq!(
        vote(claims(&["host:example.com"], &[], read_only)),
        Vote::Ask
    );
    assert_eq!(vote(claims(&["workspace:*"], &[], read_only)), Vote::Ask);
    // A write asks, whatever risk the tool declared.
    assert_eq!(vote(claims(&[], &["file:/w/a"], read_only)), Vote::Ask);
    assert_eq!(
        vote(claims(&["file:/w/a"], &[], Risk::Destructive)),
        Vote::Ask
    );
}

/// Appends events to the conversation, each with its call id, if any.
fn append(store: &JsonlStore, events: Vec<(Option<&str>, Body)>) {
    let fence = store.acquire(&conv()).unwrap();
    for (call, body) in events {
        let draft = EventDraft {
            ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
            call: call.map(|c| CallId(c.into())),
            cand: None,
            by: By::Kernel,
            body,
        };
        store.append(&conv(), draft, fence).unwrap();
    }
    store.release(&conv(), fence).unwrap();
}

fn state(state: CallState, reason: Option<&str>) -> Body {
    Body::CallState(CallStateChange {
        state,
        verdict: None,
        reason: reason.map(str::to_string),
        deadline: None,
    })
}

/// The events of call `id` of `tool` with `args`, until its Granted state.
fn granted(id: &'static str, tool: &str, args: &BlobRef) -> Vec<(Option<&'static str>, Body)> {
    let claims = claims(&[], &[], Risk::ReadOnly);
    vec![
        (
            Some(id),
            Body::CallProposed(CallProposed {
                tool: tool.into(),
                args: args.clone(),
            }),
        ),
        (
            Some(id),
            Body::CallDeclared(CallDeclared {
                tool: tool.into(),
                claims,
                args: args.clone(),
            }),
        ),
        (Some(id), state(CallState::Scheduled, None)),
        (Some(id), state(CallState::Deciding, None)),
        (Some(id), state(CallState::Granted, None)),
    ]
}

fn build(host: &Host, at: u64, budget: u32) -> Result<Vec<Value>, String> {
    let b = host.messages(&wasm("context_basic")).unwrap();
    let built = b.build(&conv(), at, budget, "").unwrap()?;
    Ok(serde_json::from_str(&built).unwrap())
}

/// A log as eft wrote it before it built messages: two messages of yours
/// open a turn, a reply makes three calls, and eft crashes while the
/// second runs. Recovery cancels the two left open, and the turn resumes
/// with a steer.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn context_basic_builds_the_chat_from_a_log_made_before_this_change() {
    let (d, store, host) = host();
    let blobs = LocalBlobStore::new(d.path());
    let put = |s: &str| blobs.put(s.as_bytes()).unwrap();
    let request = put("AN EARLIER REQUEST");
    let reply = put(&json!({"content": "Looking.", "tool_calls": [
        {"id": "x0", "tool": "fs", "args": "{\"op\":\"read_file\",\"path\":\"/w/a\"}"},
        {"id": "x0", "tool": "shell", "args": "{\"command\":\"make\",\"cwd\":\"/w\"}"},
        {"id": "x0", "tool": "shell", "args": "{\"command\":\"ls\",\"cwd\":\"/w\"}"},
    ]})
    .to_string());
    let long = format!("{}Now fix the bug.", "x".repeat(6_000));
    let mut events = vec![
        (
            None,
            Body::ConversationStarted(ConversationStarted {
                workspace: "/w".into(),
            }),
        ),
        (
            None,
            Body::InputUser(Input {
                message: put("Hi."),
            }),
        ),
        (
            None,
            Body::InputUser(Input {
                message: put(&long),
            }),
        ),
        (
            None,
            Body::ConversationState(ConversationState::Running { step: 1 }),
        ),
    ];
    events.extend(granted("2.1.model", "model", &request));
    events.push((
        Some("2.1.model"),
        Body::CallResult(CallResult {
            state: CallState::Done,
            output: reply.clone(),
            retention: Retention::Summarizable,
        }),
    ));
    events.push((
        None,
        Body::ModelResponse(ModelResponse {
            model: "m".into(),
            response: reply,
            tokens: Tokens {
                input: 1,
                output: 1,
            },
        }),
    ));
    let (read, make, ls) = (put("a"), put("b"), put("c"));
    events.extend(granted("2.1.1", "fs", &read));
    events.push((Some("2.1.1"), state(CallState::Enforcing, None)));
    events.push((
        Some("2.1.1"),
        Body::CallResult(CallResult {
            state: CallState::Done,
            output: put("{\"version\":7,\"content\":\"fn main() {}\"}"),
            retention: Retention::Refetchable,
        }),
    ));
    events.extend(granted("2.1.2", "shell", &make));
    events.push((Some("2.1.2"), state(CallState::Enforcing, None)));
    events.extend(granted("2.1.3", "shell", &ls).into_iter().take(1));
    let crash = Some("the loop stopped before the call ended");
    events.push((None, Body::ConversationState(ConversationState::Recovering)));
    events.push((Some("2.1.2"), state(CallState::Cancelled, crash)));
    events.push((Some("2.1.3"), state(CallState::Cancelled, crash)));
    events.push((
        None,
        Body::InputSteer(Input {
            message: put("Hurry."),
        }),
    ));
    let n = events.len() as u64;
    append(&store, events);

    let messages = build(&host, n, 32_000).unwrap();
    let call = |id: &str, tool: &str, args: &str| json!({"id": id, "type": "function", "function": {"name": tool, "arguments": args}});
    let reply = json!({
        "role": "assistant",
        "content": "Looking.",
        "tool_calls": [
            call("call_2_1_1", "fs", "{\"op\":\"read_file\",\"path\":\"/w/a\"}"),
            call("call_2_1_2", "shell", "{\"command\":\"make\",\"cwd\":\"/w\"}"),
            call("call_2_1_3", "shell", "{\"command\":\"ls\",\"cwd\":\"/w\"}"),
        ],
    });
    let tool =
        |id: &str, content: &str| json!({"role": "tool", "tool_call_id": id, "content": content});
    let system = messages[0]["content"].as_str().unwrap();
    assert!(system.starts_with("You are eft"), "{system}");
    assert!(system.ends_with("\n\nThe workspace is /w."), "{system}");
    assert_eq!(
        messages[1..],
        [
            json!({"role": "user", "content": "Hi."}),
            // Whole, though it is over 4 KB.
            json!({"role": "user", "content": long}),
            reply,
            tool("call_2_1_1", "{\"version\":7,\"content\":\"fn main() {}\"}"),
            tool(
                "call_2_1_2",
                "[eft stopped while this call ran. It may have done part or all of its work.]"
            ),
            tool(
                "call_2_1_3",
                "[eft stopped before this call ran. It did not run.]"
            ),
            json!({"role": "user", "content": "Hurry."}),
        ]
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn context_basic_keeps_the_start_and_end_of_a_long_output_and_marks_the_cut() {
    let (d, store, host) = host();
    let blobs = LocalBlobStore::new(d.path());
    let put = |s: &str| blobs.put(s.as_bytes()).unwrap();
    let reply = put(r#"{"content":"","tool_calls":[{"id":"","tool":"shell","args":"{}"}]}"#);
    // 100 KB of output, with a character of two bytes across each cut.
    let out = format!(
        "START{}é{}é{}END",
        "a".repeat(16_378),
        "b".repeat(67_230),
        "c".repeat(16_380)
    );
    let mut events = vec![
        (
            None,
            Body::InputUser(Input {
                message: put("Run it."),
            }),
        ),
        (
            Some("1.1.model"),
            Body::CallProposed(CallProposed {
                tool: "model".into(),
                args: put("r"),
            }),
        ),
        (
            None,
            Body::ModelResponse(ModelResponse {
                model: "m".into(),
                response: reply,
                tokens: Tokens {
                    input: 1,
                    output: 1,
                },
            }),
        ),
    ];
    events.extend(granted("1.1.1", "shell", &put("{}")));
    events.push((
        Some("1.1.1"),
        Body::CallResult(CallResult {
            state: CallState::Done,
            output: put(&out),
            retention: Retention::Summarizable,
        }),
    ));
    let n = events.len() as u64;
    append(&store, events);
    let messages = build(&host, n, 64_000).unwrap();
    let text = messages[3]["content"].as_str().unwrap();
    // 32 KB stay, half from the start and half from the end.
    let (head, rest) = text.split_once("\n[eft cut ").unwrap();
    let (line, tail) = rest.split_once("]\n").unwrap();
    assert_eq!(out.len(), 100_000);
    assert_eq!(head, &out[..16_383]);
    assert_eq!(tail, &out[100_000 - 16_383..]);
    assert_eq!(
        line,
        format!(
            "{} of 100000 bytes here. To see them, ask for less at a time, such as a \
             range of lines, or write long output to a file and read it in parts.",
            100_000 - 16_383 - 16_383
        )
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn context_basic_says_so_when_your_messages_alone_do_not_fit() {
    let (d, store, host) = host();
    let blobs = LocalBlobStore::new(d.path());
    let message = blobs.put("x".repeat(40_000).as_bytes()).unwrap();
    append(&store, vec![(None, Body::InputUser(Input { message }))]);
    let e = build(&host, 1, 8_000).unwrap_err();
    assert!(e.contains("more than context_tokens = 8000"), "{e}");
    assert!(e.contains("raise it in eft.toml"), "{e}");
    // A large budget is not an empty one.
    assert_eq!(build(&host, 1, u32::MAX).unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_claims_exactly_its_file() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    assert_eq!(t.spec().name, "fs");
    let read = r#"{"op":"read_file","path":"/w/a.rs"}"#;
    let write = r#"{"op":"write_file","path":"/w/a.rs","content":"x","version":7}"#;
    assert_eq!(
        t.declare(&conv(), read).unwrap(),
        claims(&["file:/w/a.rs"], &[], Risk::ReadOnly)
    );
    assert_eq!(
        t.declare(&conv(), write).unwrap(),
        claims(&[], &["file:/w/a.rs"], Risk::Reversible)
    );
    // Arguments it can't read claim everything, which covers nothing.
    assert_eq!(
        t.declare(&conv(), r#"{"op":"delete"}"#).unwrap(),
        claims(&[], &["*"], Risk::Destructive)
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_shell_claims_to_write_the_workspace() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_shell")).unwrap();
    assert_eq!(t.spec().name, "shell");
    assert_eq!(
        t.declare(&conv(), r#"{"command":"ls","cwd":"/w"}"#)
            .unwrap(),
        claims(&[], &["workspace:*"], Risk::Destructive)
    );
    // And to read each secret it passes to the command.
    let with_secret = r#"{"command":"ls","cwd":"/w","secrets":{"TOKEN":"api"}}"#;
    assert_eq!(
        t.declare(&conv(), with_secret).unwrap(),
        claims(&["secret:api"], &["workspace:*"], Risk::Destructive)
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn model_http_translates_chat_completions() {
    let (_d, _s, host) = host();
    let a = host.model_adapter(&wasm("model_http")).unwrap();
    let req = ModelRequest {
        model: "gpt-x".into(),
        messages: r#"[{"role":"user","content":"hi"}]"#.into(),
        tools: r#"[{"name":"fs","description":"d","parameters":"{\"type\":\"object\"}"}]"#.into(),
        max_tokens: 64,
    };
    let http = a.encode(&req).unwrap().unwrap();
    assert_eq!(http.method, "POST");
    assert_eq!(http.url, "https://api.openai.com/v1/chat/completions");
    assert!(!http.headers.iter().any(|(n, _)| n == "authorization"));
    let body: serde_json::Value = serde_json::from_slice(&http.body).unwrap();
    assert_eq!(body["model"], "gpt-x");
    assert_eq!(body["max_completion_tokens"], 64);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(body["messages"][0]["content"], "hi");
    assert_eq!(body["tools"][0]["function"]["name"], "fs");
    assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");

    let reply = r#"{"choices":[{"message":{"content":null,"tool_calls":[
        {"id":"c1","type":"function","function":{"name":"fs","arguments":"{\"op\":\"read_file\"}"}}]}}],
        "usage":{"prompt_tokens":12,"completion_tokens":3}}"#;
    let resp = HttpResponse {
        status: 200,
        headers: vec![],
        body: reply.as_bytes().to_vec(),
    };
    let m = a.decode(&resp).unwrap().unwrap();
    assert_eq!(
        (m.content.as_str(), m.input_tokens, m.output_tokens),
        ("", 12, 3)
    );
    let calls: serde_json::Value = serde_json::from_str(&m.tool_calls).unwrap();
    assert_eq!(
        calls,
        serde_json::json!([{"id": "c1", "tool": "fs", "args": "{\"op\":\"read_file\"}"}])
    );

    let refused = HttpResponse {
        status: 401,
        headers: vec![],
        body: b"no key".to_vec(),
    };
    // A refusal is the adapter's answer, not a crash, so the loop can retry.
    assert!(a.decode(&refused).unwrap().unwrap_err().contains("401"));

    // A malformed call or content is an error, not a call to nothing.
    for message in [
        r#"{"content":null,"tool_calls":[{"id":"c1","type":"function"}]}"#,
        r#"{"content":null,"tool_calls":[{"id":"c1","function":{"name":"fs","arguments":{}}}]}"#,
        r#"{"content":null,"tool_calls":[{"function":{"name":"fs","arguments":"{}"}}]}"#,
        r#"{"content":[{"type":"text","text":"hi"}]}"#,
    ] {
        let resp = HttpResponse {
            status: 200,
            headers: vec![],
            body: format!(r#"{{"choices":[{{"message":{message}}}]}}"#).into_bytes(),
        };
        assert!(a.decode(&resp).unwrap().is_err(), "{message}");
    }
}
