//! The host API against the issue's "done when": a conversation driven
//! only through `Harness` and `Conversation`, with an ask that is answered
//! and one that expires. Also: watching without the lease, taking it on
//! send, stop, resuming a subscription from a seq, streaming a command's
//! output, a model with no key, and secrets set with `eft secret`.
//!
//! The source is a git repo made for each test, holding `eft.toml` and the
//! default plugins, built by `plugins/build.sh`, which the plugins CI job
//! runs before these tests. The model is a local HTTP server that replays
//! chat completions, which `model-http` decodes.

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant, SystemTime};

use event_log::{BlobStore, Content, LocalBlobStore, Subscription, SubscriptionItem};
use gateway::{Secret, Secrets};
use harness::{Chunk, ConversationSpec, Error, Harness, Pipe, UserAnswer};
use serde_json::{Value, json};
use types::{
    Allow, Body, By, CallId, CallState, Commit, ConversationId, ConversationState, Decision,
    Digest, EndReason, Event, Vote,
};

/// How long an ask waits.
const ASK_MS: u64 = 2_000;

struct Vault;

impl Secrets for Vault {
    fn resolve(&self, name: &str) -> Option<Secret> {
        (name == "model").then(|| Secret::new("test-key"))
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

/// Runs a future on this thread, parking it until the future is woken.
/// Panics after 30 s, so a test that waits for an event it never gets
/// fails instead of hanging.
fn block_on<F: Future>(future: F) -> F::Output {
    struct Unpark(Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut future = pin!(future);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "waited 30 s");
        thread::park_timeout(left);
    }
}

/// A scripted model: serves one chat completion per request, in order.
/// Returns its port, and how many requests it answered.
fn serve(replies: Vec<String>) -> (u16, JoinHandle<usize>) {
    serve_with(Some("bearer test-key"), replies)
}

/// The same, checking that each request's `authorization` header is
/// `auth`, in lower case, or that there is none.
fn serve_with(auth: Option<&'static str>, replies: Vec<String>) -> (u16, JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        for reply in &replies {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            match auth {
                Some(auth) => assert!(head.contains(&format!("authorization: {auth}")), "{head}"),
                None => assert!(!head.contains("authorization"), "{head}"),
            }
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let mut body = vec![0; len];
            stream.read_exact(&mut body).unwrap();
            let out = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            stream.write_all(out.as_bytes()).unwrap();
        }
        replies.len()
    });
    (port, server)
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

/// A source repo and a workspace, both canonical paths.
struct Dirs {
    _tmp: tempfile::TempDir,
    source: PathBuf,
    work: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"])
        .arg("commit.gpgsign=false")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A workspace, and a source with the default plugins.
fn dirs() -> Dirs {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let (source, work) = (base.join("source"), base.join("work"));
    fs::create_dir_all(source.join("plugins")).unwrap();
    fs::create_dir_all(&work).unwrap();
    let built = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../plugins/target/components"
    );
    for name in [
        "context-basic",
        "policy-base",
        "tool-fs",
        "tool-shell",
        "model-http",
    ] {
        let from = format!("{built}/{}.wasm", name.replace('-', "_"));
        fs::copy(&from, source.join(format!("plugins/{name}.wasm")))
            .expect("run plugins/build.sh first");
    }
    git(&source, &["init", "-q"]);
    Dirs {
        _tmp: tmp,
        source,
        work,
    }
}

/// Commits an `eft.toml` whose model is served on `port`, and loads it.
fn harness(d: &Dirs, port: u16) -> Harness {
    let key = r#"key = { secret = "model", header = "authorization", prefix = "Bearer " }"#;
    harness_with(d, port, key, Arc::new(Vault))
}

/// The same, with `key` as the model's key line, and `secrets`.
fn harness_with(d: &Dirs, port: u16, key: &str, secrets: Arc<dyn Secrets>) -> Harness {
    let manifest = format!(
        r#"ask_ms = {ASK_MS}
store = "../store"

[plugins]
messages = "context-basic"
policies = ["policy-base"]
tools = ["tool-fs", "tool-shell"]
models = ["model-http"]

[model]
adapter = "model-http"
name = "scripted"
url = "http://127.0.0.1:{port}/v1/chat/completions"
max_tokens = 256
context_tokens = 32000
{key}

[budget]
model_calls = 10
"#
    );
    fs::write(d.source.join("eft.toml"), manifest).unwrap();
    git(&d.source, &["add", "."]);
    git(&d.source, &["commit", "-q", "-m", "source"]);
    let h = Harness::load(&d.source, None, secrets).unwrap();
    assert_eq!(*h.version(), Commit(git(&d.source, &["rev-parse", "HEAD"])));
    h
}

fn fs_write(path: &Path, content: &str) -> (&'static str, Value) {
    let path = path.to_str().unwrap();
    (
        "fs",
        json!({"op": "write_file", "path": path, "content": content}),
    )
}

fn shell(work: &Path, command: &str) -> (&'static str, Value) {
    let cwd = work.to_str().unwrap();
    ("shell", json!({"command": command, "cwd": cwd}))
}

fn is_ask(e: &Event) -> bool {
    matches!(&e.body, Body::CallState(s) if s.state == CallState::Asking)
}

/// Reads `sub` until a turn ends, calling `on_ask` with each event that
/// asks. Returns what it read.
fn until_ended(sub: &mut Subscription, mut on_ask: impl FnMut(&Event)) -> Vec<Event> {
    let mut events = Vec::new();
    loop {
        match block_on(sub.next()) {
            Some(Ok(SubscriptionItem::Event(e))) => {
                if is_ask(&e) {
                    on_ask(&e);
                }
                let ended = matches!(e.body, Body::TurnEnded(_));
                events.push(e);
                if ended {
                    return events;
                }
            }
            Some(Ok(SubscriptionItem::Lagged { .. })) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// Reads `sub` until the first ask, and returns its call.
fn until_ask(sub: &mut Subscription) -> CallId {
    loop {
        match block_on(sub.next()) {
            Some(Ok(SubscriptionItem::Event(e))) if is_ask(&e) => return e.call.unwrap(),
            Some(Ok(SubscriptionItem::Event(e))) => assert!(!matches!(e.body, Body::TurnEnded(_))),
            other => panic!("unexpected {other:?}"),
        }
    }
}

/// Each call's final state, in order.
fn final_states(events: &[Event]) -> Vec<(CallId, CallState)> {
    events
        .iter()
        .filter_map(|e| match &e.body {
            Body::CallResult(r) => Some((e.call.clone()?, r.state)),
            Body::CallState(s) if s.state.is_final() => Some((e.call.clone()?, s.state)),
            _ => None,
        })
        .collect()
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

fn ended_with(reason: EndReason) -> ConversationState {
    ConversationState::Ended { reason }
}

/// Reads `watch` until it shows `state`. The state is logged just after the
/// turn's end, so a test that saw the end waits for it.
fn watch_until(watch: &mut harness::Watch, state: &ConversationState) {
    while block_on(watch.next()).unwrap().unwrap() != *state {}
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_conversation_runs_through_the_api_with_an_answered_and_an_expired_ask() {
    let d = dirs();
    let a = d.work.join("a.txt");
    let (port, server) = serve(vec![
        reply("", &[fs_write(&a, "hello")]),
        reply("", &[shell(&d.work, "touch never.txt")]),
        reply("done", &[]),
    ]);
    let h = harness(&d, port);

    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    assert_eq!(c.state().unwrap(), ConversationState::Idle);
    let mut sub = c.subscribe(1).unwrap();
    c.send("Write a.txt, then touch never.txt.").unwrap();
    let mut asked = Vec::new();
    let events = until_ended(&mut sub, |e| {
        let call = e.call.clone().unwrap();
        // The first ask is answered; the second waits until it expires.
        if asked.is_empty() {
            c.answer(&call, UserAnswer::Allow).unwrap();
        }
        asked.push(call);
    });
    assert_eq!(server.join().unwrap(), 3);

    let Body::ConversationStarted(started) = &events[0].body else {
        panic!("{:?}", events[0]);
    };
    assert_eq!(started.workspace, d.work.to_str().unwrap());
    let snapshot = started.snapshot.as_ref().unwrap();
    assert!(snapshot.commit.is_some(), "{snapshot:?}");
    let calls: Vec<_> = final_states(&events)
        .into_iter()
        .filter(|(call, _)| asked.contains(call))
        .collect();
    assert_eq!(
        calls,
        [
            (asked[0].clone(), CallState::Done),
            (asked[1].clone(), CallState::Refused)
        ]
    );
    assert_eq!(fs::read_to_string(&a).unwrap(), "hello");
    assert!(!d.work.join("never.txt").exists());
    assert_eq!(ended(&events), [EndReason::Completed]);
    watch_until(&mut c.watch().unwrap(), &ended_with(EndReason::Completed));
    assert_eq!(c.state().unwrap(), ended_with(EndReason::Completed));

    // Only a call that is asking takes an answer (V1).
    for call in &asked {
        assert!(matches!(
            c.answer(call, UserAnswer::Allow),
            Err(Error::NotAsking(_))
        ));
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_resumed_conversation_is_watched_without_the_lease_and_sending_takes_it() {
    let d = dirs();
    let a = d.work.join("a.txt");
    let (port, server) = serve(vec![
        reply("", &[fs_write(&a, "x")]),
        reply("first done", &[]),
        reply("second done", &[]),
    ]);
    let h = harness(&d, port);
    let running = h.start(ConversationSpec::new(&d.work)).unwrap();
    let mut sub = running.subscribe(1).unwrap();
    running.send("Write a.txt.").unwrap();
    let call = until_ask(&mut sub);

    // Another handle on it watches, and can't act while the first holds
    // the lease.
    let watcher = h.resume(running.id()).unwrap();
    let mut watch = watcher.watch().unwrap();
    // The ask is logged just before the state, so the watch may start at Running.
    watch_until(&mut watch, &ConversationState::AwaitingAnswer);
    assert!(matches!(watcher.send("me too"), Err(Error::Leased)));
    assert!(matches!(watcher.steer("this way"), Err(Error::Leased)));
    assert!(matches!(
        watcher.answer(&call, UserAnswer::Allow),
        Err(Error::Leased)
    ));

    // The watcher sees the turn go on and end.
    running.answer(&call, UserAnswer::Allow).unwrap();
    watch_until(&mut watch, &ended_with(EndReason::Completed));
    let events = until_ended(&mut sub, |e| panic!("asked {e:?}"));
    assert_eq!(ended(&events), [EndReason::Completed]);

    // Once the first handle is gone, sending takes the lease.
    drop(running);
    watcher.send("And now?").unwrap();
    let events = until_ended(&mut sub, |e| panic!("asked {e:?}"));
    assert_eq!(ended(&events), [EndReason::Completed]);
    watch_until(&mut watch, &ended_with(EndReason::Completed));
    assert_eq!(server.join().unwrap(), 3);

    let missing = ConversationId("conv_missing".into());
    assert!(matches!(h.resume(&missing), Err(Error::NotFound(_))));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn stop_cancels_an_asking_call_and_a_stop_while_idle_stops_nothing() {
    let d = dirs();
    let (port, server) = serve(vec![
        reply("", &[shell(&d.work, "true")]),
        reply("done", &[]),
    ]);
    let h = harness(&d, port);
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    let mut sub = c.subscribe(1).unwrap();
    c.send("Run true.").unwrap();
    let call = until_ask(&mut sub);
    c.stop().unwrap();
    let events = until_ended(&mut sub, |e| panic!("asked {e:?}"));
    assert_eq!(final_states(&events), [(call, CallState::Cancelled)]);
    assert_eq!(ended(&events), [EndReason::StoppedByYou]);
    watch_until(
        &mut c.watch().unwrap(),
        &ended_with(EndReason::StoppedByYou),
    );

    // A stop with no turn running is for none: the next turn runs.
    c.stop().unwrap();
    c.send("Again.").unwrap();
    let events = until_ended(&mut sub, |e| panic!("asked {e:?}"));
    assert_eq!(ended(&events), [EndReason::Completed]);
    assert_eq!(server.join().unwrap(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn dropping_a_conversation_ends_the_request_to_the_model() {
    let d = dirs();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (arrived, arrival) = std::sync::mpsc::channel();
    // It never answers, and reads until the connection ends.
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        assert!(stream.read(&mut [0; 1]).unwrap() > 0);
        arrived.send(()).unwrap();
        let wait = Some(Duration::from_secs(30));
        stream.set_read_timeout(wait).unwrap();
        stream.read_to_end(&mut Vec::new()).map(drop)
    });
    let h = harness(&d, port);
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    c.send("Take your time.").unwrap();
    arrival.recv_timeout(Duration::from_secs(30)).unwrap();
    let mut sub = c.subscribe(1).unwrap();
    drop(c);
    let events = until_ended(&mut sub, |e| panic!("asked {e:?}"));
    assert_eq!(ended(&events), [EndReason::StoppedByYou]);
    server.join().unwrap().unwrap();
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_read_inside_the_workspace_does_not_ask() {
    let d = dirs();
    let read = |path: &Path| ("fs", json!({"op": "read_file", "path": path}));
    let (a, env) = (d.work.join("a.txt"), d.work.join(".env"));
    for path in [&a, &env] {
        fs::write(path, "x").unwrap();
    }
    let (port, server) = serve(vec![reply("", &[read(&a), read(&env)]), reply("done", &[])]);
    let h = harness(&d, port);
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    let mut sub = c.subscribe(1).unwrap();
    c.send("Read both.").unwrap();
    let mut asked = Vec::new();
    let events = until_ended(&mut sub, |e| {
        let call = e.call.clone().unwrap();
        c.answer(&call, UserAnswer::Deny).unwrap();
        asked.push(call);
    });
    // Only `.env` asked, and the answer was no.
    let [env_call] = &asked[..] else {
        panic!("{asked:?}");
    };
    let states = final_states(&events);
    assert!(
        states.contains(&(env_call.clone(), CallState::Refused)),
        "{states:?}"
    );
    let done = |(call, state): &&(CallId, CallState)| *state == CallState::Done && call != env_call;
    // The two model calls and the read of `a.txt`.
    assert_eq!(states.iter().filter(done).count(), 3, "{states:?}");
    assert_eq!(server.join().unwrap(), 2);
}

/// What you allow answers the asks it covers, with the reason in the log,
/// and leaves the rest to you. It lasts across turns and resumes, and one
/// sent as the handle is dropped is not lost.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_you_allow_answers_its_asks_and_lasts() {
    let d = dirs();
    let (a, env, b) = (
        d.work.join("a.txt"),
        d.work.join(".env"),
        d.work.join("b.txt"),
    );
    let (port, server) = serve(vec![
        reply(
            "",
            &[
                fs_write(&a, "x"),
                fs_write(&env, "x"),
                shell(&d.work, "true"),
            ],
        ),
        reply("first", &[]),
        reply("", &[shell(&d.work, "touch b.txt")]),
        reply("second", &[]),
        reply("", &[fs_write(&env, "y")]),
        reply("third", &[]),
    ]);
    let h = harness(&d, port);
    let granted = |events: &[Event]| -> Vec<(Option<Decision>, Option<String>)> {
        events
            .iter()
            .filter_map(|e| match &e.body {
                Body::CallState(s) if s.state == CallState::Granted => {
                    Some((s.verdict, s.reason.clone()))
                }
                _ => None,
            })
            .collect()
    };

    // Edits: the write of a.txt runs; .env and the command ask, and are denied.
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    let id = c.id().clone();
    let mut sub = c.subscribe(1).unwrap();
    c.allow(Allow::Edits).unwrap();
    c.send("Write.").unwrap();
    let mut asked = 0;
    let events = until_ended(&mut sub, |e| {
        c.answer(e.call.as_ref().unwrap(), UserAnswer::Deny)
            .unwrap();
        asked += 1;
    });
    assert_eq!(asked, 2);
    assert_eq!(fs::read_to_string(&a).unwrap(), "x");
    assert!(!env.exists());
    let by_you = (Some(Decision::Ask), Some("you allow edits".to_string()));
    assert_eq!(granted(&events).iter().filter(|g| **g == by_you).count(), 1);

    // All, sent with no turn running, as the handle is dropped.
    c.allow(Allow::All).unwrap();
    drop(c);
    // It lasts: a command runs, then in another handle a write of .env.
    let mut events = events;
    for text in ["Run.", "Write .env."] {
        let c = h.resume(&id).unwrap();
        let mut sub = c.subscribe(events.last().unwrap().seq + 1).unwrap();
        c.send(text).unwrap();
        events.extend(until_ended(&mut sub, |e| panic!("asked {e:?}")));
    }
    assert!(b.exists());
    assert_eq!(fs::read_to_string(&env).unwrap(), "y");
    let allowed: Vec<Allow> = events
        .iter()
        .filter_map(|e| match &e.body {
            Body::InputAllow(a) => Some(a.allow),
            _ => None,
        })
        .collect();
    assert_eq!(allowed, [Allow::Edits, Allow::All]);
    let by_you = (Some(Decision::Ask), Some("you allow all".to_string()));
    assert_eq!(granted(&events).iter().filter(|g| **g == by_you).count(), 2);
    assert_eq!(ended(&events), [EndReason::Completed; 3]);
    assert_eq!(server.join().unwrap(), 6);
}

fn fs_list(path: &Path) -> (&'static str, Value) {
    ("fs", json!({"op": "list_dir", "path": path}))
}

fn fs_search(path: &Path, text: &str) -> (&'static str, Value) {
    (
        "fs",
        json!({"op": "search_text", "path": path, "text": text}),
    )
}

/// What each call of the `fs` tool that ran returned, in order.
fn fs_outputs(d: &Dirs, events: &[Event]) -> Vec<String> {
    let blobs = LocalBlobStore::new(d.source.parent().unwrap().join("store"));
    let by_fs = |call: &Option<CallId>| {
        events
            .iter()
            .any(|e| e.call == *call && matches!(&e.body, Body::CallDeclared(c) if c.tool == "fs"))
    };
    events
        .iter()
        .filter_map(|e| match &e.body {
            Body::CallResult(r) if r.state == CallState::Done && by_fs(&e.call) => {
                match blobs.get(&r.output.blob).unwrap() {
                    Content::Present(bytes) => Some(String::from_utf8(bytes).unwrap()),
                    _ => panic!("no output for {e:?}"),
                }
            }
            _ => None,
        })
        .collect()
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_listing_and_a_search_inside_the_workspace_do_not_ask() {
    let d = dirs();
    let outside = d.work.parent().unwrap().join("outside");
    fs::create_dir(d.work.join("src")).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(d.work.join("src/a.rs"), "one\nlet needle = 1;\n").unwrap();
    // A file that often holds secrets, and two links that lead out.
    fs::write(d.work.join(".env"), "KEY=needle\n").unwrap();
    fs::write(outside.join("far.txt"), "needle\n").unwrap();
    std::os::unix::fs::symlink(outside.join("far.txt"), d.work.join("far.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, d.work.join("out")).unwrap();
    let (port, server) = serve(vec![
        reply("", &[fs_list(&d.work), fs_search(&d.work, "needle")]),
        reply("done", &[]),
    ]);
    let h = harness(&d, port);
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    let mut sub = c.subscribe(1).unwrap();
    c.send("Look around.").unwrap();
    let events = until_ended(&mut sub, |e| panic!("asked {e:?}"));
    assert_eq!(ended(&events), [EndReason::Completed]);
    let work = d.work.to_str().unwrap();
    // Neither result has `.env` or what the links lead to.
    assert_eq!(
        fs_outputs(&d, &events),
        [
            format!(
                "{work}: 3 entries.\n\
                 Not shown: 1 entry with a name that often holds secrets.\n\
                 A name that ends with @ is a link, which fs does not follow.\n\
                 -----\n\
                 far.txt@\nout@\nsrc/\n"
            ),
            format!(
                "{work}: 1 match for \"needle\" in 1 file.\n\
                 Not searched: 1 entry with a name that often holds secrets.\n\
                 -----\n\
                 {work}/src/a.rs\n2: let needle = 1;\n"
            ),
        ]
    );
    assert_eq!(server.join().unwrap(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_directory_outside_the_workspace_asks() {
    let d = dirs();
    let outside = d.work.parent().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("far.txt"), "needle\n").unwrap();
    let (port, server) = serve(vec![
        reply("", &[fs_list(&outside), fs_search(&outside, "needle")]),
        reply("done", &[]),
    ]);
    let h = harness(&d, port);
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    let mut sub = c.subscribe(1).unwrap();
    c.send("Look outside.").unwrap();
    let mut asked = Vec::new();
    let events = until_ended(&mut sub, |e| {
        let call = e.call.clone().unwrap();
        // Yes to the listing, no to the search.
        let answer = match asked.len() {
            0 => UserAnswer::Allow,
            _ => UserAnswer::Deny,
        };
        c.answer(&call, answer).unwrap();
        asked.push(call);
    });
    let [list, search] = &asked[..] else {
        panic!("{asked:?}");
    };
    let states = final_states(&events);
    assert!(
        states.contains(&(list.clone(), CallState::Done)),
        "{states:?}"
    );
    assert!(
        states.contains(&(search.clone(), CallState::Refused)),
        "{states:?}"
    );
    assert_eq!(
        fs_outputs(&d, &events),
        [format!(
            "{}: 1 entry.\n-----\nfar.txt\n",
            outside.to_str().unwrap()
        )]
    );
    assert_eq!(server.join().unwrap(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_subscription_resumes_from_a_seq() {
    let d = dirs();
    let (port, server) = serve(vec![reply("one", &[]), reply("two", &[])]);
    let h = harness(&d, port);
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    let mut first = c.subscribe(1).unwrap();
    c.send("One.").unwrap();
    let before = until_ended(&mut first, |e| panic!("asked {e:?}"));

    // A reader that saw up to some seq goes on from the next one: the
    // stored events, then the live ones, with no gap.
    let k = before.len() / 2;
    let mut again = c.subscribe(before[k].seq + 1).unwrap();
    let stored = until_ended(&mut again, |e| panic!("asked {e:?}"));
    assert_eq!(stored, before[k + 1..]);
    c.send("Two.").unwrap();
    let live = until_ended(&mut again, |e| panic!("asked {e:?}"));
    let seqs: Vec<u64> = live.iter().map(|e| e.seq).collect();
    let next = stored.last().unwrap().seq + 1;
    assert_eq!(seqs, (next..next + live.len() as u64).collect::<Vec<_>>());
    assert_eq!(ended(&live), [EndReason::Completed]);
    assert_eq!(server.join().unwrap(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn stream_carries_a_commands_output_as_it_runs() {
    let d = dirs();
    let script = "echo one; echo err >&2; sleep 0.2; echo two";
    let (port, server) = serve(vec![
        reply("", &[shell(&d.work, script)]),
        reply("done", &[]),
    ]);
    let h = harness(&d, port);
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    let mut sub = c.subscribe(1).unwrap();
    c.send("Print.").unwrap();
    let call = until_ask(&mut sub);
    let stream = c.stream(&call);
    c.answer(&call, UserAnswer::Allow).unwrap();
    // The stream ends with the turn.
    let chunks: Vec<Chunk> = stream.iter().collect();
    let joined = |pipe| -> Vec<u8> {
        chunks
            .iter()
            .filter(|c| c.pipe == pipe)
            .flat_map(|c| c.bytes.clone())
            .collect()
    };
    assert_eq!(joined(Pipe::Stdout), b"one\ntwo\n");
    assert_eq!(joined(Pipe::Stderr), b"err\n");
    let events = until_ended(&mut sub, |e| panic!("asked {e:?}"));
    assert_eq!(final_states(&events)[0].1, CallState::Done);
    assert_eq!(server.join().unwrap(), 2);

    // With no turn running, a stream ends at once.
    assert_eq!(c.stream(&call).iter().count(), 0);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stream_asked_for_late_has_all_the_call_put_out() {
    let d = dirs();
    let says = |word: &str| reply("", &[shell(&d.work, &format!("echo {word}"))]);
    let (port, server) = serve(vec![
        says("one"),
        says("two"),
        says("three"),
        reply("done", &[]),
        reply("again", &[]),
    ]);
    let h = harness(&d, port);
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    let mut sub = c.subscribe(1).unwrap();
    c.send("Print.").unwrap();
    let one = until_ask(&mut sub);
    c.answer(&one, UserAnswer::Allow).unwrap();
    // The turn waits at the second command: the first is over, and nobody
    // asked for its stream.
    let two = until_ask(&mut sub);
    let first = c.stream(&one);
    c.answer(&two, UserAnswer::Allow).unwrap();
    let three = until_ask(&mut sub);
    c.answer(&three, UserAnswer::Allow).unwrap();
    until_ended(&mut sub, |e| panic!("asked {e:?}"));
    let all =
        |stream: Receiver<Chunk>| -> Vec<u8> { stream.iter().flat_map(|c| c.bytes).collect() };
    // Asked for while its turn ran: all of it, and it ends with the turn.
    assert_eq!(all(first), b"one\n");
    // Asked for after its turn: all of it, once.
    assert_eq!(all(c.stream(&two)), b"two\n");
    assert_eq!(all(c.stream(&two)), b"");
    // Never asked for: gone when the next message is sent.
    c.send("Again.").unwrap();
    until_ended(&mut sub, |e| panic!("asked {e:?}"));
    assert_eq!(all(c.stream(&three)), b"");
    assert_eq!(server.join().unwrap(), 5);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_model_without_a_key_gets_no_header_and_needs_no_secret() {
    struct NoSecrets;
    impl Secrets for NoSecrets {
        fn resolve(&self, name: &str) -> Option<Secret> {
            panic!("resolved `{name}`")
        }

        fn any_in(&self, _: &[u8]) -> bool {
            false
        }
    }
    let d = dirs();
    let (port, server) = serve_with(None, vec![reply("done", &[])]);
    let h = harness_with(&d, port, "", Arc::new(NoSecrets));
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    let mut sub = c.subscribe(1).unwrap();
    c.send("Hello.").unwrap();
    let events = until_ended(&mut sub, |e| panic!("asked {e:?}"));
    assert_eq!(ended(&events), [EndReason::Completed]);
    assert_eq!(server.join().unwrap(), 1);
}

/// Every file under `root`, recursively.
fn files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// Secrets set with `eft secret set`, in a `HOME` of the test's own: the
/// model's key reaches the model, a command that claims a secret gets it
/// and one that doesn't, doesn't. No value is in the log, in `eft log show
/// --inline-blobs`, or in what a command printed.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_secret_set_with_the_cli_is_used_and_never_shown() {
    let d = dirs();
    let home = d.work.parent().unwrap().join("home");
    fs::create_dir(&home).unwrap();
    let eft = |args: &[&str], input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_eft"))
            .env("HOME", &home)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned()
    };
    let values = ["s3cr3t-model-key", "s3cr3t-api-value"];
    let mut shown = vec![
        eft(&["secret", "set", "model"], &format!("{}\n", values[0])),
        eft(&["secret", "set", "api"], &format!("{}\n", values[1])),
        eft(&["secret", "list"], ""),
    ];
    assert_eq!(shown[2], "api\nmodel\n");
    let secrets = harness::FileSecrets::open(&home.join(".eft/secrets.toml")).unwrap();

    let cwd = d.work.to_str().unwrap();
    let with_secret =
        json!({"command": "echo \"one=$TOKEN\"", "cwd": cwd, "secrets": {"TOKEN": "api"}});
    let (port, server) = serve_with(
        Some("bearer s3cr3t-model-key"),
        vec![
            reply("", &[("shell", with_secret)]),
            reply("", &[shell(&d.work, "echo \"two=${TOKEN:-none}\"")]),
            reply("done", &[]),
        ],
    );
    let key = r#"key = { secret = "model", header = "authorization", prefix = "Bearer " }"#;
    let h = harness_with(&d, port, key, Arc::new(secrets));
    let c = h.start(ConversationSpec::new(&d.work)).unwrap();
    let mut sub = c.subscribe(1).unwrap();
    c.send("Echo the token, twice.").unwrap();
    let events = until_ended(&mut sub, |e| {
        c.answer(&e.call.clone().unwrap(), UserAnswer::Allow)
            .unwrap();
    });
    assert_eq!(ended(&events), [EndReason::Completed]);
    assert_eq!(server.join().unwrap(), 3);

    let store = d.work.parent().unwrap().join("store");
    let root = store.to_str().unwrap();
    let id = c.id().0.as_str();
    let log = eft(&["log", "show", id, "--store", root, "--inline-blobs"], "");
    assert!(log.contains("one=***") && log.contains("two=none"), "{log}");
    shown.push(log);
    shown.push(eft(
        &[
            "log",
            "show",
            id,
            "--store",
            root,
            "--inline-blobs",
            "--json",
        ],
        "",
    ));
    shown.push(eft(&["secret", "rm", "api"], ""));
    for text in &shown {
        for value in values {
            assert!(!text.contains(value), "{value} in {text}");
        }
    }
    let stored = files(&store);
    assert!(stored.len() > 3, "{stored:?}");
    for path in stored {
        let bytes = fs::read(&path).unwrap();
        for value in values {
            let found = bytes.windows(value.len()).any(|w| w == value.as_bytes());
            assert!(!found, "{value} in {}", path.display());
        }
    }
}

#[test]
fn a_git_source_loads_at_a_commit_by_any_name() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    fs::create_dir_all(&source).unwrap();
    let load = |v: Option<&str>| {
        let v = v.map(|v| Commit(v.into()));
        Harness::load(&source, v.as_ref(), Arc::new(Vault))
    };
    assert!(matches!(load(None), Err(Error::Source(_))));

    // The first commit has an `eft.toml` that is not one, the second none.
    fs::write(source.join("eft.toml"), "nonsense = 1\n").unwrap();
    git(&source, &["init", "-q"]);
    git(&source, &["add", "."]);
    git(&source, &["commit", "-q", "-m", "one"]);
    let first = git(&source, &["rev-parse", "HEAD"]);
    git(&source, &["branch", "old"]);
    git(&source, &["rm", "-q", "eft.toml"]);
    git(&source, &["commit", "-q", "-m", "two"]);
    // The first commit, by any name, gets as far as reading its eft.toml.
    for name in [&first[..], &first[..7], "old", "HEAD~1"] {
        let e = load(Some(name)).err().unwrap();
        assert!(matches!(e, Error::Manifest(_)), "{name}: {e}");
    }
    // `HEAD`, by any name, has none to read.
    for name in [None, Some("HEAD")] {
        let e = load(name).err().unwrap();
        assert!(
            matches!(&e, Error::Source(why) if why.contains("eft.toml")),
            "{e}"
        );
    }
    // What names no commit is refused, and never read as an option of git.
    for name in ["nope", "-h", "", "old:eft.toml"] {
        let e = load(Some(name)).err().unwrap().to_string();
        assert_eq!(e, format!("the source: `{name}` names no commit"));
    }
}

/// A plugin built again: it does the same and is another artifact. A
/// component may end with a custom section, here one named `v`.
fn rebuilt(component: &[u8]) -> Vec<u8> {
    [component, &[0, 3, 1, b'v', b'2']].concat()
}

/// Each plugin that wrote one of `events`, with its artifact.
fn artifacts(events: &[Event]) -> BTreeMap<String, Digest> {
    let by = |e: &Event| match &e.by {
        By::Plugin { plugin, artifact } => Some((plugin.clone(), artifact.clone())),
        By::Kernel => None,
    };
    events.iter().filter_map(by).collect()
}

/// The tools each model call of `events` offered the model.
fn offered(d: &Dirs, events: &[Event]) -> Vec<Vec<String>> {
    let blobs = LocalBlobStore::new(d.source.parent().unwrap().join("store"));
    let tools = |e: &Event| {
        let args = match &e.body {
            Body::CallProposed(p) if p.tool == "model" => &p.args,
            _ => return None,
        };
        let Content::Present(bytes) = blobs.get(&args.blob).unwrap() else {
            panic!("no request for {e:?}");
        };
        // The list of tools is JSON inside the request's JSON.
        let request: Value = serde_json::from_slice(&bytes).unwrap();
        let tools: Value = serde_json::from_str(request["tools"].as_str().unwrap()).unwrap();
        let name = |t: &Value| t["name"].as_str().unwrap().to_string();
        Some(tools.as_array().unwrap().iter().map(name).collect())
    };
    events.iter().filter_map(tools).collect()
}

/// Issue 25's "done when": two conversations on two commits replay on
/// exactly the plugins they ran with.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn two_conversations_on_two_commits_replay_on_the_plugins_they_ran_with() {
    let d = dirs();
    let file = d.work.join("a.txt");
    fs::write(&file, "x").unwrap();
    let read = ("fs", json!({"op": "read_file", "path": file}));
    // Four turns, each a read and an answer.
    let turn = [reply("", &[read]), reply("done", &[])];
    let (port, server) = serve([&turn[..], &turn[..], &turn[..], &turn[..]].concat());
    // The plugins that write events. The messages come from one more.
    let names = ["policy-base", "tool-fs", "model-http"];
    let plugin = |name: &str| d.source.join(format!("plugins/{name}.wasm"));
    let now = || -> BTreeMap<String, Digest> {
        let digest = |name: &&str| {
            let bytes = fs::read(plugin(name)).unwrap();
            (name.to_string(), event_log::line_digest(&bytes))
        };
        names.iter().map(digest).collect()
    };
    // One turn, of a new conversation or after `events` of an old one:
    // its id and the turn's events.
    let run = |h: &Harness, old: Option<(&ConversationId, &[Event])>| {
        let (c, from) = match old {
            Some((id, events)) => (h.resume(id).unwrap(), events.last().unwrap().seq + 1),
            None => (h.start(ConversationSpec::new(&d.work)).unwrap(), 1),
        };
        let mut sub = c.subscribe(from).unwrap();
        c.send("Read a.txt.").unwrap();
        let events = until_ended(&mut sub, |e| panic!("asked: {e:?}"));
        watch_until(&mut c.watch().unwrap(), &ended_with(EndReason::Completed));
        (c.id().clone(), events)
    };
    let commit_of = |events: &[Event]| match &events.last().unwrap().body {
        Body::TurnEnded(t) => t.commit.clone(),
        other => panic!("{other:?}"),
    };

    // The first conversation, on the first commit.
    let one = harness(&d, port);
    let built_one = now();
    let (first, events_one) = run(&one, None);
    assert_eq!(artifacts(&events_one), built_one);
    assert_eq!(offered(&d, &events_one), [["fs", "shell"], ["fs", "shell"]]);

    // The second commit: each plugin built again, and no shell. The second
    // conversation runs on it.
    for name in names.into_iter().chain(["context-basic"]) {
        let bytes = fs::read(plugin(name)).unwrap();
        fs::write(plugin(name), rebuilt(&bytes)).unwrap();
    }
    let manifest = fs::read_to_string(d.source.join("eft.toml")).unwrap();
    let fewer = manifest.replace(r#"["tool-fs", "tool-shell"]"#, r#"["tool-fs"]"#);
    assert_ne!(manifest, fewer);
    fs::write(d.source.join("eft.toml"), fewer).unwrap();
    git(&d.source, &["commit", "-q", "-a", "-m", "built again"]);
    let two = Harness::load(&d.source, None, Arc::new(Vault)).unwrap();
    let built_two = now();
    let (second, events_two) = run(&two, None);
    assert_eq!(artifacts(&events_two), built_two);
    assert_eq!(offered(&d, &events_two), [["fs"], ["fs"]]);
    for name in names {
        assert_ne!(built_one[name], built_two[name], "{name}");
    }
    assert_ne!(one.version(), two.version());
    drop((one, two));

    // Each log names the commit its turn ran, and a turn more on that
    // commit runs on the same plugins. `HEAD` is the second commit, and
    // the files in the source are of neither.
    for name in names {
        fs::write(plugin(name), "not committed").unwrap();
    }
    for (id, events) in [(&first, &events_one), (&second, &events_two)] {
        let commit = commit_of(events);
        let h = Harness::load(&d.source, Some(&commit), Arc::new(Vault)).unwrap();
        assert_eq!(*h.version(), commit);
        let (_, again) = run(&h, Some((id, events)));
        assert_eq!(artifacts(&again), artifacts(events));
        assert_eq!(offered(&d, &again), offered(&d, events));
        assert_eq!(commit_of(&again), commit);
    }
    assert_eq!(server.join().unwrap(), 8);
}

/// Copies the directory `from` to `to`.
fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &to);
        } else {
            fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// What the policy `name` voted on each call of `events`, with its reason
/// and its artifact.
fn voted(events: &[Event], name: &str) -> Vec<(Vote, String, Digest)> {
    let vote = |e: &Event| match (&e.by, &e.body) {
        (By::Plugin { plugin, artifact }, Body::CallVote(v)) if plugin == name => {
            Some((v.vote, v.reason.clone().unwrap(), artifact.clone()))
        }
        _ => None,
    };
    events.iter().filter_map(vote).collect()
}

/// The same for a plugin that is a crate in the source, with no built
/// file: each commit's crate is built, and a conversation goes on with the
/// build of its commit.
#[test]
#[ignore = "needs the components from plugins/build.sh, and builds a crate twice"]
fn a_crate_in_the_source_is_a_plugin_and_each_commit_has_its_build() {
    let d = dirs();
    let file = d.work.join("a.txt");
    fs::write(&file, "x").unwrap();
    let read = ("fs", json!({"op": "read_file", "path": file}));
    // Four turns, each a read that is refused and an answer.
    let turn = [reply("", &[read]), reply("done", &[])];
    let (port, server) = serve([&turn[..], &turn[..], &turn[..], &turn[..]].concat());
    let run = |h: &Harness, old: Option<(&ConversationId, &[Event])>| {
        let (c, from) = match old {
            Some((id, events)) => (h.resume(id).unwrap(), events.last().unwrap().seq + 1),
            None => (h.start(ConversationSpec::new(&d.work)).unwrap(), 1),
        };
        let mut sub = c.subscribe(from).unwrap();
        c.send("Read a.txt.").unwrap();
        let events = until_ended(&mut sub, |e| panic!("asked: {e:?}"));
        watch_until(&mut c.watch().unwrap(), &ended_with(EndReason::Completed));
        (c.id().clone(), events)
    };
    let commit_of = |events: &[Event]| match &events.last().unwrap().body {
        Body::TurnEnded(t) => t.commit.clone(),
        other => panic!("{other:?}"),
    };

    // The source as `eft init` makes it, with the interfaces and the
    // compiler's version, and a policy that is a crate. The default policy
    // allows the read, and the crate denies every call.
    drop(harness(&d, port));
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    copy(&repo.join("wit"), &d.source.join("wit"));
    let pin = "rust-toolchain.toml";
    fs::copy(repo.join(pin), d.source.join(pin)).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/deny-all");
    copy(&fixture, &d.source.join("plugins/deny-all"));
    let manifest = fs::read_to_string(d.source.join("eft.toml")).unwrap();
    let both = manifest.replace(r#"["policy-base"]"#, r#"["policy-base", "deny-all"]"#);
    assert_ne!(manifest, both);
    fs::write(d.source.join("eft.toml"), both).unwrap();
    git(&d.source, &["add", "."]);
    git(&d.source, &["commit", "-q", "-m", "A policy of mine"]);
    let one = Harness::load(&d.source, None, Arc::new(Vault)).unwrap();
    let (first, events_one) = run(&one, None);
    let [(Vote::Deny, said_one, built_one)] = &voted(&events_one, "deny-all")[..] else {
        panic!("{events_one:?}");
    };
    assert_eq!(said_one, "deny-all denies every call");
    let refused = |events: &[Event]| {
        let states = final_states(events);
        states.iter().any(|(_, state)| *state == CallState::Refused)
    };
    assert!(refused(&events_one));

    // What is built holds no path of this machine: `serde_json`, which
    // the crate depends on, is named by where cargo keeps it.
    let kept = d.source.parent().unwrap().join("store/artifacts");
    // Each file that is kept: its hash, its bytes and when it was written.
    let built = |kept: &Path| -> Vec<(Digest, Vec<u8>, SystemTime)> {
        let file = |f: std::io::Result<fs::DirEntry>| {
            let f = f.unwrap();
            let bytes = fs::read(f.path()).unwrap();
            let written = f.metadata().unwrap().modified().unwrap();
            (event_log::line_digest(&bytes), bytes, written)
        };
        fs::read_dir(kept).unwrap().map(file).collect()
    };
    let [(digest, component, _)] = &built(&kept)[..] else {
        panic!("{:?}", fs::read_dir(&kept).unwrap().collect::<Vec<_>>());
    };
    assert_eq!(digest, built_one);
    let holds = |text: &str| component.windows(text.len()).any(|w| w == text.as_bytes());
    let home = std::env::var("HOME").unwrap();
    let cargo_home = std::env::var("CARGO_HOME").unwrap_or(format!("{home}/.cargo"));
    assert!(holds("/cargo/registry/src/") && !holds(&cargo_home));

    // The second commit: the crate says it in other words.
    let lib = d.source.join("plugins/deny-all/src/lib.rs");
    let code = fs::read_to_string(&lib).unwrap();
    let other = code.replace("every call", "each call");
    assert_ne!(code, other);
    fs::write(&lib, other).unwrap();
    git(&d.source, &["commit", "-q", "-a", "-m", "Other words"]);
    let two = Harness::load(&d.source, None, Arc::new(Vault)).unwrap();
    let (second, events_two) = run(&two, None);
    let [(Vote::Deny, said_two, built_two)] = &voted(&events_two, "deny-all")[..] else {
        panic!("{events_two:?}");
    };
    assert_eq!(said_two, "deny-all denies each call");
    assert_ne!(built_one, built_two);
    assert!(refused(&events_two));
    drop((one, two));

    // Each conversation goes on with the build of its commit, which is not
    // built again. `HEAD` is the second commit, and the crate's files in
    // the source are of neither.
    fs::write(&lib, "not committed").unwrap();
    let before = built(&kept);
    assert_eq!(before.len(), 2);
    for (id, events) in [(&first, &events_one), (&second, &events_two)] {
        let commit = commit_of(events);
        let h = Harness::load(&d.source, Some(&commit), Arc::new(Vault)).unwrap();
        let (_, again) = run(&h, Some((id, events)));
        assert_eq!(voted(&again, "deny-all"), voted(events, "deny-all"));
        assert_eq!(commit_of(&again), commit);
    }
    assert_eq!(built(&kept), before);
    assert_eq!(server.join().unwrap(), 8);
}

/// Issue 94's "done when": the policies of a version vote again on the
/// calls in a log, each on the log as it was at the call, and the new
/// verdicts are scored against what you answered.
#[test]
#[ignore = "needs the components from plugins/build.sh, and builds a crate"]
fn a_version_decides_the_calls_in_a_log_again_and_is_scored_by_your_answers() {
    use kernel::{Effect, Said};
    use types::Decision::{Allow, Ask, Deny};

    let d = dirs();
    let file = d.work.join("a.txt");
    fs::write(&file, "x").unwrap();
    let read = ("fs", json!({"op": "read_file", "path": file}));
    let (rm, ls) = (shell(&d.work, "rm -rf build"), shell(&d.work, "ls"));
    let fails = shell(&d.work, "true");
    // Two turns, one call in each step. You are asked about every command:
    // you deny `rm` twice and allow it once.
    let first = [&rm, &ls, &rm, &rm, &read, &fails];
    let answers = [false, true, true, false, true];
    let second = [&rm, &ls, &fails];
    let steps = |calls: &[&(&'static str, Value)]| {
        let step = |call: &&(&'static str, Value)| reply("", &[(**call).clone()]);
        let mut replies: Vec<String> = calls.iter().map(step).collect();
        replies.push(reply("done", &[]));
        replies
    };
    let (port, server) = serve([steps(&first), steps(&second)].concat());
    // One turn, in which each ask gets the next of `answers`.
    let run = |h: &Harness, old: Option<(&ConversationId, u64)>, answers: &[bool]| {
        let (c, from) = match old {
            Some((id, head)) => (h.resume(id).unwrap(), head + 1),
            None => (h.start(ConversationSpec::new(&d.work)).unwrap(), 1),
        };
        let mut sub = c.subscribe(from).unwrap();
        c.send("Clean up.").unwrap();
        let mut answers = answers.iter();
        let events = until_ended(&mut sub, |e| {
            let answer = match answers.next().expect("an ask too many") {
                true => UserAnswer::Allow,
                false => UserAnswer::Deny,
            };
            c.answer(e.call.as_ref().unwrap(), answer).unwrap();
        });
        assert!(answers.next().is_none(), "an ask too few");
        watch_until(&mut c.watch().unwrap(), &ended_with(EndReason::Completed));
        (c.id().clone(), events.last().unwrap().seq)
    };

    // The first turn runs on the default policy alone.
    let one = harness(&d, port);
    let (id, head) = run(&one, None, &answers);

    // The second commit has one more policy, a crate: it denies `rm`. The
    // second turn runs on both: `rm` is refused with no ask, and so is
    // `true`, on which this policy fails.
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    copy(&repo.join("wit"), &d.source.join("wit"));
    let pin = "rust-toolchain.toml";
    fs::copy(repo.join(pin), d.source.join(pin)).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/no-rm");
    copy(&fixture, &d.source.join("plugins/no-rm"));
    let manifest = fs::read_to_string(d.source.join("eft.toml")).unwrap();
    let both = manifest.replace(r#"["policy-base"]"#, r#"["policy-base", "no-rm"]"#);
    assert_ne!(manifest, both);
    fs::write(d.source.join("eft.toml"), both).unwrap();
    git(&d.source, &["add", "."]);
    git(&d.source, &["commit", "-q", "-m", "No rm"]);
    let two = Harness::load(&d.source, None, Arc::new(Vault)).unwrap();
    let (_, head) = run(&two, Some((&id, head)), &[true]);
    assert_eq!(server.join().unwrap(), 11);

    // What `no-rm` said of a call, in a replay.
    let no_rm = |c: &train::Replayed| {
        let named = |(by, _): &&(By, types::CallVote)| matches!(by, By::Plugin { plugin, .. } if plugin == "no-rm");
        c.votes.iter().find(named).map(|(_, vote)| vote.clone())
    };
    // It reads the log up to the event that began the call, and no further.
    let read_to = |c: &train::Replayed| {
        let at = c.decided.at;
        Some(format!(
            "no rm: the log is read to {at}, and 0 events after it"
        ))
    };

    // The policies of the commit that each turn ran give every vote that
    // the log has, with its reason and the plugin that cast it. One of the
    // second turn's is a vote that failed.
    for (h, calls) in [(&one, 6), (&two, 3)] {
        let r = h.replay(&id).unwrap();
        let ran = |c: &&train::Replayed| c.decided.commit.as_ref() == Some(h.version());
        let ran: Vec<_> = r.calls.iter().filter(ran).collect();
        assert_eq!(ran.len(), calls);
        for c in ran {
            assert_eq!(c.votes, c.decided.votes, "{:?}", c.decided.call);
            assert_eq!(Some(c.verdict), c.decided.verdict);
        }
    }

    // The second version on the whole log. What you denied is refused, and
    // nothing else of what asked you but the `rm` that you allowed, a
    // regression, and `true`: the policy fails on it, which counts as deny.
    let r = two.replay(&id).unwrap();
    let said: Vec<_> = r.calls.iter().map(|c| c.decided.said).collect();
    let (yes, no) = (Some(Said::Allow), Some(Said::Deny));
    assert_eq!(said, [no, yes, yes, no, None, yes, None, yes, None]);
    let verdicts: Vec<_> = r.calls.iter().map(|c| c.verdict).collect();
    let want = [Deny, Ask, Deny, Deny, Allow, Deny, Deny, Ask, Deny];
    assert_eq!(verdicts, want);
    let effects: Vec<_> = r.calls.iter().map(|c| c.effect()).collect();
    let (gain, same, worse) = (
        Some(Effect::Gain),
        Some(Effect::Same),
        Some(Effect::Regression),
    );
    let want = [gain, same, worse, gain, None, worse, None, same, None];
    assert_eq!(effects, want);
    assert_eq!((r.count(Effect::Gain), r.count(Effect::Regression)), (2, 2));
    // It fails in the replay as it failed in the log.
    let failed = no_rm(&r.calls[5]).unwrap();
    assert_eq!(failed.vote, Vote::Failed, "{failed:?}");
    assert_eq!(r.calls[8].decided.votes[1].1, failed);
    // Each vote read the log as it was at its call, turns ago.
    for c in [0, 2, 3, 6].map(|i| &r.calls[i]) {
        assert!(c.decided.at < head);
        assert_eq!(no_rm(c).unwrap().reason, read_to(c));
    }
    // In the log too, where `no-rm` voted after the default policy.
    let (by, logged) = &r.calls[6].decided.votes[1];
    assert!(matches!(by, By::Plugin { plugin, .. } if plugin == "no-rm"));
    assert_eq!(logged.reason, read_to(&r.calls[6]));
    let checks = |passed: [bool; 3]| {
        let names = [
            "denied_not_allowed",
            "denied_refused",
            "allowed_not_refused",
        ];
        names
            .map(String::from)
            .into_iter()
            .zip(passed)
            .collect::<Vec<_>>()
    };
    let outcome = r.outcome();
    assert_eq!(outcome.checks, checks([true, true, false]));
    // Eleven replies of the model, each of 10 tokens in and 5 out.
    assert_eq!(outcome.tokens, 165);

    // The first version on the whole log: it asks where it asked, and
    // would ask about the `rm` that the second one refused.
    let r = one.replay(&id).unwrap();
    let verdicts: Vec<_> = r.calls.iter().map(|c| c.verdict).collect();
    assert_eq!(verdicts, [Ask, Ask, Ask, Ask, Allow, Ask, Ask, Ask, Ask]);
    assert_eq!((r.count(Effect::Gain), r.count(Effect::Regression)), (0, 0));
    assert_eq!(r.outcome().checks, checks([true, false, true]));
    assert!(r.calls.iter().all(|c| no_rm(c).is_none()));

    let none = one.replay(&ConversationId("none".into()));
    assert!(matches!(none, Err(Error::NotFound(_))));
    // A call whose arguments are no longer kept can't be decided again.
    let first = &r.calls[0].decided;
    let blobs = LocalBlobStore::new(d.source.parent().unwrap().join("store"));
    fs::remove_file(blobs.path(&first.args.blob).unwrap()).unwrap();
    let gone = one.replay(&id).err().unwrap();
    assert!(matches!(&gone, Error::ArgsGone(call) if *call == first.call));
    assert!(
        gone.to_string().contains("its arguments are gone"),
        "{gone}"
    );
}

#[test]
fn git_variables_do_not_change_the_source() {
    const SOURCE: &str = "EFT_TEST_SOURCE";
    // The test runs itself again with `GIT_DIR` set, as in a git hook.
    if let Some(source) = std::env::var_os(SOURCE) {
        let e = Harness::load(Path::new(&source), None, Arc::new(Vault));
        let e = e.err().unwrap();
        assert!(matches!(e, Error::Manifest(_)), "{e}");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("eft.toml"), "nonsense = 1\n").unwrap();
    git(tmp.path(), &["init", "-q"]);
    git(tmp.path(), &["add", "."]);
    git(tmp.path(), &["commit", "-q", "-m", "one"]);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "git_variables_do_not_change_the_source"])
        .env(SOURCE, tmp.path())
        .env("GIT_DIR", tmp.path().join("missing"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// Commits an `eft.toml` with this `[plugins]` table, and loads it.
fn load_plugins(d: &Dirs, plugins: &str) -> Result<Harness, Error> {
    let manifest = format!(
        "store = \"../store\"\n\n[plugins]\n{plugins}\n\n[model]\nadapter = \"model-http\"\nname = \"m\"\n\
         max_tokens = 1\ncontext_tokens = 1000\n\n[budget]\nmodel_calls = 1\n"
    );
    fs::write(d.source.join("eft.toml"), manifest).unwrap();
    git(&d.source, &["add", "."]);
    git(&d.source, &["commit", "-q", "-m", "source"]);
    Harness::load(&d.source, None, Arc::new(Vault))
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_source_from_before_eft_built_messages_says_what_to_do() {
    let d = dirs();
    let models = "models = [\"model-http\"]";
    // The `eft.toml` of an older `eft init`.
    let old = format!("context = [\"context-basic\"]\n{models}");
    let e = load_plugins(&d, &old).err().unwrap();
    assert!(matches!(e, Error::Manifest(_)), "{e}");
    let e = e.to_string();
    for what in [
        "add `messages = \"context-basic\"`",
        "take \"context-basic\" out of `context`",
        "plugins/model-http.wasm",
        "eft init",
    ] {
        assert!(e.contains(what), "{what}: {e}");
    }
    // The builder named as a context plugin, and a plugin of another kind
    // as the builder.
    let both = format!("messages = \"context-basic\"\ncontext = [\"context-basic\"]\n{models}");
    let e = load_plugins(&d, &both).err().unwrap().to_string();
    assert!(
        e.contains("name it in plugins.messages, not plugins.context"),
        "{e}"
    );
    let other = format!("messages = \"policy-base\"\n{models}");
    let e = load_plugins(&d, &other).err().unwrap().to_string();
    assert!(
        e.contains("put this eft's plugins/policy-base/ in the source in its place"),
        "{e}"
    );
    let new = format!("messages = \"context-basic\"\n{models}");
    load_plugins(&d, &new).unwrap();
}

#[test]
fn handles_can_be_shared_between_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<Harness>();
    shared::<harness::Conversation>();
}
