//! A step of training with plugins of its own: what a search may see and
//! change, and what it is told. The search here does what a scripted model
//! tells it to, so each test says what it tries.

#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use event_log::{BlobStore, EventDraft, JsonlStore, LocalBlobStore, LogStore};
use gateway::{Secret, Secrets};
use harness::{Error, Trained};
use serde_json::{Value, json};
use types::{
    Body, By, CallDeclared, CallId, CallState, CallStateChange, CandState, Claims, ConversationId,
    ConversationStarted, Decision, Risk, Timestamp,
};

/// The model here has no key.
struct None_;

impl Secrets for None_ {
    fn resolve(&self, _: &str) -> Option<Secret> {
        None
    }
}

const RECIPE: &str = "[objective]\noutcomes = [\"denied_refused\", \"allowed_not_refused\"]\n\n\
    [windows]\ndev = 1\ngate = 2\ntest = 1\n\n[gate]\nrule = \"net_gain >= 1\"\n\
    regressions = 0\nreproduce = 2\ncap = 1\nqueries = 5\n";
const TRAINS: &str = "\n[plugins]\nattributor = \"plugins/tells\"\nsearch = \"plugins/scripted\"\n\n\
    [budget]\nmodel_calls = 60\n";

/// An agent in a home of its own, with a recipe and with conversations in
/// which you denied `rm x`.
struct World {
    tmp: tempfile::TempDir,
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
fn args(id: &str) -> String {
    json!({"command": "rm x", "in": id, "why": "w".repeat(9_000)}).to_string()
}

impl World {
    fn new() -> World {
        World::with(&format!("{RECIPE}{TRAINS}"))
    }

    fn with(recipe: &str) -> World {
        let w = World {
            tmp: tempfile::tempdir().unwrap(),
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
            workspace: "/w".into(),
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

        let model = thread::spawn(move || {
            for n in 0.. {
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
                let op = script(n, serde_json::from_str(last).unwrap());
                let reply = json!({
                    "choices": [{
                        "message": {"role": "assistant", "content": op.to_string()},
                        "finish_reason": "stop",
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1},
                })
                .to_string();
                let out = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                stream.write_all(out.as_bytes()).unwrap();
            }
            unreachable!()
        });
        // CI has no sandbox for a build.
        let trained = harness::train(&source, Box::new(None_), true);
        drop(std::net::TcpStream::connect(("127.0.0.1", port)));
        (trained, model.join().unwrap())
    }

    /// One step in which the search does each of `ops` in turn, with
    /// `$cand` for the last candidate that it made. Returns also what each
    /// returned.
    fn does(&self, ops: Vec<Value>) -> (Result<Trained, Error>, Vec<Value>) {
        let (tell, told) = std::sync::mpsc::channel();
        let mut cand = String::new();
        let (trained, _) = self.train(move |n, last| {
            if n > 0 {
                if ops[n - 1]["do"] == "new" {
                    cand = last.as_str().unwrap().into();
                }
                tell.send(last).unwrap();
            }
            match ops.get(n) {
                Some(op) => serde_json::from_str(&op.to_string().replace("$cand", &cand)).unwrap(),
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
    let e = harness::train(&w.source(), Box::new(None_), true).unwrap_err();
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
    let trained = harness::train(tmp.path(), Box::new(None_), false);
    assert!(matches!(trained, Err(Error::Unconfined)));
}
