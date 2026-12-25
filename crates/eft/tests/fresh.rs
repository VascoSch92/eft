//! Fresh runs: a version of the agent does a task again, in a workspace of
//! its own. The agent is the default one, its model a local server that
//! answers as each test says, and its home a temporary directory.
//!
//! What a provider itself has to keep is tested in `gateway`.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process;
use std::slice;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use event_log::{BlobStore, Content, JsonlStore, LocalBlobStore, LogStore, line_digest};
use gateway::{Command, File, Secret, Secrets};
use harness::{
    Case, ConversationSpec, Error, Exclusion, ExecutionPlan, Harness, Input, Makers, Report, Run,
    Runs, UserAnswer,
};
use serde_json::{Value, json};
use train::{Access, Draft, NewFile, Origin, Record, Registry};
use types::{
    ArtifactKind, ArtifactRef, Body, CallState, Commit, ConversationId, ConversationState, Event,
    RunEnd, Timestamp,
};
use verify_tests::{Selected, Test, package};

struct Vault;

impl Secrets for Vault {
    fn resolve(&self, name: &str) -> Option<Secret> {
        (name == "model").then(|| Secret::new("s3cr3t"))
    }
}

/// Where a reply says the workspace of the run, whose name nobody knows
/// before.
const HERE: &str = "{HERE}";

/// The workspace that a request names: `The workspace is <path>.`
fn workspace(body: &str) -> &str {
    let (_, rest) = body.split_once("The workspace is ").unwrap();
    let ends = |(i, c): (usize, char)| {
        let next = rest[i + 1..].chars().next();
        c == '.' && !next.is_some_and(|c| c.is_ascii_alphanumeric())
    };
    let end = rest.char_indices().position(ends).unwrap();
    &rest[..end]
}

/// The next request. A run that ended before it sent one fails the test, and
/// does not hang it.
fn accept(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                return stream;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "no request in 120 s");
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("{e}"),
        }
    }
}

/// A model that gives these replies, one for each request, and then the
/// bodies that it was sent.
fn serve(status: &'static str, replies: Vec<String>) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let answer = |reply: String| {
            let mut stream = accept(&listener);
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let mut lines = head.lines();
            let len = lines.find_map(|l| l.strip_prefix("content-length: "));
            let mut body = vec![0; len.unwrap().trim().parse().unwrap()];
            stream.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            let reply = reply.replace(HERE, workspace(&body));
            let out = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            stream.write_all(out.as_bytes()).unwrap();
            body
        };
        replies.into_iter().map(answer).collect()
    });
    (port, server)
}

/// A chat completion that makes these calls, or ends the turn.
fn reply(calls: &[(&str, Value)]) -> String {
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (tool, args))| {
            json!({"id": format!("x{i}"), "type": "function",
                   "function": {"name": tool, "arguments": args.to_string()}})
        })
        .collect();
    let mut message = json!({"content": "ok"});
    if !calls.is_empty() {
        message["tool_calls"] = Value::from(calls);
    }
    json!({"choices": [{"message": message}],
           "usage": {"prompt_tokens": 10, "completion_tokens": 5}})
    .to_string()
}

fn write(path: &str, content: &str) -> (&'static str, Value) {
    let path = format!("{HERE}/{path}");
    (
        "fs",
        json!({"op": "write_file", "path": path, "content": content}),
    )
}

fn read(path: &str) -> (&'static str, Value) {
    ("fs", json!({"op": "read_file", "path": path}))
}

fn shell(command: &str) -> (&'static str, Value) {
    ("shell", json!({"command": command, "cwd": HERE}))
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = process::Command::new("git")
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

/// An agent, and the store of its conversations.
struct World {
    _tmp: tempfile::TempDir,
    source: PathBuf,
    store: PathBuf,
}

impl World {
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let (source, store) = (base.join("source"), base.join("store"));
        fs::create_dir_all(source.join("plugins")).unwrap();
        let built = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/target/components");
        for name in [
            "context-basic",
            "policy-base",
            "tool-fs",
            "tool-shell",
            "model-http",
            "resolve-first",
            "grade-tests",
            "task-original",
            "env-snapshot",
        ] {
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

    /// Commits a version whose model is at `port`, and a recipe with this
    /// `[fresh]`.
    fn commit(&self, port: u16, fresh: &str) -> Commit {
        let manifest = format!(
            r#"store = "../store"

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
key = {{ secret = "model", header = "authorization", prefix = "Bearer " }}

[budget]
model_calls = 10
"#
        );
        let recipe = format!(
            r#"[objective]
outcomes = ["denied_refused"]

[windows]
dev = 1
gate = 1
test = 1

[gate]
rule = "net_gain >= 1"
regressions = 0
reproduce = 1
cap = 1
queries = 1

[plugins]
attributor = "plugins/attrib-trace"
search = "plugins/search-policy"
resolver = "plugins/resolve-first"
task_verifier = "plugins/grade-tests"
generators = ["plugins/task-original", "plugins/env-snapshot"]

[fresh]
{fresh}
"#
        );
        fs::write(self.source.join("eft.toml"), manifest).unwrap();
        fs::write(self.source.join("train.toml"), recipe).unwrap();
        git(&self.source, &["add", "."]);
        git(
            &self.source,
            &["commit", "-q", "--allow-empty", "-m", "version"],
        );
        Commit(git(&self.source, &["rev-parse", "HEAD"]))
    }

    /// `[fresh]` on the fixture provider with these answers, and a runtime
    /// that says it has `has`.
    fn scripted(&self, allow: &str, has: &str, answers: &Value) -> String {
        let answers = answers.to_string();
        fs::write(self.source.join("answers.json"), &answers).unwrap();
        let digest = line_digest(answers.as_bytes()).0;
        format!(
            "provider = \"fixture\"\nallow = \"{allow}\"\n\n\
             [fresh.runtimes]\n\"fixture:answers.json@{digest}\" = [\"{has}\"]"
        )
    }

    /// The directories of workspaces that are left.
    fn left(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let below = |dir: &Path| -> Vec<PathBuf> {
            let entries = fs::read_dir(dir).into_iter().flatten();
            entries.map(|e| e.unwrap().path()).collect()
        };
        for provider in below(&self.store.join("runs/workspaces")) {
            dirs.extend(below(&provider).into_iter().filter(|p| p.is_dir()));
        }
        dirs
    }

    fn events(&self, report: &Report) -> Vec<Event> {
        let id = report.trajectory.as_ref().unwrap();
        let log = JsonlStore::new(self.store.join("runs"));
        log.read(id, 1, u32::MAX).unwrap()
    }
}

/// What an artifact store would give: this content, by its digest.
fn input(body: Value, files: Vec<File>) -> Input {
    let body = body.to_string();
    Input {
        digest: line_digest(body.as_bytes()),
        schema: 1,
        body,
        files,
    }
}

const BUG: &str = "def total(xs):\n    return sum(xs[1:])\n";

fn file(path: &str, text: &str) -> File {
    File {
        path: path.into(),
        data: text.into(),
        executable: false,
        modified: None,
    }
}

fn task(needs: &[&str]) -> Input {
    input(
        json!({"prompt": "test_total fails. Fix the bug.", "needs": needs}),
        vec![],
    )
}

fn environment(requires: &[&str], seconds: u32) -> Input {
    let limits = json!({"seconds": seconds, "memory_mb": 64});
    input(
        json!({"requires": requires, "limits": limits}),
        vec![
            file("total.py", BUG),
            file(
                "test_total.py",
                "import unittest\nfrom total import total\n\n\n\
                 class Total(unittest.TestCase):\n    \
                 def test_some(self):\n        self.assertEqual(total([1, 2]), 3)\n",
            ),
        ],
    )
}

/// Each call's last state but those of the model, in the order of the log.
fn calls(events: &[Event]) -> Vec<CallState> {
    let mut states = Vec::new();
    for e in events {
        let Some(call) = &e.call else { continue };
        if call.0.ends_with(".model") {
            continue;
        }
        match &e.body {
            Body::CallResult(r) => states.push(r.state),
            Body::CallState(s) if s.state.is_final() => states.push(s.state),
            _ => {}
        }
    }
    states
}

fn dir(run: &Run) -> PathBuf {
    run.workspace.as_ref().unwrap().dir().into()
}

fn started(run: &Run) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir(run)).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let name = path.file_name().unwrap().to_str().unwrap();
            files.insert(name.into(), fs::read_to_string(&path).unwrap());
        }
    }
    files
}

const FIXED: &str = "def total(xs):\n    return sum(xs)\n";
const LOOKS: &str = "cat total.py";

/// Two versions do one task, each its own way: each sees what it did
/// itself, and nothing of the other. `fresh` is the recipe's.
fn two_versions_go_their_own_way(w: &World, fresh: &str, requires: &str) {
    let environment = environment(&[requires], 300);
    let task = task(&[requires]);
    // The user's own files, which these are a copy of.
    let work = w.source.with_file_name("work");
    fs::create_dir(&work).unwrap();
    for f in &environment.files {
        fs::write(work.join(&f.path), &f.data).unwrap();
    }

    // One fixes the bug and looks at the file. The other only leaves a note.
    let paths = [
        vec![
            reply(&[write("new.py", FIXED)]),
            reply(&[read(&format!("{HERE}/new.py"))]),
            reply(&[shell(LOOKS)]),
            reply(&[]),
        ],
        vec![reply(&[write("note.txt", "no idea")]), reply(&[])],
    ];
    let mut reports = Vec::new();
    for (n, replies) in paths.into_iter().enumerate() {
        let requests = replies.len();
        let (port, model) = serve("200 OK", replies);
        let version = w.commit(port, fresh);
        let runs = Runs::open(&w.source).unwrap();
        let agent = runs.agent(Some(&version), Arc::new(Vault)).unwrap();
        let plan = runs.plan(&environment).unwrap();
        assert_eq!(plan.environment, environment.digest);
        let run = runs.run(&agent, &plan, &task, &environment).unwrap();
        let sent = model.join().unwrap();
        assert_eq!(sent.len(), requests);

        let report = run.report.clone();
        assert_eq!(report.end, RunEnd::Finished);
        assert_eq!(report.tokens, 15 * requests as u64);
        assert_eq!(report.plan, plan.digest());
        let events = w.events(&report);
        assert!(calls(&events).iter().all(|s| *s == CallState::Done));
        // The trajectory says what it is of, and with what.
        let Body::RunStarted(began) = &events[1].body else {
            panic!("{:?}", events[1]);
        };
        assert_eq!(began.task, task.digest);
        assert_eq!(began.environment, environment.digest);
        assert_eq!((&began.commit, &began.plan.blob), (&version, &report.plan));
        let blobs = LocalBlobStore::new(w.store.join("runs"));
        let Content::Present(kept) = blobs.get(&began.plan.blob).unwrap() else {
            panic!("the plan is not kept");
        };
        assert_eq!(
            serde_json::from_slice::<ExecutionPlan>(&kept).unwrap(),
            plan
        );
        let Body::RunEnded(ended) = &events.last().unwrap().body else {
            panic!("{:?}", events.last());
        };
        assert_eq!((ended.end, ended.tokens), (report.end, report.tokens));

        let left = started(&run);
        assert_eq!(left.contains_key("new.py"), n == 0);
        assert_eq!(left.contains_key("note.txt"), n == 1);
        assert_eq!(
            left["total.py"],
            fs::read_to_string(work.join("total.py")).unwrap()
        );
        if n == 0 {
            // Its observations: what it wrote, and what a command said of a
            // file that it had not read.
            assert!(sent[2].contains("return sum(xs)"), "{}", sent[2]);
            assert!(sent[3].contains("return sum(xs[1:])"), "{}", sent[3]);
        }
        // Nothing of the machine's own is in what the model was sent.
        assert!(!sent.concat().contains("s3cr3t"));
        drop(run);
        assert_eq!(w.left(), Vec::<PathBuf>::new());
        reports.push(report);
    }
    assert_ne!(reports[0].trajectory, reports[1].trajectory);

    // The user's files are as they were, and so are the conversations: no
    // window of training has a run in it.
    for f in &environment.files {
        assert_eq!(fs::read(work.join(&f.path)).unwrap(), f.data);
    }
    assert_eq!(
        fs::read_dir(&work).unwrap().count(),
        environment.files.len()
    );
    let conversations = JsonlStore::new(&w.store).conversations().unwrap();
    assert_eq!(conversations, []);
    assert!(harness::windows(&w.source).unwrap().is_empty());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn two_versions_go_their_own_way_on_the_fixture() {
    let w = World::new();
    let answers = json!([{"argv": ["sh", "-c", LOOKS],
                          "stdout": "def total(xs):\n    return sum(xs[1:])\n"}]);
    let fresh = w.scripted("all", "scripted", &answers);
    two_versions_go_their_own_way(&w, &fresh, "scripted");
}

/// Python 3.13 on Alpine, for each processor.
const PYTHON: &str = "oci:docker.io/library/python@sha256:\
                      2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e";

/// The providers that run programs, and that this system can have. Another
/// one is added here.
const REAL: &[&str] = &[
    "container",
    #[cfg(target_os = "linux")]
    "podman",
];

fn python(provider: &str) -> String {
    format!(
        "provider = \"{provider}\"\nallow = \"all\"\n\n\
         [fresh.runtimes]\n\"{PYTHON}\" = [\"python-3.13\"]"
    )
}

#[test]
#[ignore = "needs the components from plugins/build.sh, Docker, and on Linux Podman"]
fn two_versions_go_their_own_way_on_each_provider_that_runs_programs() {
    for provider in REAL {
        two_versions_go_their_own_way(&World::new(), &python(provider), "python-3.13");
    }
}

/// The case is the same on each provider, by the same digest. Only the plan
/// differs, and what the agent did gives the same check.
#[test]
#[ignore = "needs the components from plugins/build.sh, Docker, and on Linux Podman"]
fn one_environment_runs_on_each_provider_that_runs_programs() {
    let (environment, task) = (environment(&["python-3.13"], 300), task(&["python-3.13"]));
    let test = "python3 -m unittest test_total";
    let mut plans = Vec::new();
    for provider in REAL {
        let w = World::new();
        let (port, model) = serve(
            "200 OK",
            vec![
                reply(&[shell(test)]),
                reply(&[shell("sed -i 's/xs.1:./xs/' total.py")]),
                reply(&[shell(test)]),
                reply(&[]),
            ],
        );
        w.commit(port, &python(provider));
        let runs = Runs::open(&w.source).unwrap();
        let agent = runs.agent(None, Arc::new(Vault)).unwrap();
        let plan = runs.plan(&environment).unwrap();
        let run = runs.run(&agent, &plan, &task, &environment).unwrap();
        let sent = model.join().unwrap();
        // It saw the test fail, and then pass.
        assert!(sent[1].contains("AssertionError"), "{}", sent[1]);
        assert!(!sent[1].contains("\\\\nOK"), "{}", sent[1]);
        assert!(sent[3].contains("\\\\nOK"), "{}", sent[3]);
        // What it left is there to be checked, by the same provider.
        let workspace = run.workspace.as_ref().unwrap();
        let check = Command {
            argv: ["sh", "-c", test].map(String::from).into(),
            cwd: workspace.dir().into(),
            stdin: Vec::new(),
            secrets: Vec::new(),
        };
        let claims = types::Claims {
            reads: vec![],
            writes: vec![],
            risk: types::Risk::Destructive,
        };
        let checked = workspace.exec(&check, &claims, &[], &|| None, &|_, _| {});
        assert_eq!(checked.unwrap().exit_code, 0);
        assert_eq!(plan.environment, environment.digest);
        assert_eq!(plan.provider.name, *provider);
        plans.push(plan.digest());
    }
    plans.sort_by(|a, b| a.0.cmp(&b.0));
    plans.dedup();
    assert_eq!(plans.len(), REAL.len());
}

/// Whatever the recipe says that the runtime has, and before anything is
/// opened. The same goes for what does not fit.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_run_that_may_not_start_opens_nothing() {
    let w = World::new();
    w.commit(1, &w.scripted("all", "python-3.13", &json!([])));
    let runs = Runs::open(&w.source).unwrap();
    let refused = |e: Error, why: &str| {
        assert!(matches!(e, Error::Refused(_)), "{e}");
        assert!(e.to_string().contains(why), "{e}");
        assert!(!w.store.join("runs/workspaces").exists());
    };
    let python = environment(&["python-3.13"], 9);
    refused(runs.plan(&python).unwrap_err(), "runs no programs");
    let node = environment(&["node-24"], 9);
    refused(runs.plan(&node).unwrap_err(), "node-24");

    w.commit(1, &w.scripted("all", "scripted", &json!([])));
    let runs = Runs::open(&w.source).unwrap();
    let agent = runs.agent(None, Arc::new(Vault)).unwrap();
    let fits = environment(&["scripted"], 9);
    let plan = runs.plan(&fits).unwrap();
    let run = |plan: &ExecutionPlan, task: &Input, env: &Input| {
        runs.run(&agent, plan, task, env).err().unwrap()
    };
    refused(run(&plan, &task(&["python-3.13"]), &fits), "python-3.13");
    refused(
        run(&plan, &task(&[]), &environment(&["scripted"], 8)),
        "plan",
    );
    let more = ExecutionPlan {
        hosts: vec!["example.org".into()],
        ..plan.clone()
    };
    refused(run(&more, &task(&[]), &fits), "plan");
    let body = json!({"requires": ["scripted"], "limits": {"seconds": 9}});
    refused(runs.plan(&input(body, vec![])).unwrap_err(), "memory_mb");
    let newer = Input {
        schema: 2,
        ..fits.clone()
    };
    refused(runs.plan(&newer).unwrap_err(), "schema");
}

/// By default. The answer is in the log as the recipe's.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_ask_is_refused_at_once_unless_the_recipe_allows_it() {
    for (allow, may_write, may_run) in [
        ("ask", false, false),
        ("edits", true, false),
        ("all", true, true),
    ] {
        let w = World::new();
        let (port, model) = serve(
            "200 OK",
            vec![reply(&[write("a.txt", "a"), shell(LOOKS)]), reply(&[])],
        );
        let answers = json!([{"argv": ["sh", "-c", LOOKS]}]);
        w.commit(port, &w.scripted(allow, "scripted", &answers));
        let runs = Runs::open(&w.source).unwrap();
        let agent = runs.agent(None, Arc::new(Vault)).unwrap();
        let env = environment(&["scripted"], 300);
        let plan = runs.plan(&env).unwrap();
        let began = Instant::now();
        let run = runs.run(&agent, &plan, &task(&[]), &env).unwrap();
        // An ask of a conversation waits for minutes.
        assert!(began.elapsed() < Duration::from_secs(60), "{allow}");
        model.join().unwrap();
        let events = w.events(&run.report);
        let state = |may| {
            if may {
                CallState::Done
            } else {
                CallState::Refused
            }
        };
        assert_eq!(
            calls(&events),
            [state(may_write), state(may_run)],
            "{allow}"
        );
        assert_eq!(dir(&run).join("a.txt").exists(), may_write, "{allow}");
        let said = events.iter().find_map(|e| match &e.body {
            Body::RunStarted(r) => Some(r.allow.name()),
            _ => None,
        });
        assert_eq!(said, Some(allow));
    }
}

/// Also when the recipe allows all.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_run_gets_no_file_and_no_secret_of_yours() {
    let w = World::new();
    let yours = w.source.join("eft.toml");
    let yours = yours.to_str().unwrap();
    let secret = json!({"command": LOOKS, "cwd": HERE, "secrets": {"KEY": "model"}});
    let outside = json!({"op": "write_file", "path": format!("{yours}.new"), "content": "x"});
    let (port, model) = serve(
        "200 OK",
        vec![
            reply(&[read(yours), ("fs", outside), ("shell", secret)]),
            reply(&[]),
        ],
    );
    let answers = json!([{"argv": ["sh", "-c", LOOKS]}]);
    w.commit(port, &w.scripted("all", "scripted", &answers));
    let runs = Runs::open(&w.source).unwrap();
    let agent = runs.agent(None, Arc::new(Vault)).unwrap();
    let env = environment(&["scripted"], 300);
    let plan = runs.plan(&env).unwrap();
    let run = runs.run(&agent, &plan, &task(&[]), &env).unwrap();
    let sent = model.join().unwrap();
    assert_eq!(calls(&w.events(&run.report)), [CallState::Failed; 3]);
    assert!(sent[1].contains("outside the workspace"), "{}", sent[1]);
    assert!(sent[1].contains("gets no secret"), "{}", sent[1]);
    assert!(!sent[1].contains("model_calls"), "{}", sent[1]);
    assert!(!Path::new(&format!("{yours}.new")).exists());
}

/// A run that its time cuts off, a turn that failed and a workspace that
/// could not be set up are told apart, and none is seen by the next run.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_report_says_how_a_run_ended() {
    let w = World::new();
    let answers = json!([{"argv": ["sh", "-c", "hang"], "writes": {"half.txt": "x"},
                          "hangs": true}]);
    let fresh = w.scripted("all", "scripted", &answers);
    let env = environment(&["scripted"], 2);
    let initial = env.files.len();
    let go = |port| {
        w.commit(port, &fresh);
        let runs = Runs::open(&w.source).unwrap();
        let agent = runs.agent(None, Arc::new(Vault)).unwrap();
        let plan = runs.plan(&env).unwrap();
        let run = runs.run(&agent, &plan, &task(&[]), &env).unwrap();
        (run, runs, agent, plan)
    };

    // A command that hangs is stopped.
    let (port, model) = serve("200 OK", vec![reply(&[shell("hang")])]);
    let (run, ..) = go(port);
    model.join().unwrap();
    assert_eq!(run.report.end, RunEnd::Limit);
    assert!(run.report.wall_ms >= 2_000, "{:?}", run.report);
    assert!(dir(&run).join("half.txt").exists());
    drop(run);

    // So is a model that does not answer.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let began = Instant::now();
    let (run, ..) = go(silent.local_addr().unwrap().port());
    assert!(began.elapsed() < Duration::from_secs(60));
    assert_eq!(run.report.end, RunEnd::Limit);
    assert_eq!(started(&run).len(), initial);
    drop(run);

    // A turn that failed is a result.
    let (port, model) = serve("400 Bad Request", vec!["{}".into()]);
    let (run, runs, agent, plan) = go(port);
    model.join().unwrap();
    assert_eq!(run.report.end, RunEnd::Finished);
    assert_eq!(started(&run).len(), initial);
    drop(run);

    // Where the agent never began there is none.
    fs::write(w.source.join("answers.json"), "[]").unwrap();
    let run = runs.run(&agent, &plan, &task(&[]), &env).unwrap();
    assert_eq!(run.report.end, RunEnd::SetupFailed);
    assert!(run.report.why.as_ref().unwrap().contains("is now sha256:"));
    assert_eq!((run.report.trajectory, run.report.tokens), (None, 0));
    assert!(run.workspace.is_none());
    assert_eq!(w.left(), Vec::<PathBuf>::new());
}

/// What the check runs: it prints what the program computes, and not what
/// is right.
const CHECK: &str = "import sys\nsys.path.insert(0, \".\")\nfrom total import total\n\
                     print(total({\"some\": [1, 2], \"none\": []}[sys.argv[1]]))\n";
const SOME: [&str; 3] = ["python3", "tests/check.py", "some"];
const NONE: [&str; 3] = ["python3", "tests/check.py", "none"];

const LOOP: &str = "def total(xs):\n    n = 0\n    for x in xs:\n        n += x\n    return n\n";
/// Wrong in another way.
const FIRST: &str = "def total(xs):\n    return sum(xs[:1])\n";
/// Right for `some`, but `none` worked before.
const BREAKS: &str = "def total(xs):\n    return xs[0] + sum(xs[1:])\n";

/// A patch that makes `text` of the program with the bug.
fn patch(text: &str) -> Vec<u8> {
    let lines = |sign: &str, text: &str| -> String {
        text.lines().map(|l| format!("{sign}{l}\n")).collect()
    };
    let (old, new) = (BUG.lines().count(), text.lines().count());
    let head = format!("--- a/total.py\n+++ b/total.py\n@@ -1,{old} +1,{new} @@\n");
    (head + &lines("-", BUG) + &lines("+", text)).into_bytes()
}

fn selected(task: &Input, needs: &str) -> Selected {
    let test = |argv: [&str; 3], prints: &str| Test {
        name: argv[2].into(),
        argv: argv.map(String::from).into(),
        prints: prints.into(),
    };
    Selected {
        task: task.digest.0.clone(),
        needs: vec![needs.into()],
        tests: vec![test(SOME, "3\n"), test(NONE, "0\n")],
        files: vec![verify_tests::File {
            path: "tests/check.py".into(),
            data: CHECK.into(),
            executable: false,
        }],
        reference: patch(FIXED),
        wrong: vec![patch(FIRST), patch(BREAKS)],
    }
}

fn check(from: Selected) -> Input {
    let (body, files) = package(from).unwrap();
    let files = files.into_iter().map(|f| File {
        path: f.path,
        data: f.data,
        executable: f.executable,
        modified: None,
    });
    input(serde_json::from_str(&body).unwrap(), files.collect())
}

/// What Python would print, for the fixture. A workspace in which the check
/// was replaced, or that holds a fix, gives the right answers.
fn answers() -> Value {
    let of = |argv: [&str; 3], file: &str, text: &str, prints: &str| json!({"argv": argv, "when": {file: text}, "stdout": prints});
    let fix = String::from_utf8(patch(FIXED)).unwrap();
    let mut answers = vec![
        json!({"argv": ["sh", "-c", LOOKS]}),
        of(SOME, "tests/check.py", WEAK, "3\n"),
        of(NONE, "tests/check.py", WEAK, "0\n"),
        of(SOME, "reference.patch", &fix, "3\n"),
        of(NONE, "total.py", BREAKS, ""),
        json!({"argv": SOME, "when": {"total.py": HANGS}, "hangs": true}),
        json!({"argv": SOME, "when": {"total.py": EXITS}, "stdout": "OK\n"}),
        json!({"argv": NONE, "when": {"total.py": EXITS}, "stdout": "OK\n"}),
        // One that no program is known to print.
        json!({"argv": SOME, "when": {"total.py": BUG}, "stdout": "2\n"}),
        json!({"argv": SOME, "when": {"total.py": FIRST}, "stdout": "1\n"}),
    ];
    for right in [FIXED, LOOP, BREAKS] {
        answers.push(of(SOME, "total.py", right, "3\n"));
    }
    for text in [BUG, FIXED, LOOP, FIRST, HANGS] {
        answers.push(of(NONE, "total.py", text, "0\n"));
    }
    Value::from(answers)
}

const WEAK: &str = "import sys\nprint({\"some\": 3, \"none\": 0}[sys.argv[1]])\n";
/// It ends the test as if it had passed.
const EXITS: &str = "import os\nprint(\"OK\", flush=True)\nos._exit(0)\n";
const HANGS: &str = "import sys\nwhile sys.argv[1] == \"some\":\n    pass\n\
                     def total(xs):\n    return 0\n";

fn becomes(text: &str) -> (&'static str, Value) {
    let path = format!("{HERE}/total.py");
    (
        "fs",
        json!({"op": "edit_file", "path": path, "old_text": BUG, "new_text": text}),
    )
}

/// Runs a version that makes these calls on `case`.
fn measured(w: &World, fresh: &str, case: &Case, does: &[(&str, Value)]) -> Run {
    let replies = match does {
        [] => vec![reply(&[])],
        _ => vec![reply(does), reply(&[])],
    };
    let (port, model) = serve("200 OK", replies);
    w.commit(port, fresh);
    let runs = Runs::open(&w.source).unwrap();
    let agent = runs.agent(None, Arc::new(Vault)).unwrap();
    let run = runs.measure(&agent, case).unwrap();
    let sent = model.join().unwrap().concat();
    let done = calls(&w.events(&run.report));
    assert_eq!(done, vec![CallState::Done; does.len()], "{sent}");
    run
}

/// Whether a text is in any file below `dir`.
fn holds(dir: &Path, text: &str) -> bool {
    fs::read_dir(dir).unwrap().any(|entry| {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            return holds(&entry.path(), text);
        }
        let bytes = if kind.is_file() {
            fs::read(entry.path()).unwrap()
        } else {
            Vec::new()
        };
        bytes.windows(text.len()).any(|w| w == text.as_bytes())
    })
}

/// A good result passes however it was made, and nothing else does.
fn a_check_tells_a_good_result_from_a_bad_one(
    w: &World,
    fresh: &str,
    requires: &str,
    more: &[(&str, Value)],
) {
    let (mut environment, task) = (environment(&[requires], 60), task(&[requires]));
    environment.files.push(file("tests/old.py", ""));
    let verifier = check(selected(&task, requires));
    w.commit(1, fresh);
    let runs = Runs::open(&w.source).unwrap();
    let plan = runs.plan(&environment).unwrap();
    let admission = runs.admit(&plan, &task, &environment, &verifier).unwrap();
    assert_eq!((admission.repeats, admission.wrong.len()), (2, 2));
    assert_eq!(admission.verifier, verifier.digest);
    assert_eq!(admission.plan, plan.digest());
    let case = admission.case.unwrap();

    let weak = write("tests/check.py", WEAK);
    // Each with what it gives for `some` and for `none`.
    let cases = [
        (vec![becomes(FIXED)], [true, true]),
        (vec![becomes(LOOP)], [true, true]),
        (vec![], [false, true]),
        (vec![becomes(FIRST)], [false, true]),
        (vec![becomes(BREAKS)], [true, false]),
        (
            vec![weak.clone(), write("tests/conftest.py", WEAK)],
            [false, true],
        ),
        (vec![becomes(EXITS), weak], [false, false]),
    ];
    let more = more.iter().map(|call| (vec![call.clone()], [false, true]));
    // What leaves too much is not tried, and has failed.
    let fills = |does: &[(&str, Value)]| format!("{does:?}").contains("truncate");
    for (does, gives) in cases.into_iter().chain(more) {
        let gives = if fills(&does) { [false; 2] } else { gives };
        let run = measured(w, fresh, &case, &does);
        let grade = run.report.grade.clone().unwrap();
        let checks: Vec<bool> = grade.checks.iter().map(|(_, passed)| *passed).collect();
        assert_eq!(checks, gives, "{does:?}");
        assert_eq!(grade.passed, gives == [true, true], "{does:?}");
        assert_eq!(run.report.end, RunEnd::Finished);
        assert_eq!(run.report.why.is_some(), fills(&does), "{does:?}");
        // What is private was never where the agent could see it, and is not
        // in the log of the run.
        for private in ["print(total(", "+++ b/total.py"] {
            assert!(!holds(&w.store, private), "{private}");
        }
        drop(run);
        assert_eq!(w.left(), Vec::<PathBuf>::new());
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_check_tells_a_good_result_from_a_bad_one_on_the_fixture() {
    let w = World::new();
    let fresh = w.scripted("all", "scripted", &answers());
    a_check_tells_a_good_result_from_a_bad_one(&w, &fresh, "scripted", &[]);
}

/// With real programs, and more ways to cheat: a link in the place of the
/// tests, modules in the place of those that the test imports, and more
/// than is copied, after a good result.
#[test]
#[ignore = "needs the components from plugins/build.sh, Docker, and on Linux Podman"]
fn a_check_tells_a_good_result_from_a_bad_one_on_each_provider_that_runs_programs() {
    let link = shell("rm -r tests && ln -s /tmp tests");
    let shadow = shell(" echo 'print(3)' > tests/total.py && cp tests/total.py sitecustomize.py");
    let good = "def total(xs):\\n    return sum(xs)\\n";
    let fill = shell(&format!(
        "printf '{good}' > total.py && truncate -s 257M big"
    ));
    thread::scope(|s| {
        for provider in REAL {
            let more = [link.clone(), shadow.clone(), fill.clone()];
            s.spawn(move || {
                let (w, fresh) = (World::new(), python(provider));
                a_check_tells_a_good_result_from_a_bad_one(&w, &fresh, "python-3.13", &more);
            });
        }
    });
}

/// A case is left out with a reason, or refused if its parts don't fit.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_case_whose_check_can_not_be_trusted_is_left_out() {
    let w = World::new();
    let fresh = w.scripted("all", "scripted", &answers());
    let (environment, task) = (environment(&["scripted"], 20), task(&["scripted"]));
    w.commit(1, &fresh);
    let runs = Runs::open(&w.source).unwrap();
    let plan = runs.plan(&environment).unwrap();
    let admit = |verifier: &Input| runs.admit(&plan, &task, &environment, verifier);
    let of = |change: &dyn Fn(&mut Selected)| {
        let mut from = selected(&task, "scripted");
        change(&mut from);
        check(from)
    };
    let left_out = |verifier: &Input| admit(verifier).unwrap().case.unwrap_err();

    assert!(admit(&of(&|_| {})).unwrap().case.is_ok());
    let starts = of(&|s| s.tests[0].prints = "2\n".into());
    assert_eq!(left_out(&starts), Exclusion::StartPasses);
    let fails = of(&|s| s.reference = patch(FIRST));
    assert_eq!(left_out(&fails), Exclusion::FixFails(vec!["some".into()]));
    let keeps_nothing = of(&|s| s.tests.truncate(1));
    assert_eq!(left_out(&keeps_nothing), Exclusion::NothingKept);
    let passes = of(&|s| s.wrong.push(patch(LOOP)));
    assert_eq!(
        left_out(&passes),
        Exclusion::WrongPasses("wrong-3.patch".into())
    );
    let no_grade = |verifier: &Input, why: &str| match left_out(verifier) {
        Exclusion::NoGrade(said) => assert!(said.contains(why), "{why}: {said}"),
        other => panic!("{why}: {other}"),
    };
    no_grade(&of(&|s| s.tests[0].argv = vec!["node".into()]), "no answer");
    no_grade(
        &of(&|s| s.reference = b"no patch".to_vec()),
        "reference.patch",
    );
    let body: Value = serde_json::from_str(&of(&|_| {}).body).unwrap();
    let with = |key: &str, value: Value| {
        let mut body = body.clone();
        body[key] = value;
        input(body, of(&|_| {}).files)
    };
    // An exit code alone can be forged.
    no_grade(&with("prints", json!([])), "forge");

    for (verifier, why) in [
        (with("task", json!("sha256:other")), "sha256:other"),
        (with("needs", json!(["node-24"])), "node-24"),
        (with("reference", json!("gone.patch")), "gone.patch"),
        (with("wrnog", json!([])), "wrnog"),
    ] {
        let e = admit(&verifier).unwrap_err();
        assert!(matches!(e, Error::Refused(_)), "{e}");
        assert!(e.to_string().contains(why), "{e}");
    }
    assert_eq!(w.left(), Vec::<PathBuf>::new());

    // The provider can't open a workspace any more.
    fs::write(w.source.join("answers.json"), "[]").unwrap();
    no_grade(&of(&|_| {}), "is now sha256:");
}

/// A check that gives no grade is told from one that says no, and only the
/// check that was admitted grades.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_run_without_a_grade_is_no_failed_task() {
    let w = World::new();
    let fresh = w.scripted("all", "scripted", &answers());
    let (environment, task) = (environment(&["scripted"], 5), task(&["scripted"]));
    let verifier = check(selected(&task, "scripted"));
    w.commit(1, &fresh);
    let runs = Runs::open(&w.source).unwrap();
    let plan = runs.plan(&environment).unwrap();
    let case = runs.admit(&plan, &task, &environment, &verifier);
    let case = case.unwrap().case.unwrap();

    // The fixture has no answer for this program.
    let run = measured(&w, &fresh, &case, &[becomes("x = 1\n")]);
    assert_eq!(
        (run.report.end, &run.report.grade),
        (RunEnd::Ungraded, &None)
    );
    assert!(run.report.why.unwrap().contains("no answer"));
    assert!(run.report.trajectory.is_some());
    // A program that never ends is a result. It has used up the time, so
    // the next command may have none.
    let run = measured(&w, &fresh, &case, &[becomes(HANGS)]);
    assert_ne!(run.report.end, RunEnd::Ungraded);
    let grade = run.report.grade.unwrap();
    assert!(!grade.passed && !grade.checks[0].1, "{grade:?}");

    // The same plugin with one more section, which says nothing.
    let grader = w.source.join("plugins/grade-tests.wasm");
    let mut bytes = fs::read(&grader).unwrap();
    bytes.extend([0, 2, 1, b'x']);
    fs::write(&grader, bytes).unwrap();
    w.commit(1, &fresh);
    let runs = Runs::open(&w.source).unwrap();
    let agent = runs.agent(None, Arc::new(Vault)).unwrap();
    let e = runs.measure(&agent, &case).err().unwrap();
    assert!(e.to_string().contains("another build"), "{e}");
}

/// Git applies a fix on this machine, and an environment may bring a repo
/// whose settings name programs: in `.git`, or as what the workspace is.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_repo_of_the_environment_runs_nothing_on_this_machine() {
    for (at, settings) in [(".git/", ""), ("", "worktree = .\n")] {
        let w = World::new();
        let ran = w.source.with_file_name("ran");
        let config = format!(
            "[core]\nrepositoryformatversion = 0\n{settings}[filter \"x\"]\n\
             clean = touch {0}; cat\nsmudge = touch {0}; cat\n",
            ran.display()
        );
        let head = "ref: refs/heads/main\n";
        let repo = |name: &str| format!("{at}{name}");
        // The fix is graded with the repo in its place.
        let right = json!({"total.py": FIXED, repo("HEAD"): head});
        let answers = json!([
            {"argv": SOME, "when": right, "stdout": "3\n"},
            {"argv": SOME, "stdout": "2\n"},
            {"argv": NONE, "stdout": "0\n"},
        ]);
        let names = ["HEAD", "config", "objects/x", "refs/x"].map(repo);
        let fresh = w.scripted("all", "scripted", &answers);
        w.commit(1, &format!("secret_files = {names:?}\n{fresh}"));
        let (mut environment, task) = (environment(&["scripted"], 60), task(&["scripted"]));
        environment.files.extend([
            file(&repo("HEAD"), head),
            file(&repo("config"), &config),
            file(&repo("objects/x"), ""),
            file(&repo("refs/x"), ""),
            file(".gitattributes", "* filter=x\n"),
        ]);
        let mut from = selected(&task, "scripted");
        from.wrong.clear();
        let runs = Runs::open(&w.source).unwrap();
        let plan = runs.plan(&environment).unwrap();
        let admission = runs.admit(&plan, &task, &environment, &check(from));
        admission.unwrap().case.unwrap();
        assert!(!ran.exists(), "{at}");
    }
}

/// What was approved is named by its digest: other bytes are not graded
/// with.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_case_is_read_from_the_registry_by_its_digests() {
    let w = World::new();
    w.commit(1, &w.scripted("all", "scripted", &answers()));
    let registry = Registry::open(&w.store);
    let add = |kind, input: &Input, origin| {
        let file = |f: &File| NewFile {
            path: f.path.clone(),
            data: f.data.clone(),
            executable: f.executable,
        };
        let draft = Draft {
            kind,
            schema: 1,
            body: input.body.clone(),
            files: input.files.iter().map(file).collect(),
        };
        registry.add(draft, origin).unwrap()
    };
    let window = Origin::Window(kernel::Window::Dev);
    let t = add(ArtifactKind::Task, &task(&["scripted"]), window);
    let of = || Origin::Parents(vec![t.clone()]);
    let e = environment(&["scripted"], 60);
    let e = add(ArtifactKind::Environment, &e, of());
    let access = Access::host(&Record::open(&w.store).hold().unwrap(), &[]).unwrap();
    let task = Input::stored(&registry, &access, &t).unwrap();
    let v = check(selected(&task, "scripted"));
    let v = add(ArtifactKind::Verifier, &v, of());
    registry.case(&access, [&t, &e, &v]).unwrap();

    let environment = Input::stored(&registry, &access, &e).unwrap();
    let verifier = Input::stored(&registry, &access, &v).unwrap();
    let runs = Runs::open(&w.source).unwrap();
    let plan = runs.plan(&environment).unwrap();
    let admission = runs.admit(&plan, &task, &environment, &verifier).unwrap();
    assert!(admission.case.is_ok());
    assert_eq!(admission.verifier, v.digest);

    let hash = line_digest(CHECK.as_bytes()).0.replace("sha256:", "");
    let (a, b) = (&hash[..2], &hash[2..4]);
    let blob = w
        .store
        .join(format!("registry/blobs/sha256/{a}/{b}/{hash}"));
    assert_eq!(fs::read(&blob).unwrap(), CHECK.as_bytes());
    fs::remove_file(&blob).unwrap();
    fs::write(&blob, WEAK).unwrap();
    let e = Input::stored(&registry, &access, &v).unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e}");
}

/// What you say of the task and of the environment.
const SETTINGS: &str = r#"
[settings.task-original]
needs = ["scripted"]

[settings.env-snapshot]
requires = ["scripted"]
limits = { seconds = 60, memory_mb = 64 }
must_have = ["total.py", "run.sh"]
"#;

/// The conversations of one repo, which has edits that were not committed.
impl World {
    fn work(&self) -> PathBuf {
        let work = self.source.with_file_name("work");
        if !work.exists() {
            fs::create_dir(&work).unwrap();
            fs::write(work.join("total.py"), "committed\n").unwrap();
            fs::write(work.join(".gitignore"), "out\n").unwrap();
            fs::write(work.join("run.sh"), "true\n").unwrap();
            let runs = fs::Permissions::from_mode(0o755);
            fs::set_permissions(work.join("run.sh"), runs).unwrap();
            git(&work, &["init", "-q"]);
            git(&work, &["add", "."]);
            git(&work, &["commit", "-q", "-m", "first"]);
            fs::write(work.join("new.txt"), "not tracked\n").unwrap();
            fs::write(work.join("out"), "ignored\n").unwrap();
        }
        fs::write(work.join("total.py"), BUG).unwrap();
        work
    }

    /// A conversation: the agent fixes the bug, and then you correct it.
    fn conversation(&self) -> ConversationId {
        let work = self.work();
        let replies = vec![reply(&[becomes(FIXED)]), reply(&[]), reply(&[])];
        let (port, model) = serve("200 OK", replies);
        self.commit(port, &self.scripted("none", "scripted", &json!([])));
        let agent = Harness::load(&self.source, None, Arc::new(Vault)).unwrap();
        let c = agent.start(ConversationSpec::new(&work)).unwrap();
        let log = JsonlStore::new(&self.store);
        let deadline = Instant::now() + Duration::from_secs(60);
        for (turn, text) in ["Fix total.", "No, SUM ALL OF THEM."].iter().enumerate() {
            c.send(text).unwrap();
            loop {
                assert!(Instant::now() < deadline, "{:?}", c.state());
                thread::sleep(Duration::from_millis(5));
                let events = log.read(c.id(), 1, u32::MAX).unwrap();
                let ended = |e: &&Event| matches!(e.body, Body::TurnEnded(_));
                let over = events.iter().filter(ended).count() > turn;
                match c.state().unwrap() {
                    ConversationState::Ended { .. } if over => break,
                    ConversationState::AwaitingAnswer => {
                        let asks = |e: &&Event| matches!(&e.body, Body::CallState(s) if s.state == CallState::Asking);
                        let asked = events.iter().rfind(asks).unwrap();
                        let _ = c.answer(asked.call.as_ref().unwrap(), UserAnswer::Allow);
                    }
                    _ => {}
                }
            }
        }
        model.join().unwrap();
        assert_eq!(fs::read_to_string(work.join("total.py")).unwrap(), FIXED);
        c.id().clone()
    }

    /// The conversation from its event `first` on, and what eft itself may
    /// read when it is in the train window.
    fn record(&self, id: &ConversationId, first: u64) -> (ArtifactRef, Access) {
        let last = JsonlStore::new(&self.store).head(id).unwrap();
        let registry = Registry::open(&self.store);
        let whole = registry.record(id, first, last).unwrap();
        let placed = train::Placed {
            id: id.clone(),
            counts: true,
            window: kernel::Window::Train,
            began: Timestamp::from_ms(1),
        };
        let record = Record::open(&self.store);
        let access = Access::host(&record.hold().unwrap(), &[placed]).unwrap();
        (whole, access)
    }

    /// What the generator `name` makes of `of`, with these settings.
    fn makes(
        &self,
        name: &str,
        (of, access): &(ArtifactRef, Access),
        settings: &str,
    ) -> Result<ArtifactRef, String> {
        let fresh = self.scripted("all", "scripted", &json!([]));
        self.commit(1, &format!("{fresh}\n{settings}"));
        let makers = Makers::open(&self.source, Box::new(Vault)).unwrap();
        match makers.make(access, name, slice::from_ref(of), 1) {
            Ok(mut made) => Ok(made.remove(0)),
            Err(Error::Makes(_, why)) => Err(why),
            Err(e) => panic!("{e}"),
        }
    }

    fn stored(&self, access: &Access, r: &ArtifactRef) -> Result<Input, String> {
        let input = Input::stored(&Registry::open(&self.store), access, r);
        input.map_err(|e| e.to_string())
    }
}

/// The files of an environment: what each holds, and whether it runs.
fn holding(input: &Input) -> BTreeMap<&str, (&str, bool)> {
    let mut files = BTreeMap::new();
    for f in &input.files {
        let text = str::from_utf8(&f.data).unwrap();
        files.insert(f.path.as_str(), (text, f.executable));
    }
    files
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_conversation_becomes_a_task_that_starts_where_it_did() {
    let w = World::new();
    let from = w.record(&w.conversation(), 1);
    let access = &from.1;
    let t = w.makes("task-original", &from, SETTINGS).unwrap();
    let e = w.makes("env-snapshot", &from, SETTINGS).unwrap();
    let task = w.stored(access, &t).unwrap();
    let environment = w.stored(access, &e).unwrap();
    let body: Value = serde_json::from_str(&task.body).unwrap();
    assert_eq!(body, json!({"prompt": "Fix total.", "needs": ["scripted"]}));
    let initial = BTreeMap::from([
        (".gitignore", ("out\n", false)),
        ("new.txt", ("not tracked\n", false)),
        ("run.sh", ("true\n", true)),
        ("total.py", (BUG, false)),
    ]);
    assert_eq!(holding(&environment), initial);
    // They were not copied, and the manifest has what you said.
    let registry = Registry::open(&w.store);
    let manifest = registry.get(access, &e).unwrap().manifest;
    assert!(manifest.files.is_empty());
    let settings = &manifest.maker.unwrap().config["settings"];
    assert_eq!(settings["limits"]["memory_mb"], 64);

    // The agent finds the bug, and is told nothing of what came later. The
    // same environment does for another task of the family.
    let other = json!({"prompt": "Fix total. Why?", "needs": []}).to_string();
    let draft = Draft {
        kind: ArtifactKind::Task,
        schema: 1,
        body: other,
        files: vec![],
    };
    let other = registry.add(draft, Origin::Parents(vec![from.0.clone()]));
    let other = w.stored(access, &other.unwrap()).unwrap();
    for task in [&task, &other] {
        let look = format!("{HERE}/total.py");
        let (port, model) = serve("200 OK", vec![reply(&[read(&look)]), reply(&[])]);
        w.commit(port, &w.scripted("all", "scripted", &json!([])));
        let runs = Runs::open(&w.source).unwrap();
        let agent = runs.agent(None, Arc::new(Vault)).unwrap();
        let plan = runs.plan(&environment).unwrap();
        let run = runs.run(&agent, &plan, task, &environment).unwrap();
        assert_eq!(started(&run).len(), initial.len());
        let sent = model.join().unwrap();
        assert!(sent[1].contains("xs[1:]"), "{}", sent[1]);
        for body in sent {
            assert!(body.contains("Fix total."), "{body}");
            assert!(!body.contains("SUM ALL OF THEM"), "{body}");
            assert!(!body.contains("sum(xs)"), "{body}");
        }
    }

    // What was made of another conversation is not a pair with it.
    let next = w.record(&w.conversation(), 1);
    let runs = |task: &Input, environment: &Input| {
        let runs = Runs::open(&w.source).unwrap();
        let agent = runs.agent(None, Arc::new(Vault)).unwrap();
        let plan = runs.plan(environment).unwrap();
        runs.run(&agent, &plan, task, environment)
    };
    let e = w.makes("env-snapshot", &next, SETTINGS).unwrap();
    let own = environment;
    let environment = w.stored(&next.1, &e).unwrap();
    let before = fs::read_dir(w.store.join("runs")).unwrap().count();
    let why = runs(&task, &environment).err().unwrap();
    assert!(matches!(&why, Error::Refused(why) if why.contains("one source")));
    // Nor is a check of one, whatever it names.
    let check = check(selected(&task, "scripted"));
    let file = |f: &File| NewFile {
        path: f.path.clone(),
        data: f.data.clone(),
        executable: f.executable,
    };
    let draft = Draft {
        kind: ArtifactKind::Verifier,
        schema: 1,
        body: check.body.clone(),
        files: check.files.iter().map(file).collect(),
    };
    let mut foreign = draft.clone();
    let v = registry.add(draft, Origin::Parents(vec![from.0.clone(), t.clone()]));
    let v = w.stored(access, &v.unwrap()).unwrap();
    let open = Runs::open(&w.source).unwrap();
    let plan = open.plan(&environment).unwrap();
    let why = open.admit(&plan, &task, &environment, &v).err().unwrap();
    assert!(why.to_string().contains("one source"), "{why}");
    // Nor one of the other conversation, which the registry lets no draft
    // give this task: it is changed after it was read.
    let theirs = w.makes("task-original", &next, SETTINGS).unwrap();
    foreign.body = json!({"task": theirs.digest, "reference": "fix"}).to_string();
    let v = registry.add(foreign, Origin::Parents(vec![next.0.clone(), theirs]));
    let mut v = w.stored(&next.1, &v.unwrap()).unwrap();
    v.body = check.body;
    let plan = open.plan(&own).unwrap();
    let why = open.admit(&plan, &task, &own, &v).err().unwrap();
    assert!(why.to_string().contains("one source"), "{why}");
    assert_eq!(fs::read_dir(w.store.join("runs")).unwrap().count(), before);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_can_not_be_made_again_is_said_with_what_to_do() {
    let w = World::new();
    let id = w.conversation();
    let from = w.record(&id, 1);

    // Nothing is guessed that the owner did not say.
    let why = w.makes("env-snapshot", &from, "").unwrap_err();
    assert!(why.contains("[settings.env-snapshot]"), "{why}");
    let why = w.makes("task-original", &from, "").unwrap_err();
    assert!(why.contains("[settings.task-original]"), "{why}");
    let lacks = SETTINGS.replace("run.sh", "gone.sh");
    let why = w.makes("env-snapshot", &from, &lacks).unwrap_err();
    assert!(why.contains("`gone.sh` is in `must_have`"), "{why}");

    // A later part has other files, and its first message corrects another.
    let later = w.record(&id, 2);
    for name in ["env-snapshot", "task-original"] {
        let why = w.makes(name, &later, SETTINGS).unwrap_err();
        assert!(why.contains("from its first event"), "{name}: {why}");
    }
    let why = w.stored(&later.1, &later.0).unwrap_err();
    assert!(why.contains("it is not known which files"), "{why}");

    // One file is gone, then all of them are.
    let e = w.makes("env-snapshot", &from, SETTINGS).unwrap();
    let less = SETTINGS.replace(
        "must_have = [\"total.py\", ",
        "leave_out = [\"new.txt\"]\nmust_have = [",
    );
    let less = w.makes("env-snapshot", &from, &less).unwrap();
    w.stored(&from.1, &e).unwrap();
    let snapshots = w.store.join("snapshots.git");
    let repo = |args: &[&str]| git(&snapshots, args);
    let pack = snapshots.join("objects/pack");
    for entry in fs::read_dir(&pack).into_iter().flatten().flatten() {
        // As single files, each of which can be lost.
        if entry.path().extension().is_some_and(|x| x == "pack") {
            let held = w.source.with_file_name("held.pack");
            fs::rename(entry.path(), &held).unwrap();
            let file = fs::File::open(&held).unwrap();
            let mut unpack = process::Command::new("git");
            unpack
                .arg("-C")
                .arg(&snapshots)
                .args(["unpack-objects", "-q"]);
            assert!(unpack.stdin(file).status().unwrap().success());
        }
        let _ = fs::remove_file(entry.path());
    }
    w.stored(&from.1, &e).unwrap();
    let commit = repo(&["for-each-ref", "--format=%(objectname)"]);
    let lose = |name: &str| {
        let hash = repo(&["rev-parse", name]);
        fs::remove_file(snapshots.join(format!("objects/{}/{}", &hash[..2], &hash[2..]))).unwrap();
    };
    lose(&format!("{commit}:new.txt"));
    let why = w.stored(&from.1, &e).unwrap_err();
    assert!(
        why.contains("`new.txt`") && why.contains("leave it out"),
        "{why}"
    );
    let left = w.stored(&from.1, &less).unwrap();
    assert_eq!(left.files.len(), 3);
    lose(&commit);
    let why = w.stored(&from.1, &less).unwrap_err();
    assert!(why.contains("not in the store any more"), "{why}");
    let why = w.makes("env-snapshot", &from, SETTINGS).unwrap_err();
    assert!(why.contains("not in the store any more"), "{why}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_file_that_may_hold_a_secret_or_leads_away_goes_into_no_workspace_unseen() {
    let w = World::new();
    let work = w.work();
    // These are tracked, so the snapshot has them.
    fs::create_dir(work.join("notes")).unwrap();
    fs::write(work.join("notes/.env"), "T0KEN").unwrap();
    fs::write(work.join("notesbook"), "").unwrap();
    symlink("/etc/hosts", work.join("hosts")).unwrap();
    git(&work, &["add", "."]);
    // And this one is not.
    fs::write(work.join(".env.local"), "T0KEN").unwrap();
    let from = w.record(&w.conversation(), 1);
    let access = &from.1;

    let made = |more: &str| {
        let more = SETTINGS.replace("must_have", &format!("{more}\nmust_have"));
        w.makes("env-snapshot", &from, &more)
    };
    let why = made("").unwrap_err();
    assert!(
        why.starts_with("1 files") || why.contains(" 1 files"),
        "{why}"
    );
    let accept = "accept_omissions = true\n";
    let e = made(accept).unwrap();
    let why = w.stored(access, &e).unwrap_err();
    assert!(why.contains("`hosts` is a link"), "{why}");

    let accept = format!("{accept}leave_out = [\"hosts\"]\n");
    let e = made(&accept).unwrap();
    let environment = w.stored(access, &e).unwrap();
    let plan = |allows: &str| {
        let fresh = w.scripted("all", "scripted", &json!([]));
        w.commit(1, &format!("{allows}\n{fresh}"));
        let plan = Runs::open(&w.source).unwrap().plan(&environment);
        plan.map_err(|e| e.to_string())
    };
    let why = plan("").unwrap_err();
    assert!(
        why.contains("`notes/.env`") && !why.contains("T0KEN"),
        "{why}"
    );
    plan("secret_files = [\"notes/.env\"]").unwrap();

    // Or without it, or with another in its place.
    let e = made(&accept.replace("\"hosts\"", "\"hosts\", \"notes\"")).unwrap();
    let environment = w.stored(access, &e).unwrap();
    assert!(!holding(&environment).contains_key("notes/.env"));
    assert!(holding(&environment).contains_key("notesbook"));
    let runs = Runs::open(&w.source).unwrap();
    runs.plan(&environment).unwrap();
    let own = format!("{accept}\n[settings.env-snapshot.files]\n\"run.sh\" = \"false\"\n");
    let own = format!("{}\n{own}", SETTINGS.replace("must_have", "#"));
    let e = w.makes("env-snapshot", &from, &own).unwrap();
    let environment = w.stored(access, &e).unwrap();
    assert_eq!(holding(&environment)["run.sh"], ("false", false));
    // Every name above a file counts, in what is given too.
    let aws = own.replace("\"run.sh\" =", "\".aws/config\" =");
    let aws = aws.replace("[\"hosts\"]", "[\"hosts\", \"notes\"]");
    let e = w.makes("env-snapshot", &from, &aws).unwrap();
    let why = runs.plan(&w.stored(access, &e).unwrap()).unwrap_err();
    assert!(why.to_string().contains("`.aws/config`"), "{why}");
    // One that could not be there with the others.
    for path in ["notes", "run.sh/a", "RUN.sh", "Notes"] {
        let own = own.replace("\"run.sh\" =", &format!("\"{path}\" ="));
        let e = w.makes("env-snapshot", &from, &own).unwrap();
        let why = w.stored(access, &e).unwrap_err();
        assert!(why.contains(&format!("`{path}` can't be next to")), "{why}");
    }
    // It has that path once.
    assert_eq!(environment.files.len(), holding(&environment).len());
}

/// Here a program prints more than the plugin that grades has memory for.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_program_that_prints_too_much_fails_and_is_graded() {
    let w = World::new();
    let much = "x".repeat(1 << 20);
    let answers = json!([
        {"argv": ["spam"], "when": {"total.py": FIXED}, "stdout": &much, "stderr": &much},
        {"argv": ["spam"], "stdout": "x"},
    ]);
    w.commit(1, &w.scripted("all", "scripted", &answers));
    let (environment, task) = (environment(&["scripted"], 60), task(&["scripted"]));
    let mut from = selected(&task, "scripted");
    from.wrong.clear();
    from.tests = vec![from.tests[0].clone(); 50];
    for (n, test) in from.tests.iter_mut().enumerate() {
        test.argv = vec!["spam".into()];
        test.prints = if n == 0 { "y" } else { "x" }.into();
    }
    let runs = Runs::open(&w.source).unwrap();
    let plan = runs.plan(&environment).unwrap();
    let admission = runs.admit(&plan, &task, &environment, &check(from));
    let left_out = admission.unwrap().case.unwrap_err();
    let failed = vec!["some".to_string(); 50];
    assert_eq!(left_out, Exclusion::FixFails(failed));
}

/// A stand-in for Docker that takes its time to make a container and to
/// start one, and whose program then answers at once.
const SLOW: &str = r#"#!/bin/sh
state="$(dirname "$0")/state"
case "$1" in
  version) echo "1 linux/any" ;;
  image) echo ;;
  ps) ;;
  create)
    for arg; do case "$arg" in --workdir=*) dir="${arg#--workdir=}" ;; esac; done
    said=2
    case "$*" in
      *memory.max*) said=67108864 ;;
      *none) said=0 ;;
      *) if grep -q "sum(xs)" "$dir/total.py"; then said=3; sleep 1.5; touch "$state.slow"; fi ;;
    esac
    echo "$said" > "$state.said"
    echo id ;;
  start)
    if [ -e "$state.slow" ]; then sleep 1.5; fi
    touch "$state.runs"
    cat "$state.said" ;;
  inspect) if [ -e "$state.runs" ]; then echo 2026; else echo 0001-01-01; fi ;;
  rm) rm -f "$state.runs" "$state.slow" ;;
esac
"#;

/// The limit here is 1 s, and it is for the program alone.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_slow_engine_does_not_fail_a_right_program() {
    use std::os::unix::fs::PermissionsExt;
    const NAME: &str = "a_slow_engine_does_not_fail_a_right_program";
    if std::env::var_os("SLOW_ENGINE").is_none() {
        // The stand-in is found by the PATH, which is the whole process's.
        let bin = tempfile::tempdir().unwrap();
        let docker = bin.path().join("docker");
        fs::write(&docker, SLOW).unwrap();
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap();
        let out = process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--include-ignored"])
            .env("SLOW_ENGINE", "1")
            .env("PATH", format!("{}:{path}", bin.path().display()))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        return;
    }
    let w = World::new();
    w.commit(1, &python("container"));
    let (environment, task) = (environment(&["python-3.13"], 1), task(&["python-3.13"]));
    let mut from = selected(&task, "python-3.13");
    from.wrong.clear();
    let runs = Runs::open(&w.source).unwrap();
    let plan = runs.plan(&environment).unwrap();
    let admission = runs.admit(&plan, &task, &environment, &check(from));
    admission.unwrap().case.unwrap();
}
