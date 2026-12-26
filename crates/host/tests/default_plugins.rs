//! The default plugins load in the host and do what they declare.
//! They are built by `plugins/build.sh`, which the plugins CI job runs
//! before these tests.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use event_log::{BlobStore, EventDraft, JsonlStore, LocalBlobStore, LogStore};
use gateway::{Gateway, Live, Secret, Secrets, UnconfinedBackend};
use host::{Grant, Host, HttpResponse, Limits, ModelRequest, SideModel, Tool};
use kernel::{Action, Proposal, Turn};
use serde_json::{Value, json};
use types::{
    BlobRef, Body, By, CallDeclared, CallId, CallProposed, CallResult, CallState, CallStateChange,
    Claims, ConversationId, ConversationStarted, ConversationState, Decision, Digest, InputBody,
    ModelResponse, Retention, Risk, Timestamp, Tokens, Vote,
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

/// Starts the conversation in the workspace `/w`.
fn start_in_w(store: &JsonlStore) {
    let fence = store.acquire(&conv()).unwrap();
    let started = EventDraft {
        ts: Timestamp::from_ms(1),
        call: None,
        cand: None,
        by: By::Kernel,
        body: Body::ConversationStarted(ConversationStarted {
            workspace: "/w".into(),
            snapshot: None,
        }),
    };
    store.append(&conv(), started, fence).unwrap();
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn policy_base_allows_reads_inside_the_workspace_and_asks_about_the_rest() {
    let (_d, store, host) = host();
    let p = host.policy(&wasm("policy_base")).unwrap();
    let vote = |c: Claims| {
        let at = store.head(&conv()).unwrap();
        p.vote(&conv(), at, &CallId("1".into()), "t", "{}", &c).vote
    };
    let read_only = Risk::ReadOnly;
    assert_eq!(vote(claims(&[], &[], read_only)), Vote::Allow);
    // The log doesn't name a workspace, so every read asks (P1).
    assert_eq!(vote(claims(&["file:/w/a"], &[], read_only)), Vote::Ask);

    start_in_w(&store);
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
fn policy_base_allows_a_directory_read_inside_the_workspace_and_asks_outside_it() {
    let (_d, store, host) = host();
    let p = host.policy(&wasm("policy_base")).unwrap();
    let vote = |c: Claims| {
        let at = store.head(&conv()).unwrap();
        p.vote(&conv(), at, &CallId("1".into()), "t", "{}", &c).vote
    };
    let reads = |keys: &[&str]| vote(claims(keys, &[], Risk::ReadOnly));
    // The log doesn't name a workspace yet, so the read asks (P1).
    assert_eq!(reads(&["dir:/w/"]), Vote::Ask);

    start_in_w(&store);
    for key in ["dir:/w/", "dir:/w", "dir:/w/src/", "dir:/w/.github/"] {
        assert_eq!(reads(&[key]), Vote::Allow, "{key}");
    }
    assert_eq!(reads(&["dir:/w/src/", "file:/w/a"]), Vote::Allow);
    for key in [
        // Outside the workspace, or not plainly inside it.
        "dir:/",
        "dir:/w2/",
        "dir:/home/u/",
        "dir:/w/../etc/",
        "dir:/w//",
        "dir:/w/./src/",
        // A directory that often holds secrets.
        "dir:/w/.git/",
        "dir:/w/.ssh/",
        "dir:/w/app/secrets/",
    ] {
        assert_eq!(reads(&[key]), Vote::Ask, "{key}");
    }
    assert_eq!(reads(&["dir:/w/", "dir:/home/u/"]), Vote::Ask);
    // A write to a directory asks, as every write does.
    assert_eq!(vote(claims(&[], &["dir:/w/"], Risk::Reversible)), Vote::Ask);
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
                snapshot: None,
            }),
        ),
        (
            None,
            Body::InputUser(InputBody {
                message: put("Hi."),
            }),
        ),
        (
            None,
            Body::InputUser(InputBody {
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
                reasoning: 0,
            },
            reasoning: None,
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
        Body::InputSteer(InputBody {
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
            Body::InputUser(InputBody {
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
                    reasoning: 0,
                },
                reasoning: None,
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
    append(&store, vec![(None, Body::InputUser(InputBody { message }))]);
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
    let read = r#"{"op":"read_file","path":"/w/a.rs","first_line":3,"lines":2}"#;
    let edit = r#"{"op":"edit_file","path":"/w/a.rs","old_text":"x","new_text":"y"}"#;
    let write = r#"{"op":"write_file","path":"/w/a.rs","content":"x","version":7}"#;
    assert_eq!(
        t.declare(&conv(), read).unwrap(),
        claims(&["file:/w/a.rs"], &[], Risk::ReadOnly)
    );
    for args in [edit, write] {
        assert_eq!(
            t.declare(&conv(), args).unwrap(),
            claims(&[], &["file:/w/a.rs"], Risk::Reversible)
        );
    }
    // Arguments it can't read claim everything, which covers nothing.
    assert_eq!(
        t.declare(&conv(), r#"{"op":"delete"}"#).unwrap(),
        claims(&[], &["*"], Risk::Destructive)
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_claims_to_read_its_directory_so_two_searches_run_together() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    let declare = |args: &str| t.declare(&conv(), args).unwrap();
    let list = r#"{"op":"list_dir","path":"/w/src"}"#;
    let search = r#"{"op":"search_text","path":"/w/","text":"x"}"#;
    assert_eq!(declare(list), claims(&["dir:/w/src/"], &[], Risk::ReadOnly));
    assert_eq!(declare(search), claims(&["dir:/w/"], &[], Risk::ReadOnly));
    assert_eq!(
        declare(r#"{"op":"list_dir","path":"/"}"#),
        claims(&["dir:/"], &[], Risk::ReadOnly)
    );

    // `schedule` puts the two searches in one group, with the listing and
    // a read. An edit below a searched directory waits for them.
    let calls: Vec<Option<Claims>> = [
        search,
        r#"{"op":"search_text","path":"/w/src","text":"y"}"#,
        list,
        r#"{"op":"read_file","path":"/w/src/a.rs"}"#,
        r#"{"op":"edit_file","path":"/w/src/a.rs","old_text":"x","new_text":"y"}"#,
    ]
    .iter()
    .map(|args| Some(declare(args)))
    .collect();
    let s = kernel::schedule(&calls, &[]);
    assert_eq!(s.groups, [vec![0, 1, 2, 3], vec![4]]);
    assert!(s.refused.is_empty());
}

/// A grant for one call with `claims`, minted by a real turn, and the
/// turn, where the call is running.
fn grant(claims: Claims) -> (Turn, Grant) {
    let limits = kernel::GateSettings {
        base: Decision::Allow,
        ask_ms: 1_000,
    };
    let mut turn = Turn::new(conv(), 1, limits, 0);
    let args = BlobRef {
        blob: Digest(format!("sha256:{}", "0".repeat(64))),
        size: 0,
    };
    let mut actions = turn
        .on(kernel::TurnInput::Propose(vec![Proposal {
            call: CallId("1".into()),
            tool: "fs".into(),
            args,
            claims: Some(claims),
        }]))
        .unwrap();
    let mut seq = 1;
    while !actions.is_empty() {
        let mut next = Vec::new();
        for a in actions {
            let input = match a {
                Action::Append { .. } => {
                    seq += 1;
                    kernel::TurnInput::Durable(seq)
                }
                Action::CollectVotes(id) => kernel::TurnInput::Voted(id, vec![]),
                Action::Run(g) => return (turn, g),
                Action::AskUser(_) => unreachable!("the base allows"),
            };
            next.extend(turn.on(input).unwrap());
        }
        actions = next;
    }
    unreachable!("the call was never granted")
}

struct NoSecrets;

impl Secrets for NoSecrets {
    fn resolve(&self, _name: &str) -> Option<Secret> {
        None
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

/// A model that answers each question with the same text, and keeps what it
/// was asked.
#[derive(Default)]
struct Reader(Mutex<Vec<(String, String)>>);

impl SideModel for Reader {
    fn ask(&self, _g: &Grant, instructions: &str, text: &str) -> Result<String, String> {
        let asked = (instructions.to_string(), text.to_string());
        self.0.lock().unwrap().push(asked);
        Ok("The answer.".into())
    }
}

/// The turn a call runs in. Before the gateway's `at`th effect, counted
/// from 1, it calls `hook`: the file can change between a read and a write.
struct Hooked {
    turn: Mutex<Turn>,
    effects: AtomicUsize,
    at: usize,
    hook: Box<dyn Fn() + Send + Sync>,
}

impl Live for Hooked {
    fn live(&self, g: &Grant) -> bool {
        if self.effects.fetch_add(1, Ordering::SeqCst) + 1 == self.at {
            (self.hook)();
        }
        self.turn.lock().unwrap().live(g)
    }
}

/// Runs `t` with `args`, granted what it declares, through a real
/// gateway, calling `hook` before its `at`th effect.
fn run_hooked(
    t: &Tool,
    args: &Value,
    at: usize,
    hook: impl Fn() + Send + Sync + 'static,
) -> Result<String, String> {
    run_with(t, args, Arc::default(), at, hook)
}

/// The same, with `model` to answer its questions.
fn run_with(
    t: &Tool,
    args: &Value,
    model: Arc<Reader>,
    at: usize,
    hook: impl Fn() + Send + Sync + 'static,
) -> Result<String, String> {
    let args = args.to_string();
    let gateway = Arc::new(Gateway::new(Box::new(UnconfinedBackend), Box::new(NoSecrets)).unwrap());
    let (turn, g) = grant(t.declare(&conv(), &args).unwrap());
    let live = Arc::new(Hooked {
        turn: Mutex::new(turn),
        effects: AtomicUsize::new(0),
        at,
        hook: Box::new(hook),
    });
    let out = t.invoke(&conv(), &args, &gateway, live, model, g).unwrap();
    out.map(|o| o.content)
}

fn run(t: &Tool, args: &Value) -> Result<String, String> {
    run_hooked(t, args, 0, || {})
}

/// A file's version, as the gateway sees it.
fn version_of(path: &Path) -> u64 {
    let path = path.to_str().unwrap();
    let gateway = Gateway::new(Box::new(UnconfinedBackend), Box::new(NoSecrets)).unwrap();
    let (turn, g) = grant(claims(&[&format!("file:{path}")], &[], Risk::ReadOnly));
    gateway.read_file(&turn, &g, path).unwrap().1
}

/// A read's notes, and the text after them.
fn notes_and_text(shown: &str) -> (&str, &str) {
    shown.split_once("\n-----\n").expect(shown)
}

/// A canonical temporary directory.
fn work() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(dir.path()).unwrap();
    (dir, path)
}

const PARTIAL: &str = "Not the whole file, so no version: change it with edit_file.";

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_reads_a_50_kb_file_in_parts_and_changes_one_line() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    let (_w, work) = work();
    let path = work.join("big.txt");
    let lines: Vec<String> = (1..=1000)
        .map(|k| format!("line {k:04}: {}\n", "x".repeat(39)))
        .collect();
    let before = lines.concat();
    assert_eq!(before.len(), 51_000);
    fs::write(&path, &before).unwrap();

    // Read on as the notes say, until they don't.
    let mut seen = String::new();
    let mut first = Some(1);
    let mut reads = Vec::new();
    while let Some(line) = first {
        let shown = run(
            &t,
            &json!({"op": "read_file", "path": path, "first_line": line}),
        )
        .unwrap();
        let (notes, text) = notes_and_text(&shown);
        assert!(notes.ends_with(PARTIAL), "{notes}");
        assert!(!notes.contains("version "), "{notes}");
        seen.push_str(text);
        first = notes
            .split_once("To read on, use first_line ")
            .map(|(_, rest)| rest.split('.').next().unwrap().parse::<u64>().unwrap());
        reads.push(notes.lines().next().unwrap().to_string());
    }
    let name = path.display();
    assert_eq!(
        reads,
        [
            format!("{name}: lines 1-321 of 1000. To read on, use first_line 322."),
            format!("{name}: lines 322-642 of 1000. To read on, use first_line 643."),
            format!("{name}: lines 643-963 of 1000. To read on, use first_line 964."),
            format!("{name}: lines 964-1000 of 1000."),
        ]
    );
    assert_eq!(seen, before);

    // Copied from what the reads showed.
    let old = seen.lines().nth(499).unwrap();
    let out = run(
        &t,
        &json!({"op": "edit_file", "path": path, "old_text": old, "new_text": "line 0500: changed"}),
    )
    .unwrap();
    assert_eq!(out, format!("Replaced the text at line 500 of {name}."));
    let mut after = lines.clone();
    after[499] = "line 0500: changed\n".into();
    assert_eq!(fs::read_to_string(&path).unwrap(), after.concat());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_edits_only_text_that_appears_once() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    let (_w, work) = work();
    let path = work.join("a.rs");
    let before = "let x = 1;\nlet y = 1;\n";
    fs::write(&path, before).unwrap();
    let edit = |old: &str| {
        run(
            &t,
            &json!({"op": "edit_file", "path": path, "old_text": old, "new_text": "z"}),
        )
    };
    let name = path.display();
    assert_eq!(
        edit("let z"),
        Err(format!(
            "old_text is not in {name}. Copy it exactly from a read, with its spaces and line ends."
        ))
    );
    assert_eq!(
        edit(" = 1;"),
        Err(format!(
            "old_text appears 2 times in {name}; it must appear once. Add lines around it to make it unique."
        ))
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_writes_nothing_over_a_change_made_since_its_read() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    let (_w, work) = work();
    let path = work.join("a.txt");
    fs::write(&path, "one\ntwo\n").unwrap();
    let name = path.display();

    // An edit reads, then writes: the file changes in between.
    let p = path.clone();
    let edited = run_hooked(
        &t,
        &json!({"op": "edit_file", "path": path, "old_text": "one", "new_text": "ONE"}),
        2,
        move || fs::write(&p, "one\ntwo\nthree\n").unwrap(),
    );
    assert_eq!(
        edited,
        Err(format!(
            "{name} changed while it was being edited, so nothing was written. Try again."
        ))
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\nthree\n");

    // A write with the version of a read from before a change.
    let shown = run(&t, &json!({"op": "read_file", "path": path})).unwrap();
    let version = version_of(&path);
    assert_eq!(
        notes_and_text(&shown).0,
        format!("{name}: lines 1-3 of 3, the whole file, version {version}.")
    );
    fs::write(&path, "changed\n").unwrap();
    let write = json!({"op": "write_file", "path": path, "content": "mine\n", "version": version});
    let e = run(&t, &write).unwrap_err();
    assert_eq!(
        e,
        format!(
            "{name} changed since that version was read, so nothing was written. Change it with edit_file, or read all of it again."
        )
    );
    assert!(!e.contains(&version_of(&path).to_string()), "{e}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "changed\n");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_keeps_line_ends_and_a_missing_final_newline() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    let (_w, work) = work();
    let (crlf, bare) = (work.join("crlf.txt"), work.join("bare.txt"));
    fs::write(&crlf, b"one\r\ntwo\r\nthree").unwrap();
    fs::write(&bare, b"one\ntwo").unwrap();

    let shown = run(&t, &json!({"op": "read_file", "path": crlf})).unwrap();
    let (notes, text) = notes_and_text(&shown);
    assert_eq!(text, "one\r\ntwo\r\nthree");
    assert!(
        notes.ends_with("\nThe file does not end with a newline.\nLines end with CRLF."),
        "{notes}"
    );
    // A model copies with `\n`; the file keeps `\r\n`.
    let edit =
        json!({"op": "edit_file", "path": crlf, "old_text": "one\ntwo\n", "new_text": "1\n2\n"});
    run(&t, &edit).unwrap();
    assert_eq!(fs::read(&crlf).unwrap(), b"1\r\n2\r\nthree");

    let edit = json!({"op": "edit_file", "path": bare, "old_text": "two", "new_text": "2"});
    run(&t, &edit).unwrap();
    assert_eq!(fs::read(&bare).unwrap(), b"one\n2");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_never_replaces_a_file_it_showed_only_part_of() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    let (_w, work) = work();
    let path = work.join("a.txt");
    let before = "one\ntwo\nthree\n";
    fs::write(&path, before).unwrap();
    let version = version_of(&path).to_string();
    let name = path.display();

    let shown = run(
        &t,
        &json!({"op": "read_file", "path": path, "first_line": 2, "lines": 1}),
    )
    .unwrap();
    assert_eq!(
        shown,
        format!("{name}: lines 2-2 of 3. To read on, use first_line 3.\n{PARTIAL}\n-----\ntwo\n")
    );
    // Without a version, or with a made-up one, the write is refused, and
    // the error gives no version to copy.
    let write = |version: Option<u64>| {
        let mut args = json!({"op": "write_file", "path": path, "content": "two\n"});
        if let Some(v) = version {
            args["version"] = v.into();
        }
        run(&t, &args).unwrap_err()
    };
    let without = write(None);
    assert_eq!(
        without,
        format!(
            "{name} exists. Change it with edit_file, or replace it with the version from a read that showed all of it."
        )
    );
    let made_up = write(Some(1));
    assert!(made_up.contains("Change it with edit_file"), "{made_up}");
    for e in [&without, &made_up] {
        assert!(!e.contains(&version), "{e}");
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_reads_an_empty_file_and_refuses_past_the_end_or_not_utf8() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    let (_w, work) = work();
    let (empty, latin1) = (work.join("empty.txt"), work.join("latin1.txt"));
    fs::write(&empty, b"").unwrap();
    let latin1_bytes = b"caf\xe9\nna\xefve\n";
    fs::write(&latin1, latin1_bytes).unwrap();
    let read = |path: &Path, first: Option<u64>| {
        let mut args = json!({"op": "read_file", "path": path});
        if let Some(f) = first {
            args["first_line"] = f.into();
        }
        run(&t, &args)
    };

    let version = version_of(&empty);
    assert_eq!(
        read(&empty, None),
        Ok(format!(
            "{}: empty, the whole file, version {version}.\n-----\n",
            empty.display()
        ))
    );
    assert_eq!(
        read(&empty, Some(2)),
        Err(format!(
            "{} has 0 lines; first_line 2 is past its end",
            empty.display()
        ))
    );
    // The whole file was seen, so it can be replaced.
    let write = json!({"op": "write_file", "path": empty, "content": "a\nb\n", "version": version});
    assert!(run(&t, &write).unwrap().starts_with("Wrote 4 bytes to "));
    assert_eq!(
        read(&empty, Some(3)),
        Err(format!(
            "{} has 2 lines; first_line 3 is past its end",
            empty.display()
        ))
    );

    let not_text = format!(
        "{} is not UTF-8 text: line 1 has a byte that isn't. fs reads and edits only UTF-8 text.",
        latin1.display()
    );
    assert_eq!(read(&latin1, None), Err(not_text.clone()));
    let edit = json!({"op": "edit_file", "path": latin1, "old_text": "caf", "new_text": "CAF"});
    assert_eq!(run(&t, &edit), Err(not_text));
    assert_eq!(fs::read(&latin1).unwrap(), latin1_bytes);
}

const SECRETS_NOTE: &str = "with names that often hold secrets";

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_lists_a_directory_without_its_secrets_and_follows_no_link() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    let (_w, work) = work();
    let (_o, outside) = self::work();
    fs::create_dir(work.join("src")).unwrap();
    fs::write(work.join("a.txt"), "a\n").unwrap();
    fs::write(work.join(".env"), "KEY=1\n").unwrap();
    fs::write(work.join("server.pem"), "key\n").unwrap();
    fs::write(outside.join("far.txt"), "far\n").unwrap();
    std::os::unix::fs::symlink(&outside, work.join("out")).unwrap();
    let w = work.to_str().unwrap();

    let list = |path: &Path| run(&t, &json!({"op": "list_dir", "path": path}));
    assert_eq!(
        list(&work).unwrap(),
        format!(
            "{w}: 3 entries.\n\
             Not shown: 2 entries {SECRETS_NOTE}.\n\
             A name that ends with @ is a link, which fs does not follow.\n\
             -----\n\
             a.txt\nout@\nsrc/\n"
        )
    );
    assert_eq!(
        list(&work.join("src")).unwrap(),
        format!("{w}/src: no entries.\n-----\n")
    );
    // The link is not a way in: a path through it is not canonical.
    let refused = list(&work.join("out")).unwrap_err();
    assert!(refused.starts_with("not granted: "), "{refused}");
    // A file is not a directory.
    let failed = list(&work.join("a.txt")).unwrap_err();
    assert!(failed.starts_with("failed: "), "{failed}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_searches_below_a_directory_without_its_secrets_and_follows_no_link() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    let (_w, work) = work();
    let (_o, outside) = self::work();
    for dir in ["src/deep", ".git", "target"] {
        fs::create_dir_all(work.join(dir)).unwrap();
    }
    for (path, content) in [
        ("src/a.rs", "one\nlet needle = 1;\nthree\nneedle();\n"),
        ("src/deep/b.rs", "// a Needle\n// the needle\n"),
        // Names that often hold secrets, a file and a directory.
        (".env", "KEY=needle\n"),
        (".git/config", "needle\n"),
        // What .gitignore names.
        (".gitignore", "target/\n"),
        ("target/out.txt", "needle\n"),
        // A binary file.
        ("data.bin", "\0needle\n"),
    ] {
        fs::write(work.join(path), content).unwrap();
    }
    // Links out of the directory, to a file and to a directory.
    fs::write(outside.join("far.txt"), "needle\n").unwrap();
    std::os::unix::fs::symlink(outside.join("far.txt"), work.join("far.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, work.join("out")).unwrap();
    let w = work.to_str().unwrap();

    let search = |path: &Path, text: &str| {
        run(
            &t,
            &json!({"op": "search_text", "path": path, "text": text}),
        )
    };
    assert_eq!(
        search(&work, "needle").unwrap(),
        format!(
            "{w}: 3 matches for \"needle\" in 2 files.\n\
             Not searched: 2 entries {SECRETS_NOTE}.\n\
             -----\n\
             {w}/src/a.rs\n2: let needle = 1;\n4: needle();\n\
             {w}/src/deep/b.rs\n2: // the needle\n"
        )
    );
    assert_eq!(
        search(&work.join("src/deep"), "absent").unwrap(),
        format!("{w}/src/deep: no match for \"absent\".\n-----\n")
    );
    let refused = search(&work.join("out"), "needle").unwrap_err();
    assert!(refused.starts_with("not granted: "), "{refused}");
    let long = "x".repeat((1 << 10) + 1);
    for (text, problem) in [
        ("", "text is empty"),
        ("a\nb", "text has a line end"),
        (&long[..], "text is longer than 1024 bytes"),
    ] {
        let e = search(&work, text).unwrap_err();
        assert!(e.starts_with(problem), "{e}");
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fs_cuts_a_long_listing_and_a_long_search_and_says_so() {
    let (_d, _s, host) = host();
    let t = host.tool(&wasm("tool_fs")).unwrap();
    let (_w, work) = work();
    let w = work.to_str().unwrap();
    for i in 0..1200 {
        fs::write(work.join(format!("f{i:04}")), "").unwrap();
    }
    let lines: String = (1..=300).map(|i| format!("needle {i}\n")).collect();
    fs::write(work.join("many.txt"), lines).unwrap();

    let listed = run(&t, &json!({"op": "list_dir", "path": work})).unwrap();
    let (notes, names) = notes_and_text(&listed);
    assert_eq!(
        notes,
        format!("{w}: the first 1000 of 1201 entries, by name. fs can't list the rest.")
    );
    assert_eq!(names.lines().count(), 1000);
    assert!(names.starts_with("f0000\nf0001\n") && names.ends_with("f0999\n"));

    let found = run(
        &t,
        &json!({"op": "search_text", "path": work, "text": "needle"}),
    )
    .unwrap();
    let (notes, matches) = notes_and_text(&found);
    assert_eq!(
        notes,
        format!(
            "{w}: the first 200 matches for \"needle\", in 1 file; there are more. \
             To narrow the search, use a longer text or a directory below this one."
        )
    );
    // The file's path, then its matches.
    assert_eq!(matches.lines().count(), 201);
    assert!(matches.starts_with(&format!("{w}/many.txt\n1: needle 1\n")));
    assert!(matches.ends_with("\n200: needle 200\n"));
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

/// Serves each of `answers` to one request on 127.0.0.1, in order: a head
/// without its length, and a body. Returns the port, and the requests' heads.
fn serve(answers: Vec<(String, Vec<u8>)>) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let answer = |(head, body): (String, Vec<u8>)| {
            let mut stream = BufReader::new(listener.accept().unwrap().0);
            let mut asked = String::new();
            while !asked.ends_with("\r\n\r\n") {
                assert!(stream.read_line(&mut asked).unwrap() > 0);
            }
            let head = format!(
                "HTTP/1.1 {head}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let stream = stream.get_mut();
            // The gateway may close before it has read all.
            let _ = stream.write_all(&[head.as_bytes(), &body].concat());
            asked
        };
        answers.into_iter().map(answer).collect()
    });
    (port, server)
}

const HTML: &str = "200 OK\r\ncontent-type: text/html";

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fetch_asks_the_model_about_a_page_and_follows_no_redirect_to_another_host() {
    let (_d, _store, host) = host();
    let t = host.tool(&wasm("tool_fetch")).unwrap();
    assert_eq!(t.spec().name, "fetch");
    let page = "<nav>Menu</nav><main><h1>Title</h1><p>Some <b>text</b>.</p></main>";
    let (port, server) = serve(vec![
        ("302 Found\r\nlocation: /new".into(), vec![]),
        (HTML.into(), page.into()),
        ("302 Found\r\nlocation: http://localhost:1/x".into(), vec![]),
        ("404 Not Found".into(), b"gone".to_vec()),
    ]);
    let url = format!("http://127.0.0.1:{port}");
    let args = json!({"url": format!("{url}/old"), "question": "What is it?"});
    assert_eq!(
        t.declare(&conv(), &args.to_string()).unwrap(),
        claims(&["host:127.0.0.1"], &[], Risk::ReadOnly)
    );
    let model = Arc::new(Reader::default());
    let ask = |args: &Value| run_with(&t, args, model.clone(), 0, || {});
    // The agent gets the answer, and not the page.
    assert_eq!(
        ask(&args).unwrap(),
        format!("{url}/new\n-----\nThe answer.")
    );
    let asked = std::mem::take(&mut *model.0.lock().unwrap());
    let [(instructions, text)] = &asked[..] else {
        panic!("{asked:?}")
    };
    assert_eq!(text.trim_end(), "# Title\n\nSome **text**.");
    assert!(
        instructions.ends_with(&format!("The page: {url}/new\n\nThe question: What is it?")),
        "{instructions}"
    );

    // Another host was not allowed: the agent is told where it leads.
    let args = json!({"url": url, "question": "What is it?"});
    let shown = ask(&args).unwrap();
    assert!(shown.contains("\nhttp://localhost:1/x\n"), "{shown}");
    let e = ask(&args).unwrap_err();
    assert!(e.ends_with("answered with status 404"), "{e}");
    let heads = server.join().unwrap();
    assert!(heads[0].starts_with("GET /old ") && heads[1].starts_with("GET /new "));
    assert!(heads[0].contains("accept: text/markdown, text/html"));
    // Refused before any request.
    let e = ask(&json!({"url": "https://a.example@127.0.0.1/", "question": "q"})).unwrap_err();
    assert!(e.contains("user name"), "{e}");
    assert!(model.0.lock().unwrap().is_empty());
}

/// Within the limits that eft gives a plugin's call.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_fetch_reads_a_large_page_and_a_hostile_one_only_ends_its_call() {
    let (_d, _store, host) = host();
    let limits = Limits {
        fuel: 1_000_000_000,
        time_ms: 5_000,
        memory_bytes: 64 << 20,
    };
    let t = host.tool(&wasm("tool_fetch")).unwrap().with_limits(limits);
    let large = "<p>A <a href='/x'>link</a> and some more words of text.</p>\n".repeat(40_000);
    let (port, server) = serve(vec![(HTML.into(), large.into_bytes())]);
    let args = json!({"url": format!("http://127.0.0.1:{port}/"), "question": "q"});
    let model = Arc::new(Reader::default());
    let shown = run_with(&t, &args, model.clone(), 0, || {}).unwrap();
    let (notes, answer) = notes_and_text(&shown);
    assert!(notes.contains("only its first 1 MB"), "{notes}");
    assert!(notes.contains("Only the first 100000 of its"), "{notes}");
    assert_eq!(answer, "The answer.");
    // The model knows too that it has not all of it.
    let (instructions, text) = &model.0.lock().unwrap()[0];
    assert!(instructions.contains(notes) && text.len() == 100_000);
    assert!(text.starts_with("A [link](/x) and"));
    server.join().unwrap();

    let deep = "<div>".repeat(200_000);
    let (port, server) = serve(vec![(HTML.into(), deep.into())]);
    let args = json!({"url": format!("http://127.0.0.1:{port}/"), "question": "q"}).to_string();
    let gateway = Gateway::new(Box::new(UnconfinedBackend), Box::new(NoSecrets)).unwrap();
    let (turn, g) = grant(t.declare(&conv(), &args).unwrap());
    let live = Arc::new(Mutex::new(turn));
    let model = Arc::new(Reader::default());
    let ended = t.invoke(&conv(), &args, &Arc::new(gateway), live, model, g);
    assert!(ended.is_err(), "{ended:?}");
    server.join().unwrap();
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn model_http_reads_a_long_streamed_reply_within_its_limits() {
    let (_d, _s, host) = host();
    let a = host.model_adapter(&wasm("model_http")).unwrap();
    let chunk = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m",
        "choices":[{"index":0,"delta":{"content":"word "},"logprobs":null}],"usage":null}"#;
    let piece = a.piece(&[chunk.into()]).unwrap().unwrap();
    assert_eq!(piece.content, "word ");
    let end = a.piece(&["[DONE]".into()]).unwrap().unwrap();
    // The worst case: each chunk of a long reply came alone, so each has
    // a line of its own in what was kept.
    let chunks = 60_000;
    let resp = host::HttpResponse {
        status: 200,
        headers: vec![("content-type".into(), "text/event-stream".into())],
        body: (format!("{}\n", piece.keep).repeat(chunks) + &end.keep).into_bytes(),
    };
    let reply = a.decode(&resp).unwrap().unwrap();
    assert_eq!(reply.content.len(), "word ".len() * chunks);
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
        effort: None,
        streaming: false,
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

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_mcp_has_the_servers_that_you_set_and_claims_the_host_of_the_one_it_asks() {
    let (_d, _store, host) = host();
    let set = json!({
        "docs": {"url": "https://a.example/mcp", "about": "the docs", "key": null},
        "issues": {"url": "https://b.example/mcp", "about": null,
                   "key": {"secret": "k", "header": "x-key", "prefix": ""}},
    });
    let set = [("mcp".to_string(), set.to_string())].into();
    let t = host.tool_with(&wasm("tool_mcp"), Arc::new(set)).unwrap();
    assert_eq!(t.spec().name, "mcp");
    let says = &t.spec().description;
    assert!(says.ends_with("\n- docs: the docs\n- issues"), "{says}");
    let declared = |t: &Tool, args: Value| t.declare(&conv(), &args.to_string()).unwrap();
    assert_eq!(
        declared(&t, json!({"server": "issues", "action": "list"})),
        claims(&["host:b.example", "secret:k"], &[], Risk::ReadOnly)
    );
    let call = json!({"server": "docs", "action": "call", "tool": "x"});
    assert_eq!(
        declared(&t, call.clone()),
        claims(&["host:a.example"], &["host:a.example"], Risk::Destructive)
    );
    // With no server set, there is none to ask.
    let none = host.tool(&wasm("tool_mcp")).unwrap();
    assert!(none.spec().description.contains("The servers: none."));
    assert_eq!(
        declared(&none, call),
        claims(&[], &["*"], Risk::Destructive)
    );
}
