//! The five default plugins load in the host and do what they declare.
//! They are built by `plugins/build.sh`, which the plugins CI job runs
//! before these tests.

use std::fs;
use std::sync::Arc;

use host::{Host, HttpResponse, Limits, ModelRequest};
use log::{BlobStore, EventDraft, JsonlStore, LocalBlobStore, LogStore};
use types::{
    BlobRef, Body, By, CallDeclared, CallId, CallProposed, CallResult, CallState, Claims,
    ConversationId, ConversationStarted, ConversationState, Digest, Input, ModelResponse,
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

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn context_basic_fits_the_prompt_and_recent_events_in_the_budget() {
    let (_d, store, host) = host();
    let p = host.projection(&wasm("context_basic")).unwrap();
    let prompt = p.view(&conv(), 0, 1_000).unwrap();
    assert!(prompt.starts_with("You are eft"), "{prompt}");
    assert_eq!(p.view(&conv(), 0, 2).unwrap(), prompt[..8]);

    let fence = store.acquire(&conv()).unwrap();
    for _ in 0..100 {
        let draft = EventDraft {
            ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::ConversationState(ConversationState::Idle),
        };
        store.append(&conv(), draft, fence).unwrap();
    }
    let line = |seq: u64| format!("\n{seq} conversation.state {{\"state\":\"Idle\"}}");
    // Room for the prompt and the three newest events at `at`.
    let budget = prompt.len() + line(97).len() + line(98).len() + line(99).len();
    let view = p.view(&conv(), 99, budget.div_ceil(4) as u32).unwrap();
    assert_eq!(
        view,
        format!("{prompt}{}{}{}", line(97), line(98), line(99))
    );

    // All 100 events fit: two pages of `read`, in order.
    let all: String = (1..=100).map(line).collect();
    let budget = prompt.len() + all.len();
    let view = p.view(&conv(), 100, budget.div_ceil(4) as u32).unwrap();
    assert_eq!(view, format!("{prompt}{all}"));

    // 2^30 tokens are 2^32 bytes, which a 32-bit `usize` can't hold: still
    // a large budget, not an empty one.
    assert_eq!(p.view(&conv(), 0, 1 << 30).unwrap(), prompt);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn context_basic_shows_the_text_of_the_payloads() {
    let (d, store, host) = host();
    let p = host.projection(&wasm("context_basic")).unwrap();
    let blobs = LocalBlobStore::new(d.path());
    let fence = store.acquire(&conv()).unwrap();
    let long = "y".repeat(5_000);
    let gone = BlobRef {
        blob: Digest(format!("sha256:{}", "0".repeat(64))),
        size: 3,
    };
    for message in [
        blobs.put(b"hello \"there\"").unwrap(),
        blobs.put(long.as_bytes()).unwrap(),
        gone,
    ] {
        let draft = EventDraft {
            ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::InputUser(Input { message }),
        };
        store.append(&conv(), draft, fence).unwrap();
    }
    let view = p.view(&conv(), 3, 100_000).unwrap();
    let lines: Vec<&str> = view.lines().skip(1).collect();
    assert_eq!(lines[0], r#"1 input.user {"message":"hello \"there\""}"#);
    // A payload is cut to 4096 bytes, and a missing one is null.
    assert_eq!(
        lines[1],
        format!(r#"2 input.user {{"message":"{}"}}"#, &long[..4096])
    );
    assert_eq!(lines[2], r#"3 input.user {"message":null}"#);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn context_basic_leaves_out_the_model_calls_own_request_and_reply() {
    let (d, store, host) = host();
    let p = host.projection(&wasm("context_basic")).unwrap();
    let blobs = LocalBlobStore::new(d.path());
    let fence = store.acquire(&conv()).unwrap();
    let request = blobs.put(b"AN EARLIER VIEW").unwrap();
    let reply = blobs.put(b"THE REPLY").unwrap();
    let args = blobs.put(b"ls").unwrap();
    let claims = Claims {
        reads: vec![],
        writes: vec![],
        risk: Risk::ReadOnly,
    };
    let model = Some(CallId("1.1.model".into()));
    let tool = Some(CallId("1.1.1".into()));
    let events = [
        (
            model.clone(),
            Body::CallProposed(CallProposed {
                tool: "model".into(),
                args: request.clone(),
            }),
        ),
        (
            model.clone(),
            Body::CallDeclared(CallDeclared {
                tool: "model".into(),
                claims: claims.clone(),
                args: request,
            }),
        ),
        (
            model,
            Body::CallResult(CallResult {
                state: CallState::Done,
                output: reply.clone(),
                retention: Retention::Summarizable,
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
        (
            tool,
            Body::CallProposed(CallProposed {
                tool: "shell".into(),
                args,
            }),
        ),
    ];
    for (call, body) in events {
        let draft = EventDraft {
            ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
            call,
            cand: None,
            by: By::Kernel,
            body,
        };
        store.append(&conv(), draft, fence).unwrap();
    }
    let view = p.view(&conv(), 5, 100_000).unwrap();
    let lines: Vec<&str> = view.lines().skip(1).collect();
    assert_eq!(
        lines,
        [
            r#"4 model.response {"model":"m","response":"THE REPLY","tokens":{"in":1,"out":1}}"#,
            r#"5 call.proposed call=1.1.1 {"args":"ls","tool":"shell"}"#,
        ]
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn context_basic_stops_at_the_first_event_that_does_not_fit() {
    let (_d, store, host) = host();
    let p = host.projection(&wasm("context_basic")).unwrap();
    let prompt = p.view(&conv(), 0, 1_000).unwrap();
    let fence = store.acquire(&conv()).unwrap();
    let states = [
        ConversationState::Idle,
        ConversationState::Idle,
        ConversationState::Idle,
        ConversationState::AwaitingAnswer,
        ConversationState::Idle,
    ];
    for state in states {
        let draft = EventDraft {
            ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::ConversationState(state),
        };
        store.append(&conv(), draft, fence).unwrap();
    }
    let line =
        |seq: u64, state: &str| format!("\n{seq} conversation.state {{\"state\":\"{state}\"}}");
    // Room for event 5 and a short event, but not for the long event 4:
    // event 3 would fit, and is left out so the view has no gap.
    let budget = prompt.len() + line(5, "Idle").len() + line(3, "Idle").len();
    let view = p.view(&conv(), 5, budget.div_ceil(4) as u32).unwrap();
    assert_eq!(view, format!("{prompt}{}", line(5, "Idle")));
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
