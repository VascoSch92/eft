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
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use event_log::{BlobStore, Content, JsonlStore, LocalBlobStore, LogStore, line_digest};
use gateway::{Command, File, Secret, Secrets};
use harness::{Error, ExecutionPlan, Input, Report, Run, Runs};
use serde_json::{Value, json};
use types::{Body, CallState, Commit, Event, RunEnd};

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

[fresh]
{fresh}
"#
        );
        fs::write(self.source.join("eft.toml"), manifest).unwrap();
        fs::write(self.source.join("train.toml"), recipe).unwrap();
        git(&self.source, &["add", "."]);
        git(&self.source, &["commit", "-q", "-m", "version"]);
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

fn file(path: &str, text: &str) -> File {
    File {
        path: path.into(),
        data: text.into(),
        executable: false,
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
            file("total.py", "def total(xs):\n    return sum(xs[1:])\n"),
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
