//! What the model sees, against the issue's "done when": the messages of
//! each request are a chat, every call is answered, nothing is cut without
//! saying so, your message stays, and the start of the request stays put
//! between steps once the context is full. Real log and blob stores,
//! kernel, host, gateway and default plugins, with a fixed one in place of
//! a builder or a context plugin in two tests; the model is a local HTTP
//! server that checks each request as a strict provider would, and
//! answers 400, as DeepSeek does, when a reasoning field is left out.
//!
//! The plugins are built by `plugins/build.sh`, which the plugins CI job
//! runs before these tests.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use agent_loop::{AgentLoop, Config, Inbox, InboxItem, LoadedPlugin, Model, Plugins, UserAnswer};
use event_log::{BlobStore, Content, EventDraft, Fence, JsonlStore, LocalBlobStore, LogStore};
use gateway::{Gateway, Secret, Secrets, UnconfinedBackend};
use host::{CrashKind, Host, Limits};
use kernel::Budget;
use serde_json::{Value, json};
use types::{
    BlobRef, Body, By, CallId, ConversationId, ConversationStarted, ConversationState, Digest,
    EndReason, Seq, Timestamp,
};

const LIMITS: Limits = Limits {
    fuel: 1_000_000_000,
    time_ms: 5_000,
    memory_bytes: 64 << 20,
};

fn wasm(name: &str) -> Vec<u8> {
    let dir = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../plugins/target/components"
    );
    fs::read(format!("{dir}/{name}.wasm")).expect("run plugins/build.sh first")
}

fn named<T>(name: &str, load: impl FnOnce(&[u8]) -> T) -> LoadedPlugin<T> {
    named_bytes(name, &wasm(&name.replace('-', "_")), load)
}

fn named_bytes<T>(name: &str, bytes: &[u8], load: impl FnOnce(&[u8]) -> T) -> LoadedPlugin<T> {
    LoadedPlugin {
        name: name.into(),
        artifact: event_log::line_digest(bytes),
        plugin: load(bytes),
    }
}

/// A context plugin whose view is always `text`.
fn fixed_view(text: &str) -> Vec<u8> {
    let len = text.len();
    wat::parse_str(format!(
        r#"(component
          (core module $m
            (memory (export "memory") 1)
            (data (i32.const 16) {text:?})
            (func (export "files") (result i32) (i32.const 8))
            (func (export "view") (param i64 i32) (result i32)
              (i32.store (i32.const 0) (i32.const 16))
              (i32.store (i32.const 4) (i32.const {len}))
              (i32.const 0)))
          (core instance $i (instantiate $m))
          (func (export "files") (result (list string))
            (canon lift (core func $i "files") (memory (core memory $i "memory"))))
          (func (export "view") (param "at" u64) (param "budget-tokens" u32) (result string)
            (canon lift (core func $i "view") (memory (core memory $i "memory")))))"#
    ))
    .unwrap()
}

/// A messages plugin that always builds `text`.
fn fixed_build(text: &str) -> Vec<u8> {
    let len = text.len();
    // The 0 at 0 says `ok`; the string's address and length follow.
    wat::parse_str(format!(
        r#"(component
          (core module $m
            (memory (export "memory") 1)
            (data (i32.const 16) {text:?})
            (func (export "realloc") (param i32 i32 i32 i32) (result i32) (i32.const 32768))
            (func (export "build") (param i64 i32 i32 i32) (result i32)
              (i32.store (i32.const 4) (i32.const 16))
              (i32.store (i32.const 8) (i32.const {len}))
              (i32.const 0)))
          (core instance $i (instantiate $m))
          (func (export "build") (param "at" u64) (param "budget-tokens" u32)
            (param "system" string) (result (result string (error string)))
            (canon lift (core func $i "build") (memory (core memory $i "memory"))
              (realloc (core func $i "realloc")))))"#
    ))
    .unwrap()
}

struct NoSecrets;

impl Secrets for NoSecrets {
    fn resolve(&self, _: &str) -> Option<Secret> {
        None
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

fn conv() -> ConversationId {
    ConversationId("c".into())
}

fn id(s: &str) -> CallId {
    CallId(s.into())
}

/// How a strict provider checks a request.
#[derive(Clone, Copy)]
struct Strict {
    /// As DeepSeek in thinking mode: a request with tools must carry the
    /// `reasoning_content` of every assistant message.
    reasoning: bool,
}

/// Why a strict provider would refuse this request, if it would: roles,
/// the fields of each message, call ids, and each call answered by one tool
/// message right after the assistant message that made it, in order.
fn refusal(body: &str, strict: Strict) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let ms = v["messages"].as_array()?;
    let tools = v["tools"].as_array().is_some_and(|t| !t.is_empty());
    let mut ids = HashSet::new();
    let mut owed: Vec<String> = Vec::new();
    for (i, m) in ms.iter().enumerate() {
        let role = m["role"].as_str().unwrap_or("");
        let keys: Vec<&str> = m.as_object()?.keys().map(String::as_str).collect();
        let allowed: &[&str] = match role {
            "system" | "user" => &["role", "content"],
            "assistant" if strict.reasoning => {
                &["role", "content", "tool_calls", "reasoning_content"]
            }
            "assistant" => &["role", "content", "tool_calls"],
            "tool" => &["role", "tool_call_id", "content"],
            _ => return Some(format!("messages[{i}]: unknown role `{role}`")),
        };
        if let Some(k) = keys.iter().find(|k| !allowed.contains(k)) {
            return Some(format!("messages[{i}]: unknown field `{k}`"));
        }
        if let Some(want) = owed.first() {
            if role != "tool" || m["tool_call_id"] != **want {
                return Some(format!(
                    "messages[{i}]: tool_call_id `{want}` has no response"
                ));
            }
            owed.remove(0);
        } else if role == "tool" {
            return Some(format!(
                "messages[{i}]: a tool message must answer a tool call"
            ));
        }
        if (role == "system") != (i == 0) {
            return Some(format!("messages[{i}]: one system message, first"));
        }
        if role == "assistant" {
            let calls = m["tool_calls"].as_array().map_or(&[][..], |c| &c[..]);
            if m["content"].as_str().is_none_or(str::is_empty) && calls.is_empty() {
                return Some(format!(
                    "messages[{i}]: an assistant message must have content"
                ));
            }
            if strict.reasoning && tools && !m["reasoning_content"].is_string() {
                return Some(
                    "The reasoning_content in the thinking mode must be passed back to the API."
                        .into(),
                );
            }
            for c in calls {
                let id = c["id"].as_str().unwrap_or("");
                let well_formed = (1..=40).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                if !well_formed || !ids.insert(id.to_string()) {
                    return Some(format!("messages[{i}]: bad or reused tool call id `{id}`"));
                }
                let args = c["function"]["arguments"].as_str().unwrap_or("");
                if c["type"] != "function" || serde_json::from_str::<Value>(args).is_err() {
                    return Some(format!("messages[{i}]: a malformed tool call"));
                }
                owed.push(id.to_string());
            }
        } else if !m["content"].is_string() {
            return Some(format!("messages[{i}]: content must be a string"));
        }
    }
    owed.first()
        .map(|id| format!("tool_call_id `{id}` has no response"))
}

/// A scripted model: serves one reply per request, in order, after
/// checking the request as a strict provider would. A request it refuses
/// gets a 400, and its reason is kept.
struct Server {
    port: u16,
    done: JoinHandle<(Vec<String>, Vec<String>)>,
}

impl Server {
    /// Each request's body, after checking that none was refused.
    fn bodies(self) -> Vec<String> {
        let (bodies, refused) = self.done.join().unwrap();
        assert!(refused.is_empty(), "{refused:?}");
        bodies
    }
}

fn serve(replies: Vec<String>, strict: Strict) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let done = thread::spawn(move || {
        let (mut bodies, mut refused) = (Vec::new(), Vec::new());
        for reply in replies {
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
            let (status, out) = match refusal(&body, strict) {
                Some(why) => {
                    refused.push(why.clone());
                    (400, json!({"error": {"message": why}}).to_string())
                }
                None => (200, reply),
            };
            let out = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{out}",
                out.len()
            );
            stream.write_all(out.as_bytes()).unwrap();
            bodies.push(body);
        }
        (bodies, refused)
    });
    Server { port, done }
}

/// A chat completion with `content` and these calls. Every call has the
/// id `x0`, as servers that reuse ids send them.
fn reply(content: &str, calls: &[(&str, Value)]) -> String {
    reply_with(content, calls, None)
}

/// The same, with the model's reasoning, as DeepSeek sends it.
fn reply_with(content: &str, calls: &[(&str, Value)], reasoning: Option<&str>) -> String {
    let calls: Vec<Value> = calls
        .iter()
        .map(|(tool, args)| {
            json!({"id": "x0", "type": "function",
                   "function": {"name": tool, "arguments": args.to_string()}})
        })
        .collect();
    let mut message = json!({"role": "assistant", "content": content});
    if !calls.is_empty() {
        message["tool_calls"] = Value::from(calls);
    }
    if let Some(r) = reasoning {
        message["reasoning_content"] = r.into();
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

impl Dirs {
    fn path(&self, name: &str) -> String {
        self.work.join(name).to_str().unwrap().to_string()
    }

    fn read(&self, name: &str) -> (&'static str, Value) {
        ("fs", json!({"op": "read_file", "path": self.path(name)}))
    }

    fn shell(&self, command: &str) -> (&'static str, Value) {
        let cwd = self.work.to_str().unwrap();
        ("shell", json!({"command": command, "cwd": cwd}))
    }
}

struct Setup {
    model: &'static str,
    context_tokens: u32,
    model_calls: u64,
    ask_ms: u64,
    /// The view of each context plugin.
    views: Vec<&'static str>,
    /// With context-agents-md after them.
    agents_md: bool,
    /// With context-skills last, and this home folder.
    skills: Option<PathBuf>,
    /// What the messages plugin builds, in place of context-basic.
    built: Option<String>,
    /// Bytes the loop's blob store refuses to keep, as a full disk would.
    refused_blob: Option<String>,
}

impl Default for Setup {
    fn default() -> Self {
        Setup {
            model: "scripted",
            context_tokens: 32_000,
            model_calls: 10,
            ask_ms: 10_000,
            views: vec![],
            agents_md: false,
            skills: None,
            built: None,
            refused_blob: None,
        }
    }
}

/// A blob store that refuses to keep one text.
struct Refusing {
    inner: Arc<LocalBlobStore>,
    refused: Option<String>,
}

impl BlobStore for Refusing {
    fn put(&self, bytes: &[u8]) -> event_log::Result<BlobRef> {
        if self.refused.as_ref().is_some_and(|r| r.as_bytes() == bytes) {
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

/// The loop of a conversation in `d.work`, which it starts, as
/// `Harness::start` does, if it is new.
fn start(d: &Dirs, port: u16, s: Setup) -> (AgentLoop, Arc<JsonlStore>) {
    let store = Arc::new(JsonlStore::new(&d.root));
    let blobs = Arc::new(LocalBlobStore::new(&d.root));
    if store.head(&conv()).unwrap() == 0 {
        let fence = store.acquire(&conv()).unwrap();
        let workspace = d.work.to_str().unwrap().into();
        let draft = EventDraft {
            ts: Timestamp::from_ms(1),
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::ConversationStarted(ConversationStarted {
                workspace,
                snapshot: None,
            }),
        };
        store.append(&conv(), draft, fence).unwrap();
        store.release(&conv(), fence).unwrap();
    }
    let host = Host::new(store.clone(), blobs.clone(), LIMITS).unwrap();
    let plugins = Plugins {
        messages: match &s.built {
            Some(text) => named_bytes("fixed", &fixed_build(text), |b| host.messages(b).unwrap()),
            None => named("context-basic", |b| host.messages(b).unwrap()),
        },
        context: s
            .views
            .iter()
            .map(|text| named_bytes("view", &fixed_view(text), |b| host.projection(b).unwrap()))
            .chain(
                s.agents_md
                    .then(|| named("context-agents-md", |b| host.projection(b).unwrap())),
            )
            .chain(
                s.skills
                    .iter()
                    .map(|_| named("context-skills", |b| host.projection(b).unwrap())),
            )
            .collect(),
        models: HashMap::from([(
            "model-http".to_string(),
            named("model-http", |b| host.model_adapter(b).unwrap()),
        )]),
        tools: ["tool-fs", "tool-shell"]
            .iter()
            .map(|t| named(t, |b| host.tool(b).unwrap()))
            .collect(),
        policies: vec![named("policy-base", |b| host.policy(b).unwrap())],
    };
    let gateway = Gateway::new(Box::new(UnconfinedBackend), Box::new(NoSecrets)).unwrap();
    let gateway = Arc::new(gateway.with_home(s.skills.as_deref()));
    let config = Config {
        gate: kernel::GateSettings {
            base: types::Decision::Allow,
            ask_ms: s.ask_ms,
        },
        budget: Budget {
            tokens: Budget::UNLIMITED,
            cost_micro_usd: Budget::UNLIMITED,
            model_calls: s.model_calls,
            wall_ms: Budget::UNLIMITED,
        },
        retry: kernel::RetrySettings {
            attempts: 1,
            first_ms: 0,
        },
        context_tokens: s.context_tokens,
        model: Model {
            adapter: "model-http".into(),
            name: s.model.into(),
            max_tokens: 256,
            effort: None,
            stream: false,
            key: None,
            url: Some(format!("http://127.0.0.1:{port}/v1/chat/completions")),
        },
        commit: types::Commit("test".into()),
    };
    let refusing = Arc::new(Refusing {
        inner: blobs,
        refused: s.refused_blob,
    });
    let agent = AgentLoop::new(plugins, store.clone(), refusing, gateway, config).unwrap();
    (agent, store)
}

/// The messages of a request body.
fn messages(body: &str) -> Vec<Value> {
    let v: Value = serde_json::from_str(body).unwrap();
    v["messages"].as_array().unwrap().clone()
}

fn roles(ms: &[Value]) -> Vec<&str> {
    ms.iter().map(|m| m["role"].as_str().unwrap()).collect()
}

/// The text of each tool message, by its call id.
fn answers(ms: &[Value]) -> HashMap<String, String> {
    ms.iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| {
            let id = m["tool_call_id"].as_str().unwrap().to_string();
            (id, m["content"].as_str().unwrap().to_string())
        })
        .collect()
}

/// Sends `item` once the log shows the conversation waiting for you after
/// seq `after`.
fn send_when_asked(root: &Path, after: Seq, inbox: &Inbox, item: InboxItem) -> JoinHandle<()> {
    let (root, inbox) = (root.to_path_buf(), inbox.clone());
    thread::spawn(move || {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            let log = JsonlStore::new(&root)
                .read(&conv(), after + 1, u32::MAX)
                .unwrap();
            let asked = log.iter().any(|e| {
                matches!(
                    e.body,
                    Body::ConversationState(ConversationState::AwaitingAnswer)
                )
            });
            if asked {
                inbox.send(item);
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("never asked");
    })
}

fn turn(agent: &mut AgentLoop, inbox: &Inbox) -> Option<EndReason> {
    agent.turn(&conv(), inbox).unwrap()
}

/// How many calls the log has, the model's included.
fn calls(store: &JsonlStore) -> usize {
    let log = store.read(&conv(), 1, u32::MAX).unwrap();
    log.iter()
        .filter(|e| matches!(e.body, Body::CallProposed(_)))
        .count()
}

/// Why the last turn in the log failed.
fn turn_error(store: &JsonlStore) -> String {
    let log = store.read(&conv(), 1, u32::MAX).unwrap();
    log.iter()
        .rev()
        .find_map(|e| match &e.body {
            Body::TurnEnded(t) => t.error.clone(),
            _ => None,
        })
        .unwrap()
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_reply_with_a_read_and_a_refused_call_then_a_reply_is_a_chat() {
    let d = dirs();
    fs::write(d.work.join("a.txt"), "hello\n").unwrap();
    let server = serve(
        vec![
            reply("Let me look.", &[d.read("a.txt"), d.shell("rm a.txt")]),
            reply("a.txt says hello. I left it, since you said no.", &[]),
        ],
        Strict { reasoning: false },
    );
    let (mut agent, _) = start(&d, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message(
        "What is in a.txt? Then delete it.".into(),
    ));
    inbox.send(InboxItem::Answer(id("2.1.2"), UserAnswer::Deny));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
    let bodies = server.bodies();
    let ms = messages(&bodies[1]);
    assert_eq!(roles(&ms), ["system", "user", "assistant", "tool", "tool"]);
    assert_eq!(ms[1]["content"], "What is in a.txt? Then delete it.");
    let call = |id: &str, (tool, args): (&str, Value)| {
        json!({"id": id, "type": "function",
               "function": {"name": tool, "arguments": args.to_string()}})
    };
    assert_eq!(
        ms[2],
        json!({"role": "assistant", "content": "Let me look.", "tool_calls": [
            call("call_2_1_1", d.read("a.txt")),
            call("call_2_1_2", d.shell("rm a.txt")),
        ]})
    );
    assert_eq!(ms[3]["tool_call_id"], "call_2_1_1");
    let read = ms[3]["content"].as_str().unwrap();
    assert!(read.contains(": lines 1-1 of 1, the whole file, version "));
    assert!(read.ends_with("\n-----\nhello\n"), "{read}");
    assert_eq!(
        ms[4],
        json!({"role": "tool", "tool_call_id": "call_2_1_2",
               "content": "[The user refused this call. It did not run.]"})
    );
    assert!(d.work.join("a.txt").exists());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn every_way_a_call_ends_gets_an_answer_the_model_understands() {
    let d = dirs();
    let server = serve(
        vec![
            reply(
                "",
                &[
                    d.read("missing.txt"),
                    ("nope", json!({})),
                    d.shell("echo one"),
                    d.shell("echo four"),
                    d.shell("echo five"),
                ],
            ),
            // Neither text nor calls: the turn ends, and the reply says nothing.
            reply("", &[]),
            reply("", &[d.shell("echo six")]),
            reply("ok", &[]),
        ],
        Strict { reasoning: false },
    );
    let setup = Setup {
        ask_ms: 500,
        ..Setup::default()
    };
    let (mut agent, store) = start(&d, server.port, setup);
    let inbox = Inbox::default();
    // Two messages open the turn.
    inbox.send(InboxItem::Message("First.".into()));
    inbox.send(InboxItem::Message("Second.".into()));
    let edit = json!({"command": "echo two", "cwd": d.work.to_str().unwrap()}).to_string();
    inbox.send(InboxItem::Answer(
        id("2.1.3"),
        UserAnswer::Edit(edit.clone()),
    ));
    inbox.send(InboxItem::Answer(id("2.1.3"), UserAnswer::Allow));
    // 1.1.4 gets no answer, and its ask expires.
    inbox.send(InboxItem::Answer(id("2.1.5"), UserAnswer::Deny));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));

    // The next turn: you stop it while its call asks.
    inbox.send(InboxItem::Message("Third.".into()));
    let after = store.head(&conv()).unwrap();
    let stop = send_when_asked(&d.root, after, &inbox, InboxItem::Stop);
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::StoppedByYou));
    stop.join().unwrap();
    inbox.send(InboxItem::Message("Fourth.".into()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
    let bodies = server.bodies();

    let first = messages(&bodies[0]);
    assert_eq!(roles(&first), ["system", "user", "user"]);
    let ms = messages(&bodies[3]);
    assert_eq!(
        roles(&ms),
        [
            "system",
            "user",
            "user",
            "assistant",
            "tool",
            "tool",
            "tool",
            "tool",
            "tool",
            "user",
            "assistant",
            "tool",
            "user"
        ]
    );
    let a = answers(&ms);
    let failed = &a["call_2_1_1"];
    assert!(failed.starts_with("[The call failed: failed: "), "{failed}");
    assert_eq!(
        a["call_2_1_2"],
        "[A policy refused this call: no tool is named `nope`. It did not run.]"
    );
    let edited = &a["call_2_1_3"];
    let ran = format!("[The user changed the arguments of this call to: {edit}]\n");
    assert!(edited.starts_with(&ran), "{edited}");
    assert!(edited.contains(r#""stdout":"two\n""#), "{edited}");
    assert_eq!(
        a["call_2_1_4"],
        "[The user did not answer in time, so this call did not run.]"
    );
    assert_eq!(
        a["call_2_1_5"],
        "[The user refused this call. It did not run.]"
    );
    let stopped = ms[10]["tool_calls"][0]["id"].as_str().unwrap();
    assert_eq!(
        a[stopped],
        "[The user stopped the turn before this call ran. It did not run.]"
    );
    assert_eq!(ms[12]["content"], "Fourth.");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_turn_resumed_after_a_crash_in_a_batch_answers_every_call() {
    let d = dirs();
    // The first command's output can't be kept, so the loop stops while
    // the batch runs, as in a crash.
    let lost = r#"{"exit_code":0,"stderr":"","stdout":"lost\n"}"#;
    let calls = [d.read("a.txt"), d.shell("echo lost"), d.shell("echo never")];
    fs::write(d.work.join("a.txt"), "a").unwrap();
    let server = serve(
        vec![reply("", &calls), reply("ok", &[])],
        Strict { reasoning: false },
    );
    let setup = Setup {
        refused_blob: Some(lost.into()),
        ..Setup::default()
    };
    let (mut agent, _) = start(&d, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Go.".into()));
    inbox.send(InboxItem::Answer(id("2.1.2"), UserAnswer::Allow));
    assert!(agent.turn(&conv(), &inbox).is_err());
    // The next turn recovers the conversation and resumes the turn.
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
    let ms = messages(&server.bodies()[1]);
    assert_eq!(
        roles(&ms),
        ["system", "user", "assistant", "tool", "tool", "tool"]
    );
    let a = answers(&ms);
    assert!(a["call_2_1_1"].ends_with("\n-----\na"), "{a:?}");
    assert_eq!(
        a["call_2_1_2"],
        "[eft stopped while this call ran. It may have done part or all of its work.]"
    );
    assert_eq!(
        a["call_2_1_3"],
        "[eft stopped before this call ran. It did not run.]"
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn reasoning_goes_back_to_the_model_that_wrote_it_and_to_no_other() {
    let d = dirs();
    fs::write(d.work.join("a.txt"), "a").unwrap();
    let server = serve(
        vec![
            reply_with("", &[d.read("a.txt")], Some("Read it first.")),
            reply_with("", &[d.read("a.txt"), d.read("a.txt")], Some("Twice.")),
            reply_with("Done.", &[], Some("Enough.")),
        ],
        Strict { reasoning: true },
    );
    let setup = Setup {
        model: "deep",
        ..Setup::default()
    };
    let (mut agent, _) = start(&d, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Read a.txt.".into()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
    let bodies = server.bodies();
    let ms = messages(&bodies[2]);
    assert_eq!(ms[2]["reasoning_content"], "Read it first.");
    assert_eq!(ms[4]["reasoning_content"], "Twice.");
    drop(agent);

    // Another model on the same conversation gets none of it.
    let server = serve(vec![reply("Hi.", &[])], Strict { reasoning: false });
    let (mut agent, _) = start(&d, server.port, Setup::default());
    inbox.send(InboxItem::Message("Hello.".into()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
    let body = &server.bodies()[0];
    assert!(!body.contains("reasoning"), "{body}");
    assert!(body.contains("Done."), "{body}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_long_message_arrives_whole_and_one_too_long_for_the_context_fails_the_turn() {
    let d = dirs();
    let message = format!(
        "{}\nNow, the request: add a test.",
        "Some context. ".repeat(730)
    );
    assert!(message.len() > 10_000);
    let server = serve(vec![reply("ok", &[])], Strict { reasoning: false });
    let (mut agent, store) = start(&d, server.port, Setup::default());
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message(message.clone()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
    assert_eq!(messages(&server.bodies()[0])[1]["content"], message);

    let server = serve(vec![], Strict { reasoning: false });
    let setup = Setup {
        context_tokens: 2_000,
        ..Setup::default()
    };
    drop(agent);
    let (mut agent, _) = start(&d, server.port, setup);
    inbox.send(InboxItem::Message(message));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Failed));
    // The first message's model call is the only one.
    assert_eq!(calls(&store), 1);
    let error = turn_error(&store);
    assert!(error.contains("more than context_tokens = 2000"), "{error}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_model_sees_what_the_context_plugins_say() {
    let d = dirs();
    let server = serve(vec![reply("ok", &[])], Strict { reasoning: false });
    let setup = Setup {
        views: vec!["You prefer tabs.", "", "The tests are slow."],
        ..Setup::default()
    };
    let (mut agent, _) = start(&d, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Hello.".into()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
    let ms = messages(&server.bodies()[0]);
    assert_eq!(roles(&ms), ["system", "user"]);
    let system = ms[0]["content"].as_str().unwrap();
    let workspace = format!("The workspace is {}.", d.work.display());
    let end = format!("{workspace}\n\nYou prefer tabs.\n\nThe tests are slow.");
    assert!(system.ends_with(&end), "{system}");
}

/// The files that each `context.files` event of the log names, with whether
/// it has their content.
fn context_files(store: &JsonlStore) -> Vec<Vec<(String, bool)>> {
    let log = store.read(&conv(), 1, u32::MAX).unwrap();
    log.iter()
        .filter_map(|e| match &e.body {
            Body::ContextFiles(f) => Some(&f.files),
            _ => None,
        })
        .map(|files| {
            let of = files.iter().map(|f| (f.path.clone(), f.content.is_some()));
            of.collect()
        })
        .collect()
}

/// The prompt has the file as it was when the conversation began, also in
/// a loop that starts later from the log.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_model_sees_the_agents_md_that_the_conversation_began_with() {
    let d = dirs();
    std::fs::write(d.work.join("AGENTS.md"), "Use tabs.\n").unwrap();
    let replies = vec![reply("ok", &[]), reply("ok", &[]), reply("ok", &[])];
    let server = serve(replies, Strict { reasoning: false });
    let setup = || Setup {
        views: vec!["You are kind."],
        agents_md: true,
        ..Setup::default()
    };
    let inbox = Inbox::default();
    let (mut agent, store) = start(&d, server.port, setup());
    for _ in 0..2 {
        inbox.send(InboxItem::Message("Hello.".into()));
        assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
        std::fs::write(d.work.join("AGENTS.md"), "Use spaces.\n").unwrap();
    }
    drop(agent);
    let (mut agent, _) = start(&d, server.port, setup());
    inbox.send(InboxItem::Message("Hello.".into()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));

    let bodies = server.bodies();
    assert_eq!(bodies.len(), 3);
    for body in &bodies {
        let ms = messages(body);
        let system = ms[0]["content"].as_str().unwrap();
        let end = "\n\nYou are kind.\n\nThe workspace's AGENTS.md says how to work in it. \
                   Follow it, but what the user says comes first.\n\
                   <AGENTS.md>\nUse tabs.\n</AGENTS.md>";
        assert!(system.ends_with(end), "{system}");
    }
    assert_eq!(context_files(&store), [[("AGENTS.md".to_string(), true)]]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_agents_md_that_is_not_text_is_not_loaded_and_the_model_is_told() {
    let d = dirs();
    std::fs::write(d.work.join("AGENTS.md"), b"U\0s\0e\0 \0t\0a\0b\0s\0").unwrap();
    let server = serve(vec![reply("ok", &[])], Strict { reasoning: false });
    let setup = Setup {
        agents_md: true,
        ..Setup::default()
    };
    let (mut agent, store) = start(&d, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Hello.".into()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
    let ms = messages(&server.bodies()[0]);
    let system = ms[0]["content"].as_str().unwrap();
    let end = "\n\n[eft did not load the workspace's AGENTS.md: AGENTS.md is not UTF-8 text]";
    assert!(system.ends_with(end), "{system}");
    assert_eq!(context_files(&store), [[("AGENTS.md".to_string(), false)]]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_workspace_with_no_agents_md_adds_nothing_and_a_long_one_is_cut() {
    for (text, context_tokens) in [(None, 32_000), (Some("Use tabs.\n".repeat(10_000)), 8_000)] {
        let d = dirs();
        if let Some(text) = &text {
            std::fs::write(d.work.join("AGENTS.md"), text).unwrap();
        }
        let server = serve(vec![reply("ok", &[])], Strict { reasoning: false });
        let setup = Setup {
            agents_md: true,
            context_tokens,
            ..Setup::default()
        };
        let (mut agent, store) = start(&d, server.port, setup);
        let inbox = Inbox::default();
        inbox.send(InboxItem::Message("Hello.".into()));
        assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
        let ms = messages(&server.bodies()[0]);
        let system = ms[0]["content"].as_str().unwrap();
        if text.is_some() {
            let end = "\nUse tabs.\n[eft cut AGENTS.md here. Read the file for the rest.]\n\
                       </AGENTS.md>";
            assert!(system.ends_with(end), "{system}");
            // A quarter of the budget, and eft's own words.
            assert!(system.len() < 8_000 + 600, "{}", system.len());
        } else {
            let end = format!("The workspace is {}.", d.work.display());
            assert!(system.ends_with(&end), "{system}");
        }
        let found = ("AGENTS.md".to_string(), text.is_some());
        assert_eq!(context_files(&store), [[found]]);
    }
}

/// The prompt lists the skills that the conversation began with, also in a
/// loop that starts later from the log, and the model reads one at the path
/// that the list has.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_model_sees_the_skills_that_the_conversation_began_with_and_reads_one() {
    let d = dirs();
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    let skill = |root: &Path, name: &str, about: &str| {
        let at = root.join(".agents/skills").join(name);
        std::fs::create_dir_all(&at).unwrap();
        let text = format!("---\nname: {name}\ndescription: {about}\n---\nThe steps.\n");
        std::fs::write(at.join("SKILL.md"), text).unwrap();
        at.join("SKILL.md")
    };
    let release = skill(&d.work, "release", "Make a release.");
    let pdf = skill(&home, "pdf", "Fill in a PDF.");
    let read = (
        "fs",
        json!({"op": "read_file", "path": pdf.to_str().unwrap()}),
    );
    let replies = vec![reply("", &[read]), reply("ok", &[]), reply("ok", &[])];
    let server = serve(replies, Strict { reasoning: false });
    let setup = || Setup {
        skills: Some(home.clone()),
        ..Setup::default()
    };
    let inbox = Inbox::default();
    let (mut agent, store) = start(&d, server.port, setup());
    inbox.send(InboxItem::Allow(types::Allow::All));
    inbox.send(InboxItem::Message("Hello.".into()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
    drop(agent);
    skill(&home, "late", "Come late.");
    let (mut agent, _) = start(&d, server.port, setup());
    inbox.send(InboxItem::Message("Hello.".into()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));

    let bodies = server.bodies();
    assert_eq!(bodies.len(), 3);
    for body in &bodies {
        let ms = messages(body);
        let system = ms[0]["content"].as_str().unwrap();
        let end = format!(
            "the directory of its file.\n- release: Make a release. ({})\n- pdf: Fill in a PDF. ({})",
            release.display(),
            pdf.display()
        );
        assert!(system.ends_with(&end), "{system}");
    }
    let last = messages(&bodies[1]);
    let result = last.last().unwrap()["content"].as_str().unwrap();
    assert!(result.contains("The steps."), "{result}");
    let logged = [
        (".agents/skills/release/SKILL.md".to_string(), true),
        ("~/.agents/skills/pdf/SKILL.md".to_string(), true),
    ];
    assert_eq!(context_files(&store), [logged]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn wrong_messages_from_a_builder_fail_the_turn_and_are_not_sent() {
    let d = dirs();
    let server = serve(vec![], Strict { reasoning: false });
    let unanswered = json!([
        {"role": "system", "content": "s"},
        {"role": "assistant", "content": "", "tool_calls": [
            {"id": "x", "type": "function", "function": {"name": "fs", "arguments": "{}"}}]},
        {"role": "user", "content": "q"},
    ]);
    let setup = Setup {
        built: Some(unanswered.to_string()),
        ..Setup::default()
    };
    let (mut agent, store) = start(&d, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Hello.".into()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Failed));
    assert_eq!(calls(&store), 0);
    assert_eq!(
        turn_error(&store),
        "the messages plugin `fixed` built wrong messages: \
         call `x` is not answered right after its message"
    );
}

/// How much of each request's messages, as JSON, starts as the request
/// before it did: the shared bytes over the earlier request's bytes.
fn shared_starts(bodies: &[String]) -> Vec<f64> {
    bodies
        .windows(2)
        .map(|w| {
            let a = serde_json::to_string(&messages(&w[0])).unwrap();
            let b = serde_json::to_string(&messages(&w[1])).unwrap();
            let same = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
            same as f64 / a.len() as f64
        })
        .collect()
}

/// A turn of `steps` steps that each read a file of `bytes` bytes, with a
/// context of `context_tokens`. Returns the dirs and each request's body.
fn reads(steps: usize, bytes: usize, context_tokens: u32) -> (Dirs, Vec<String>) {
    let d = dirs();
    let text: String = (0..bytes)
        .map(|i| if i % 64 == 63 { '\n' } else { 'x' })
        .collect();
    fs::write(d.work.join("big.txt"), text).unwrap();
    let mut replies: Vec<String> = (0..steps)
        .map(|k| reply(&format!("Step {k}."), &[d.read("big.txt")]))
        .collect();
    replies.push(reply("Done.", &[]));
    let server = serve(replies, Strict { reasoning: false });
    let setup = Setup {
        context_tokens,
        model_calls: steps as u64 + 1,
        ..Setup::default()
    };
    let (mut agent, _) = start(&d, server.port, setup);
    let inbox = Inbox::default();
    inbox.send(InboxItem::Message("Read big.txt again and again.".into()));
    assert_eq!(turn(&mut agent, &inbox), Some(EndReason::Completed));
    (d, server.bodies())
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_60_step_turn_keeps_your_message_and_most_requests_share_their_start() {
    let (_d, bodies) = reads(60, 4_096, 32_000);
    assert_eq!(bodies.len(), 61);
    let cut_line = |b: &String| b.contains("were left out here to fit the context");
    let first_cut = bodies.iter().position(cut_line).unwrap();
    for b in &bodies {
        let ms = messages(b);
        assert_eq!(ms[1]["content"], "Read big.txt again and again.");
        // The 32,000 tokens are 128,000 bytes.
        let size = serde_json::to_string(&ms).unwrap().len();
        assert!(size < 140_000, "{size}");
    }
    // Every request once the context is full says what it left out.
    assert!(bodies[first_cut..].iter().all(cut_line));
    let shared = shared_starts(&bodies[first_cut - 1..]);
    let most = shared.iter().filter(|s| **s >= 0.9).count();
    let mut sorted = shared.clone();
    sorted.sort_by(f64::total_cmp);
    eprintln!(
        "first cut at request {}; of the {} requests from then on, {most} share at least 90% \
         of the start of the one before; the least shares {:.1}%, the median {:.1}%",
        first_cut + 1,
        shared.len(),
        sorted[0] * 100.0,
        sorted[sorted.len() / 2] * 100.0
    );
    assert!(most * 10 >= shared.len() * 8, "{shared:?}");
}

/// The time and fuel the messages plugin takes to build the last request
/// of a 200-step turn whose steps each read 16 KB, with the context of
/// `eft init`. The budget of each plugin call is 10^9 fuel and 5 s.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_messages_of_a_200_step_turn_with_16_kb_reads_cost_little() {
    let (d, bodies) = reads(200, 16 << 10, 64_000);
    let last = messages(bodies.last().unwrap());
    assert_eq!(last[1]["content"], "Read big.txt again and again.");
    assert!(answers(&last).values().all(|a| !a.contains("[eft cut ")));

    let store = Arc::new(JsonlStore::new(&d.root));
    let blobs = Arc::new(LocalBlobStore::new(&d.root));
    let head = store.head(&conv()).unwrap();
    let host = Host::new(store, blobs, LIMITS).unwrap();
    let builder = host.messages(&wasm("context_basic")).unwrap();
    let build = |fuel| {
        let b = builder.clone().with_limits(Limits { fuel, ..LIMITS });
        b.build(&conv(), head, 64_000, "")
    };
    let mut times: Vec<Duration> = (0..5)
        .map(|_| {
            let start = Instant::now();
            build(LIMITS.fuel).unwrap().unwrap();
            start.elapsed()
        })
        .collect();
    times.sort();
    // The least fuel that builds them, to within 1%.
    let (mut low, mut high) = (0, LIMITS.fuel);
    while high - low > high / 100 {
        let mid = low + (high - low) / 2;
        match build(mid) {
            Ok(_) => high = mid,
            Err(c) if c.kind == CrashKind::OutOfFuel => low = mid,
            Err(c) => panic!("{c}"),
        }
    }
    eprintln!(
        "{head} events: built in {:?} (median of 5), with {high} fuel",
        times[2]
    );
    assert!(times[2] < Duration::from_millis(LIMITS.time_ms / 10));
    assert!(high < LIMITS.fuel / 10);
}
