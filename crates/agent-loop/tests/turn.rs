//! The built-in loop against the issue's "done when": a turn with several
//! tool calls logs every call's Granted event before its effect, and a
//! final state for every call. Real log and blob stores, kernel, host,
//! gateway and default plugins; the model is a local HTTP server that
//! replays chat completions, which `model-http` decodes.
//!
//! The plugins are built by `plugins/build.sh`, which the plugins CI job
//! runs before these tests.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use std::time::{Duration, Instant};

use agent_loop::{
    AgentLoop, Config, Error, Inbox, InboxItem, LoadedPlugin, Model, Plugins, UserAnswer,
};
use event_log::{
    BlobStore, Content, EventDraft, Fence, Integrity, JsonlStore, LocalBlobStore, LogStore,
};
use gateway::{Gateway, Secret, SecretHeader, Secrets, Tap, UnconfinedBackend};
use host::{Host, Limits};
use kernel::{Budget, RetrySettings};
use serde_json::{Value, json};
use types::{
    BlobRef, Body, By, CallId, CallState, Commit, ConversationId, ConversationStarted,
    ConversationState, Decision, Digest, EndReason, Event, Seq, Timestamp, Vote,
};

fn wasm(name: &str) -> Vec<u8> {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../plugins/target/components"
    );
    fs::read(format!("{dir}/{name}.wasm")).expect("run plugins/build.sh first")
}

fn named<T>(name: &str, load: impl FnOnce(&[u8]) -> T) -> LoadedPlugin<T> {
    let bytes = wasm(&name.replace('-', "_"));
    LoadedPlugin {
        name: name.into(),
        artifact: event_log::line_digest(&bytes),
        plugin: load(&bytes),
    }
}

struct Vault;

impl Secrets for Vault {
    fn resolve(&self, name: &str) -> Option<Secret> {
        (name == "model").then(|| Secret::new("test-key"))
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

fn conv() -> ConversationId {
    ConversationId("c".into())
}

/// A scripted model: serves one chat completion per request, in order, and
/// calls `hook` with each request's index and body before it answers.
struct Server {
    port: u16,
    bodies: JoinHandle<Vec<String>>,
}

type Hook = Box<dyn FnMut(usize, &str) + Send>;

fn serve(replies: Vec<String>, hook: Hook) -> Server {
    serve_with(replies.into_iter().map(|r| (200, r)).collect(), hook)
}

/// Like [`serve`], with each reply's HTTP status.
fn serve_with(replies: Vec<(u16, String)>, hook: Hook) -> Server {
    let head = |status| format!("{status} X");
    serve_heads(
        replies.into_iter().map(|(s, r)| (head(s), r)).collect(),
        hook,
    )
}

/// Like [`serve`], with the first lines of each reply's head: its status,
/// then any headers. With none, the connection is closed without a reply.
fn serve_heads(replies: Vec<(String, String)>, mut hook: Hook) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = thread::spawn(move || {
        let mut bodies = Vec::new();
        for (k, (first, reply)) in replies.iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let mut body = vec![0; len];
            stream.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            assert!(head.contains("authorization: bearer test-key"), "{head}");
            hook(k, &body);
            bodies.push(body);
            if first.is_empty() {
                continue;
            }
            let out = format!(
                "HTTP/1.1 {first}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            // The client may be gone, as after a stop.
            let _ = stream.write_all(out.as_bytes());
        }
        bodies
    });
    Server { port, bodies }
}

/// A chat completion with `content` and these tool calls.
fn reply(content: &str, calls: &[(&str, Value)]) -> String {
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (tool, args))| {
            json!({"id": format!("x{i}"), "type": "function",
                   "function": {"name": tool, "arguments": args.to_string()}})
        })
        .collect();
    let mut message = json!({"content": content});
    if !calls.is_empty() {
        message["tool_calls"] = Value::from(calls);
    }
    json!({"choices": [{"message": message}],
           "usage": {"prompt_tokens": 10, "completion_tokens": 5}})
    .to_string()
}

/// A store root and a workspace, both canonical paths.
struct Dirs {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    work: PathBuf,
}

fn dirs() -> Dirs {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let (root, work) = (base.join("store"), base.join("work"));
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&work).unwrap();
    Dirs {
        _tmp: tmp,
        root,
        work,
    }
}

/// How a test sets up the loop.
struct Setup {
    /// Fuel for the policy; too little makes every vote a crash, which
    /// counts as deny (A2).
    policy_fuel: u64,
    /// Fuel for the context plugin and the model adapter.
    context_fuel: u64,
    adapter_fuel: u64,
    ask_ms: u64,
    base: Decision,
    tokens: u64,
    model_calls: u64,
    wall_ms: u64,
    cost_micro_usd: u64,
    retry: RetrySettings,
    /// The adapter the model names.
    adapter: &'static str,
    tools: Vec<&'static str>,
    /// Bytes the loop's blob store refuses to keep.
    refused_blob: Option<&'static str>,
    /// What sees a reply as it is streamed.
    tap: Option<Tap>,
}

impl Default for Setup {
    fn default() -> Self {
        Setup {
            policy_fuel: 1_000_000_000,
            context_fuel: 1_000_000_000,
            adapter_fuel: 1_000_000_000,
            ask_ms: 10_000,
            base: Decision::Allow,
            tokens: Budget::UNLIMITED,
            model_calls: 10,
            wall_ms: Budget::UNLIMITED,
            cost_micro_usd: Budget::UNLIMITED,
            retry: RetrySettings {
                attempts: 3,
                first_ms: 1,
            },
            adapter: "model-http",
            tools: vec!["tool-fs", "tool-shell"],
            refused_blob: None,
            tap: None,
        }
    }
}

/// A blob store that refuses to keep one text, as a full disk would.
struct Refusing {
    inner: Arc<LocalBlobStore>,
    refused: Option<&'static str>,
}

impl BlobStore for Refusing {
    fn put(&self, bytes: &[u8]) -> event_log::Result<BlobRef> {
        if self.refused.is_some_and(|r| r.as_bytes() == bytes) {
            return Err(event_log::Error::Io(std::io::Error::other("refused")));
        }
        self.inner.put(bytes)
    }

    fn get(&self, blob: &Digest) -> event_log::Result<Content> {
        self.inner.get(blob)
    }

    fn get_prefix(&self, blob: &Digest, max: usize) -> event_log::Result<Content> {
        self.inner.get_prefix(blob, max)
    }

    fn redact(
        &self,
        log: &dyn LogStore,
        conversation: &ConversationId,
        fence: Fence,
        ts: Timestamp,
        blob: &Digest,
        reason: &str,
    ) -> event_log::Result<Seq> {
        self.inner
            .redact(log, conversation, fence, ts, blob, reason)
    }
}

type Agent = (AgentLoop, Arc<JsonlStore>, Arc<LocalBlobStore>);

fn agent(root: &Path, port: u16, s: Setup) -> Agent {
    try_agent(root, port, s).unwrap()
}

fn try_agent(root: &Path, port: u16, s: Setup) -> Result<Agent, Error> {
    let store = Arc::new(JsonlStore::new(root));
    let blobs = Arc::new(LocalBlobStore::new(root));
    let limits = Limits {
        fuel: 1_000_000_000,
        time_ms: 5_000,
        memory_bytes: 64 << 20,
    };
    let host = Host::new(store.clone(), blobs.clone(), limits).unwrap();
    let fuel = |fuel| Limits { fuel, ..limits };
    let plugins = Plugins {
        messages: named("context-basic", |b| {
            host.messages(b).unwrap().with_limits(fuel(s.context_fuel))
        }),
        context: Vec::new(),
        models: ["model-http", "model-responses"]
            .map(|name| {
                let load = |b: &[u8]| {
                    let adapter = host.model_adapter(b).unwrap();
                    adapter.with_limits(fuel(s.adapter_fuel))
                };
                (name.to_string(), named(name, load))
            })
            .into(),
        tools: s
            .tools
            .iter()
            .map(|t| named(t, |b| host.tool(b).unwrap()))
            .collect(),
        policies: vec![named("policy-base", |b| {
            host.policy(b).unwrap().with_limits(fuel(s.policy_fuel))
        })],
    };
    let gateway = Gateway::new(Box::new(UnconfinedBackend), Box::new(Vault)).unwrap();
    let gateway = Arc::new(match s.tap {
        Some(tap) => gateway.with_tap(tap),
        None => gateway,
    });
    let config = Config {
        gate: kernel::GateSettings {
            base: s.base,
            ask_ms: s.ask_ms,
        },
        budget: Budget {
            tokens: s.tokens,
            cost_micro_usd: s.cost_micro_usd,
            model_calls: s.model_calls,
            wall_ms: s.wall_ms,
        },
        retry: s.retry,
        context_tokens: 32_000,
        model: Model {
            adapter: s.adapter.into(),
            name: "scripted".into(),
            max_tokens: 256,
            effort: None,
            stream: false,
            key: Some(SecretHeader {
                secret: "model".into(),
                header: "authorization".into(),
                prefix: "Bearer ".into(),
            }),
            url: Some(format!("http://127.0.0.1:{port}/v1/chat/completions")),
        },
        commit: Commit("test".into()),
    };
    let refusing = Arc::new(Refusing {
        inner: blobs.clone(),
        refused: s.refused_blob,
    });
    let agent = AgentLoop::new(plugins, store.clone(), refusing, gateway, config)?;
    Ok((agent, store, blobs))
}

fn events(store: &dyn LogStore) -> Vec<Event> {
    store.read(&conv(), 1, u32::MAX).unwrap()
}

/// The log as a fresh reader sees it now, as another process would.
fn snapshot(root: &Path) -> Vec<Event> {
    events(&JsonlStore::new(root))
}

fn segment(root: &Path) -> PathBuf {
    root.join("conversations/c/log/00000000000000000001.jsonl")
}

fn id(s: &str) -> CallId {
    CallId(s.into())
}

fn final_state(e: &Event) -> Option<CallState> {
    match &e.body {
        Body::CallResult(r) => Some(r.state),
        Body::CallState(s)
            if matches!(
                s.state,
                CallState::Done | CallState::Refused | CallState::Failed | CallState::Cancelled
            ) =>
        {
            Some(s.state)
        }
        _ => None,
    }
}

fn is_state(e: &Event, call: &CallId, state: CallState) -> bool {
    e.call.as_ref() == Some(call) && matches!(&e.body, Body::CallState(s) if s.state == state)
}

/// Every call in `events` has exactly one final state, logged last among
/// its events, and a call that ran was Granted, then Enforcing, before
/// it. Returns each call's final state.
fn final_states(events: &[Event]) -> HashMap<CallId, CallState> {
    let mut out = HashMap::new();
    for e in events {
        let Body::CallProposed(_) = e.body else {
            continue;
        };
        let call = e.call.clone().unwrap();
        let mine: Vec<&Event> = events
            .iter()
            .filter(|x| x.call.as_ref() == Some(&call))
            .collect();
        let finals: Vec<CallState> = mine.iter().filter_map(|x| final_state(x)).collect();
        assert_eq!(finals.len(), 1, "{call:?}: {finals:?}");
        let last = mine.last().unwrap();
        assert_eq!(
            final_state(last),
            Some(finals[0]),
            "{call:?} ends with {last:?}"
        );
        if matches!(finals[0], CallState::Done | CallState::Failed) {
            let at = |state| mine.iter().position(|x| is_state(x, &call, state));
            let (granted, enforcing) = (at(CallState::Granted), at(CallState::Enforcing));
            assert!(granted.is_some() && granted < enforcing, "{call:?}");
        }
        out.insert(call, finals[0]);
    }
    out
}

/// Whether the log text `log`, as an effect saw it, holds the Granted
/// event of `call` and no final state for it yet.
fn granted_and_open(log: &str, call: &str) -> bool {
    let lines: Vec<Event> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let call = id(call);
    lines.iter().any(|e| is_state(e, &call, CallState::Granted))
        && !lines
            .iter()
            .any(|e| e.call.as_ref() == Some(&call) && final_state(e).is_some())
}

fn blob_text(blobs: &LocalBlobStore, e: &Event) -> String {
    let Body::CallResult(r) = &e.body else {
        panic!("not a result: {e:?}")
    };
    match blobs.get(&r.output.blob).unwrap() {
        Content::Present(b) => String::from_utf8(b).unwrap(),
        other => panic!("{other:?}"),
    }
}

fn result_of<'a>(events: &'a [Event], call: &str) -> &'a Event {
    let call = id(call);
    events
        .iter()
        .find(|e| e.call.as_ref() == Some(&call) && matches!(e.body, Body::CallResult(_)))
        .unwrap()
}

fn position(events: &[Event], pred: impl Fn(&Event) -> bool) -> usize {
    events.iter().position(pred).unwrap()
}

fn ended(events: &[Event]) -> Vec<EndReason> {
    events
        .iter()
        .filter_map(|e| match &e.body {
            Body::TurnEnded(t) => Some(t.reason),
            _ => None,
        })
        .collect()
}

fn verifies(store: &JsonlStore) {
    assert!(matches!(
        store.verify(&conv()).unwrap(),
        Integrity::Intact { .. }
    ));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn every_effect_follows_its_granted_event_and_every_call_ends_once() {
    let d = dirs();
    let (seg, a) = (segment(&d.root), d.work.join("a.txt"));
    let s = |p: &Path| p.to_str().unwrap().to_string();
    let replies = vec![
        reply(
            "",
            &[
                (
                    "fs",
                    json!({"op": "write_file", "path": s(&a), "content": "hello from the model"}),
                ),
                ("fs", json!({"op": "read_file", "path": s(&seg)})),
                (
                    "shell",
                    json!({"command": format!("cat a.txt; echo; cat {}", s(&seg)), "cwd": s(&d.work)}),
                ),
            ],
        ),
        reply("done", &[]),
    ];
    // The log as each model request found it.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (root, seen2) = (d.root.clone(), seen.clone());
    let server = serve(
        replies,
        Box::new(move |_, _| seen2.lock().unwrap().push(snapshot(&root))),
    );
    let (mut agent, store, blobs) = agent(&d.root, server.port, Setup::default());

    let inbox = Inbox::default();
    inbox.send(InboxItem::Message(
        "Write a.txt, then show me the log.".into(),
    ));
    // Every read, write and command asks; these answers wait for their call.
    for call in ["1.1.1", "1.1.2", "1.1.3"] {
        inbox.send(InboxItem::Answer(id(call), UserAnswer::Allow));
    }
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    let bodies = server.bodies.join().unwrap();
    assert_eq!(fs::read_to_string(&a).unwrap(), "hello from the model");
    assert!(inbox.pending().is_empty());

    let log = events(&*store);
    let states = final_states(&log);
    for call in ["1.1.model", "1.1.1", "1.1.2", "1.1.3", "1.2.model"] {
        assert_eq!(states[&id(call)], CallState::Done, "{call}");
    }
    assert_eq!(states.len(), 5);
    assert_eq!(ended(&log), [EndReason::Completed]);
    verifies(&store);

    // Each effect saw its own Granted event already durable, and no
    // final state: the model calls at the server, the read and the
    // command in the log file they read.
    let seen = seen.lock().unwrap();
    for (k, call) in ["1.1.model", "1.2.model"].iter().enumerate() {
        let log: String = seen[k]
            .iter()
            .map(|e| serde_json::to_string(e).unwrap() + "\n")
            .collect();
        assert!(granted_and_open(&log, call), "{call}");
    }
    let read = blob_text(&blobs, result_of(&log, "1.1.2"));
    let (notes, text) = read.split_once("\n-----\n").unwrap();
    assert!(notes.contains(", the whole file, version "), "{notes}");
    assert!(granted_and_open(text, "1.1.2"));
    let shell: Value = serde_json::from_str(&blob_text(&blobs, result_of(&log, "1.1.3"))).unwrap();
    let stdout = shell["stdout"].as_str().unwrap();
    let (written, log_text) = stdout.split_once('\n').unwrap();
    assert_eq!(written, "hello from the model");
    assert!(granted_and_open(log_text, "1.1.3"));

    // The second request shows the model your message, its reply, and
    // each output right after it, but not the first request again.
    let body: Value = serde_json::from_str(&bodies[1]).unwrap();
    let messages = body["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        ["system", "user", "assistant", "tool", "tool", "tool"]
    );
    assert_eq!(messages[1]["content"], "Write a.txt, then show me the log.");
    assert_eq!(messages[5]["tool_call_id"], "call_1_1_3");
    let output = messages[5]["content"].as_str().unwrap();
    assert!(output.contains("hello from the model"), "{output}");
    assert_eq!(bodies[1].matches("You are eft").count(), 1, "{}", bodies[1]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_model_reads_a_50_kb_file_in_parts_and_changes_one_line() {
    let d = dirs();
    let path = d.work.join("big.txt");
    let lines: Vec<String> = (1..=1000)
        .map(|k| format!("line {k:04}: {}\n", "x".repeat(39)))
        .collect();
    let before = lines.concat();
    assert_eq!(before.len(), 51_000);
    fs::write(&path, &before).unwrap();
    let p = path.to_str().unwrap();
    let call = |args: Value| reply("", &[("fs", args)]);
    let read = |first: u64| call(json!({"op": "read_file", "path": p, "first_line": first}));
    let old = format!("line 0500: {}", "x".repeat(39));
    let replies = vec![
        read(1),
        read(322),
        read(643),
        read(964),
        call(
            json!({"op": "edit_file", "path": p, "old_text": old, "new_text": "line 0500: changed"}),
        ),
        reply("Changed line 500.", &[]),
    ];
    let server = serve(replies, Box::new(|_, _| {}));
    let (mut agent, store, blobs) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Change line 500 of big.txt.".into()));
    for step in 1..=5 {
        inbox.send(InboxItem::Answer(
            id(&format!("1.{step}.1")),
            UserAnswer::Allow,
        ));
    }
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    assert_eq!(server.bodies.join().unwrap().len(), 6);

    let log = events(&*store);
    let mut shown = String::new();
    for (step, next) in [(1, Some(322)), (2, Some(643)), (3, Some(964)), (4, None)] {
        let out = blob_text(&blobs, result_of(&log, &format!("1.{step}.1")));
        let (notes, text) = out.split_once("\n-----\n").unwrap();
        let read_on = next.map_or("To read on".into(), |n| {
            format!("To read on, use first_line {n}.")
        });
        assert_eq!(notes.contains(&read_on), next.is_some(), "{notes}");
        assert!(!notes.contains("version "), "{notes}");
        shown.push_str(text);
    }
    // Every line was shown once, in order.
    assert_eq!(shown, before);
    assert_eq!(
        blob_text(&blobs, result_of(&log, "1.5.1")),
        format!("Replaced the text at line 500 of {p}.")
    );
    let mut after = lines.clone();
    after[499] = "line 0500: changed\n".into();
    assert_eq!(fs::read_to_string(&path).unwrap(), after.concat());
    verifies(&store);
}

/// Copies a directory tree.
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A store as a crash during the second model call of a turn leaves it:
/// that call is Enforcing. Returns its root.
fn crash_in_the_second_model_call(d: &Dirs) -> PathBuf {
    let a = d.work.join("a.txt");
    let crashed = d.root.with_file_name("crashed");
    let replies = vec![
        reply(
            "",
            &[(
                "fs",
                json!({"op": "write_file", "path": a.to_str().unwrap(), "content": "x"}),
            )],
        ),
        reply("done", &[]),
    ];
    let (root, to) = (d.root.clone(), crashed.clone());
    let server = serve(
        replies,
        Box::new(move |k, _| {
            if k == 1 {
                copy_dir(&root, &to);
            }
        }),
    );
    let (mut first, _, _) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Write a.txt.".into()));
    inbox.send(InboxItem::Answer(id("1.1.1"), UserAnswer::Allow));
    first.turn(&conv(), &inbox).unwrap();
    server.bodies.join().unwrap();

    let at_crash = events(&JsonlStore::new(&crashed));
    assert!(is_state(
        at_crash.last().unwrap(),
        &id("1.2.model"),
        CallState::Enforcing
    ));
    crashed
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn recovery_cancels_what_a_crash_left_open_and_resumes_the_turn() {
    let d = dirs();
    let crashed = crash_in_the_second_model_call(&d);
    let at_crash = events(&JsonlStore::new(&crashed));

    let server = serve(
        vec![reply("done after the crash", &[])],
        Box::new(|_, _| {}),
    );
    let (mut agent, store, _) = agent(&crashed, server.port, Setup::default());
    assert!(agent.recover(&conv()).unwrap());
    let log = events(&*store);
    let n = at_crash.len();
    assert_eq!(
        log[n].body,
        Body::ConversationState(ConversationState::Recovering)
    );
    assert!(is_state(
        &log[n + 1],
        &id("1.2.model"),
        CallState::Cancelled
    ));
    assert_eq!(log.len(), n + 2);

    // The turn goes on at a new step, and ends through the continue rule.
    assert_eq!(
        agent.turn(&conv(), &Inbox::default()).unwrap(),
        Some(EndReason::Completed)
    );
    server.bodies.join().unwrap();
    let log = events(&*store);
    let states = final_states(&log);
    assert_eq!(states[&id("1.1.1")], CallState::Done);
    assert_eq!(states[&id("1.2.model")], CallState::Cancelled);
    assert_eq!(states[&id("1.3.model")], CallState::Done);
    assert_eq!(ended(&log), [EndReason::Completed]);
    verifies(&store);
    // Nothing more to recover, and no message: nothing to do.
    assert!(!agent.recover(&conv()).unwrap());
    assert_eq!(agent.turn(&conv(), &Inbox::default()).unwrap(), None);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_steer_lands_only_at_a_step_boundary_and_never_answers_an_ask() {
    let d = dirs();
    let b = d.work.join("b.txt");
    let replies = vec![
        reply(
            "",
            &[(
                "fs",
                json!({"op": "write_file", "path": b.to_str().unwrap(), "content": "x"}),
            )],
        ),
        reply("ok", &[]),
        reply("next done", &[]),
    ];
    let inbox = Inbox::default();
    let sender = inbox.clone();
    // During the first model call: a steer, and a message for later.
    let server = serve(
        replies,
        Box::new(move |k, _| {
            if k == 0 {
                sender.send(InboxItem::Steer("write c.txt instead".into()));
                sender.send(InboxItem::Message("next task".into()));
            }
        }),
    );
    let setup = Setup {
        ask_ms: 300,
        ..Setup::default()
    };
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    inbox.send(InboxItem::Message("Write b.txt.".into()));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    // The message waits for the next turn.
    assert_eq!(inbox.pending(), [InboxItem::Message("next task".into())]);

    let log = events(&*store);
    // The steer was waiting while the write asked, and did not answer it:
    // the ask expired (V2), and the file was never written.
    let refused = position(&log, |e| is_state(e, &id("1.1.1"), CallState::Refused));
    let Body::CallState(s) = &log[refused].body else {
        unreachable!()
    };
    assert_eq!(s.reason.as_deref(), Some("the ask expired"));
    assert!(!b.exists());
    // It landed after the step's last call ended, before the next model call.
    let steers: Vec<usize> = (0..log.len())
        .filter(|&i| matches!(log[i].body, Body::InputSteer(_)))
        .collect();
    let next = position(&log, |e| {
        e.call == Some(id("1.2.model")) && matches!(e.body, Body::CallProposed(_))
    });
    assert_eq!(steers.len(), 1);
    assert!(refused < steers[0] && steers[0] < next);

    // The next turn opens on the waiting message.
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    let bodies = server.bodies.join().unwrap();
    assert!(!bodies[0].contains("write c.txt instead"));
    assert!(bodies[1].contains("write c.txt instead"));
    assert!(bodies[2].contains("next task"));
    let log = events(&*store);
    let first_end = position(&log, |e| matches!(e.body, Body::TurnEnded(_)));
    let messages: Vec<usize> = (0..log.len())
        .filter(|&i| matches!(log[i].body, Body::InputUser(_)))
        .collect();
    assert_eq!(messages.len(), 2);
    assert!(messages[1] > first_end);
    final_states(&log);
    verifies(&store);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_denied_call_never_runs() {
    let d = dirs();
    let c = d.work.join("c.txt");
    let replies = vec![
        reply(
            "",
            &[(
                "fs",
                json!({"op": "write_file", "path": c.to_str().unwrap(), "content": "x"}),
            )],
        ),
        reply("ok", &[]),
    ];
    let server = serve(replies, Box::new(|_, _| {}));
    // A policy that runs out of fuel casts a failed vote: deny (A2).
    let setup = Setup {
        policy_fuel: 1,
        ..Setup::default()
    };
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Write c.txt.".into()));
    // An answer can't help a call that never asks.
    inbox.send(InboxItem::Answer(id("1.1.1"), UserAnswer::Allow));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    server.bodies.join().unwrap();
    assert!(!c.exists());
    assert!(inbox.pending().is_empty());

    let log = events(&*store);
    let call = id("1.1.1");
    let vote = log
        .iter()
        .find_map(|e| match &e.body {
            Body::CallVote(v) if e.call.as_ref() == Some(&call) => Some(v.vote),
            _ => None,
        })
        .unwrap();
    assert_eq!(vote, Vote::Failed);
    let refused = &log[position(&log, |e| is_state(e, &call, CallState::Refused))];
    let Body::CallState(s) = &refused.body else {
        unreachable!()
    };
    assert_eq!(s.verdict, Some(Decision::Deny));
    assert!(!log.iter().any(|e| is_state(e, &call, CallState::Granted)));
    assert_eq!(final_states(&log)[&call], CallState::Refused);
    verifies(&store);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_budget_ends_the_turn_before_a_model_call_past_it() {
    let d = dirs();
    let path = d.work.join("d.txt");
    let replies = vec![reply(
        "",
        &[(
            "fs",
            json!({"op": "write_file", "path": path.to_str().unwrap(), "content": "x"}),
        )],
    )];
    let server = serve(replies, Box::new(|_, _| {}));
    let setup = Setup {
        policy_fuel: 1,
        model_calls: 1,
        ..Setup::default()
    };
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Write d.txt.".into()));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::BudgetExhausted)
    );
    assert_eq!(server.bodies.join().unwrap().len(), 1);
    let log = events(&*store);
    assert_eq!(ended(&log), [EndReason::BudgetExhausted]);
    final_states(&log);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_zero_budget_ends_the_turn_before_any_model_call() {
    let d = dirs();
    let server = serve(vec![], Box::new(|_, _| {}));
    let setup = Setup {
        model_calls: 0,
        ..Setup::default()
    };
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Anything.".into()));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::BudgetExhausted)
    );
    let log = events(&*store);
    assert!(!log.iter().any(|e| matches!(e.body, Body::CallProposed(_))));
    assert_eq!(ended(&log), [EndReason::BudgetExhausted]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_resumed_turn_keeps_the_model_calls_and_time_it_spent() {
    // Two model calls started before the crash, the second cut off: a
    // budget of two is spent, and no request is sent.
    let d = dirs();
    let crashed = crash_in_the_second_model_call(&d);
    let server = serve(vec![], Box::new(|_, _| {}));
    let setup = Setup {
        model_calls: 2,
        ..Setup::default()
    };
    let (mut spent, store, _) = agent(&crashed, server.port, setup);
    assert_eq!(
        spent.turn(&conv(), &Inbox::default()).unwrap(),
        Some(EndReason::BudgetExhausted)
    );
    assert!(server.bodies.join().unwrap().is_empty());
    let log = events(&*store);
    assert!(!log.iter().any(|e| e.call == Some(id("1.3.model"))));
    final_states(&log);

    // The time counts from the turn's first event, not from the restart.
    let d = dirs();
    let crashed = crash_in_the_second_model_call(&d);
    thread::sleep(Duration::from_millis(50));
    let server = serve(vec![], Box::new(|_, _| {}));
    let setup = Setup {
        wall_ms: 50,
        ..Setup::default()
    };
    let (mut late, _, _) = agent(&crashed, server.port, setup);
    assert_eq!(
        late.turn(&conv(), &Inbox::default()).unwrap(),
        Some(EndReason::BudgetExhausted)
    );
    assert!(server.bodies.join().unwrap().is_empty());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_finite_cost_budget_is_refused() {
    let d = dirs();
    let setup = Setup {
        cost_micro_usd: 1_000,
        ..Setup::default()
    };
    assert!(matches!(
        try_agent(&d.root, 1, setup),
        Err(Error::CostNotMetered)
    ));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_unlimited_model_calls_budget_is_refused() {
    let d = dirs();
    let setup = Setup {
        model_calls: Budget::UNLIMITED,
        ..Setup::default()
    };
    assert!(matches!(
        try_agent(&d.root, 1, setup),
        Err(Error::UnlimitedModelCalls)
    ));
}

/// A reply that writes `content` to `path`.
fn write_reply(path: &Path, content: &str) -> String {
    reply(
        "",
        &[(
            "fs",
            json!({"op": "write_file", "path": path.to_str().unwrap(), "content": content}),
        )],
    )
}

/// The verdict and reason logged when a call was refused.
fn refused(log: &[Event], call: &str) -> (Option<Decision>, Option<String>) {
    let e = &log[position(log, |e| is_state(e, &id(call), CallState::Refused))];
    let Body::CallState(s) = &e.body else {
        unreachable!()
    };
    (s.verdict, s.reason.clone())
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_call_you_deny_never_runs() {
    let d = dirs();
    let path = d.work.join("e.txt");
    let server = serve(
        vec![write_reply(&path, "x"), reply("ok", &[])],
        Box::new(|_, _| {}),
    );
    let (mut agent, store, _) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Write e.txt.".into()));
    inbox.send(InboxItem::Answer(id("1.1.1"), UserAnswer::Deny));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    server.bodies.join().unwrap();
    assert!(!path.exists());
    let log = events(&*store);
    assert_eq!(refused(&log, "1.1.1"), (None, Some("denied by you".into())));
    assert_eq!(final_states(&log)[&id("1.1.1")], CallState::Refused);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_edited_call_runs_with_your_args_and_their_claims() {
    let d = dirs();
    let (asked, edited) = (d.work.join("f.txt"), d.work.join("g.txt"));
    let server = serve(
        vec![write_reply(&asked, "x"), reply("ok", &[])],
        Box::new(|_, _| {}),
    );
    let (mut agent, store, _) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Write f.txt.".into()));
    let args = json!({"op": "write_file", "path": edited.to_str().unwrap(), "content": "yours"});
    inbox.send(InboxItem::Answer(
        id("1.1.1"),
        UserAnswer::Edit(args.to_string()),
    ));
    // The edit is decided again, and asks again.
    inbox.send(InboxItem::Answer(id("1.1.1"), UserAnswer::Allow));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    server.bodies.join().unwrap();
    assert!(!asked.exists());
    assert_eq!(fs::read_to_string(&edited).unwrap(), "yours");
    let log = events(&*store);
    let declared: Vec<&types::Claims> = log
        .iter()
        .filter_map(|e| match &e.body {
            Body::CallDeclared(d) if e.call == Some(id("1.1.1")) => Some(&d.claims),
            _ => None,
        })
        .collect();
    let file = |p: &Path| format!("file:{}", p.to_str().unwrap());
    assert_eq!(declared.len(), 2);
    assert_eq!(declared[0].writes, [file(&asked)]);
    assert_eq!(declared[1].writes, [file(&edited)]);
    assert_eq!(final_states(&log)[&id("1.1.1")], CallState::Done);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_edit_of_the_model_call_is_a_deny() {
    let d = dirs();
    let server = serve(vec![], Box::new(|_, _| {}));
    let setup = Setup {
        base: Decision::Ask,
        ..Setup::default()
    };
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Anything.".into()));
    inbox.send(InboxItem::Answer(
        id("1.1.model"),
        UserAnswer::Edit("{}".into()),
    ));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Failed)
    );
    assert!(server.bodies.join().unwrap().is_empty());
    let log = events(&*store);
    assert_eq!(
        refused(&log, "1.1.model"),
        (None, Some("denied by you".into()))
    );
    final_states(&log);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_command_runs_once() {
    let d = dirs();
    let n = d.work.join("n.txt");
    let call = (
        "shell",
        json!({"command": "echo x >> n.txt", "cwd": d.work.to_str().unwrap()}),
    );
    let server = serve(
        vec![reply("", &[call]), reply("ok", &[])],
        Box::new(|_, _| {}),
    );
    let (mut agent, _, _) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Append x.".into()));
    inbox.send(InboxItem::Answer(id("1.1.1"), UserAnswer::Allow));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    server.bodies.join().unwrap();
    assert_eq!(fs::read_to_string(&n).unwrap(), "x\n");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_tool_that_is_not_loaded_is_denied_without_asking() {
    let d = dirs();
    let server = serve(
        vec![reply("", &[("nope", json!({}))]), reply("ok", &[])],
        Box::new(|_, _| {}),
    );
    let (mut agent, store, _) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Use nope.".into()));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    server.bodies.join().unwrap();
    let log = events(&*store);
    let votes: Vec<(&types::By, Vote)> = log
        .iter()
        .filter_map(|e| match &e.body {
            Body::CallVote(v) if e.call == Some(id("1.1.1")) => Some((&e.by, v.vote)),
            _ => None,
        })
        .collect();
    assert_eq!(votes, [(&types::By::Kernel, Vote::Deny)]);
    assert_eq!(refused(&log, "1.1.1").0, Some(Decision::Deny));
    assert!(!log.iter().any(|e| matches!(
        e.body,
        Body::ConversationState(ConversationState::AwaitingAnswer)
    )));
    final_states(&log);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stop_while_the_model_answers_ends_the_turn_though_the_answer_came() {
    let d = dirs();
    let inbox = Inbox::default();
    let sender = inbox.clone();
    // The answer comes right after the stop, and its calls are not made.
    let server = serve(
        vec![reply("", &[("nope", json!({}))])],
        Box::new(move |_, _| sender.send(InboxItem::Stop)),
    );
    let (mut agent, store, _) = agent(&d.root, server.port, Setup::default());
    inbox.send(InboxItem::Message("Go.".into()));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::StoppedByYou)
    );
    assert_eq!(server.bodies.join().unwrap().len(), 1);
    let log = events(&*store);
    assert_eq!(
        final_states(&log),
        HashMap::from([(id("1.1.model"), CallState::Cancelled)])
    );
    assert_eq!(ended(&log), [EndReason::StoppedByYou]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stop_sent_before_the_message_stops_no_turn() {
    let d = dirs();
    let server = serve(vec![reply("done", &[])], Box::new(|_, _| {}));
    let (mut agent, _, _) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Stop);
    assert_eq!(agent.turn(&conv(), &inbox).unwrap(), None);
    inbox.send(InboxItem::Stop);
    inbox.send(InboxItem::Message("Go.".into()));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    assert!(inbox.pending().is_empty());
}

/// Sends `item` once the log shows the conversation waiting for you.
fn send_when_asked(root: &Path, inbox: &Inbox, item: InboxItem) -> JoinHandle<()> {
    send_when(root, inbox, item, |e| {
        matches!(
            e.body,
            Body::ConversationState(ConversationState::AwaitingAnswer)
        )
    })
}

/// Sends `item` once the log holds an event that `pred` matches.
fn send_when(
    root: &Path,
    inbox: &Inbox,
    item: InboxItem,
    pred: impl Fn(&Event) -> bool + Send + 'static,
) -> JoinHandle<()> {
    let (root, inbox) = (root.to_path_buf(), inbox.clone());
    thread::spawn(move || {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if snapshot(&root).iter().any(&pred) {
                inbox.send(item);
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("never seen");
    })
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_answer_sent_while_the_ask_waits_is_taken() {
    let d = dirs();
    let path = d.work.join("h.txt");
    let server = serve(
        vec![write_reply(&path, "x"), reply("ok", &[])],
        Box::new(|_, _| {}),
    );
    let (mut agent, store, _) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Write h.txt.".into()));
    let sender = send_when_asked(
        &d.root,
        &inbox,
        InboxItem::Answer(id("1.1.1"), UserAnswer::Allow),
    );
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    sender.join().unwrap();
    server.bodies.join().unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "x");
    assert_eq!(
        final_states(&events(&*store))[&id("1.1.1")],
        CallState::Done
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stop_during_an_ask_cancels_the_call() {
    let d = dirs();
    let path = d.work.join("i.txt");
    let server = serve(vec![write_reply(&path, "x")], Box::new(|_, _| {}));
    let (mut agent, store, _) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Write i.txt.".into()));
    let sender = send_when_asked(&d.root, &inbox, InboxItem::Stop);
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::StoppedByYou)
    );
    sender.join().unwrap();
    assert_eq!(server.bodies.join().unwrap().len(), 1);
    assert!(!path.exists());
    let log = events(&*store);
    assert_eq!(final_states(&log)[&id("1.1.1")], CallState::Cancelled);
    assert_eq!(ended(&log), [EndReason::StoppedByYou]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_model_error_or_a_malformed_reply_fails_the_turn() {
    let bad_call = json!({"choices": [{"message": {"content": "", "tool_calls": [{"function": {"name": 5}}]}}],
                          "usage": {"prompt_tokens": 1, "completion_tokens": 1}})
    .to_string();
    for reply in [(401, "{}".to_string()), (200, bad_call)] {
        let d = dirs();
        let server = serve_with(vec![reply], Box::new(|_, _| {}));
        let (mut agent, store, _) = agent(&d.root, server.port, Setup::default());
        let inbox = Inbox::default();
        inbox.send(InboxItem::Message("Anything.".into()));
        assert_eq!(
            agent.turn(&conv(), &inbox).unwrap(),
            Some(EndReason::Failed)
        );
        server.bodies.join().unwrap();
        let log = events(&*store);
        assert_eq!(final_states(&log)[&id("1.1.model")], CallState::Failed);
        // The model call's state says why, and no reply was logged.
        let failed = position(&log, |e| is_state(e, &id("1.1.model"), CallState::Failed));
        let Body::CallState(s) = &log[failed].body else {
            unreachable!()
        };
        assert!(s.reason.is_some());
        assert!(!log.iter().any(|e| matches!(e.body, Body::ModelResponse(_))));
        assert_eq!(ended(&log), [EndReason::Failed]);
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stop_kills_a_running_command() {
    let d = dirs();
    let call = (
        "shell",
        json!({"command": "sleep 30", "cwd": d.work.to_str().unwrap()}),
    );
    let server = serve(vec![reply("", &[call])], Box::new(|_, _| {}));
    let (mut agent, store, _) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Sleep.".into()));
    inbox.send(InboxItem::Answer(id("1.1.1"), UserAnswer::Allow));
    let sender = send_when(&d.root, &inbox, InboxItem::Stop, |e| {
        is_state(e, &id("1.1.1"), CallState::Enforcing)
    });
    let start = Instant::now();
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::StoppedByYou)
    );
    // Long before the command ends, or the gateway's timeout.
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    sender.join().unwrap();
    assert_eq!(server.bodies.join().unwrap().len(), 1);
    let log = events(&*store);
    assert_eq!(final_states(&log)[&id("1.1.1")], CallState::Cancelled);
    assert_eq!(ended(&log), [EndReason::StoppedByYou]);
    assert!(inbox.pending().is_empty());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_plugin_that_fails_before_the_model_call_logs_why_the_turn_failed() {
    let crash = [
        Setup {
            context_fuel: 1,
            ..Setup::default()
        },
        Setup {
            adapter_fuel: 1,
            ..Setup::default()
        },
    ];
    for (setup, plugin) in crash.into_iter().zip(["context-basic", "model-http"]) {
        let d = dirs();
        let server = serve(vec![], Box::new(|_, _| {}));
        let (mut agent, store, _) = agent(&d.root, server.port, setup);
        let inbox = Inbox::default();
        inbox.send(InboxItem::Message("Anything.".into()));
        assert_eq!(
            agent.turn(&conv(), &inbox).unwrap(),
            Some(EndReason::Failed)
        );
        assert!(server.bodies.join().unwrap().is_empty());
        let log = events(&*store);
        assert!(!log.iter().any(|e| matches!(e.body, Body::CallProposed(_))));
        let error = log
            .iter()
            .find_map(|e| match &e.body {
                Body::TurnEnded(t) => t.error.clone(),
                _ => None,
            })
            .unwrap();
        assert!(error.contains(plugin), "{error}");
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_resumed_turn_counts_the_tokens_the_live_turn_counted() {
    // Each reply spends 15 tokens. Live, a budget of 15 ends the turn
    // before its second model call.
    let d = dirs();
    let server = serve(vec![reply("", &[("nope", json!({}))])], Box::new(|_, _| {}));
    let setup = Setup {
        tokens: 15,
        ..Setup::default()
    };
    let (mut live, _, _) = agent(&d.root, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Go.".into()));
    assert_eq!(
        live.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::BudgetExhausted)
    );
    assert_eq!(server.bodies.join().unwrap().len(), 1);

    // Resumed after a crash in its second model call, the turn has spent
    // the same 15 tokens: so 15 is spent, and 16 is not.
    for (tokens, requests) in [(15, 0), (16, 1)] {
        let d = dirs();
        let crashed = crash_in_the_second_model_call(&d);
        let server = serve(
            (0..requests).map(|_| reply("done", &[])).collect(),
            Box::new(|_, _| {}),
        );
        let setup = Setup {
            tokens,
            ..Setup::default()
        };
        let (mut resumed, _, _) = agent(&crashed, server.port, setup);
        let end = resumed.turn(&conv(), &Inbox::default()).unwrap();
        assert_eq!(server.bodies.join().unwrap().len(), requests, "{tokens}");
        let want = if requests == 0 {
            EndReason::BudgetExhausted
        } else {
            EndReason::Completed
        };
        assert_eq!(end, Some(want), "{tokens}");
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_steer_that_was_not_logged_goes_back_to_the_inbox() {
    let d = dirs();
    let inbox = Inbox::default();
    let sender = inbox.clone();
    let server = serve(
        vec![reply("", &[("nope", json!({}))])],
        Box::new(move |_, _| {
            sender.send(InboxItem::Steer("first".into()));
            sender.send(InboxItem::Steer("second".into()));
            sender.send(InboxItem::Steer("third".into()));
        }),
    );
    let setup = Setup {
        refused_blob: Some("second"),
        ..Setup::default()
    };
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    inbox.send(InboxItem::Message("Go.".into()));
    assert!(matches!(agent.turn(&conv(), &inbox), Err(Error::Log(_))));
    server.bodies.join().unwrap();
    assert_eq!(
        inbox.pending(),
        [
            InboxItem::Steer("second".into()),
            InboxItem::Steer("third".into())
        ]
    );
    let steers = events(&*store)
        .iter()
        .filter(|e| matches!(e.body, Body::InputSteer(_)))
        .count();
    assert_eq!(steers, 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_missing_adapter_or_two_tools_of_one_name_are_refused() {
    let d = dirs();
    let setup = Setup {
        adapter: "nope",
        ..Setup::default()
    };
    assert!(matches!(
        try_agent(&d.root, 1, setup),
        Err(Error::NoAdapter(key)) if key == "nope"
    ));
    let setup = Setup {
        tools: vec!["tool-fs", "tool-shell", "tool-fs"],
        ..Setup::default()
    };
    assert!(matches!(
        try_agent(&d.root, 1, setup),
        Err(Error::DuplicateTool(name)) if name == "fs"
    ));
}

/// The retries in `log`: the status of each, and how long the wait was.
fn retries(log: &[Event]) -> Vec<(Option<u16>, u64)> {
    let retry = |e: &Event| match &e.body {
        Body::ModelRetry(r) => Some((r.status, r.wait_ms)),
        _ => None,
    };
    log.iter().filter_map(retry).collect()
}

fn head(first: &str) -> (String, String) {
    (first.into(), r#"{"error": "why"}"#.into())
}

/// Far longer than these turns take, so one that waits for it shows.
const MINUTE_MS: u64 = 60_000;

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_turn_completes_after_failures_that_pass_each_attempt_a_call_of_its_own() {
    // What fails, twice; an empty head closes the connection.
    for (first, status) in [
        ("429 X", Some(429)),
        ("408 X", Some(408)),
        ("503 X", Some(503)),
        ("", None),
    ] {
        let d = dirs();
        let replies = vec![
            head(first),
            head(first),
            ("200 X".into(), reply("done", &[])),
        ];
        let server = serve_heads(replies, Box::new(|_, _| {}));
        // Three calls are all it needs, so each attempt spends one.
        let setup = Setup {
            model_calls: 3,
            ..Setup::default()
        };
        let (mut agent, store, _) = agent(&d.root, server.port, setup);
        let inbox = Inbox::default();
        inbox.send(InboxItem::Message("Go.".into()));
        assert_eq!(
            agent.turn(&conv(), &inbox).unwrap(),
            Some(EndReason::Completed),
            "{first}"
        );
        // The same request each time.
        let bodies = server.bodies.join().unwrap();
        assert_eq!(bodies.len(), 3);
        assert!(bodies.iter().all(|b| *b == bodies[0]));

        let log = events(&*store);
        let states = final_states(&log);
        assert_eq!(states[&id("1.1.model")], CallState::Failed);
        assert_eq!(states[&id("1.2.model")], CallState::Failed);
        assert_eq!(states[&id("1.3.model")], CallState::Done);
        // Each wait is logged after its attempt failed, before the next.
        let retried = retries(&log);
        assert_eq!(retried, [(status, 1), (status, retried[1].1)]);
        assert!((2..=3).contains(&retried[1].1), "{retried:?}");
        let failed = position(&log, |e| is_state(e, &id("1.1.model"), CallState::Failed));
        assert!(matches!(log[failed + 1].body, Body::ModelRetry(_)));
        let Body::CallState(s) = &log[failed].body else {
            unreachable!()
        };
        assert!(s.reason.is_some());
        verifies(&store);
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_wait_the_server_asks_for_is_used_instead() {
    let d = dirs();
    let replies = vec![
        head("429 X\r\nRetry-After: 1"),
        head("503 X\r\nRetry-After: 1"),
        ("200 X".into(), reply("done", &[])),
    ];
    let server = serve_heads(replies, Box::new(|_, _| {}));
    let setup = Setup {
        retry: RetrySettings {
            attempts: 3,
            first_ms: MINUTE_MS,
        },
        ..Setup::default()
    };
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Go.".into()));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Completed)
    );
    server.bodies.join().unwrap();
    let log = events(&*store);
    assert_eq!(retries(&log), [(Some(429), 1000), (Some(503), 1000)]);
    // It answered in the end.
    assert_eq!(agent.unanswered(), None);
    // The next attempt came after the wait.
    let waits = position(&log, |e| matches!(e.body, Body::ModelRetry(_)));
    let next = position(&log, |e| e.call == Some(id("1.2.model")));
    let waited = log[next].ts.as_ms() - log[waits].ts.as_ms();
    assert!(waited >= 999, "{waited}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_turn_fails_at_once_when_another_attempt_is_no_use_or_too_late() {
    // A bad key; a wait past the turn's time; the last model call.
    for (first, wall_ms, model_calls) in [
        ("401 X\r\nRetry-After: 0", MINUTE_MS, 10),
        ("429 X\r\nRetry-After: 60", MINUTE_MS, 10),
        ("429 X\r\nRetry-After: 0", MINUTE_MS, 1),
    ] {
        let d = dirs();
        let server = serve_heads(vec![head(first)], Box::new(|_, _| {}));
        let setup = Setup {
            wall_ms,
            model_calls,
            ..Setup::default()
        };
        let (mut agent, store, _) = agent(&d.root, server.port, setup);
        let inbox = Inbox::default();
        inbox.send(InboxItem::Message("Go.".into()));
        assert_eq!(
            agent.turn(&conv(), &inbox).unwrap(),
            Some(EndReason::Failed),
            "{first}"
        );
        assert_eq!(server.bodies.join().unwrap().len(), 1);
        let status = agent.unanswered().unwrap().status;
        assert_eq!(status, Some(first[..3].parse().unwrap()));
        let log = events(&*store);
        assert_eq!(retries(&log), []);
        let failed = position(&log, |e| is_state(e, &id("1.1.model"), CallState::Failed));
        let Body::CallState(s) = &log[failed].body else {
            unreachable!()
        };
        let why = s.reason.as_deref().unwrap();
        assert!(why.contains("why") && why.contains(&first[..3]), "{why}");
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_provider_that_always_fails_ends_the_turn_when_the_attempts_are_used_up() {
    let d = dirs();
    // The second attempt answers, so the count of the next step starts anew.
    let replies = vec![
        head("500 X"),
        ("200 X".into(), reply("", &[("nope", json!({}))])),
        head("500 X"),
        head("500 X"),
        head("500 X"),
    ];
    let server = serve_heads(replies, Box::new(|_, _| {}));
    let (mut agent, store, _) = agent(&d.root, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Go.".into()));
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::Failed)
    );
    assert_eq!(agent.unanswered().unwrap().status, Some(500));
    let log = events(&*store);
    assert_eq!(retries(&log).len(), 3);
    assert_eq!(server.bodies.join().unwrap().len(), 5);
    assert_eq!(ended(&log), [EndReason::Failed]);
    final_states(&log);
    verifies(&store);
}

/// Whatever its status, a reply that can't be used is none, and only what the
/// request can cause is no outage.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_reply_that_can_not_be_used_is_none() {
    let stream = "200 X\r\nContent-Type: text/event-stream";
    let error = "data: {\"error\": {\"code\": 502, \"message\": \"gone\"}}\n\n";
    // The connection is closed after one piece, or in the middle of a page.
    let breaks = format!("{stream}\r\nTransfer-Encoding: chunked");
    let half = "data: {\"choices\": [{\"delta\": {\"content\": \"Hal\"}}]}\n\n";
    let half = format!("{:x}\r\n{half}\r\n", half.len());
    let cut = "200 X\r\nTransfer-Encoding: chunked";
    for (first, body, status, outage) in [
        (&breaks[..], &half[..], None, true),
        (stream, error, Some(502), true),
        ("200 X", "<html>Back soon</html>", Some(200), true),
        (cut, "ff\r\n{", None, true),
        ("401 X", "{}", Some(401), true),
        ("402 X", "{}", Some(402), true),
        ("400 X", "{}", Some(400), false),
        ("413 X", "{}", Some(413), false),
    ] {
        let d = dirs();
        let replies = vec![(first.to_string(), body.to_string())];
        let server = serve_heads(replies, Box::new(|_, _| {}));
        let setup = Setup {
            retry: RetrySettings {
                attempts: 1,
                first_ms: 1,
            },
            ..Setup::default()
        };
        let (mut agent, _, _) = agent(&d.root, server.port, setup);
        let inbox = Inbox::default();
        inbox.send(InboxItem::Message("Go.".into()));
        let end = agent.turn(&conv(), &inbox).unwrap();
        assert_eq!(end, Some(EndReason::Failed), "{first}: {body}");
        server.bodies.join().unwrap();
        let failure = agent.unanswered().unwrap();
        assert_eq!(failure.status, status, "{first}: {body}");
        assert_eq!(kernel::outage(&failure), outage, "{first}: {body}");
    }
}

const STREAM: &str = "200 X\r\nContent-Type: text/event-stream";

/// A chunk of a streamed chat completion that adds `delta`.
fn chunk(delta: Value) -> String {
    format!("data: {}\n\n", json!({"choices": [{"delta": delta}]}))
}

/// A stream of `chunks` whose connection is cut after them.
fn cut(chunks: &str) -> (String, String) {
    let head = format!("{STREAM}\r\nTransfer-Encoding: chunked");
    (head, format!("{:x}\r\n{chunks}\r\n", chunks.len()))
}

/// A call of `tool-fs` that would write a file, but only a part of it unless
/// `whole`.
fn write_call(whole: bool) -> Value {
    let args = r#"{"op": "write_file", "path": "never.txt", "content": "x"}"#;
    let args = if whole { args } else { &args[..20] };
    json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
        "function": {"name": "fs", "arguments": args}}]})
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_reply_that_broke_off_is_asked_for_again_and_nothing_of_it_runs() {
    let half = chunk(json!({"content": "Half"}));
    let error = r#"{"error": {"code": 502, "message": "gone"}}"#;
    let page = "200 X\r\nTransfer-Encoding: chunked";
    // What breaks off, the status it is tried again for, and the bytes of its
    // text that came.
    for (adapter, broken, status, came) in [
        ("model-http", cut(&half), None, 4),
        ("model-http", cut(&chunk(write_call(false))), None, 0),
        ("model-http", cut(&chunk(write_call(true))), None, 0),
        (
            "model-http",
            (
                STREAM.into(),
                format!("{half}{}data: {error}\n\n", chunk(write_call(true))),
            ),
            Some(502),
            4,
        ),
        ("model-http", (page.into(), "ff\r\n{".into()), None, 0),
        // Its reasoning counts as its text does.
        (
            "model-http",
            cut(&chunk(
                json!({"reasoning_content": "Hmm, ", "content": "Half"}),
            )),
            None,
            9,
        ),
        // The stream ends in good order in the middle of an event.
        (
            "model-http",
            (
                STREAM.into(),
                format!("{half}data: {{\"choices\": [{{\"del"),
            ),
            None,
            4,
        ),
        (
            "model-responses",
            (
                STREAM.into(),
                "data: {\"type\": \"response.completed\", \"response\": {\"status\": \"compl"
                    .into(),
            ),
            None,
            0,
        ),
        // It ends in good order, but with no event that says how.
        (
            "model-responses",
            (
                STREAM.into(),
                "data: {\"type\": \"response.output_text.delta\", \"delta\": \"Half\"}\n\n".into(),
            ),
            None,
            4,
        ),
    ] {
        let d = dirs();
        let whole = match adapter {
            "model-http" => reply("done", &[]),
            _ => json!({"status": "completed", "output": [
                {"type": "message", "content": [{"type": "output_text", "text": "done"}]}]})
            .to_string(),
        };
        let replies = vec![broken.clone(), broken, ("200 X".into(), whole)];
        let server = serve_heads(replies, Box::new(|_, _| {}));
        // Each attempt spends one model call.
        let setup = Setup {
            model_calls: 3,
            adapter,
            ..Setup::default()
        };
        let (mut agent, store, _) = agent(&d.root, server.port, setup);
        let inbox = Inbox::default();
        inbox.send(InboxItem::Message("Go.".into()));
        let end = agent.turn(&conv(), &inbox).unwrap();
        assert_eq!(end, Some(EndReason::Completed), "{adapter}");
        assert_eq!(agent.unanswered(), None);
        // The same request each time: the model is told of no half reply.
        let bodies = server.bodies.join().unwrap();
        assert_eq!(bodies.len(), 3);
        assert!(bodies.iter().all(|b| *b == bodies[0]));

        let log = events(&*store);
        let states = final_states(&log);
        assert_eq!(states[&id("1.1.model")], CallState::Failed);
        assert_eq!(states[&id("1.2.model")], CallState::Failed);
        assert_eq!(states[&id("1.3.model")], CallState::Done);
        // No other call was even proposed.
        assert_eq!(states.len(), 3);
        assert!(!d.work.join("never.txt").exists());
        // The waits of any other failure.
        let retried = retries(&log);
        assert_eq!(retried, [(status, 1), (status, retried[1].1)]);
        assert!((2..=3).contains(&retried[1].1), "{retried:?}");
        let took: Vec<_> = log
            .iter()
            .filter(|e| matches!(e.body, Body::ModelRetry(_)))
            .map(|e| e.body.tokens().map(|t| (t.input, t.output)))
            .collect();
        let sent = bodies[0].len().div_ceil(4) as u64;
        assert_eq!(took, [Some((sent, u64::div_ceil(came, 4))); 2]);
        verifies(&store);
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_reply_that_came_whole_or_has_an_error_that_stays_is_not_asked_for_again() {
    let error = |error: Value| {
        let half = chunk(json!({"content": "Half"}));
        let error = json!({ "error": error });
        (STREAM.to_string(), format!("{half}data: {error}\n\n"))
    };
    let cut_short = json!({"type": "response.incomplete", "response": {
        "status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}}});
    for (adapter, reply) in [
        ("model-http", error(json!({"code": 400, "message": "no"}))),
        // It names no status.
        ("model-http", error(json!({"message": "no"}))),
        // Whole, but it can't be used.
        (
            "model-http",
            ("200 X".into(), "<html>Back soon</html>".into()),
        ),
        (
            "model-http",
            (
                "200 X".into(),
                r#"{"choices": [{"message": {"tool_calls": [{}]}}]}"#.into(),
            ),
        ),
        (
            "model-responses",
            (STREAM.into(), format!("data: {cut_short}\n\n")),
        ),
    ] {
        let d = dirs();
        let server = serve_heads(vec![reply.clone()], Box::new(|_, _| {}));
        let setup = Setup {
            adapter,
            ..Setup::default()
        };
        let (mut agent, store, _) = agent(&d.root, server.port, setup);
        let inbox = Inbox::default();
        inbox.send(InboxItem::Message("Go.".into()));
        let end = agent.turn(&conv(), &inbox).unwrap();
        assert_eq!(end, Some(EndReason::Failed), "{reply:?}");
        server.bodies.join().unwrap();
        assert_eq!(retries(&events(&*store)), [], "{reply:?}");
    }
}

/// What a broken reply took counts before the model is called again.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_reply_that_broke_off_spends_the_turns_tokens() {
    let run = |tokens, breaks| {
        let d = dirs();
        let half = cut(&chunk(json!({"content": "Half"})));
        let mut replies = vec![half; breaks];
        replies.push(("200 X".into(), reply("done", &[])));
        let server = serve_heads(replies, Box::new(|_, _| {}));
        let setup = Setup {
            tokens,
            ..Setup::default()
        };
        let (mut agent, store, _) = agent(&d.root, server.port, setup);
        let inbox = Inbox::default();
        inbox.send(InboxItem::Message("Go.".into()));
        let end = agent.turn(&conv(), &inbox).unwrap().unwrap();
        let log = events(&*store);
        let took = log.iter().filter(|e| matches!(e.body, Body::ModelRetry(_)));
        let took = took.filter_map(|e| e.body.tokens());
        (end, took.map(|t| t.input + t.output).collect::<Vec<_>>())
    };
    let (end, took) = run(Budget::UNLIMITED, 1);
    assert_eq!((end, took.len()), (EndReason::Completed, 1));
    // Nothing would be left after the second.
    let (end, tried) = run(2 * took[0], 2);
    assert_eq!((end, tried), (EndReason::Failed, took.clone()));
    let (end, tried) = run(2 * took[0] + 1, 2);
    assert_eq!((end, tried.len()), (EndReason::Completed, 2));
}

/// A model that streams its reply when the turn is stopped did answer.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stop_in_the_middle_of_a_reply_is_no_silence() {
    let d = dirs();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let inbox = Inbox::default();
    let sender = inbox.clone();
    let (release, hold) = std::sync::mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let out = "HTTP/1.1 200 X\r\ncontent-type: text/event-stream\r\n\r\n\
                   data: {\"choices\": [{\"delta\": {\"content\": \"Hal\"}}]}\n\n";
        stream.write_all(out.as_bytes()).unwrap();
        // Until the turn has ended.
        let _ = hold.recv_timeout(Duration::from_secs(60));
    });
    let setup = Setup {
        tap: Some(Box::new(move |_, _, _| sender.send(InboxItem::Stop))),
        ..Setup::default()
    };
    let (mut agent, _, _) = agent(&d.root, port, setup);
    inbox.send(InboxItem::Message("Go.".into()));
    let end = agent.turn(&conv(), &inbox).unwrap();
    assert_eq!(end, Some(EndReason::StoppedByYou));
    assert!(agent.unanswered().is_none());
    drop(release);
    server.join().unwrap();
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stop_during_a_wait_ends_the_turn_at_once() {
    let d = dirs();
    let server = serve_heads(vec![head("429 X")], Box::new(|_, _| {}));
    let setup = Setup {
        retry: RetrySettings {
            attempts: 3,
            first_ms: MINUTE_MS,
        },
        ..Setup::default()
    };
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Go.".into()));
    let sender = send_when(&d.root, &inbox, InboxItem::Stop, |e| {
        matches!(e.body, Body::ModelRetry(_))
    });
    let start = Instant::now();
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::StoppedByYou)
    );
    let took = start.elapsed();
    assert!(took < Duration::from_millis(MINUTE_MS), "{took:?}");
    // Nor had the model answered by then.
    assert_eq!(agent.unanswered().unwrap().status, Some(429));
    sender.join().unwrap();
    assert_eq!(server.bodies.join().unwrap().len(), 1);
    let log = events(&*store);
    assert_eq!(final_states(&log).len(), 1);
    assert_eq!(ended(&log), [EndReason::StoppedByYou]);
    assert!(inbox.pending().is_empty());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stop_ends_a_request_the_model_has_not_answered() {
    let d = dirs();
    let inbox = Inbox::default();
    let sender = inbox.clone();
    let (release, hold) = std::sync::mpsc::channel::<()>();
    // The answer is held until the turn has ended.
    let server = serve(
        vec![reply("too late", &[])],
        Box::new(move |_, _| {
            sender.send(InboxItem::Stop);
            let _ = hold.recv_timeout(Duration::from_secs(60));
        }),
    );
    let (mut agent, store, _) = agent(&d.root, server.port, Setup::default());
    inbox.send(InboxItem::Message("Go.".into()));
    let start = Instant::now();
    assert_eq!(
        agent.turn(&conv(), &inbox).unwrap(),
        Some(EndReason::StoppedByYou)
    );
    // Within a second, but for a busy machine.
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}",
        start.elapsed()
    );
    drop(release);
    server.bodies.join().unwrap();
    let log = events(&*store);
    assert_eq!(final_states(&log)[&id("1.1.model")], CallState::Cancelled);
    // It had said nothing.
    assert_eq!(agent.unanswered().unwrap().status, None);
    // It ran, so it counts as a model call.
    assert!(
        log.iter()
            .any(|e| is_state(e, &id("1.1.model"), CallState::Enforcing))
    );
    assert_eq!(ended(&log), [EndReason::StoppedByYou]);
    assert!(inbox.pending().is_empty());
    verifies(&store);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_turn_resumed_after_a_crash_counts_the_attempts_before_it() {
    // A store as a crash in the second attempt leaves it.
    let crash = || {
        let d = dirs();
        let crashed = d.root.with_file_name("crashed");
        let (root, to) = (d.root.clone(), crashed.clone());
        let server = serve_heads(
            vec![head("503 X"), ("200 X".into(), reply("done", &[]))],
            Box::new(move |k, _| {
                if k == 1 {
                    copy_dir(&root, &to);
                }
            }),
        );
        let (mut live, _, _) = agent(&d.root, server.port, Setup::default());
        let inbox = Inbox::default();
        inbox.send(InboxItem::Message("Go.".into()));
        live.turn(&conv(), &inbox).unwrap();
        server.bodies.join().unwrap();
        (d, crashed)
    };
    // It has spent two model calls. One failed, and that is one of the two
    // attempts there are; what the crash cut off did not fail.
    for (model_calls, requests, end) in [
        (2, 0, EndReason::BudgetExhausted),
        (10, 1, EndReason::Failed),
    ] {
        let (_d, crashed) = crash();
        let server = serve_heads(vec![head("503 X"); requests], Box::new(|_, _| {}));
        let setup = Setup {
            model_calls,
            retry: RetrySettings {
                attempts: 2,
                first_ms: 1,
            },
            ..Setup::default()
        };
        let (mut resumed, store, _) = agent(&crashed, server.port, setup);
        assert_eq!(resumed.turn(&conv(), &Inbox::default()).unwrap(), Some(end));
        let log = events(&*store);
        assert_eq!(retries(&log).len(), 1);
        assert_eq!(server.bodies.join().unwrap().len(), requests);
        final_states(&log);
        verifies(&store);
    }
}

/// A page on `localhost`, which is not the name of the model's host.
fn serve_page() -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let page = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        assert!(!head.contains("test-key"), "{head}");
        let body = "The page says 42.";
        let out = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(out.as_bytes()).unwrap();
    });
    (format!("http://localhost:{port}/"), page)
}

/// A turn that fetches a page, in `d`: how it ended, its log, and the
/// bodies of the requests the model got. The model has `replies` replies.
fn fetch_turn(
    d: &Dirs,
    setup: Setup,
    replies: usize,
    hook: Hook,
) -> (EndReason, Vec<Event>, Vec<String>) {
    let (url, page) = serve_page();
    let call = ("fetch", json!({"url": url, "question": "Which number?"}));
    let mut all = vec![
        reply("", &[call]),
        reply("It is 42.", &[]),
        reply("done", &[]),
    ];
    all.truncate(replies);
    let server = serve(all, hook);
    let setup = Setup {
        tools: vec!["tool-fetch"],
        ..setup
    };
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Look it up, secretly.".into()));
    inbox.send(InboxItem::Answer(id("1.1.1"), UserAnswer::Allow));
    let end = agent.turn(&conv(), &inbox).unwrap().unwrap();
    page.join().unwrap();
    (end, events(&*store), server.bodies.join().unwrap())
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_tools_question_to_the_model_is_logged_and_only_its_answer_reaches_the_agent() {
    let d = dirs();
    let (end, log, bodies) = fetch_turn(&d, Setup::default(), 3, Box::new(|_, _| {}));
    assert_eq!(end, EndReason::Completed);
    // The question has the page, and nothing of the conversation.
    let asked: Value = serde_json::from_str(&bodies[1]).unwrap();
    assert_eq!(asked["messages"][1]["content"], "The page says 42.");
    assert!(bodies[1].contains("Which number?") && !bodies[1].contains("secretly"));
    assert!(asked["tools"].as_array().is_none_or(Vec::is_empty));
    // The agent gets the answer, and not the page.
    assert!(bodies[2].contains("It is 42.") && !bodies[2].contains("The page says"));

    let of_call = |kind: &str| position(&log, |e| e.kind() == kind && e.call == Some(id("1.1.1")));
    assert!(of_call("model.request") < of_call("model.answer"));
    assert!(of_call("model.answer") < of_call("call.result"));
    let replies = log.iter().filter(|e| e.kind() == "model.response").count();
    assert_eq!(replies, 2);
    final_states(&log);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_tools_question_to_the_model_spends_the_turns_budget() {
    // Each reply is 15 tokens: the agent's call and the question spend 30.
    for (model_calls, tokens, requests, state) in [
        (2, Budget::UNLIMITED, 2, CallState::Done),
        (10, 30, 2, CallState::Done),
        // The agent's call spent it all, so the question is not sent.
        (1, Budget::UNLIMITED, 1, CallState::Failed),
        (10, 15, 1, CallState::Failed),
    ] {
        let d = dirs();
        let setup = Setup {
            model_calls,
            tokens,
            ..Setup::default()
        };
        let (end, log, bodies) = fetch_turn(&d, setup, requests, Box::new(|_, _| {}));
        assert_eq!(end, EndReason::BudgetExhausted);
        assert_eq!(bodies.len(), requests);
        assert_eq!(final_states(&log)[&id("1.1.1")], state);
        let asked = log.iter().filter(|e| e.kind() == "model.request").count();
        assert_eq!(asked, requests - 1);
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_resumed_turn_keeps_what_a_tools_question_spent() {
    let d = dirs();
    // As a crash leaves it while the model answers the question.
    let crashed = d.root.with_file_name("crashed");
    let (root, to) = (d.root.clone(), crashed.clone());
    let copy = move |k, _: &str| {
        if k == 1 {
            copy_dir(&root, &to);
        }
    };
    fetch_turn(&d, Setup::default(), 3, Box::new(copy));

    let server = serve(vec![], Box::new(|_, _| {}));
    let setup = Setup {
        model_calls: 2,
        tools: vec!["tool-fetch"],
        ..Setup::default()
    };
    let (mut resumed, store, _) = agent(&crashed, server.port, setup);
    assert_eq!(
        resumed.turn(&conv(), &Inbox::default()).unwrap(),
        Some(EndReason::BudgetExhausted)
    );
    assert!(server.bodies.join().unwrap().is_empty());
    let states = final_states(&events(&*store));
    assert_eq!(states[&id("1.1.1")], CallState::Cancelled);
}

/// The log of the only sub-agent that the conversation started.
fn sub_agent(root: &Path) -> Vec<Event> {
    let store = JsonlStore::new(root);
    // A list of the conversations does not have it.
    assert_eq!(store.conversations().unwrap(), [conv()]);
    let agents = store.agents(&conv()).unwrap();
    assert_eq!(agents.len(), 1, "{agents:?}");
    store.read(&agents[0], 1, u32::MAX).unwrap()
}

/// The `agent.ended` of a log.
fn agent_ended(log: &[Event]) -> &types::AgentEnded {
    log.iter()
        .find_map(|e| match &e.body {
            Body::AgentEnded(a) => Some(a),
            _ => None,
        })
        .unwrap()
}

/// Runs a turn whose model gives `replies`, with the tools `tools` too, and
/// allows everything in advance.
fn agent_turn(
    d: &Dirs,
    setup: Setup,
    replies: Vec<String>,
) -> (EndReason, Vec<Event>, Vec<String>) {
    let server = serve(replies, Box::new(|_, _| {}));
    let store = JsonlStore::new(&d.root);
    let fence = store.acquire(&conv()).unwrap();
    let draft = EventDraft {
        ts: Timestamp::from_ms(1),
        call: None,
        cand: None,
        by: By::Kernel,
        body: Body::ConversationStarted(ConversationStarted {
            workspace: d.work.to_str().unwrap().into(),
            snapshot: None,
        }),
    };
    store.append(&conv(), draft, fence).unwrap();
    store.release(&conv(), fence).unwrap();
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Allow(types::Allow::All));
    inbox.send(InboxItem::Message("Look into it, secretly.".into()));
    let end = agent.turn(&conv(), &inbox).unwrap().unwrap();
    (end, events(&*store), server.bodies.join().unwrap())
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_sub_agent_reads_the_workspace_and_only_its_answer_reaches_the_agent() {
    let d = dirs();
    let file = d.work.join("a.txt");
    fs::write(&file, "The number is 42.").unwrap();
    let path = file.to_str().unwrap();
    let new = d.work.join("new.txt");
    let write = json!({"op": "write_file", "path": new.to_str().unwrap(), "content": "x"});
    let outside = d.root.join("outside.txt");
    fs::write(&outside, "not for it").unwrap();
    let outside = json!({"op": "read_file", "path": outside.to_str().unwrap()});
    let (end, log, bodies) = agent_turn(
        &d,
        Setup {
            tools: vec!["tool-fs", "tool-shell", "tool-agent"],
            ..Setup::default()
        },
        vec![
            reply("", &[("agent", json!({"task": "Which number?"}))]),
            reply(
                "",
                &[
                    ("fs", json!({"op": "read_file", "path": path})),
                    ("fs", write),
                    ("fs", outside),
                    ("shell", json!({"command": "ls", "cwd": "/"})),
                ],
            ),
            reply("It is 42, in a.txt.", &[]),
            reply("done", &[]),
        ],
    );
    assert_eq!(end, EndReason::Completed);
    // It is told the task, and nothing of the conversation.
    assert!(bodies[1].contains("Task: Which number?") && !bodies[1].contains("secretly"));
    let asked: Value = serde_json::from_str(&bodies[1]).unwrap();
    let tools = asked["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["function"]["name"], "fs");
    // The agent gets the answer, and nothing of what was read.
    assert!(bodies[3].contains("It is 42, in a.txt.") && !bodies[3].contains("The number is"));

    // It read the file. What this call did not claim is refused, though you
    // allow everything.
    let its = sub_agent(&d.root);
    let states = final_states(&its);
    let of = |k: u32| {
        let ends = |id: &&CallId| id.0.ends_with(&format!(".1.{k}"));
        states[states.keys().find(ends).unwrap()]
    };
    assert_eq!(of(1), CallState::Done);
    for k in [2, 3, 4] {
        assert_eq!(of(k), CallState::Refused, "{k}");
    }
    assert!(!new.exists());
    assert!(bodies[2].contains("only what the call that started it may"));

    // Each reply is 15 tokens.
    let ended = agent_ended(&log);
    assert_eq!((ended.reason, ended.model_calls), (EndReason::Completed, 2));
    assert_eq!(ended.tokens.input + ended.tokens.output, 30);
    let started = position(&log, |e| e.kind() == "agent.started");
    assert!(started < position(&log, |e| e.kind() == "agent.ended"));
    final_states(&log);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_sub_agent_gets_half_of_what_is_left_and_what_it_spends_counts_in_the_turn() {
    // Each reply is one call and 15 tokens. One goes to the call of the
    // agent, and two of the other four to the sub-agent: two are left.
    for (model_calls, tokens) in [(5, Budget::UNLIMITED), (100, 5 * 15)] {
        let d = dirs();
        let work = d.work.to_str().unwrap();
        let look = || reply("", &[("fs", json!({"op": "list_dir", "path": work}))]);
        let mut replies = vec![reply("", &[("agent", json!({"task": "Look."}))])];
        replies.extend((0..4).map(|_| look()));
        let setup = Setup {
            model_calls,
            tokens,
            tools: vec!["tool-fs", "tool-agent"],
            ..Setup::default()
        };
        let (end, log, bodies) = agent_turn(&d, setup, replies);
        assert_eq!(end, EndReason::BudgetExhausted);
        assert_eq!(bodies.len(), 5);
        let ended = agent_ended(&log);
        assert_eq!(ended.reason, EndReason::BudgetExhausted);
        assert_eq!(ended.model_calls, 2);
        assert!(bodies[3].contains("spent its budget"), "{}", bodies[3]);
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_sub_agent_starts_no_other_and_has_only_tools_there_are() {
    let d = dirs();
    let delegate = |tools: &[&str]| ("delegate", json!({"task": "Go.", "tools": tools}));
    let (end, _, bodies) = agent_turn(
        &d,
        Setup {
            tools: vec!["tool-fs", "fixture-delegates"],
            ..Setup::default()
        },
        vec![
            reply("", &[delegate(&["delegate"]), delegate(&["nothing"])]),
            reply("", &[delegate(&["fs"])]),
            reply("I could not.", &[]),
            reply("done", &[]),
        ],
    );
    assert_eq!(end, EndReason::Completed);
    assert!(bodies[2].contains("a sub-agent can't start another one"));
    assert!(bodies[3].contains("I could not.") && bodies[3].contains("no tool is named `nothing`"));
    sub_agent(&d.root);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stop_ends_a_sub_agent_that_waits_for_the_model() {
    let d = dirs();
    let inbox = Inbox::default();
    let (stops, root) = (inbox.clone(), d.root.clone());
    let hook = move |k, _: &str| {
        if k == 1 {
            // While it runs so does the turn: neither log can be deleted.
            let store = JsonlStore::new(&root);
            let its = store.agents(&conv()).unwrap().remove(0);
            assert!(store.held(&conv()).unwrap() && store.held(&its).unwrap());
            stops.send(InboxItem::Stop);
            thread::sleep(Duration::from_secs(3));
        }
    };
    let task = ("agent", json!({"task": "Look."}));
    let server = serve(vec![reply("", &[task]), reply("late", &[])], Box::new(hook));
    let setup = Setup {
        tools: vec!["tool-fs", "tool-agent"],
        ..Setup::default()
    };
    let (mut agent, store, _) = agent(&d.root, server.port, setup);
    inbox.send(InboxItem::Message("Go.".into()));
    let start = Instant::now();
    let end = agent.turn(&conv(), &inbox).unwrap();
    assert_eq!(end, Some(EndReason::StoppedByYou));
    assert!(start.elapsed() < Duration::from_secs(3));
    let log = events(&*store);
    assert_eq!(agent_ended(&log).reason, EndReason::StoppedByYou);
    assert_eq!(final_states(&log)[&id("1.1.1")], CallState::Cancelled);
    final_states(&sub_agent(&d.root));
    server.bodies.join().unwrap();
}

/// The turn goes on without its answer, which is not the version's fault,
/// unless what the sub-agent sent is to blame.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_outage_that_ends_a_sub_agent_stays_with_the_turn() {
    let ok = |text: &str, calls: &[(&str, Value)]| ("200 X".to_string(), reply(text, calls));
    let task = ("agent", json!({"task": "Look."}));
    for (first, outage) in [("401 X", Some(401)), ("400 X", None)] {
        let d = dirs();
        let replies = vec![
            ok("", std::slice::from_ref(&task)),
            head(first),
            ok("I could not look.", &[]),
            ok("Hello.", &[]),
        ];
        let server = serve_heads(replies, Box::new(|_, _| {}));
        let setup = Setup {
            tools: vec!["tool-fs", "tool-agent"],
            ..Setup::default()
        };
        let (mut agent, store, _) = agent(&d.root, server.port, setup);
        let inbox = Inbox::default();
        let mut turn = |text: &str| {
            inbox.send(InboxItem::Message(text.into()));
            let end = agent.turn(&conv(), &inbox).unwrap();
            assert_eq!(end, Some(EndReason::Completed));
            agent.unanswered()
        };
        let failure = turn("Go.");
        assert_eq!(failure.and_then(|f| f.status), outage);
        assert_eq!(agent_ended(&events(&*store)).reason, EndReason::Failed);
        // Of the next turn it says nothing.
        assert_eq!(turn("Hi."), None);
        server.bodies.join().unwrap();
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_resumed_turn_keeps_what_a_sub_agent_spent() {
    let d = dirs();
    // As a crash leaves it while the model answers the sub-agent.
    let crashed = d.root.with_file_name("crashed");
    let (root, to) = (d.root.clone(), crashed.clone());
    let copy = move |k, _: &str| {
        if k == 1 {
            copy_dir(&root, &to);
        }
    };
    let setup = |model_calls| Setup {
        model_calls,
        tools: vec!["tool-fs", "tool-agent"],
        ..Setup::default()
    };
    let task = ("agent", json!({"task": "Look."}));
    let replies = vec![reply("", &[task]), reply("a", &[]), reply("b", &[])];
    let server = serve(replies, Box::new(copy));
    let (mut first, _, _) = agent(&d.root, server.port, setup(10));
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Go.".into()));
    first.turn(&conv(), &inbox).unwrap();
    server.bodies.join().unwrap();

    // The agent's call and the sub-agent's spent both.
    let server = serve(vec![], Box::new(|_, _| {}));
    let (mut resumed, store, _) = agent(&crashed, server.port, setup(2));
    assert_eq!(
        resumed.turn(&conv(), &Inbox::default()).unwrap(),
        Some(EndReason::BudgetExhausted)
    );
    assert!(server.bodies.join().unwrap().is_empty());
    let log = events(&*store);
    assert_eq!(agent_ended(&log).reason, EndReason::Failed);
    assert_eq!(agent_ended(&log).model_calls, 1);
    assert_eq!(final_states(&log)[&id("1.1.1")], CallState::Cancelled);
}
