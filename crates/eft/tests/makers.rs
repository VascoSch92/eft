//! What the plugins of a recipe make from a conversation, and what they
//! can't. `fixture-told` does what a task that it gets tells it to, so a test
//! says what a plugin tries. The home is a temporary directory, and the model
//! a local server.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use event_log::{BlobStore, EventDraft, JsonlStore, LocalBlobStore, LogStore, REGISTRY};
use gateway::{Secret, Secrets};
use harness::{Contents, Error, Index, Input, Makers, Runs};
use host::Reading;
use kernel::Window;
use serde_json::{Value, json};
use train::{Access, Draft, NewFile, Origin, Record, Registry};
use types::{
    ArtifactKind, ArtifactRef, BlobRef, Body, By, CallDeclared, CallId, Claims, Commit,
    ConversationId, ConversationStarted, Digest, InputBody, Risk, Snapshot, Timestamp,
};

use ArtifactKind::{Environment, Task, Trajectory, Verifier};

struct NoKey;

impl Secrets for NoKey {
    fn resolve(&self, _: &str) -> Option<Secret> {
        None
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

const PLUGINS: [&str; 8] = [
    "context-basic",
    "policy-base",
    "model-http",
    "fixture-prefixes",
    "fixture-first",
    "fixture-asks",
    "fixture-told",
    "resolve-first",
];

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

/// An agent, and the store of its conversations.
struct World {
    _tmp: tempfile::TempDir,
    source: PathBuf,
    store: PathBuf,
}

impl World {
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let (source, store) = (tmp.path().join("source"), tmp.path().join("store"));
        fs::create_dir_all(source.join("plugins")).unwrap();
        let built = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/target/components");
        for name in PLUGINS {
            let from = built.join(format!("{}.wasm", name.replace('-', "_")));
            fs::copy(from, source.join(format!("plugins/{name}.wasm")))
                .expect("run plugins/build.sh first");
        }
        git(&source, &["init", "-q", "-b", "main"]);
        World {
            _tmp: tmp,
            source,
            store,
        }
    }

    /// The makers of a recipe with these, whose model is at `port` and may be
    /// asked `calls` times.
    fn makers(&self, transformers: &[&str], generators: &[&str], model: (u16, u32)) -> Makers {
        let (port, calls) = model;
        let names = |all: &[&str]| {
            json!(
                all.iter()
                    .map(|n| format!("plugins/{n}"))
                    .collect::<Vec<_>>()
            )
        };
        let manifest = format!(
            "store = \"../store\"\n[plugins]\nmessages = \"context-basic\"\n\
             policies = [\"policy-base\"]\ntools = []\nmodels = [\"model-http\"]\n\
             [model]\nadapter = \"model-http\"\nname = \"scripted\"\n\
             url = \"http://127.0.0.1:{port}/v1/chat/completions\"\nmax_tokens = 256\n\
             context_tokens = 32000\n[budget]\nmodel_calls = 9\n"
        );
        let recipe = format!(
            "[objective]\noutcomes = [\"denied_refused\"]\n[windows]\ndev = 1\ngate = 1\ntest = 1\n\
             [gate]\nrule = \"net_gain >= 1\"\nregressions = 0\nreproduce = 1\ncap = 1\nqueries = 1\n\
             [plugins]\nattributor = \"plugins/none\"\nsearch = \"plugins/none\"\n\
             transformers = {}\ngenerators = {}\n[budget]\nmodel_calls = {calls}\n",
            names(transformers),
            names(generators),
        );
        fs::write(self.source.join("eft.toml"), manifest).unwrap();
        fs::write(self.source.join("train.toml"), recipe).unwrap();
        git(&self.source, &["add", "."]);
        git(&self.source, &["commit", "-q", "-m", "version"]);
        Makers::open(&self.source, Box::new(NoKey)).unwrap()
    }

    fn told(&self) -> Makers {
        self.makers(&[], &["fixture-told"], (9, 0))
    }

    fn blob(&self, text: &str) -> BlobRef {
        LocalBlobStore::new(&self.store)
            .put(text.as_bytes())
            .unwrap()
    }

    fn append(&self, c: &str, call: Option<&str>, body: Body) {
        let (id, log) = (ConversationId(c.into()), JsonlStore::new(&self.store));
        let draft = EventDraft {
            ts: Timestamp::from_ms(100),
            call: call.map(|c| CallId(c.into())),
            cand: None,
            by: By::Kernel,
            body,
        };
        let fence = log.acquire(&id).unwrap();
        log.append(&id, draft, fence).unwrap();
        log.release(&id, fence).unwrap();
    }

    /// The conversation `c` with these messages, as a trajectory.
    fn conversation(&self, c: &str, messages: &[&str]) -> ArtifactRef {
        self.started_with(c, messages, None)
    }

    /// The same, which started from the files of a commit.
    fn started_with(&self, c: &str, messages: &[&str], commit: Option<Commit>) -> ArtifactRef {
        let snapshot = commit.is_some().then(|| Snapshot {
            commit,
            ..Snapshot::default()
        });
        let started = ConversationStarted {
            workspace: "/w".into(),
            snapshot,
        };
        self.append(c, None, Body::ConversationStarted(started));
        for text in messages {
            let message = self.blob(text);
            self.append(c, None, Body::InputUser(InputBody { message }));
        }
        let last = messages.len() as u64 + 1;
        let id = ConversationId(c.into());
        Registry::open(&self.store).record(&id, 1, last).unwrap()
    }

    fn access(&self, host: bool, all: &[(&str, Window)]) -> Access {
        let placed = |(c, window): &(&str, Window)| train::Placed {
            id: ConversationId((*c).into()),
            counts: true,
            window: *window,
            began: Timestamp::from_ms(100),
        };
        let placed: Vec<_> = all.iter().map(placed).collect();
        let record = Record::open(&self.store);
        let held = record.hold().unwrap();
        let access = if host { Access::host } else { Access::search };
        access(&held, &placed).unwrap()
    }

    /// As eft itself reads the conversation `c`.
    fn host(&self) -> Access {
        self.access(true, &[("c", Window::Train), ("held", Window::Gate)])
    }

    /// Adds an artifact to the family of `of`.
    fn add(&self, of: &ArtifactRef, kind: ArtifactKind, body: Value, file: &str) -> ArtifactRef {
        let files = (!file.is_empty()).then(|| NewFile {
            path: "a.txt".into(),
            data: file.into(),
            executable: false,
        });
        let draft = Draft {
            kind,
            schema: 1,
            body: body.to_string(),
            files: files.into_iter().collect(),
        };
        let registry = Registry::open(&self.store);
        registry
            .add(draft, Origin::Parents(vec![of.clone()]))
            .unwrap()
    }

    /// One call of `fixture-told`, which gets `inputs` and does `steps`. What
    /// each step returned, or why nothing was made. Then nothing is left of
    /// the call.
    fn tells(
        &self,
        makers: &Makers,
        inputs: &[&ArtifactRef],
        steps: Value,
    ) -> Result<(Vec<Value>, Vec<ArtifactRef>), String> {
        let does = self.add(inputs[0], Task, json!({ "do": steps.to_string() }), "");
        let mut all: Vec<_> = inputs.iter().map(|r| (*r).clone()).collect();
        all.push(does);
        let (lines, blobs) = self.kept();
        let host = self.host();
        match makers.make(&host, "fixture-told", &all, 1) {
            Ok(mut made) => {
                let said = made.pop().unwrap();
                let body = makers.registry().get(&host, &said).unwrap().body;
                let body: Value = serde_json::from_str(&body).unwrap();
                Ok((body["said"].as_array().unwrap().clone(), made))
            }
            Err(Error::Makes(name, why)) => {
                assert_eq!(name, "fixture-told");
                assert_eq!(self.kept(), (lines, blobs), "{why}");
                Err(why)
            }
            Err(e) => panic!("{e}"),
        }
    }

    /// How many lines the registry has, and how many blobs.
    fn kept(&self) -> (u64, usize) {
        fn files(dir: &Path) -> usize {
            let entries = fs::read_dir(dir).into_iter().flatten().flatten();
            let count = |e: fs::DirEntry| match e.path() {
                path if path.is_dir() => files(&path),
                _ => 1,
            };
            entries.map(count).sum()
        }
        let log = JsonlStore::registry(&self.store);
        let lines = log.head(&ConversationId(REGISTRY.into())).unwrap();
        (lines, files(&self.store.join("registry/blobs")))
    }

    fn redact(&self, c: &str, text: &str) {
        let (log, blobs) = (
            JsonlStore::new(&self.store),
            LocalBlobStore::new(&self.store),
        );
        let id = ConversationId(c.into());
        let fence = log.acquire(&id).unwrap();
        let ts = Timestamp::from_ms(200);
        let blob = event_log::line_digest(text.as_bytes());
        blobs.redact(&log, &id, fence, ts, &blob, "test").unwrap();
        log.release(&id, fence).unwrap();
    }
}

/// A model that gives `reply` to every request, until the test ends. It
/// keeps what it was asked.
fn serve(reply: &'static str) -> (u16, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let keep = asked.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (mut head, mut byte) = (Vec::new(), [0u8; 1]);
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "));
            let mut body = vec![0; len.unwrap().trim().parse().unwrap()];
            stream.read_exact(&mut body).unwrap();
            keep.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            let reply =
                json!({"choices": [{"message": {"content": reply}, "finish_reason": "stop"}],
                               "usage": {"prompt_tokens": 1, "completion_tokens": 1}})
                .to_string();
            let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close";
            let len = reply.len();
            write!(stream, "{head}\r\ncontent-length: {len}\r\n\r\n{reply}").unwrap();
        }
    });
    (port, asked)
}

fn prompts(makers: &Makers, access: &Access, all: &[ArtifactRef]) -> Vec<String> {
    let tasks = all.iter().filter(|r| r.kind == Task);
    let prompt = |r: &ArtifactRef| {
        let body = makers.registry().get(access, r).unwrap().body;
        let body: Value = serde_json::from_str(&body).unwrap();
        body["prompt"].as_str().unwrap().to_string()
    };
    tasks.map(prompt).collect()
}

fn step(name: &str, r: &ArtifactRef, rest: Value) -> Value {
    let mut step = json!({"do": name, "kind": r.kind, "digest": r.digest,
                          "start": 0, "limit": 99, "max": 99});
    for (key, value) in rest.as_object().unwrap() {
        step[key] = value.clone();
    }
    step
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn another_binding_in_the_recipe_makes_other_examples() {
    let w = World::new();
    let input = w.conversation("c", &["fix the sum", "no, that way", "thanks"]);
    let host = w.host();
    let (port, asked) = serve("sum it\nadd it up");

    // The first message is the task.
    let makers = w.makers(&[], &["fixture-first"], (port, 5));
    let from = std::slice::from_ref(&input);
    let made = makers.make_all(&host, from, 7).unwrap();
    assert_eq!(prompts(&makers, &host, &made), ["fix the sum"]);
    let first = &made[0];
    let manifest = makers.registry().get(&host, first).unwrap().manifest;
    let maker = manifest.maker.unwrap();
    assert_eq!((&*maker.plugin, maker.seed), ("fixture-first", 7));
    let wasm = fs::read(w.source.join("plugins/fixture-first.wasm")).unwrap();
    assert_eq!(maker.artifact, event_log::line_digest(&wasm));
    assert_eq!(maker.config, json!({}));
    assert_eq!(manifest.parents[0].artifact, input);
    assert_eq!(manifest.parents[0].events, Some((1, 4)));
    // The same call makes the same again, and nothing new.
    let kept = w.kept();
    assert_eq!(makers.make_all(&host, from, 7).unwrap(), made);
    assert_eq!(w.kept(), kept);

    // Another strategy makes several from what is there: the task, and in the
    // order of the recipe that is there only once it was made.
    let makers = w.makers(&[], &["fixture-asks", "fixture-first"], (port, 5));
    let made = makers.make_all(&host, from, 7).unwrap();
    assert_eq!(made, std::slice::from_ref(first));
    assert!(asked.lock().unwrap().is_empty());
    let makers = w.makers(&[], &["fixture-first", "fixture-asks"], (port, 5));
    let made = makers.make_all(&host, from, 7).unwrap();
    assert_eq!(
        prompts(&makers, &host, &made),
        ["fix the sum", "sum it", "add it up"]
    );
    let request = asked.lock().unwrap().remove(0);
    assert!(request.to_string().contains("fix the sum"), "{request}");
    let manifest = makers.registry().get(&host, &made[2]).unwrap().manifest;
    assert_eq!(manifest.parents[0].artifact, *first);
    assert_eq!(manifest.maker.unwrap().config, json!({"model": "scripted"}));

    // And from an environment alone, with no trajectory.
    let environment = w.add(&input, Environment, json!({"requires": ["cobol"]}), "");
    let made = makers.make_all(&host, &[environment], 7).unwrap();
    assert_eq!(prompts(&makers, &host, &made), ["sum it", "add it up"]);
    let request = asked.lock().unwrap().remove(0);
    assert!(request.to_string().contains("cobol"), "{request}");

    // A transformer first: a trajectory up to each message but the first.
    let makers = w.makers(&["fixture-prefixes"], &["fixture-told"], (port, 0));
    let does = w.add(
        &input,
        Task,
        json!({"do": json!([step("events", &input, json!({}))]).to_string()}),
        "",
    );
    let made = makers.make_all(&host, &[input.clone(), does], 7).unwrap();
    let kinds: Vec<_> = made.iter().map(|r| r.kind).collect();
    assert_eq!(kinds, [Trajectory, Trajectory, Task]);
    let registry = makers.registry();
    let all = registry.events(&host, &input, 1, 99).unwrap();
    for (prefix, len) in made.iter().zip([2, 3]) {
        // The host wrote what the plugin did not see of an event.
        assert_eq!(registry.events(&host, prefix, 1, 99).unwrap(), all[..len]);
        registry.verify(prefix).unwrap();
    }
    // The generator got them all.
    let told = registry.get(&host, &made[2]).unwrap().manifest.parents;
    assert!(
        made[..2]
            .iter()
            .all(|r| told.iter().any(|p| p.artifact == *r))
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_call_that_does_what_it_may_not_leaves_nothing() {
    let w = World::new();
    let input = w.conversation("c", &["fix it"]);
    let held = w.conversation("held", &["held back"]);
    let (port, asked) = serve("ok");
    let makers = w.makers(&[], &["fixture-told", "fixture-first"], (port, 2));
    let good = json!({"do": "draft", "kind": "task", "body": {"prompt": "good"}});
    let draft = |kind: &str, rest: Value| {
        let mut draft = json!({"do": "draft", "kind": kind, "body": {}});
        for (key, value) in rest.as_object().unwrap() {
            draft[key] = value.clone();
        }
        draft
    };
    let fails = |step: Value| {
        let steps = json!([good, step]);
        w.tells(&makers, &[&input], steps).unwrap_err()
    };
    let (ok, _) = w.tells(&makers, &[&input], json!([good])).unwrap();
    assert_eq!(ok, [Value::Null]);

    // It does not say that it makes an environment.
    assert!(fails(draft("environment", json!({}))).contains("Environment"));
    // Neither registry nor contract takes these.
    fails(draft("trajectory", json!({})));
    fails(draft("task", json!({"path": "../x", "files": 1})));
    // Too many, and too large. One draft is what the calls returned.
    fails(draft("task", json!({"times": 15})));
    fails(draft(
        "task",
        json!({"path": "f", "files": 2, "bytes": 8 << 20}),
    ));
    fails(draft("task", json!({"path": "f", "files": 1100})));
    let (_, made) = w
        .tells(
            &makers,
            &[&input],
            json!([draft("task", json!({"times": 15}))]),
        )
        .unwrap();
    assert_eq!(made.len(), 15);
    // What it may not read looks the same, whatever it is: held back, not
    // there, or there and no input. And it is known that it asked.
    let environment = w.add(&input, Environment, json!({}), "text");
    let none = ArtifactRef {
        kind: Trajectory,
        digest: Digest(format!("sha256:{}", "0".repeat(64))),
    };
    let odd = ArtifactRef {
        kind: Trajectory,
        digest: Digest("../../x".into()),
    };
    let mut said = Vec::new();
    for other in [&held, &none, &odd, &environment] {
        for way in ["get", "events", "files", "read"] {
            said.push(fails(step(way, other, json!({"path": "a.txt"}))));
        }
    }
    said.dedup();
    assert_eq!(said, ["it asked for an artifact that it may not read"]);
    // 64 MiB is all that it reads, and to ask for a file that is not there
    // counts for 16 KiB: so does the task that tells it.
    let large = w.add(&input, Environment, json!({}), &"x".repeat(33 << 20));
    let read = |max: u64| step("read", &large, json!({"path": "a.txt", "max": max}));
    let nothing = || step("read", &large, json!({"path": "no"}));
    let mut steps = vec![read(33 << 20), read((31 << 20) - (64 << 10))];
    steps.extend([nothing(), nothing(), nothing()]);
    w.tells(&makers, &[&input, &large], json!(steps)).unwrap();
    steps.push(nothing());
    let why = w
        .tells(&makers, &[&input, &large], json!(steps))
        .unwrap_err();
    assert!(why.contains("it read more than"), "{why}");
    assert!(!why.contains("wasm"), "{why}");
    // No end, which its fuel or its time stops.
    let why = fails(json!({"do": "loop"}));
    assert!(why.contains("out of"), "{why}");
    // The model answers twice, whoever asks. Then it can't go on without it.
    assert_eq!(asked.lock().unwrap().len(), 0);
    let ask = json!({"do": "ask"});
    let (said, _) = w.tells(&makers, &[&input], json!([ask])).unwrap();
    assert_eq!(said, ["ok"]);
    let why = w
        .tells(&makers, &[&input], json!([good, ask, ask]))
        .unwrap_err();
    assert!(why.contains("the budget of model calls is spent"), "{why}");
    assert_eq!(asked.lock().unwrap().len(), 2);
    // Nor if the model does not answer: nobody listens there.
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr();
    let port = port.unwrap().port();
    let deaf = w.makers(&[], &["fixture-told"], (port, 9));
    w.tells(&deaf, &[&input], json!([good, ask])).unwrap_err();

    // It gets only what it takes, all of it of one family.
    let host = w.host();
    let kept = w.kept();
    let other = w.conversation("held", &[]);
    for (name, inputs, says) in [
        (
            "fixture-first",
            vec![environment.clone()],
            "it does not take",
        ),
        ("fixture-first", vec![input.clone(), other], "one source"),
        ("fixture-first", vec![none], "no such artifact"),
        ("fixture-first", vec![], "made from nothing"),
        ("fixture-none", vec![input.clone()], "of that name"),
    ] {
        let why = makers.make(&host, name, &inputs, 1).unwrap_err();
        assert!(why.to_string().contains(says), "{name}: {why}");
    }
    let search = w.access(false, &[("c", Window::Train), ("held", Window::Gate)]);
    let made = makers.make(&search, "fixture-first", &[held], 1);
    let why = made.unwrap_err().to_string();
    assert!(why.ends_with("there is no such artifact to read"), "{why}");
    assert_eq!(w.kept().0, kept.0 + 1);
}

/// All in one family make 64 at most, however the recipe multiplies them.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_variants_of_a_family_have_a_limit() {
    let w = World::new();
    let texts: Vec<String> = (0..10).map(|i| format!("message {i}")).collect();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let input = w.conversation("c", &texts);
    let host = w.host();
    let count = |makers: &Makers| {
        let all = makers.registry().find(&host, Window::Train, Trajectory);
        all.unwrap().len()
    };
    // 9, and then the shorter ones of each of these, which are others: they
    // are made from another.
    let from = [input];
    let twice = w.makers(&["fixture-prefixes", "fixture-prefixes"], &[], (9, 0));
    assert_eq!(twice.make_all(&host, &from, 1).unwrap().len(), 9 + 36);
    let thrice = w.makers(&["fixture-prefixes"; 3], &[], (9, 0));
    let made = thrice.make_all(&host, &from, 1).unwrap_err().to_string();
    assert!(made.contains("may be made"), "{made}");
    assert!(count(&thrice) <= 1 + 64);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_plugin_is_shown_the_text_of_what_it_may_read_and_no_other() {
    let w = World::new();
    let long = "é".repeat(200 << 10);
    let input = w.conversation("c", &["fix it", &long]);
    let args = w.blob("{\"command\": \"ls\"}");
    let whole = w.blob(&"w".repeat(9 << 10));
    for (tool, args) in [("shell", args), (agent_loop::MODEL_TOOL, whole)] {
        let claims = Claims {
            reads: vec![],
            writes: vec![],
            risk: Risk::ReadOnly,
        };
        let declared = CallDeclared {
            tool: tool.into(),
            claims,
            args,
        };
        w.append("c", Some("1.1.1"), Body::CallDeclared(declared));
    }
    let id = ConversationId("c".into());
    let all = Registry::open(&w.store).record(&id, 1, 5).unwrap();
    let makers = w.told();
    let shown = |r: &ArtifactRef, start: u64, limit: u32| -> Vec<Value> {
        let steps = json!([step("events", r, json!({"start": start, "limit": limit}))]);
        let (said, _) = w.tells(&makers, &[r], steps).unwrap();
        said[0].as_array().unwrap().clone()
    };
    let body = |e: &Value| -> Value { serde_json::from_str(e["body"].as_str().unwrap()).unwrap() };

    let events = shown(&all, 0, 99);
    let seqs: Vec<_> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5]);
    assert_eq!(body(&events[1])["message"]["text"], "fix it");
    // A long one is cut, and says how long it is.
    let message = &body(&events[2])["message"];
    let text = message["text"].as_str().unwrap();
    assert!(text.len() <= 256 << 10 && long.starts_with(text));
    assert_eq!(message["size"], long.len());
    assert_eq!(body(&events[3])["args"]["text"], "{\"command\": \"ls\"}");
    assert_eq!(events[3]["call"], "1.1.1");
    assert_eq!(body(&events[4])["args"]["text"], "w".repeat(8 << 10));
    // From a number on, and no event of the conversation after the part that
    // it is.
    assert_eq!(shown(&all, 4, 1).len(), 1);
    assert_eq!(shown(&input, 3, 99).len(), 1);
    assert_eq!(shown(&input, 4, 99).len(), 0);

    // What there is to know of an environment, and no files that are not
    // known of a trajectory.
    let environment = w.add(&all, Environment, json!({"x": 1}), "text");
    let steps = json!([
        step("get", &environment, json!({})),
        step("files", &environment, json!({})),
        step(
            "read",
            &environment,
            json!({"path": "a.txt", "start": 1, "max": 2})
        ),
        step("read", &environment, json!({"path": "b.txt"})),
        step("events", &environment, json!({})),
        step("files", &all, json!({})),
    ]);
    let (said, _) = w.tells(&makers, &[&environment, &all], steps).unwrap();
    let got = json!({"body": "{\"x\":1}", "parents": [["trajectory", all.digest]]});
    let rest = [
        json!([["a.txt", 4]]),
        json!("ex"),
        Value::Null,
        Value::Null,
        Value::Null,
    ];
    assert_eq!((&said[0], &said[1..]), (&got, &rest[..]));
    let own = w.add(&all, Trajectory, json!({"source": "fresh"}), "text");
    let steps = json!([step("files", &own, json!({}))]);
    let (said, _) = w.tells(&makers, &[&own], steps).unwrap();
    assert_eq!(said, [json!([["a.txt", 4]])]);

    // Long pages end early, and the next goes on. All of it is there.
    let texts: Vec<String> = (0..9).map(|i| i.to_string().repeat(200 << 10)).collect();
    let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
    let many = w.conversation("held", &texts);
    let (mut next, mut pages) = (1, 0);
    loop {
        let page = shown(&many, next, 99);
        let Some(last) = page.last() else { break };
        assert_eq!(page[0]["seq"], next);
        next = last["seq"].as_u64().unwrap() + 1;
        pages += 1;
    }
    assert_eq!((next, pages), (11, 2));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_draft_can_not_change_the_text_of_an_event_or_name_one_that_it_did_not_read() {
    let w = World::new();
    let input = w.conversation("c", &["fix it", "again"]);
    w.conversation("held", &["held back"]);
    let makers = w.told();
    let read = step("events", &input, json!({"limit": 2}));
    let tries = |event: Value| {
        let body = json!({"source": "derived", "events": [event]});
        let draft = json!({"do": "draft", "kind": "trajectory", "body": body});
        w.tells(&makers, &[&input], json!([read, draft]))
    };
    let message = |text: &str| json!(event_log::line_digest(text.as_bytes()));
    let made = tries(json!({"seq": 2})).unwrap().1.remove(0);
    let host = w.host();
    let events = makers.registry().events(&host, &made, 1, 9).unwrap();
    assert_eq!(
        events,
        makers.registry().events(&host, &input, 2, 1).unwrap()
    );
    // It may say something else of its own, with what it read.
    let steered = tries(json!({"seq": 2, "kind": "input.steer"})).unwrap().1;
    let events = makers.registry().events(&host, &steered[0], 1, 9).unwrap();
    assert_eq!((events[0].kind(), events[0].seq), ("input.steer", 2));

    for event in [
        // It would look changed and not be: whoever reads it gets the blob's.
        json!({"seq": 2, "body": {"message": {"blob": message("fix it"), "size": 6, "text": "x"}}}),
        json!({"seq": 3}),
        json!({"seq": 9}),
        json!({"seq": 2, "conversation": "held"}),
        json!({"seq": 2, "body": {"message": {"blob": message("again"), "size": 5}}}),
        json!({"seq": 2, "body": {"message": {"blob": message("held back"), "size": 9}}}),
        json!({"seq": 2, "body": {"message": [message("held back"), 9]}}),
        json!({"seq": 2, "kind": "x", "body": {"y": {"blob": message("held back")}}}),
    ] {
        let why = tries(event.clone()).unwrap_err();
        assert!(!why.contains("held"), "{event}: {why}");
    }
}

/// What a redaction or a deletion takes away is not there at the next read,
/// also for what was made from it and in a call that began before.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_was_revoked_is_shown_to_no_plugin() {
    for deletes in [false, true] {
        let w = World::new();
        let input = w.conversation("c", &["fix it", "a secret"]);
        // Another conversation has the same text.
        let same = w.conversation("held", &["a secret"]);
        let host = w.host();
        let makers = w.makers(&["fixture-prefixes"], &["fixture-first"], (9, 0));
        let mut made = makers
            .make_all(&host, std::slice::from_ref(&input), 1)
            .unwrap();
        let by = train::Maker {
            plugin: "p".into(),
            artifact: Digest(String::new()),
            config: json!({}),
            seed: 1,
        };
        let inputs = std::slice::from_ref(&input);
        let began = makers.registry().making(host.clone(), by, inputs).unwrap();
        let shown = began.shown(&input, 1, 9, 1 << 20, &|_, _| false).unwrap();
        assert!(shown[2].1.contains("a secret"));
        // One event at least, and then as many as fit.
        assert_eq!(
            began.shown(&input, 1, 9, 0, &|_, _| false).unwrap().len(),
            0
        );
        assert_eq!(
            began.shown(&input, 1, 9, 1, &|_, _| false).unwrap().len(),
            1
        );

        match deletes {
            true => harness::delete(&w.store, &ConversationId("c".into())).unwrap(),
            false => w.redact("c", "a secret"),
        }
        let none = began
            .shown(&input, 1, 9, 1 << 20, &|_, _| false)
            .unwrap_err()
            .to_string();
        assert_eq!(none, "there is no such artifact to read");
        assert!(began.finish(vec![]).is_err());
        made.push(input);
        if !deletes {
            made.push(same);
        }
        for r in &made {
            // The shorter trajectories have no part of what was redacted, but
            // they were made from what has.
            let name = if r.kind == Trajectory {
                "fixture-first"
            } else {
                continue;
            };
            let why = makers.make(&host, name, std::slice::from_ref(r), 1);
            let why = why.unwrap_err().to_string();
            assert!(why.ends_with("there is no such artifact to read"), "{why}");
        }
        if deletes {
            // No text of it is left, wherever a call put it.
            let out = Command::new("grep")
                .args(["-rlE", "fix it"])
                .arg(&w.store)
                .output()
                .unwrap();
            assert!(out.stdout.is_empty(), "{out:?}");
        }
    }
}

/// The files that a conversation started from are read from the store of the
/// snapshots, also by way of a trajectory that was made from it.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_files_that_a_conversation_started_from_can_be_read() {
    let w = World::new();
    let snapshots = w.store.join("snapshots.git");
    fs::create_dir_all(w.store.join("files")).unwrap();
    let files = w.store.join("files");
    fs::write(files.join("a b.txt"), "0123456789").unwrap();
    fs::write(files.join("old"), "a secret").unwrap();
    fs::create_dir(files.join(".aws")).unwrap();
    fs::write(files.join(".aws/config"), "T0KEN").unwrap();
    symlink("/etc/hosts", files.join("link")).unwrap();
    git(&files, &["init", "-q"]);
    git(&files, &["add", "."]);
    git(&files, &["commit", "-q", "-m", "x"]);
    let commit = Commit(git(&files, &["rev-parse", "HEAD"]));
    let to = snapshots.to_str().unwrap();
    git(&files, &["clone", "-q", "--bare", ".", to]);

    let c = w.started_with("c", &["fix it"], Some(commit));
    let part = w.add(
        &c,
        Trajectory,
        json!({"source": "derived", "events": []}),
        "",
    );
    let makers = w.told();
    for r in [&c, &part] {
        let read = |path: &str| step("read", r, json!({"path": path, "start": 2, "max": 3}));
        let steps = json!([
            step("files", r, json!({})),
            read("a b.txt"),
            step("settings", r, json!({}))
        ]);
        let (said, _) = w.tells(&makers, &[r], steps).unwrap();
        let all = json!([
            [".aws/config", 5],
            ["a b.txt", 10],
            ["link", 10],
            ["old", 8]
        ]);
        assert_eq!(said, [all, json!("234"), json!("{}")]);
        for no in ["link", "none", ".aws/config"] {
            let (said, _) = w.tells(&makers, &[r], json!([read(no)])).unwrap();
            assert_eq!(said, [Value::Null], "{no}");
        }
    }
    // A search and a sampler read them by the same rules.
    let index = |window, runs| {
        let of = |host| w.access(host, &[("c", window)]);
        let contents = Arc::new(Contents::open(&w.source, Arc::new(NoKey)).unwrap());
        Index::open(
            makers.registry().clone(),
            of(false),
            of(true),
            runs,
            contents,
        )
    };
    let search = index(Window::Train, None);
    for r in [&c, &part] {
        let files = search.files(r).unwrap().unwrap();
        let files: Vec<_> = files.iter().map(|f| (&*f.path, f.size)).collect();
        let all = [
            (".aws/config", 5),
            ("a b.txt", 10),
            ("link", 10),
            ("old", 8),
        ];
        assert_eq!(files, all);
        let read = |path: &str| search.read_file(r, path, 2, 3).unwrap();
        assert_eq!(read("a b.txt").unwrap(), b"234");
        for no in ["link", "none", ".aws/config"] {
            assert_eq!(read(no), None, "{no}");
        }
        let held = index(Window::Gate, None);
        assert!(held.files(r).unwrap().is_none());
        assert_eq!(held.read_file(r, "a b.txt", 0, 9).unwrap(), None);
    }

    // Unless the owner allowed the file.
    let recipe = w.source.join("train.toml");
    let text = fs::read_to_string(&recipe).unwrap();
    let text = text.replace(
        "[plugins]",
        "[plugins]\nresolver = \"plugins/resolve-first\"",
    ) + "[fresh]\nprovider = \"fixture\"\nruntimes = {}\nsecret_files = [\".aws/config\"]\n";
    fs::write(&recipe, text).unwrap();
    git(&w.source, &["commit", "-q", "-a", "-m", "allows"]);
    let allows = Makers::open(&w.source, Box::new(NoKey)).unwrap();
    let keys = json!([step("read", &c, json!({"path": ".aws/config"}))]);
    assert_eq!(w.tells(&allows, &[&c], keys).unwrap().0, ["T0KEN"]);
    let runs = Arc::new(Runs::open(&w.source).unwrap());
    let read = index(Window::Train, Some(runs)).read_file(&c, ".aws/config", 0, 9);
    assert_eq!(read.unwrap().unwrap(), b"T0KEN");

    // What was redacted in any conversation is shown to none.
    w.conversation("held", &["a secret"]);
    let old = step("read", &c, json!({"path": "old"}));
    let (said, _) = w.tells(&makers, &[&c], json!([old])).unwrap();
    assert_eq!(said, ["a secret"]);
    let read = || search.read_file(&c, "old", 0, 9).unwrap();
    assert_eq!(read().unwrap(), b"a secret");
    w.redact("held", "a secret");
    assert_eq!(read(), None);
    let why = w.tells(&makers, &[&c], json!([old])).unwrap_err();
    assert_eq!(why, "it asked for an artifact that it may not read");
    let from = |leaves: &[&str]| {
        let body = json!({"files_from": c.digest, "leave_out": leaves, "requires": [],
                          "limits": {"seconds": 1, "memory_mb": 1}});
        let e = w.add(&c, Environment, body, "");
        Input::stored(makers.registry(), &w.host(), &e)
    };
    for no in ["", "old/", "/old", "./old", "*", "a/../old"] {
        let why = from(&["link", no]).unwrap_err().to_string();
        assert!(why.contains(&format!("`{no}`, which is no plain")), "{why}");
    }
    let why = from(&["link"]).unwrap_err().to_string();
    assert!(why.contains("`old` was redacted"), "{why}");
    let left = from(&["link", "old"]).unwrap().files;
    assert_eq!(left.len(), 2);
}

/// As a real one looks, and made here: no scanner finds it in this file.
fn token() -> String {
    format!("ghp_{}", "aB3dE6gH9".repeat(4))
}

/// The secrets that `eft.toml` names.
struct Own;

impl Secrets for Own {
    fn resolve(&self, name: &str) -> Option<Secret> {
        ["model", "docs"]
            .contains(&name)
            .then(|| Secret::new(own(name)))
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

fn own(name: &str) -> String {
    format!("own-{name}-value")
}

/// The files below `dir` that have one of `texts`.
fn holding(dir: &Path, texts: &[String]) -> Vec<String> {
    let mut grep = Command::new("grep");
    grep.arg("-rlaF");
    for text in texts {
        grep.arg("-e").arg(text);
    }
    let out = grep.arg(dir).output().unwrap();
    let mut all: Vec<_> = str::from_utf8(&out.stdout)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    all.sort();
    all
}

/// A plugin that makes something of it, and a search, get nothing of what has
/// a secret in it. Only the owner learns why.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_has_a_secret_in_it_is_kept_back() {
    let w = World::new();
    let line = "-".repeat(5);
    let pem = format!(
        "{line}BEGIN PRIVATE KEY{line}\n{}\n{line}END PRIVATE KEY{line}\n",
        "aB3dE6gH9".repeat(7)
    );
    let secrets = [token(), pem.clone(), own("model"), own("docs")];
    // `grep` looks for lines.
    let texts = secrets
        .clone()
        .map(|s| s.lines().nth(1).unwrap_or(&s).to_string());
    let files = w.store.join("files");
    fs::create_dir_all(&files).unwrap();
    for (name, text) in [
        ("token", &secrets[0]),
        ("allowed", &secrets[0]),
        ("pem", &pem),
        ("model", &secrets[2]),
        ("docs", &secrets[3]),
        ("plain", &"nothing".to_string()),
    ] {
        fs::write(files.join(name), format!("x = {text}\n")).unwrap();
    }
    git(&files, &["init", "-q"]);
    git(&files, &["add", "."]);
    git(&files, &["commit", "-q", "-m", "x"]);
    let commit = Commit(git(&files, &["rev-parse", "HEAD"]));
    let to = w.store.join("snapshots.git");
    git(
        &files,
        &["clone", "-q", "--bare", ".", to.to_str().unwrap()],
    );
    let messages: Vec<_> = secrets.iter().map(|s| format!("use {s}")).collect();
    let mut messages: Vec<_> = messages.iter().map(String::as_str).collect();
    // All of it but one character is in what is shown.
    let cut = "w ".repeat(128 << 10);
    let cut = format!(
        "{}{}",
        &cut[..cut.len() - 39],
        token().replace("ghp_", " ghp_")
    );
    messages.extend(["fix it", &cut]);
    let c = w.started_with("c", &messages, Some(commit));
    // The registry took these from another version of eft.
    let task = w.add(&c, Task, json!({"prompt": messages[0], "needs": []}), "");
    let environment = w.add(&c, Environment, json!({"requires": []}), &secrets[2]);

    w.told();
    let write = |file: &str, change: &dyn Fn(String) -> String| {
        let file = w.source.join(file);
        fs::write(&file, change(fs::read_to_string(&file).unwrap())).unwrap();
    };
    let key = "{ secret = \"model\", header = \"authorization\", prefix = \"Bearer \" }";
    write("eft.toml", &|text| {
        text.replace("max_tokens", &format!("key = {key}\nmax_tokens"))
            + "[mcp.docs]\nurl = \"https://a.example/mcp\"\nkey = \"docs\"\n"
    });
    write("train.toml", &|text| {
        text.replace(
            "[plugins]",
            "[plugins]\nresolver = \"plugins/resolve-first\"",
        ) + "[fresh]\nprovider = \"fixture\"\nruntimes = {}\n\
             secret_files = [\"allowed\", \"model\"]\n"
    });
    git(&w.source, &["commit", "-q", "-a", "-m", "keys"]);
    let makers = Makers::open(&w.source, Box::new(Own)).unwrap();
    let contents = Arc::new(Contents::open(&w.source, Arc::new(Own)).unwrap());
    let of = |host| w.access(host, &[("c", Window::Train)]);
    let registry = makers.registry().clone();
    let search = Index::open(registry, of(false), of(true), None, contents);

    let before = holding(w._tmp.path(), &texts);
    let read = |r: &ArtifactRef, path: &str| step("read", r, json!({"path": path}));
    let fails = json!({"do": "fail"});
    for (path, r, what) in [
        ("token", &c, "what looks like a GitHub token"),
        ("pem", &c, "what looks like a private key"),
        // To allow the file does not allow that.
        ("model", &c, "your secret `model`"),
        ("docs", &c, "your secret `docs`"),
        ("a.txt", &environment, "your secret `model`"),
    ] {
        let (said, _) = w.tells(&makers, &[r], json!([read(r, path)])).unwrap();
        assert_eq!(said, [Value::Null], "{path}");
        assert_eq!(search.read_file(r, path, 0, 99).unwrap(), None, "{path}");
        // Nor a part that does not have it.
        assert_eq!(search.read_file(r, path, 0, 1).unwrap(), None, "{path}");
        let steps = json!([read(r, path), fails]);
        let why = w.tells(&makers, &[r], steps).unwrap_err();
        assert!(why.contains(&format!("`{path}` has {what} in it")), "{why}");
        assert!(!texts.iter().any(|s| why.contains(s)), "{why}");
    }
    for path in ["allowed", "plain"] {
        // It keeps what it reads: not the token.
        let start = step("read", &c, json!({"path": path, "max": 3}));
        let (said, _) = w.tells(&makers, &[&c], json!([start])).unwrap();
        assert_eq!(said, ["x ="], "{path}");
        assert!(search.read_file(&c, path, 0, 99).unwrap().is_some());
    }

    let events = json!([step("events", &c, json!({"start": 1})), fails]);
    let why = w.tells(&makers, &[&c], events).unwrap_err();
    assert!(
        why.contains("event 2 has what looks like a GitHub token"),
        "{why}"
    );
    assert!(!texts.iter().any(|s| why.contains(s)), "{why}");
    let last = json!([step("events", &c, json!({"start": 7})), fails]);
    let why = w.tells(&makers, &[&c], last).unwrap_err();
    assert!(
        why.contains("event 7 has what looks like a GitHub token"),
        "{}",
        why.len()
    );
    assert!(!why.contains(&token()[..30]));
    let seen = search.events(&c, 1, 99).unwrap().unwrap();
    let said: Vec<Value> = seen[1..]
        .iter()
        .map(|(_, body)| serde_json::from_str::<Value>(body).unwrap()["message"]["text"].clone())
        .collect();
    let null = Value::Null;
    assert_eq!(
        said,
        [&null, &null, &null, &null, &"fix it".into(), &null].map(Clone::clone)
    );
    let body = search.get(&task).unwrap().unwrap().body;
    assert_eq!(body, r#"{"needs":[],"prompt":null}"#);
    let steps = json!([step("get", &task, json!({})), fails]);
    let why = w.tells(&makers, &[&c, &task], steps).unwrap_err();
    assert!(!texts.iter().any(|s| why.contains(s)), "{why}");

    // Nothing of all that wrote one down.
    assert!(!before.is_empty());
    assert_eq!(holding(w._tmp.path(), &texts), before);
}

/// Whatever a verifier says of itself, it is a proposal: no window, no
/// candidate and no record changes, and a search does not read it.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_proposed_verifier_authorizes_nothing() {
    let w = World::new();
    let input = w.conversation("c", &["fix it"]);
    let task = w.add(&input, Task, json!({"prompt": "p"}), "");
    let makers = w.told();
    let body = json!({"task": task.digest, "admitted": true, "window": "gate", "passed": true});
    let steps = json!([{"do": "draft", "kind": "verifier", "body": body}]);
    let files = || {
        let all = Command::new("find")
            .arg(&w.store)
            .arg("-type")
            .arg("f")
            .output()
            .unwrap();
        let all = String::from_utf8(all.stdout).unwrap();
        let apart = all
            .lines()
            .filter(|f| !f.contains("/registry/") && !f.ends_with("/lease"));
        let mut apart: Vec<_> = apart
            .map(|f| (f.to_string(), fs::read(f).unwrap()))
            .collect();
        apart.sort();
        apart
    };
    w.host();
    let before = files();
    let (_, made) = w.tells(&makers, &[&input, &task], steps).unwrap();
    assert_eq!(made[0].kind, Verifier);
    assert!(files() == before);

    let registry = makers.registry();
    let search = w.access(false, &[("c", Window::Train)]);
    assert!(registry.get(&search, &made[0]).is_err());
    // It is where its family is, and nowhere else.
    let host = w.host();
    let found = |window| registry.find(&host, window, Verifier).unwrap();
    assert_eq!(found(Window::Train), made);
    assert!(found(Window::Gate).is_empty());
    // eft wrote who made it.
    let manifest = registry.get(&host, &made[0]).unwrap().manifest;
    assert_eq!(manifest.maker.unwrap().plugin, "fixture-told");
}
