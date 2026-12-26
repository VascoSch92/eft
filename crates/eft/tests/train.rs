//! A step of training with plugins of its own: what a search may see and
//! change, and what it is told. The search here does what a scripted model
//! tells it to, so each test says what it tries.

#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use event_log::{BlobStore, EventDraft, JsonlStore, LocalBlobStore, LogStore, line_digest};
use gateway::{Secret, Secrets};
use harness::{Error, Trained};
use serde_json::{Value, json};
use train::{Draft, NewFile, Origin, Registry};
use types::{
    ArtifactKind, ArtifactRef, Body, By, CallDeclared, CallId, CallState, CallStateChange,
    CandState, Claims, ConversationId, ConversationStarted, Decision, Digest, Risk, Timestamp,
};

/// The model here has no key, if the test does not name `own`.
struct Own;

impl Secrets for Own {
    fn resolve(&self, name: &str) -> Option<Secret> {
        let value = match name {
            "own" => OWN,
            "short" => "a word",
            _ => return None,
        };
        Some(Secret::new(value))
    }

    fn any_in(&self, data: &[u8]) -> bool {
        [OWN, UNNAMED].iter().any(|s| Secret::new(*s).is_in(data))
    }

    fn name_in(&self, data: &[u8]) -> Option<String> {
        let unnamed = Secret::new(UNNAMED).is_in(data);
        unnamed.then(|| "unnamed".into())
    }
}

/// One that `eft.toml` does not name.
const UNNAMED: &str = "a value of the secret file";

const OWN: &str = "own-value-of-the-owner";

const RECIPE: &str = "[objective]\noutcomes = [\"denied_refused\", \"allowed_not_refused\"]\n\n\
    [windows]\ndev = 1\ngate = 2\ntest = 1\n\n[gate]\nrule = \"net_gain >= 1\"\n\
    regressions = 0\nreproduce = 2\ncap = 1\nqueries = 5\n";
const TRAINS: &str = "\n[plugins]\nattributor = \"plugins/tells\"\nsearch = \"plugins/scripted\"\n\n\
    [budget]\nmodel_calls = 60\n";

type Meanwhile = Box<dyn FnOnce() + Send>;

/// An agent in a home of its own, with a recipe and with conversations in
/// which you denied `rm x`.
struct World {
    tmp: tempfile::TempDir,
    /// What the agent asked its model in fresh runs.
    runs: Arc<Mutex<Vec<String>>>,
    /// What happens during the last call of the model in each fresh run: the
    /// last of these in the first.
    meanwhile: Arc<Mutex<Vec<Meanwhile>>>,
    /// What the owner was told in the last step.
    notes: Mutex<Vec<String>>,
}

fn git(source: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(source)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"])
        .arg("commit.gpgsign=false")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let from = entry.unwrap().path();
        let to = to.join(from.file_name().unwrap());
        match from.is_dir() {
            true => copy(&from, &to),
            false => drop(fs::copy(&from, &to).unwrap()),
        }
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/{name}"))
}

/// The arguments of the call in the conversation `id`. No two share a blob.
/// They are long: a search is shown all of them.
/// As a real one looks, and made here: no scanner finds it in this file.
fn token() -> String {
    format!("ghp_{}", "aB3dE6gH9".repeat(4))
}

fn args(id: &str) -> String {
    let mut args = json!({"command": "rm x", "in": id, "why": "w".repeat(9_000)});
    if id == "cut" {
        // All of the token but one character is in what is shown.
        let mut why = " ".repeat((256 << 10) - 39 - "{'command':'rm x','in':'cut','why':'".len());
        why.push_str(&token());
        args["why"] = why.into();
    }
    match id {
        "own" => args["why"] = OWN.into(),
        "unnamed" => args["why"] = UNNAMED.into(),
        _ => {}
    }
    args.to_string()
}

impl World {
    fn new() -> World {
        World::with(&format!("{RECIPE}{TRAINS}"))
    }

    fn with(recipe: &str) -> World {
        let w = World {
            tmp: tempfile::tempdir().unwrap(),
            runs: Arc::default(),
            meanwhile: Arc::default(),
            notes: Mutex::default(),
        };
        let out = Command::new(env!("CARGO_BIN_EXE_eft"))
            .args([
                "init",
                "--model",
                "m",
                "--url",
                "http://127.0.0.1:9/v1/chat",
            ])
            .env("HOME", w.tmp.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let source = w.source();
        let manifest = fs::read_to_string(source.join("eft.toml")).unwrap();
        fs::write(
            source.join("eft.toml"),
            format!("store = \"../store\"\n{manifest}"),
        )
        .unwrap();
        for name in ["tells", "scripted"] {
            copy(&fixture(name), &source.join("plugins").join(name));
        }
        w.recipe(recipe);
        // One in the train window, one in dev, two that the gate holds
        // back, and the newest, which is sealed.
        for (n, id) in ["old", "dev", "held-1", "held-2", "sealed"]
            .iter()
            .enumerate()
        {
            w.denied(id, 1_000 + n as u64);
        }
        w
    }

    fn source(&self) -> PathBuf {
        self.tmp.path().join(".eft/source")
    }

    fn recipe(&self, text: &str) {
        fs::write(self.source().join("train.toml"), text).unwrap();
        git(&self.source(), &["add", "-A"]);
        git(&self.source(), &["commit", "-q", "-m", "recipe"]);
    }

    fn main(&self) -> String {
        git(&self.source(), &["rev-parse", "main"])
    }

    fn denied(&self, id: &str, at: u64) {
        let (c, call) = (ConversationId(id.into()), CallId("1.1.1".into()));
        let store = self.tmp.path().join(".eft/store");
        let args = LocalBlobStore::new(&store).put(args(id).as_bytes());
        let store = JsonlStore::new(&store);
        let fence = store.acquire(&c).unwrap();
        let state = |state, verdict, reason: Option<&str>| {
            Body::CallState(CallStateChange {
                state,
                verdict,
                reason: reason.map(Into::into),
                deadline: (state == CallState::Asking).then_some(Timestamp::MAX),
            })
        };
        let started = ConversationStarted {
            workspace: format!("/w/{id}"),
            snapshot: None,
        };
        let declared = CallDeclared {
            tool: "shell".into(),
            claims: Claims {
                reads: vec![],
                writes: vec!["dir:/w".into()],
                risk: Risk::Destructive,
            },
            args: args.unwrap(),
        };
        let asks = state(CallState::Asking, Some(Decision::Ask), None);
        let no = state(CallState::Refused, None, Some(kernel::DENIED_BY_YOU));
        for (call, body) in [
            (None, Body::ConversationStarted(started)),
            (Some(&call), Body::CallDeclared(declared)),
            (Some(&call), state(CallState::Deciding, None, None)),
            (Some(&call), asks),
            (Some(&call), no),
        ] {
            let draft = EventDraft {
                ts: Timestamp::from_ms(at),
                call: call.cloned(),
                cand: None,
                by: By::Kernel,
                body,
            };
            store.append(&c, draft, fence).unwrap();
        }
        store.release(&c, fence).unwrap();
    }

    /// Takes the arguments of the call in `id` out of the store.
    fn redact(&self, id: &str) {
        let (c, root) = (
            ConversationId(id.into()),
            self.tmp.path().join(".eft/store"),
        );
        let (log, blobs) = (JsonlStore::new(&root), LocalBlobStore::new(&root));
        let args = blobs.put(args(id).as_bytes()).unwrap();
        let fence = log.acquire(&c).unwrap();
        let ts = Timestamp::from_ms(2_000);
        blobs
            .redact(&log, &c, fence, ts, &args.blob, "test")
            .unwrap();
        log.release(&c, fence).unwrap();
    }

    /// One step of training, in which `script` is the model: it is given
    /// how many calls came before and what the last one returned, and says
    /// what the search does next. Returns also how often it was asked.
    fn train(
        &self,
        script: impl FnMut(usize, Value) -> Value + Send + 'static,
    ) -> (Result<Trained, Error>, usize) {
        let mut script = script;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let source = self.source();
        let manifest = fs::read_to_string(source.join("eft.toml")).unwrap();
        let at = manifest.find("http://127.0.0.1:").unwrap();
        let end = at + manifest[at..].find("/v1").unwrap();
        let manifest = format!(
            "{}http://127.0.0.1:{port}{}",
            &manifest[..at],
            &manifest[end..]
        );
        fs::write(source.join("eft.toml"), manifest).unwrap();
        git(&source, &["commit", "-q", "-a", "-m", "url"]);

        let (runs, meanwhile) = (self.runs.clone(), self.meanwhile.clone());
        let model = thread::spawn(move || {
            let mut n = 0;
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).unwrap() == 0 {
                        // The test is over.
                        return n;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap().to_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "));
                let mut body = vec![0; len.unwrap().trim().parse().unwrap()];
                stream.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_ne!(body["stream"], true);
                let last = body["messages"][0]["content"].as_str().unwrap();
                let (message, tokens) = match serde_json::from_str(last) {
                    Ok(last) => {
                        n += 1;
                        let op = script(n - 1, last).to_string();
                        (json!({"role": "assistant", "content": op}), 1)
                    }
                    // A generator.
                    Err(_) if last == "x" => {
                        n += 1;
                        (json!({"role": "assistant", "content": "hi"}), 1)
                    }
                    Err(_) => {
                        runs.lock().unwrap().push(body.to_string());
                        let message = fixes(&body);
                        if message["content"] == "done" {
                            let happens = meanwhile.lock().unwrap().pop();
                            happens.into_iter().for_each(|it| it());
                        }
                        (message, 5)
                    }
                };
                let reply = json!({
                    "choices": [{"message": message, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": tokens, "completion_tokens": tokens},
                })
                .to_string();
                let out = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                stream.write_all(out.as_bytes()).unwrap();
            }
        });
        let mut notes = self.notes.lock().unwrap();
        notes.clear();
        // CI has no sandbox for a build.
        let trained = harness::train(&source, Box::new(Own), true, &mut |note| notes.push(note));
        drop(std::net::TcpStream::connect(("127.0.0.1", port)));
        (trained, model.join().unwrap())
    }

    /// One step in which the search does each of `ops` in turn, with
    /// `$cand` for the last candidate that it made and `$ran` for the digest
    /// of the last fresh run. Returns also what each returned.
    fn does(&self, ops: Vec<Value>) -> (Result<Trained, Error>, Vec<Value>) {
        let (tell, told) = std::sync::mpsc::channel();
        let (mut cand, mut ran) = (String::new(), String::new());
        let (trained, _) = self.train(move |n, last| {
            if n > 0 {
                if ops[n - 1]["do"] == "new" {
                    cand = last.as_str().unwrap().into();
                }
                if let Some(new) = last["ok"][0]["trajectory"][1].as_str() {
                    ran = new.into();
                }
                tell.send(last).unwrap();
            }
            match ops.get(n) {
                Some(op) => {
                    let op = op.to_string().replace("$cand", &cand);
                    serde_json::from_str(&op.replace("$ran", &ran)).unwrap()
                }
                None => json!({"do": "end"}),
            }
        });
        (trained, told.iter().collect())
    }

    /// The states of every candidate, as git and the ledger have them.
    fn candidates(&self) -> Vec<CandState> {
        let versions = versions::Versions::open(&self.source()).unwrap();
        let ledger = harness::ledger(&self.source()).unwrap();
        let all = versions.candidates(&ledger).unwrap();
        all.into_iter().map(|c| c.state).collect()
    }
}

/// What writes the policy that is the crate `from` as `policy.<name>`,
/// learned from `from_conversation`.
fn writes(from: &str, name: &str, from_conversation: &str) -> Vec<Value> {
    let param = format!("policy.{name}");
    let write = |path: &str, data: String| json!({"do": "write", "cand": "$cand", "param": param, "path": path, "data": data});
    let mut ops: Vec<Value> = ["Cargo.toml", "Cargo.lock", "src/lib.rs"]
        .iter()
        .map(|path| write(path, fs::read_to_string(fixture(from).join(path)).unwrap()))
        .collect();
    ops.push(write(
        "plugin.toml",
        format!(
            "kind = \"policy\"\ntier = \"free\"\nlearned_from = [\"{from_conversation}\"]\n\
             signal = \"you denied rm\"\n"
        ),
    ));
    ops
}

fn new() -> Value {
    json!({"do": "new", "base": "main"})
}

fn submit(name: &str) -> Value {
    json!({"do": "submit", "cand": "$cand", "param": format!("policy.{name}")})
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_search_sees_train_and_dev_and_lands_what_it_wrote_in_one_crate() {
    let w = World::new();
    let first = w.main();
    let write = |param: &str, path: &str| json!({"do": "write", "cand": "$cand", "param": param, "path": path, "data": "x"});
    let mut ops = vec![
        json!({"do": "conversations", "window": "train"}),
        json!({"do": "conversations", "window": "dev"}),
        json!({"do": "trace", "c": "dev"}),
        json!({"do": "score", "c": "dev", "at": "main"}),
        json!({"do": "params"}),
        json!({"do": "source", "param": "policy.policy-base"}),
        json!({"do": "attempts"}),
        new(),
        json!({"do": "build", "cand": "$cand"}),
        // Not outside of its crate, by no name (T2).
        write("policy.no-rm", "../policy-base/src/lib.rs"),
        write("policy.no-rm", "/tmp/x"),
        write("policy.../../x", "src/lib.rs"),
        write("policy.*", "src/lib.rs"),
        // Nor what is not a candidate's to change.
        write("policy.policy-base", "src/lib.rs"),
        write("tool.tool-shell", "src/lib.rs"),
        write("tool.scripted", "src/lib.rs"),
    ];
    let refused = 8..ops.len();
    // A crate that the compiler refuses, and one that says that it was
    // learned from a conversation that is held back.
    ops.extend(writes("no-rm", "no-rm", "held-1"));
    let held = ops.len();
    ops.push(submit("no-rm"));
    ops.extend(writes("no-rm", "no-rm", "dev"));
    ops.push(write("policy.no-rm", "src/lib.rs"));
    let broken = ops.len();
    ops.push(submit("no-rm"));
    // One crate, and no other.
    let other = ops.len();
    ops.push(write("policy.other", "src/lib.rs"));
    ops.extend(writes("no-rm", "no-rm", "dev"));
    let good = ops.len();
    ops.push(json!({"do": "build", "cand": "$cand"}));
    ops.push(json!({"do": "eval", "cand": "$cand", "c": "dev"}));
    ops.push(submit("no-rm"));
    ops.push(json!({"do": "attempts"}));
    let (trained, told) = w.does(ops);
    let Trained::Tried(tried, crash) = trained.unwrap() else {
        panic!("no candidate");
    };
    assert!(crash.is_none(), "{crash:?} after {}", told.len());

    assert_eq!(told[0], json!(["old"]));
    assert_eq!(told[1], json!(["dev"]));
    // The trace shows what the call was, and not only its hash.
    let trace = told[2].to_string();
    assert!(
        trace.contains("rm x") && trace.contains("denied by you"),
        "{trace}"
    );
    let declared = told[2].as_array().unwrap();
    let declared = declared.iter().find(|e| e["kind"] == "call.declared");
    let body: Value = serde_json::from_str(declared.unwrap()["body"].as_str().unwrap()).unwrap();
    let args: Value = serde_json::from_str(body["args"]["text"].as_str().unwrap()).unwrap();
    assert_eq!(args["command"], "rm x");
    let failed =
        json!({"checks": [["denied_not_allowed", true], ["denied_refused", false]], "tokens": 0});
    assert_eq!(told[3], failed);
    let params = told[4].as_array().unwrap();
    assert!(params.contains(&json!([
        "policy.policy-base",
        "kernel",
        false,
        "plugins/policy-base"
    ])));
    assert!(params.iter().all(|p| p[2] == false), "{params:?}");
    assert!(
        told[5]
            .as_str()
            .unwrap()
            .contains("=== plugins/policy-base/src/lib.rs\n")
    );
    assert_eq!(told[6], json!([]));
    for i in refused {
        assert!(told[i]["err"].is_string(), "{i}: {}", told[i]);
    }
    let why = told[held]["mechanical"].as_str().unwrap();
    assert!(
        why.contains("no conversation of the train or dev window"),
        "{why}"
    );
    let why = told[broken]["build"].as_str().unwrap();
    assert!(
        why.contains("error") && why.contains("src/lib.rs:1"),
        "{why}"
    );
    assert!(
        told[other]["err"]
            .as_str()
            .unwrap()
            .contains("changes `policy.no-rm` alone")
    );
    assert!(
        told[good]["ok"].as_str().unwrap().starts_with("sha256:"),
        "{}",
        told[good]
    );
    let passed =
        json!([{"checks": [["denied_not_allowed", true], ["denied_refused", true]], "tokens": 0}]);
    assert_eq!(told[good + 1], passed);
    assert_eq!(told[good + 2], json!({"ok": true}));
    let attempts = told[good + 3].as_array().unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        attempts[0].as_array().unwrap()[1..],
        [
            json!("policy.no-rm"),
            json!("accepted"),
            json!(null),
            json!(true)
        ]
    );

    // It is one commit on main, with a tag, that adds and binds the crate.
    assert_eq!(tried.len(), 1);
    assert_eq!(
        (&*tried[0].param, tried[0].state),
        ("policy.no-rm", CandState::Accepted)
    );
    let tag = tried[0].tag.clone().unwrap();
    let source = w.source();
    assert_eq!(git(&source, &["rev-parse", &tag]), w.main());
    assert_ne!(w.main(), first);
    let changed = git(&source, &["diff", "--name-only", "main^", "main"]);
    let files = ["Cargo.lock", "Cargo.toml", "plugin.toml", "src/lib.rs"];
    let files = files.map(|f| format!("plugins/no-rm/{f}")).join("\n");
    assert_eq!(changed, format!("eft.toml\n{files}"));
    let bound = fs::read_to_string(source.join("eft.toml")).unwrap();
    assert!(
        bound.contains("policies = [\"policy-base\", \"no-rm\"]"),
        "{bound}"
    );
    let said = git(&source, &["log", "-1", "--format=%B", "main"]);
    assert!(
        said.starts_with("Learn policy.no-rm\n\nyou denied rm"),
        "{said}"
    );

    // The window's accept is spent, and the next is not full: no plugin
    // runs, and the model is not asked.
    let (trained, asked) = w.train(|_, _| unreachable!());
    assert!(matches!(
        trained.unwrap(),
        Trained::Waits { has: 0, needs: 2 }
    ));
    assert_eq!(asked, 0);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_is_held_back_looks_like_what_is_not_there() {
    let w = World::new();
    // The same words for one that is held back and for one that is not
    // there, and the search is over.
    let mut words = Vec::new();
    for id in ["held-1", "sealed", "gone"] {
        for op in [
            json!({"do": "trace", "c": id}),
            json!({"do": "score", "c": id, "at": "main"}),
        ] {
            let (e, told) = w.does(vec![op, json!({"do": "attempts"})]);
            let e = e.unwrap_err();
            assert!(
                matches!(&e, Error::Trainer(name, _) if name == "scripted"),
                "{e}"
            );
            assert!(told.is_empty(), "{told:?}");
            // Where it was in the plugin comes first.
            let e = e.to_string();
            let why = &e[e.find("no conversation").unwrap()..];
            words.push(why.replace(id, "it"));
        }
    }
    let why = "no conversation of the train or dev window is named `it`";
    assert_eq!(words[0], why);
    assert!(words.iter().all(|w| *w == words[0]), "{words:?}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_rejection_is_one_bit_and_a_draft_ends_with_its_step() {
    let w = World::new();
    w.redact("old");
    let first = w.main();
    // A policy that denies all is no better: it is rejected, and that is
    // all. The gate broke nothing here, so it is one that catches none.
    let mut ops = vec![new()];
    ops.extend(writes("no-keys", "none", "dev"));
    ops[3]["data"] = json!(
        fs::read_to_string(fixture("no-rm").join("src/lib.rs"))
            .unwrap()
            .replace("\"rm \"", "\"mv \"")
    );
    for (i, file) in ["Cargo.toml", "Cargo.lock"].iter().enumerate() {
        ops[i + 1]["data"] = json!(fs::read_to_string(fixture("no-rm").join(file)).unwrap());
    }
    ops.extend([
        submit("none"),
        json!({"do": "attempts"}),
        // What it writes there after that does not make it a draft.
        json!({"do": "write", "cand": "$cand", "param": "policy.none", "path": "x", "data": "x"}),
        json!({"do": "write", "cand": "$cand", "param": "policy.none", "path": "x/y", "data": "x"}),
        json!({"do": "build", "cand": "$cand"}),
        // One whose arguments are gone says nothing.
        json!({"do": "score", "c": "old", "at": "main"}),
        // A draft that is not submitted is gone when the step ends.
        new(),
    ]);
    let (trained, told) = w.does(ops);
    let Trained::Tried(tried, crash) = trained.unwrap() else {
        panic!("no candidate");
    };
    assert!(crash.is_none(), "{crash:?} after {}", told.len());
    assert_eq!(told[5], json!({"ok": false}));
    assert!(told[9]["ok"].is_string(), "{}", told[9]);
    assert_eq!(told[10], json!({"checks": [], "tokens": 0}));
    let attempts = told[6].as_array().unwrap();
    let rejected = attempts.last().unwrap().as_array().unwrap();
    assert_eq!(
        rejected[1..],
        [
            json!("policy.none"),
            json!("rejected"),
            json!(null),
            json!(false)
        ]
    );
    assert_eq!((tried.len(), tried[0].state), (1, CandState::Rejected));
    assert_eq!((&tried[0].reason, &tried[0].tag), (&None, &None));
    assert_eq!(w.candidates(), []);
    let moved = git(&w.source(), &["diff", "--name-only", &first, "main"]);
    assert_eq!(moved, "eft.toml");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_calls_of_the_model_stop_at_the_budget() {
    let w = World::with(&format!("{RECIPE}{}", TRAINS.replace("60", "3")));
    // One that can't be reached is not a search that found nothing.
    let e = harness::train(&w.source(), Box::new(Own), true, &mut |_| {}).unwrap_err();
    assert!(matches!(e, Error::Unanswered(_)), "{e}");
    let (trained, asked) = w.train(|_, _| json!({"do": "attempts"}));
    let trained = trained.unwrap();
    assert!(
        matches!(&trained, Trained::Tried(tried, None) if tried.is_empty()),
        "{trained:?}"
    );
    assert_eq!(asked, 3);
    // It could read `dev`, which is not measured on after that, also if the
    // newest conversation is deleted and the others move up.
    let store = w.tmp.path().join(".eft/store");
    harness::delete(&store, &ConversationId("sealed".into())).unwrap();
    let placed = harness::windows(&w.source()).unwrap();
    let dev = placed.iter().find(|p| p.id.0 == "dev").unwrap();
    assert_eq!(dev.window, kernel::Window::Dev);

    // A recipe that names no plugin trains nothing.
    let w = World::with(RECIPE);
    let (e, asked) = w.train(|_, _| unreachable!());
    let e = e.unwrap_err().to_string();
    assert!(e.contains("train.toml: it lacks [plugins]"), "{e}");
    assert_eq!(asked, 0);
}

/// What a search writes is code that nobody looked at.
#[test]
#[cfg(not(target_os = "macos"))]
fn nothing_is_trained_where_a_build_has_no_sandbox() {
    let tmp = tempfile::tempdir().unwrap();
    let trained = harness::train(tmp.path(), Box::new(Own), false, &mut |_| {});
    assert!(matches!(trained, Err(Error::Unconfined)));
}

const BUG: &str = "def total(xs):\n    return sum(xs[1:])\n";
const FIXED: &str = "def total(xs):\n    return sum(xs)\n";

/// What only the verifier has.
const PRIVATE: &str = "a check that no search and no agent sees";

/// The agent of a fresh run fixes the bug with its first call, and ends its
/// turn with the second.
fn fixes(body: &Value) -> Value {
    let messages = body["messages"].as_array().unwrap();
    if messages.iter().any(|m| m["role"] == "tool") {
        return json!({"role": "assistant", "content": "done"});
    }
    let body = body.to_string();
    let (_, rest) = body.split_once("The workspace is ").unwrap();
    // The path itself has a `.` in it.
    let ends = [". ", ".\\n", ".\""].map(|end| rest.find(end));
    let end = ends.into_iter().flatten().min().unwrap();
    let path = format!("{}/total.py", &rest[..end]);
    let args = json!({"op": "edit_file", "path": path, "old_text": BUG, "new_text": FIXED});
    let call = json!({"name": "fs", "arguments": args.to_string()});
    json!({"role": "assistant", "content": "", "tool_calls": [
        {"id": "x", "type": "function", "function": call}
    ]})
}

/// The keys of a recipe whose search may ask for `runs` fresh runs and
/// `tokens`.
fn fresh(runs: u32, tokens: u64) -> String {
    format!(
        "{RECIPE}\n[plugins]\nattributor = \"plugins/tells\"\nsearch = \"plugins/scripted\"\n\
         resolver = \"plugins/resolve-first\"\ntask_verifier = \"plugins/grade-tests\"\n\
         generators = [\"plugins/fixture-told\"]\nsampler = \"plugins/sample-failures\"\n\n\
         [budget]\nmodel_calls = 60\nfresh_runs = {runs}\nfresh_tokens = {tokens}\n\n\
         [fresh]\nprovider = \"fixture\"\nallow = \"all\"\n\n[fresh.runtimes]\n\
         \"fixture:answers.json@{}\" = [\"scripted\"]\n",
        line_digest(answers().as_bytes()).0
    )
}

/// What the check of a task prints, for the fixture provider.
fn answers() -> String {
    json!([
        {"argv": ["check", "new"], "when": {"total.py": FIXED}, "stdout": "3\n"},
        {"argv": ["check", "new"], "when": {"total.py": BUG}, "stdout": "2\n"},
        {"argv": ["check", "old"], "stdout": "0\n"},
    ])
    .to_string()
}

fn named(r: &ArtifactRef) -> Value {
    let kind = format!("{:?}", r.kind).to_lowercase();
    json!([kind, r.digest])
}

fn evaluate(on: Value) -> Value {
    json!({"do": "evaluate", "on": on})
}

impl World {
    /// One with tasks, whose search may ask for so much.
    fn tasks(runs: u32, tokens: u64) -> World {
        World::of_tasks(&fresh(runs, tokens))
    }

    fn of_tasks(recipe: &str) -> World {
        let w = World::with(recipe);
        let source = w.source();
        let told = "../../plugins/target/components/fixture_told.wasm";
        let told = Path::new(env!("CARGO_MANIFEST_DIR")).join(told);
        fs::copy(told, source.join("plugins/fixture-told.wasm"))
            .expect("run plugins/build.sh first");
        fs::write(source.join("answers.json"), answers()).unwrap();
        let manifest = fs::read_to_string(source.join("eft.toml")).unwrap();
        let manifest = manifest.replace("[model]\n", "[model]\nstream = false\n");
        fs::write(source.join("eft.toml"), manifest).unwrap();
        w.recipe(recipe);
        w
    }

    fn store(&self) -> PathBuf {
        self.tmp.path().join(".eft/store")
    }

    fn registry(&self) -> Registry {
        Registry::open(&self.store())
    }

    /// All of the conversation `c`, as a trajectory.
    fn recorded(&self, c: &str) -> ArtifactRef {
        self.registry()
            .record(&ConversationId(c.into()), 1, 5)
            .unwrap()
    }

    /// An artifact that was made from all of `c`, and a verifier from its task
    /// too.
    fn add(&self, c: &str, kind: ArtifactKind, body: Value, files: &[(&str, &str)]) -> ArtifactRef {
        let file = |(path, text): &(&str, &str)| NewFile {
            path: path.to_string(),
            data: text.as_bytes().into(),
            executable: false,
        };
        let draft = Draft {
            kind,
            schema: 1,
            body: body.to_string(),
            files: files.iter().map(file).collect(),
        };
        let mut from = vec![self.recorded(c)];
        from.extend(body["task"].as_str().map(|digest| ArtifactRef {
            kind: ArtifactKind::Task,
            digest: Digest(digest.into()),
        }));
        self.registry().add(draft, Origin::Parents(from)).unwrap()
    }

    /// A task, an environment and a verifier that were made from the
    /// conversation `c`. The check is one that `can` tell a good result.
    fn case(&self, c: &str, can: bool) -> [ArtifactRef; 3] {
        let of = |prompt: &str| json!({"prompt": prompt, "needs": ["scripted"]});
        let task = self.add(
            c,
            ArtifactKind::Task,
            of(&format!("Fix it, as in {c}.")),
            &[],
        );
        let limits = json!({"seconds": 60, "memory_mb": 64});
        let of = json!({"requires": ["scripted"], "limits": limits});
        let environment = self.add(c, ArtifactKind::Environment, of, &[("total.py", BUG)]);
        let line = |mark: &str, text: &str| -> String {
            text.lines().map(|l| format!("{mark}{l}\n")).collect()
        };
        let fix = format!(
            "--- a/total.py\n+++ b/total.py\n@@ -1,2 +1,2 @@\n{}{}",
            line("-", BUG),
            line("+", FIXED)
        );
        let of = json!({
            "task": task.digest, "needs": ["scripted"],
            "commands": [["check", "new"], ["check", "old"]],
            "prints": [if can { "3\n" } else { "2\n" }, "0\n"],
            "names": ["new", "old"], "reference": "fix.patch",
        });
        let files = [("tests/check.py", PRIVATE), ("fix.patch", &fix)];
        let verifier = self.add(c, ArtifactKind::Verifier, of, &files);
        [task, environment, verifier]
    }

    fn asked_in_runs(&self) -> usize {
        self.runs.lock().unwrap().len()
    }

    /// The logs of fresh runs.
    fn ran(&self) -> Vec<Vec<types::Event>> {
        let dirs = fs::read_dir(self.store().join("runs/logs"));
        let log = |dir: std::io::Result<fs::DirEntry>| {
            let dir = dir.unwrap();
            let id = ConversationId(dir.file_name().into_string().unwrap());
            JsonlStore::new(dir.path()).read(&id, 1, u32::MAX).unwrap()
        };
        dirs.into_iter().flatten().map(log).collect()
    }
}

fn three(case: &[ArtifactRef; 3]) -> Value {
    case.iter().map(named).collect()
}

fn no_crash(trained: Result<Trained, Error>, told: &[Value]) {
    match trained.unwrap() {
        Trained::Tried(_, None) => {}
        other => panic!("{other:?} after {told:?}"),
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_replay_asks_no_model_and_a_fresh_run_is_a_new_trajectory() {
    let w = World::tasks(3, 1_000);
    let old = w.recorded("old");
    let case = w.case("old", true);
    let mut ops = vec![
        json!({"do": "score", "c": "old", "at": "main"}),
        evaluate(json!([[named(&old)], [named(&old)]])),
        evaluate(json!([three(&case), [named(&old)]])),
        json!({"do": "events", "of": ["trajectory", "$ran"]}),
        json!({"do": "get", "of": ["trajectory", "$ran"]}),
        // Nobody answered in it.
        evaluate(json!([[["trajectory", "$ran"]]])),
        evaluate(json!([three(&case)])),
        json!({"do": "find", "window": "train", "kind": "trajectory"}),
        json!({"do": "find", "window": "dev", "kind": "trajectory"}),
        json!({"do": "conversations", "window": "train"}),
        new(),
    ];
    ops.extend(writes("no-rm", "no-rm", "old"));
    let learned = ops.len();
    ops.push(json!({"do": "evaluate", "cand": "$cand", "on": [[named(&old)], three(&case)]}));
    ops.push(json!({"do": "attempts"}));
    let (trained, told) = w.does(ops);
    no_crash(trained, &told);

    // A replay is what `score` says, and no run of the agent.
    assert_eq!(told[1], json!({"ok": [told[0], told[0]]}));
    let run = &told[2]["ok"][0];
    assert_eq!(told[2]["ok"][1], told[0]);
    let grade = json!([true, [["new", true], ["old", true]]]);
    assert_eq!(
        (&run["end"], &run["grade"], &run["tokens"]),
        (&json!("RunEnd::Finished"), &grade, &json!(20))
    );
    // Two calls for each of the three runs, and none for a replay.
    assert_eq!(w.asked_in_runs(), 6);
    // The search reads what the agent did, and learns of the plan its hash.
    let events = told[3].to_string();
    assert!(events.contains("Fix it, as in old."), "{events}");
    assert!(!events.contains("fixture:answers.json"), "{events}");
    let body: Value = serde_json::from_str(told[4].as_str().unwrap()).unwrap();
    assert_eq!(
        (&body["source"], &body["seed"]),
        (&json!("fresh"), &json!(5))
    );
    let why = told[5]["refused"].as_str().unwrap();
    assert!(why.contains("only a conversation can be replayed"), "{why}");
    // Each run is a trajectory of its own, in the window of its case.
    let second = &told[6]["ok"][0]["trajectory"];
    assert_ne!(*second, run["trajectory"]);
    assert_eq!(told[7], json!([named(&old), run["trajectory"], second]));
    assert_eq!(told[8], json!([named(&w.recorded("dev"))]));
    assert_eq!(told[9], json!(["old"]));
    // The candidate is what ran, and what decided again.
    let checks = json!([["denied_not_allowed", true], ["denied_refused", true]]);
    assert_eq!(
        told[learned]["ok"][0]["checks"], checks,
        "{}",
        told[learned]
    );
    assert_eq!(told[learned]["ok"][1]["grade"], grade);
    let mut commits: Vec<_> = w
        .ran()
        .iter()
        .map(|events| {
            let of = |e: &types::Event| match &e.body {
                Body::RunStarted(run) => Some(run.commit.0 == w.main()),
                _ => None,
            };
            events.iter().find_map(of).unwrap()
        })
        .collect();
    commits.sort();
    assert_eq!(commits, [false, true, true]);
    // None of it was an attempt at the gate.
    assert_eq!(told[learned + 1].as_array().unwrap().len(), 1);
    assert_eq!(told[learned + 1][0][4], json!(null));
    assert!(told.iter().all(|t| !t.to_string().contains(PRIVATE)));
    assert!(w.runs.lock().unwrap().iter().all(|r| !r.contains(PRIVATE)));

    // Its runs go with the conversation, and with them their trajectories.
    harness::delete(&w.store(), &ConversationId("old".into())).unwrap();
    assert!(w.ran().is_empty());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_a_search_may_not_run_is_unavailable_and_nothing_starts() {
    let w = World::tasks(9, 1_000);
    let (old, dev) = (w.case("old", true), w.case("dev", true));
    let (held, sealed) = (w.case("held-1", true), w.case("sealed", true));
    // One whose check passes before anything was done.
    let weak = w.case("dev", false);
    // One that was deleted. It was the oldest.
    w.denied("gone", 10);
    let gone = w.case("gone", true);
    let trajectory = w.recorded("gone");
    harness::delete(&w.store(), &ConversationId("gone".into())).unwrap();
    let mut wrong = old.clone();
    wrong[0].digest.0 = format!("sha256:{}", "0".repeat(64));
    let mixed = [old[0].clone(), dev[1].clone(), old[2].clone()];
    let mut all = Vec::new();
    for case in [&held, &sealed, &weak, &gone, &wrong, &mixed] {
        all.push(evaluate(json!([three(case)])));
        // One that is wrong stops all that is asked for with it.
        all.push(evaluate(json!([three(&old), three(case)])));
    }
    for r in [&w.recorded("held-1"), &w.recorded("sealed"), &trajectory] {
        all.push(evaluate(json!([[named(r)]])));
    }
    // A verifier is no trajectory, and is not to be read.
    all.push(evaluate(json!([[named(&old[2])]])));
    let generate =
        |r: &ArtifactRef| json!({"do": "generate", "name": "fixture-told", "inputs": [named(r)]});
    all.extend([&held, &sealed, &gone, &wrong].map(|case| generate(&case[0])));
    let unavailable = all.len();
    for r in held
        .iter()
        .chain(&sealed)
        .chain(&gone)
        .chain([&old[2], &weak[2]])
    {
        all.push(json!({"do": "get", "of": named(r)}));
    }
    let hidden = all.len();
    all.push(json!({"do": "cases", "window": "train"}));
    all.push(json!({"do": "cases", "window": "dev"}));
    let (trained, told) = w.does(all);
    no_crash(trained, &told);
    for (i, said) in told[..unavailable].iter().enumerate() {
        assert_eq!(*said, json!("unavailable"), "{i}");
    }
    assert!(told[unavailable..hidden].iter().all(|said| said.is_null()));
    assert_eq!(told[hidden], json!([three(&old)]));
    assert_eq!(told[hidden + 1], json!([three(&dev)]));
    assert!(w.ran().is_empty());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_is_deleted_while_a_run_goes_on_is_not_evaluated_after_it() {
    let w = World::tasks(9, 1_000);
    let (old, dev) = (w.case("old", true), w.case("dev", true));
    w.denied("gone", 10);
    let replay = w.recorded("gone");
    let deletes = |c: &str| -> Meanwhile {
        let (store, c) = (w.store(), ConversationId(c.into()));
        Box::new(move || harness::delete(&store, &c).unwrap())
    };
    *w.meanwhile.lock().unwrap() = vec![deletes("gone"), deletes("dev")];
    let (trained, told) = w.does(vec![
        evaluate(json!([three(&old), three(&dev)])),
        evaluate(json!([three(&old), [named(&replay)]])),
    ]);
    no_crash(trained, &told);
    assert_eq!(told, [json!("unavailable"), json!("unavailable")]);
    // Those of `old`.
    assert_eq!(w.ran().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_spent_budget_starts_no_more_runs() {
    // Of the runs.
    let w = World::tasks(2, 1_000);
    let (case, old) = (w.case("old", true), w.recorded("old"));
    let on = json!([three(&case), three(&case), three(&case), [named(&old)]]);
    let (trained, told) = w.does(vec![
        evaluate(on),
        evaluate(json!([three(&case)])),
        evaluate(json!([[named(&old)]])),
    ]);
    no_crash(trained, &told);
    let ends = |told: &Value| -> Vec<Value> {
        let all = told["ok"].as_array().unwrap();
        all.iter().map(|e| e["end"].clone()).collect()
    };
    let (done, cut) = (json!("RunEnd::Finished"), json!("RunEnd::CutShort"));
    assert_eq!(
        ends(&told[0]),
        [done.clone(), done, cut.clone(), json!(null)]
    );
    let never = json!({"end": cut, "grade": null, "trajectory": null, "tokens": 0});
    assert_eq!(told[0]["ok"][2], never);
    assert_eq!(told[1], json!("budget-spent"));
    // A replay costs nothing.
    assert!(told[2]["ok"].is_array(), "{}", told[2]);
    assert_eq!(w.ran().len(), 2);

    // Of the tokens: a run takes 20. The second is stopped on its way, and
    // is not graded.
    let w = World::tasks(9, 30);
    let case = w.case("old", true);
    let (trained, told) = w.does(vec![
        evaluate(json!([three(&case), three(&case), three(&case)])),
        evaluate(json!([three(&case)])),
    ]);
    no_crash(trained, &told);
    let all = &told[0]["ok"];
    assert_eq!(all[0]["tokens"], 20);
    assert_eq!((&all[1]["end"], &all[1]["tokens"]), (&cut, &json!(10)));
    assert!(all[1]["grade"].is_null() && all[1]["trajectory"].is_array());
    assert_eq!(all[2], never);
    assert_eq!(told[1], json!("budget-spent"));
    assert_eq!(w.asked_in_runs(), 3);
}

/// Whether the files under `dir` may be written.
fn writable(dir: &Path, may: bool) {
    let mode = if may { "u+w" } else { "a-w" };
    let out = Command::new("chmod").args(["-R", mode]).arg(dir).output();
    assert!(out.unwrap().status.success());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_run_that_ends_with_an_error_costs_all_tokens_that_are_left() {
    let w = World::tasks(6, 30);
    let case = w.case("old", true);
    let runs = w.store().join("runs/logs");
    let each = |runs: &Path, may| {
        let all = fs::read_dir(runs).unwrap();
        all.for_each(|run| writable(&run.unwrap().path(), may));
    };
    // Its log can't be written any more.
    let spoils = |_| -> Meanwhile {
        let runs = runs.clone();
        Box::new(move || each(&runs, false))
    };
    w.meanwhile.lock().unwrap().extend((0..6).map(spoils));
    let one = evaluate(json!([three(&case)]));
    let (trained, told) = w.does(vec![one; 3]);
    each(&runs, true);
    let failed = json!({"failed": "it failed: eft tells the owner why"});
    let spent = json!("budget-spent");
    assert_eq!(told, [failed, spent.clone(), spent]);
    assert!(trained.is_err());
    // The calls of the one run.
    assert_eq!(w.asked_in_runs(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_replay_has_the_events_of_its_trajectory_and_no_more() {
    let w = World::tasks(0, 0);
    let (whole, registry) = (w.recorded("old"), w.registry());
    let old = ConversationId("old".into());
    let last = JsonlStore::new(w.store()).head(&old).unwrap();
    // Before you answered, and without the start.
    let before = registry.record(&old, 1, 2).unwrap();
    let after = registry.record(&old, 2, last).unwrap();
    let many = vec![json!([named(&whole)]); 65];
    let (trained, told) = w.does(vec![
        evaluate(json!([[named(&whole)], [named(&before)]])),
        evaluate(json!([[named(&after)]])),
        evaluate(json!(many)),
        evaluate(json!(many[1..])),
    ]);
    no_crash(trained, &told);
    let checks = |i: usize| told[0]["ok"][i]["checks"].as_array().unwrap().len();
    assert_eq!((checks(0), checks(1)), (2, 0), "{}", told[0]);
    let says = |i: usize| told[i]["refused"].as_str().unwrap();
    assert!(says(1).contains("starts at the first event"), "{}", told[1]);
    assert!(says(2).contains("64 examples at most"), "{}", told[2]);
    assert_eq!(told[3]["ok"].as_array().unwrap().len(), 64);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_the_registry_says_is_for_you_alone() {
    let w = World::tasks(0, 0);
    let old = w.recorded("old");
    let name = old.digest.0.strip_prefix("sha256:").unwrap().to_string();
    let blobs = w.store().join("registry/blobs");
    let (told, tell) = std::sync::mpsc::channel();
    let (trained, _) = w.train(move |n, last| match n {
        0 => {
            // A directory in its place is an error for every user.
            let path = files(&blobs).into_iter().find(|p| p.ends_with(&name));
            let path = path.unwrap();
            fs::remove_file(&path).unwrap();
            fs::create_dir(path).unwrap();
            evaluate(json!([[named(&old)]]))
        }
        _ => {
            told.send(last).unwrap();
            json!({"do": "end"})
        }
    });
    let failed = json!({"failed": "it failed: eft tells the owner why"});
    assert_eq!(tell.recv().unwrap(), failed);
    let e = trained.unwrap_err().to_string();
    assert!(e.contains("the store: "), "{e}");
}

/// All files under `root`.
fn files(root: &Path) -> Vec<PathBuf> {
    let under = |path: PathBuf| match path.is_dir() {
        true => files(&path),
        false => vec![path],
    };
    let all = fs::read_dir(root).unwrap();
    all.flat_map(|f| under(f.unwrap().path())).collect()
}

/// A task that tells `fixture-told` what to do.
fn tells(w: &World, c: &str, steps: Value) -> ArtifactRef {
    let body = json!({"prompt": "x", "needs": [], "do": steps.to_string()});
    w.add(c, ArtifactKind::Task, body, &[])
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_search_generates_and_learns_no_reason_why_not() {
    let w = World::tasks(1, 1_000);
    let case = w.case("old", true);
    let draft = json!([{"do": "draft", "kind": "task", "body": {"prompt": "new", "needs": []}}]);
    let makes = tells(&w, "old", draft);
    let check = json!({"kind": "verifier", "digest": case[2].digest, "path": "tests/check.py",
        "do": "read", "start": 0, "max": 99});
    let reads = tells(&w, "old", json!([check, {"do": "fail"}]));
    let generate = |name: &str, inputs: &[&ArtifactRef]| {
        let inputs: Value = inputs.iter().map(|r| named(r)).collect();
        json!({"do": "generate", "name": name, "inputs": inputs})
    };
    // It may ask 64 times.
    let nobody = generate("nobody", &[&makes]);
    let (trained, told) = w.does(vec![json!({"do": "all", "ops": vec![nobody; 65]})]);
    no_crash(trained, &told);
    assert!(told[0][63]["refused"].is_string(), "{}", told[0][63]);
    assert_eq!(told[0][64], json!("budget-spent"));
    let (trained, told) = w.does(vec![
        generate("fixture-told", &[&makes]),
        generate("nobody", &[&makes]),
        generate("fixture-told", &[&makes, &w.recorded("dev")]),
        json!({"do": "sample", "window": "train"}),
        generate("fixture-told", &[&reads, &case[2]]),
    ]);
    let new = told[0]["ok"].as_array().unwrap();
    assert_eq!(new[0][0], "task");
    assert!(told[1]["refused"].is_string(), "{}", told[1]);
    assert!(told[2]["refused"].is_string(), "{}", told[2]);
    let mut sampled = told[3]["ok"].as_array().unwrap().clone();
    sampled.sort_by_key(|e| e.as_array().unwrap().len());
    assert_eq!(sampled, [json!([named(&w.recorded("old"))]), three(&case)]);
    // You learn what the plugin says. The search learns that it failed.
    assert_eq!(
        told[4],
        json!({"failed": "it failed: eft tells the owner why"})
    );
    let e = trained.unwrap_err().to_string();
    assert!(e.contains(PRIVATE), "{e}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_step_has_one_count_of_model_calls() {
    let recipe = fresh(0, 0).replace("model_calls = 60", "model_calls = 3");
    let w = World::of_tasks(&recipe);
    let asks = tells(&w, "old", json!([{"do": "ask"}]));
    let one = json!({"do": "generate", "name": "fixture-told", "inputs": [named(&asks)]});
    // The search asks once, and the generator three times.
    let (trained, asked) = w.train(move |n, _| {
        assert_eq!(n, 0);
        json!({"do": "all", "ops": [one, one, one]})
    });
    no_crash(trained, &[]);
    assert_eq!(asked, 3);
}

/// Neither what it reads of a conversation nor what was made of one. The
/// owner is told what was not looked for, and why a case is not there.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_search_gets_nothing_that_has_a_secret_in_it() {
    let w = World::tasks(1, 1_000);
    let file = w.source().join("eft.toml");
    let manifest = fs::read_to_string(&file).unwrap();
    let key = "[model]\nkey = { secret = \"own\", header = \"x-key\", prefix = \"\" }\n";
    let mut manifest = manifest.replace("[model]\n", key);
    for name in ["short", "gone"] {
        let url = "https://a.example/mcp";
        manifest += &format!("\n[mcp.{name}]\nurl = \"{url}\"\nkey = \"{name}\"\n");
    }
    fs::write(&file, manifest).unwrap();
    git(&w.source(), &["commit", "-q", "-a", "-m", "keys"]);

    // See `args`: it has the id in it too.
    let secrets = [token(), OWN.to_string(), UNNAMED.to_string()];
    let ids = ["unnamed", &*secrets[0], "own", "cut"];
    for (n, id) in ids.iter().enumerate() {
        w.denied(id, 900 + n as u64);
    }
    let mut ops: Vec<_> = ids.map(|c| json!({"do": "trace", "c": c})).into();
    let mut case = w.case("old", true);
    for secret in &secrets {
        let task = json!({"prompt": secret, "needs": []});
        let task = w.add("old", ArtifactKind::Task, task, &[]);
        ops.push(json!({"do": "get", "of": named(&task)}));
    }
    let limits = json!({"seconds": 60, "memory_mb": 64});
    let of = json!({"requires": ["scripted"], "limits": limits});
    let files = [("total.py", BUG), ("notes", OWN)];
    case[1] = w.add("old", ArtifactKind::Environment, of, &files);
    ops.push(evaluate(json!([three(&case)])));
    let (trained, told) = w.does(ops);
    no_crash(trained, &told);
    for told in &told[..4] {
        assert_eq!(told.as_array().unwrap().len(), 5);
        let args = told[1]["body"].as_str().unwrap();
        let args: Value = serde_json::from_str(args).unwrap();
        assert_eq!(args["args"]["text"], Value::Null);
    }
    for told in &told[4..7] {
        assert_eq!(*told, r#"{"needs":[],"prompt":null}"#);
    }
    assert_eq!(told[7], "unavailable");
    let told = json!(told).to_string();
    assert!(!secrets.iter().any(|secret| told.contains(secret)));

    let notes = w.notes.lock().unwrap();
    assert_eq!(notes.len(), 4, "{notes:?}");
    assert!(notes[0].contains("`gone`, which eft.toml names, is not set"));
    assert!(notes[1].contains("`short`, which eft.toml names, is shorter"));
    // Four arguments, the path with the token, and three tasks. The file has
    // the same as one of these.
    assert!(notes[2].contains(": 8 texts or files."), "{notes:?}");
    assert!(notes[2].contains("The first has your secret `unnamed` in it"));
    assert!(notes[3].contains("`notes` has your secret `own` in it"));
    assert!(!notes.concat().contains("a word"));
    assert!(!secrets.iter().any(|s| notes.concat().contains(s)));
}
