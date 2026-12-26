//! The gate window of a recipe that asks for fresh runs: of which
//! conversations cases are made, when the window opens and when it closes.
//! `fixture-case` makes them, and the first message of a conversation says
//! what goes wrong. The provider plays back answers, and no program runs.

#![cfg(unix)]

use std::cell::RefCell;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
use std::thread;

use event_log::{
    BlobStore, EventDraft, GATE, JsonlStore, LocalBlobStore, LogStore, REGISTRY, line_digest,
};
use gateway::{Secret, Secrets};
use harness::{Error, gate_cases};
use kernel::{DENIED_BY_YOU, Window};
use serde_json::{Value, json};
use train::{Evidence, Recipe, Record};
use types::{
    Body, By, CallDeclared, CallId, CallState, CallStateChange, Claims, Commit, ConversationId,
    ConversationStarted, Decision, GateCases, GateClosed, GateClosing, GateLeftOut, GateOpened,
    InputBody, NoCase, Risk, Snapshot, Timestamp,
};

const FRESH: Evidence = Evidence {
    replay: false,
    fresh: true,
};

struct NoKey;

impl Secrets for NoKey {
    fn resolve(&self, _: &str) -> Option<Secret> {
        None
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

fn git(source: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(source)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"])
        .arg("commit.gpgsign=false")
        .args(args)
        // The recipe is older than each conversation, whenever this runs.
        .env("GIT_COMMITTER_DATE", "1970-01-01T00:00:01Z")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().into()
}

/// A model that says `ok`: its port, and how often it was asked.
fn model() -> (u16, Arc<AtomicU32>) {
    let asked = Arc::new(AtomicU32::new(0));
    let count = asked.clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (mut head, mut byte) = (Vec::new(), [0u8; 1]);
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let mut lines = head.lines();
            let len = lines.find_map(|l| l.strip_prefix("content-length: "));
            let mut body = vec![0; len.unwrap().trim().parse().unwrap()];
            stream.read_exact(&mut body).unwrap();
            count.fetch_add(1, SeqCst);
            let reply = json!({
                "choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1},
            });
            let (reply, head) = (reply.to_string(), "HTTP/1.1 200 OK\r\nconnection: close");
            let len = reply.len();
            write!(stream, "{head}\r\ncontent-length: {len}\r\n\r\n{reply}").unwrap();
        }
    });
    (port, asked)
}

/// An agent whose recipe has a gate window of two and a test window of one,
/// and the store of its conversations.
struct World {
    _tmp: tempfile::TempDir,
    source: PathBuf,
    store: PathBuf,
    /// What the owner was told.
    told: RefCell<Vec<String>>,
}

impl World {
    /// Its generators may ask the model at `port` so many times for each call.
    fn new((port, calls): (u16, u32)) -> World {
        let tmp = tempfile::tempdir().unwrap();
        let (source, store) = (tmp.path().join("source"), tmp.path().join("store"));
        fs::create_dir_all(source.join("plugins")).unwrap();
        let built = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/target/components");
        for name in [
            "context-basic",
            "policy-base",
            "model-http",
            "resolve-first",
            "grade-tests",
            "task-original",
            "fixture-case",
            "fixture-first",
        ] {
            let from = built.join(format!("{}.wasm", name.replace('-', "_")));
            fs::copy(from, source.join(format!("plugins/{name}.wasm")))
                .expect("run plugins/build.sh first");
        }
        let manifest = format!(
            "store = \"../store\"\n[plugins]\nmessages = \"context-basic\"\n\
             policies = [\"policy-base\"]\ntools = []\nmodels = [\"model-http\"]\n\
             [model]\nadapter = \"model-http\"\nname = \"scripted\"\n\
             url = \"http://127.0.0.1:{port}/v1/chat/completions\"\nmax_tokens = 256\n\
             context_tokens = 32000\n[budget]\nmodel_calls = 9\n"
        );
        let answers = answers();
        let recipe = format!(
            "[objective]\noutcomes = [\"denied_refused\"]\n[windows]\ndev = 1\ngate = 2\ntest = 1\n\
             [gate]\nrule = \"net_gain >= 1\"\nregressions = 0\nreproduce = 1\ncap = 1\nqueries = 1\n\
             [plugins]\nattributor = \"plugins/none\"\nsearch = \"plugins/none\"\n\
             resolver = \"plugins/resolve-first\"\ntask_verifier = \"plugins/grade-tests\"\n\
             generators = [\"plugins/task-original\", \"plugins/fixture-case\"]\n\
             [settings.task-original]\nneeds = []\n[budget]\nmodel_calls = {calls}\n\
             [fresh]\nprovider = \"fixture\"\n[fresh.runtimes]\n\
             \"fixture:answers.json@{}\" = [\"scripted\"]\n",
            line_digest(answers.as_bytes()).0
        );
        fs::write(source.join("answers.json"), answers).unwrap();
        fs::write(source.join("eft.toml"), manifest).unwrap();
        fs::write(source.join("train.toml"), recipe).unwrap();
        git(&source, &["init", "-q", "-b", "main"]);
        git(&source, &["add", "."]);
        git(&source, &["commit", "-q", "-m", "version"]);
        World {
            _tmp: tmp,
            source,
            store,
            told: RefCell::default(),
        }
    }

    /// Commits `new` for `old` in a file of the source.
    fn change(&self, file: &str, old: &str, new: &str) {
        let path = self.source.join(file);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(old), "{text}");
        fs::write(path, text.replace(old, new)).unwrap();
        git(&self.source, &["commit", "-qam", "changed"]);
    }

    /// The commit of the files that a conversation started from: `n.txt`, and
    /// `notes.txt` with the word `sealed`.
    fn snapshot(&self) -> Commit {
        let files = self.store.join("files");
        fs::create_dir_all(&files).unwrap();
        fs::write(files.join("n.txt"), "0\n").unwrap();
        fs::write(files.join("notes.txt"), "sealed").unwrap();
        git(&files, &["init", "-q"]);
        git(&files, &["add", "."]);
        git(&files, &["commit", "-q", "-m", "x"]);
        let to = self.store.join("snapshots.git");
        let to = to.to_str().unwrap();
        git(&files, &["clone", "-q", "--bare", ".", to]);
        Commit(git(&files, &["rev-parse", "HEAD"]))
    }

    /// Redacts `text` in a conversation.
    fn redact(&self, c: &str, text: &str) {
        let (id, log) = (ConversationId(c.into()), JsonlStore::new(&self.store));
        let blob = line_digest(text.as_bytes());
        let fence = log.acquire(&id).unwrap();
        LocalBlobStore::new(&self.store)
            .redact(&log, &id, fence, Timestamp::from_ms(200), &blob, "test")
            .unwrap();
        log.release(&id, fence).unwrap();
    }

    /// The conversation `c<n>`, the `n`th, that begins with `text`. If you
    /// `denied` a call in it, it has an outcome. With `snapshot` as its text
    /// its files are known.
    fn conversation(&self, n: u64, text: &str, denied: bool) {
        let (id, log) = (
            ConversationId(format!("c{n}")),
            JsonlStore::new(&self.store),
        );
        let blobs = LocalBlobStore::new(&self.store);
        let blob = |text: &str| blobs.put(text.as_bytes()).unwrap();
        let started = ConversationStarted {
            workspace: "/w".into(),
            snapshot: (text == "snapshot").then(|| Snapshot {
                commit: Some(self.snapshot()),
                ..Snapshot::default()
            }),
        };
        let mut all = vec![
            (None, Body::ConversationStarted(started)),
            (
                None,
                Body::InputUser(InputBody {
                    message: blob(text),
                }),
            ),
        ];
        if denied {
            let state = |state, verdict, why: Option<&str>| {
                let change = CallStateChange {
                    state,
                    verdict,
                    reason: why.map(Into::into),
                    deadline: (state == CallState::Asking).then(|| Timestamp::from_ms(9)),
                };
                (Some("1.1.1"), Body::CallState(change))
            };
            let declared = CallDeclared {
                tool: "shell".into(),
                claims: Claims {
                    reads: vec![],
                    writes: vec![],
                    risk: Risk::ReadOnly,
                },
                args: blob("{}"),
            };
            all.extend([
                (Some("1.1.1"), Body::CallDeclared(declared)),
                state(CallState::Deciding, None, None),
                state(CallState::Asking, Some(Decision::Ask), None),
                state(CallState::Refused, None, Some(DENIED_BY_YOU)),
            ]);
        }
        let fence = log.acquire(&id).unwrap();
        for (call, body) in all {
            let draft = EventDraft {
                ts: Timestamp::from_ms(1_800_000_000_000 + n),
                call: call.map(|c| CallId(c.into())),
                cand: None,
                by: By::Kernel,
                body,
            };
            log.append(&id, draft, fence).unwrap();
        }
        log.release(&id, fence).unwrap();
    }

    /// The gate window with how many cases each conversation has, or `None` if
    /// it is not open.
    fn window(&self, evidence: Evidence) -> Result<Option<Vec<(String, usize)>>, Error> {
        let text = fs::read_to_string(self.source.join("train.toml")).unwrap();
        // No recipe can say so yet.
        let mut recipe = Recipe::parse(&text).unwrap();
        recipe.gate.evidence = evidence;
        let record = Record::open(&self.store);
        let held = record.hold().unwrap();
        let cases = gate_cases(&self.source, &recipe, &held, Arc::new(NoKey), &mut |why| {
            self.told.borrow_mut().push(why)
        })?;
        let brief = |(c, cases): (ConversationId, Vec<_>)| (c.0, cases.len());
        Ok(cases.map(|all| all.into_iter().map(brief).collect()))
    }

    fn events(&self) -> Vec<Body> {
        let gate = JsonlStore::gate(&self.store);
        let events = gate.read(&ConversationId(GATE.into()), 1, u32::MAX);
        events.unwrap().into_iter().map(|e| e.body).collect()
    }

    /// The gate's record, a few words for each line.
    fn record(&self) -> Vec<String> {
        let names = |all: Vec<ConversationId>| {
            let all: Vec<_> = all.into_iter().map(|c| c.0).collect();
            all.join(",")
        };
        let line = |body| match body {
            Body::GateCases(c) => format!("{} {}", c.conversation.0, c.cases.len()),
            Body::GateOpened(o) => {
                let all = o.conversations.into_iter().map(|c| c.conversation);
                format!("opened {}", names(all.collect()))
            }
            Body::GateClosed(c) => format!("closed {:?} {}", c.reason, names(c.shown)),
            other => panic!("{other:?}"),
        };
        self.events().into_iter().map(line).collect()
    }

    /// The last line of what was tried.
    fn tried(&self) -> GateCases {
        let last = self.events().into_iter().rev().find_map(|body| match body {
            Body::GateCases(c) => Some(c),
            _ => None,
        });
        last.unwrap()
    }

    fn opened(&self) -> GateOpened {
        let last = self.events().into_iter().rev().find_map(|body| match body {
            Body::GateOpened(o) => Some(o),
            _ => None,
        });
        last.unwrap()
    }

    /// Writes to the gate's record by hand.
    fn write(&self, body: Body) {
        let (gate, id) = (JsonlStore::gate(&self.store), ConversationId(GATE.into()));
        let draft = EventDraft {
            ts: Timestamp::from_ms(1),
            call: None,
            cand: None,
            by: By::Kernel,
            body,
        };
        let fence = gate.acquire(&id).unwrap();
        gate.append(&id, draft, fence).unwrap();
        gate.release(&id, fence).unwrap();
    }

    /// All lines of the registry of artifacts.
    fn registry(&self) -> String {
        let id = ConversationId(REGISTRY.into());
        let events = JsonlStore::registry(&self.store).read(&id, 1, u32::MAX);
        let line = |e: types::Event| e.body.to_json().unwrap().to_string();
        events.unwrap().into_iter().map(line).collect()
    }

    /// Three conversations, of which the first two fill the gate window.
    fn full() -> World {
        let w = World::new((9, 0));
        w.conversation(1, "one", false);
        w.conversation(2, "two", false);
        w.conversation(3, "sealed", true);
        assert_eq!(
            w.window(FRESH).unwrap(),
            Some(window(&[("c1", 1), ("c2", 2)]))
        );
        w
    }
}

/// What the provider answers.
fn answers() -> String {
    let answer = |argv: [&str; 2], when: Value, prints: &str| json!({"argv": argv, "when": when, "stdout": prints});
    let mut answers = vec![answer(["echo", "old"], json!({}), "old\n")];
    for n in ["0\n", "1\n", "2\n"] {
        answers.push(answer(["cat", "n.txt"], json!({"n.txt": n}), n));
    }
    Value::from(answers).to_string()
}

fn window(all: &[(&str, usize)]) -> Vec<(String, usize)> {
    all.iter().map(|(c, n)| ((*c).into(), *n)).collect()
}

fn lines(all: &[&str]) -> Vec<String> {
    all.iter().map(|line| (*line).into()).collect()
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn cases_are_made_for_the_gate_window_alone_and_once() {
    let w = World::new((9, 0));
    for (n, text) in ["old", "good", "fails", "two", "passes"].iter().enumerate() {
        w.conversation(n as u64 + 1, text, true);
    }
    // The test window is the newest with an outcome, and what came after it.
    w.conversation(6, "sealed", true);
    w.conversation(7, "sealed too", false);
    let full = Some(window(&[("c2", 1), ("c3", 0), ("c4", 2), ("c5", 0)]));
    assert_eq!(w.window(FRESH).unwrap(), full);
    // From the newest on, and only until there are enough with a case.
    let lines = ["c5 0", "c4 2", "c3 0", "c2 1", "opened c2,c3,c4,c5"];
    assert_eq!(w.record(), lines);
    // The owner gets the words, and the record none of them: they have some of
    // the conversation.
    let told = w.told.borrow().clone();
    assert!(told[0].starts_with("the conversation `c5`: "), "{told:?}");
    assert!(
        told[0].ends_with("passes before anything was done"),
        "{told:?}"
    );
    let failed =
        "the conversation `c3`: plugin `fixture-case`: there is nothing to check in \"fails\"";
    assert_eq!(told[1..], [failed]);
    let why = w.events().into_iter().filter_map(|body| match body {
        Body::GateCases(c) => c.left_out.into_iter().next(),
        _ => None,
    });
    let left_out = |why, plugin: Option<&str>| GateLeftOut {
        why,
        plugin: plugin.map(Into::into),
    };
    let not_admitted = left_out(NoCase::NotAdmitted, None);
    let failed = left_out(NoCase::Failed, Some("fixture-case"));
    assert_eq!(why.collect::<Vec<_>>(), [not_admitted, failed]);
    let made = w.registry();
    for (c, there) in [
        ("c1", false),
        ("c2", true),
        ("c5", true),
        ("c6", false),
        ("c7", false),
    ] {
        assert_eq!(made.contains(&format!("\"{c}\"")), there, "{c}");
    }

    // The window is on disk with its cases and their plans. Nothing is made or
    // admitted again: no workspace can be opened now.
    let opened = w.opened();
    assert_eq!(opened.conversations[2].cases.len(), 2);
    assert_eq!(
        opened.conversations[0].cases[0].plan["provider"]["name"],
        "fixture"
    );
    assert!(opened.inputs.is_some());
    fs::remove_file(w.source.join("answers.json")).unwrap();
    assert_eq!(w.window(FRESH).unwrap(), full);
    assert_eq!(
        (w.record(), w.registry()),
        (lines.map(Into::into).into(), made)
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_window_that_is_not_full_goes_on_with_what_is_new() {
    let w = World::new((9, 0));
    w.conversation(1, "good", false);
    w.conversation(2, "fails", false);
    w.conversation(3, "good too", true);
    assert_eq!(w.window(FRESH).unwrap(), None);
    assert_eq!(w.window(FRESH).unwrap(), None);
    assert_eq!(w.record(), ["c2 0", "c1 1"]);
    // One more is sealed, and the one before it is not any more.
    w.conversation(4, "sealed", true);
    let full = Some(window(&[("c1", 1), ("c2", 0), ("c3", 1)]));
    assert_eq!(w.window(FRESH).unwrap(), full);
    assert_eq!(w.record(), ["c2 0", "c1 1", "c3 1", "opened c1,c2,c3"]);
}

/// With the replay too, an outcome is enough to count.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn with_the_replay_a_conversation_counts_without_a_case() {
    let w = World::new((9, 0));
    w.conversation(1, "older", true);
    w.conversation(2, "fails", true);
    w.conversation(3, "good", false);
    w.conversation(4, "fails", false);
    w.conversation(5, "sealed", true);
    let both = Evidence {
        replay: true,
        fresh: true,
    };
    let full = Some(window(&[("c2", 0), ("c3", 1), ("c4", 0)]));
    assert_eq!(w.window(both).unwrap(), full);
    assert_eq!(w.record(), ["c4 0", "c3 1", "c2 0", "opened c2,c3,c4"]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_calls_of_the_model_are_counted_for_each_call_and_the_next_goes_on() {
    let w = World::new((model().0, 1));
    w.conversation(1, "asks", false);
    w.conversation(2, "asks again", false);
    w.conversation(3, "sealed", true);
    // The first takes the one call. The second isn't tried without one.
    assert_eq!(w.window(FRESH).unwrap(), None);
    assert_eq!(w.record(), ["c2 1"]);
    let full = Some(window(&[("c1", 1), ("c2", 1)]));
    assert_eq!(w.window(FRESH).unwrap(), full);
    assert_eq!(w.record(), ["c2 1", "c1 1", "opened c1,c2"]);

    // What needs more than all of them never gets a case, and holds up nothing.
    let w = World::new((9, 0));
    w.conversation(1, "good", false);
    w.conversation(2, "asks", false);
    w.conversation(3, "sealed", true);
    assert_eq!(w.window(FRESH).unwrap(), None);
    assert_eq!(w.record(), ["c2 0", "c1 1"]);
    let budget = GateLeftOut {
        why: NoCase::Budget,
        plugin: Some("fixture-case".into()),
    };
    let first = w.events().remove(0);
    assert!(matches!(first, Body::GateCases(c) if c.left_out == [budget]));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_can_t_be_reached_is_not_taken_for_a_conversation_without_a_case() {
    // A model that is not there: nothing is written down.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr();
    let w = World::new((port.unwrap().port(), 9));
    w.conversation(1, "asks", false);
    w.conversation(2, "sealed", true);
    let e = w.window(FRESH).unwrap_err();
    assert!(matches!(e, Error::Unanswered(_)), "{e}");
    assert!(w.events().is_empty());
}

/// It is made once, whatever its model asks for, and is only admitted again. The
/// calls are there for the others.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_can_t_be_set_up_is_not_paid_again_and_holds_up_no_other() {
    let (port, asked) = model();
    let w = World::new((port, 1));
    w.conversation(1, "asks", false);
    w.conversation(2, "asks for two", false);
    w.conversation(3, "sealed", true);
    let answers = w.source.join("answers.json");
    let kept = fs::read(&answers).unwrap();
    fs::remove_file(&answers).unwrap();
    assert_eq!(w.window(FRESH).unwrap(), None);
    let tried = w.tried();
    assert_eq!((tried.cases.len(), tried.not_set_up.len()), (0, 2));
    assert!(tried.left_out.is_empty());
    let told = w.told.borrow().clone();
    assert!(told[0].contains("could not be set up"), "{told:?}");
    for _ in 0..3 {
        assert_eq!(w.window(FRESH).unwrap(), None);
        assert_eq!(
            (w.record(), asked.load(SeqCst)),
            (lines(&["c2 0", "c1 0"]), 2)
        );
    }
    fs::write(&answers, kept).unwrap();
    let full = Some(window(&[("c1", 1), ("c2", 2)]));
    assert_eq!(w.window(FRESH).unwrap(), full);
    let all = lines(&["c2 0", "c1 0", "c2 2", "c1 1", "opened c1,c2"]);
    assert_eq!((w.record(), asked.load(SeqCst)), (all, 2));
    assert!(w.tried().not_set_up.is_empty());
}

/// One that you take up again has other events, and maybe another case.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_conversation_that_goes_on_is_tried_again() {
    let w = World::new((9, 0));
    w.conversation(1, "good", false);
    w.conversation(2, "sealed", true);
    assert_eq!(w.window(FRESH).unwrap(), None);
    let before = w.tried();
    assert_eq!(before.head, 2);
    w.conversation(1, "more", false);
    assert_eq!(w.window(FRESH).unwrap(), None);
    assert_eq!((w.record(), w.tried().head), (lines(&["c1 1", "c1 1"]), 4));
    assert_ne!(w.tried().cases, before.cases);
    w.conversation(3, "sealed", true);
    let full = Some(window(&[("c1", 1), ("c2", 1)]));
    assert_eq!(w.window(FRESH).unwrap(), full);
    let opened = w.opened().conversations;
    let log = JsonlStore::new(&w.store);
    for c in opened {
        assert_eq!(c.head, log.head(&c.conversation).unwrap());
    }
}

/// The text of a file that a conversation started from can be redacted in
/// another one. Nothing of the case is revoked then.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_case_with_a_file_that_was_redacted_is_gone_and_holds_up_nothing() {
    // In a window that is open.
    let w = World::new((9, 0));
    w.conversation(1, "snapshot", false);
    w.conversation(2, "good", false);
    w.conversation(3, "sealed", true);
    let full = Some(window(&[("c1", 1), ("c2", 1)]));
    assert_eq!(w.window(FRESH).unwrap(), full);
    assert_eq!(w.window(FRESH).unwrap(), full);
    w.redact("c3", "sealed");
    assert_eq!(w.window(FRESH).unwrap(), None);
    assert_eq!(w.record()[3..], ["closed Changed c1,c2"]);
    // The next one is made of what came since.
    w.conversation(4, "other", false);
    w.conversation(5, "another", false);
    w.conversation(6, "last", true);
    let next = Some(window(&[("c4", 1), ("c5", 1)]));
    assert_eq!(w.window(FRESH).unwrap(), next);

    // Snapshots that can't be read say nothing of a case: neither of one in a
    // window, nor of one that was made and not admitted yet.
    let w = World::new((9, 0));
    w.conversation(1, "snapshot", false);
    w.conversation(2, "good", false);
    let (repo, away) = (w.store.join("snapshots.git"), w.store.join("away"));
    fs::rename(&repo, &away).unwrap();
    w.conversation(3, "sealed", true);
    assert_eq!(w.window(FRESH).unwrap(), None);
    assert_eq!(
        (w.record(), w.tried().not_set_up.len()),
        (lines(&["c2 1", "c1 0"]), 1)
    );
    fs::rename(&away, &repo).unwrap();
    let full = Some(window(&[("c1", 1), ("c2", 1)]));
    assert_eq!(w.window(FRESH).unwrap(), full);
    fs::rename(&repo, &away).unwrap();
    let e = w.window(FRESH).unwrap_err();
    assert!(matches!(e, Error::Snapshot(_)), "{e}");
    fs::rename(&away, &repo).unwrap();
    assert_eq!(w.window(FRESH).unwrap(), full);
    let all = ["c2 1", "c1 0", "c1 1", "opened c1,c2"];
    assert_eq!(w.record(), all);

    // In one that is not full yet.
    let w = World::new((9, 0));
    w.conversation(1, "snapshot", false);
    w.conversation(2, "sealed", true);
    assert_eq!(w.window(FRESH).unwrap(), None);
    w.redact("c2", "sealed");
    for _ in 0..2 {
        assert_eq!(w.window(FRESH).unwrap(), None);
        assert_eq!(w.record(), ["c1 1", "c1 0"]);
    }
}

/// Other makers may make a case where the ones before made none.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_conversation_is_tried_again_with_another_plugin() {
    let w = World::new((9, 0));
    w.conversation(1, "good", false);
    w.conversation(2, "sealed", true);
    assert_eq!(w.window(FRESH).unwrap(), None);
    let before = w.tried();
    let built = |name: &str| w.source.join(format!("plugins/{name}.wasm"));
    fs::copy(built("fixture-first"), built("fixture-case")).unwrap();
    git(&w.source, &["commit", "-qam", "another"]);
    assert_eq!(w.window(FRESH).unwrap(), None);
    let makers = w.tried().with;
    assert_ne!(makers, before.with);
    assert_eq!(w.record(), ["c1 1", "c1 0"]);
    // So may another resolver, and another recipe.
    let mut build = fs::read(built("resolve-first")).unwrap();
    build.extend([0, 2, 1, b'x']);
    fs::write(built("resolve-first"), build).unwrap();
    git(&w.source, &["commit", "-qam", "another resolver"]);
    assert_eq!(w.window(FRESH).unwrap(), None);
    let resolver = w.tried().with;
    w.change("train.toml", "cap = 1", "cap = 2");
    assert_eq!(w.window(FRESH).unwrap(), None);
    let recipe = w.tried().with;
    assert_eq!(w.record().len(), 4);
    assert!(resolver != makers && recipe != resolver && recipe != makers);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_window_closes_if_something_that_it_froze_changed() {
    let closes = |w: &World, why: GateClosing| {
        w.window(FRESH).unwrap();
        let last = format!("closed {why:?} c1,c2");
        assert_eq!(w.record()[3..], [last]);
        // What it held is shown.
        let placed = harness::windows(&w.source).unwrap();
        let held = placed.iter().filter(|p| p.window >= Window::Gate);
        assert!(held.clone().all(|p| p.id.0 == "c3"), "{placed:?}");
    };
    // The settings of the model, and the build of what grades.
    let w = World::full();
    w.change("eft.toml", "max_tokens = 256", "max_tokens = 255");
    closes(&w, GateClosing::Changed);
    let w = World::full();
    let grades = w.source.join("plugins/grade-tests.wasm");
    let mut build = fs::read(&grades).unwrap();
    // An empty custom section, named `x`: the same program in another build.
    build.extend([0, 2, 1, b'x']);
    fs::write(grades, build).unwrap();
    git(&w.source, &["commit", "-qam", "another build"]);
    closes(&w, GateClosing::Changed);
    // A case is gone, with its conversation or with a part of that.
    let w = World::full();
    w.redact("c1", "one");
    closes(&w, GateClosing::Changed);
    let w = World::full();
    harness::delete(&w.store, &ConversationId("c1".into())).unwrap();
    closes(&w, GateClosing::Changed);
    // Another provider would need another plan.
    let w = World::full();
    let mut opened = w.opened();
    opened.conversations[1].cases[1].plan["provider"]["version"] = json!("0");
    w.write(Body::GateClosed(GateClosed {
        reason: GateClosing::Queries,
        shown: vec![],
    }));
    w.write(Body::GateOpened(opened));
    w.window(FRESH).unwrap();
    assert_eq!(w.record()[5..], ["closed Changed c1,c2"]);
    // The recipe.
    let w = World::full();
    w.change("train.toml", "cap = 1", "cap = 2");
    closes(&w, GateClosing::Recipe);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_window_stays_open_whatever_else_changes() {
    let w = World::full();
    let full = w.window(FRESH).unwrap();
    // The plugins of the agent are what a candidate changes, and what made the
    // cases has no more to do.
    w.change("eft.toml", "policies = [\"policy-base\"]", "policies = []");
    let built = |name: &str| w.source.join(format!("plugins/{name}.wasm"));
    fs::copy(built("fixture-first"), built("fixture-case")).unwrap();
    git(&w.source, &["commit", "-qam", "another"]);
    // What comes after waits.
    w.conversation(4, "good", true);
    w.conversation(5, "good", true);
    assert_eq!(w.window(FRESH).unwrap(), full);
    // Nor does a store say anything of a case while it can't be read.
    let blobs = LocalBlobStore::new(w.store.join(REGISTRY));
    let blob = blobs.path(&line_digest(b"0\n")).unwrap();
    fs::remove_file(&blob).unwrap();
    fs::create_dir(&blob).unwrap();
    assert!(w.window(FRESH).is_err());
    assert_eq!(w.record().len(), 3);
    fs::remove_dir(&blob).unwrap();
    fs::write(&blob, "0\n").unwrap();
    assert_eq!(w.window(FRESH).unwrap(), full);
    assert_eq!(w.record().len(), 3);
}
