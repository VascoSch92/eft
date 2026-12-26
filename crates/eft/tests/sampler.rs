//! What a search finds among the training artifacts, and what a sampler may
//! choose of it. `fixture-chooses` does what the test tells it to. What a
//! sampler asks of the conversations is answered by the test itself. No
//! model is asked, and no program runs but a stand-in for an engine.

#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use event_log::{BlobStore, EventDraft, JsonlStore, LocalBlobStore, LogStore, line_digest};
use gateway::{Secret, Secrets};
use harness::{Contents, Error, Index, Input, Runs, Sampler};
use host::{Attempt, BuildReport, Example, Index as _, Outcome, ParamInfo, Rejection, Request};
use host::{RunCase, Training};
use kernel::Window;
use serde_json::{Value, json};
use train::{Access, Draft, NewFile, Origin, Record, Registry};
use types::{
    ArtifactKind, ArtifactRef, Body, By, Commit, ConversationId, ConversationStarted, Digest,
    Event, InputBody, Snapshot, Timestamp,
};

use ArtifactKind::{Environment, Task, Trajectory, Verifier};

const TRAIN: host::Window = host::Window::Train;
const DEV: host::Window = host::Window::Dev;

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
    String::from_utf8(out.stdout).unwrap().trim().into()
}

/// What a sampler is told of the conversations.
struct Told {
    windows: Vec<(String, host::Window)>,
    fails: Vec<String>,
    /// What `fixture-chooses` does.
    does: String,
}

impl Training for Told {
    fn conversations(&self, window: host::Window) -> Result<Vec<String>, String> {
        let of = self.windows.iter().filter(|(_, w)| *w == window);
        Ok(of.map(|(c, _)| c.clone()).collect())
    }
    fn trace(&self, _: &str) -> Result<Vec<(Event, String)>, String> {
        unreachable!()
    }
    fn score(&self, conversation: &str, at: &str) -> Result<Outcome, String> {
        assert_eq!(at, "main");
        let failed = self.fails.iter().any(|c| c == conversation);
        Ok(Outcome {
            checks: vec![("a".into(), true), ("b".into(), !failed)],
            tokens: 0,
        })
    }
    fn params(&self) -> Result<Vec<ParamInfo>, String> {
        unreachable!()
    }
    fn source(&self, param: &str) -> Result<String, String> {
        assert_eq!(param, "does");
        Ok(self.does.clone())
    }
    fn attempts(&self) -> Result<Vec<Attempt>, String> {
        unreachable!()
    }
    fn new_candidate(&self, _: &str) -> Result<String, String> {
        unreachable!()
    }
    fn write(&self, _: &str, _: &str, _: &str, _: String) -> Result<Result<(), String>, String> {
        unreachable!()
    }
    fn build(&self, _: &str) -> Result<Result<BuildReport, String>, String> {
        unreachable!()
    }
    fn eval_dev(&self, _: &str, _: &[String]) -> Result<Vec<Outcome>, String> {
        unreachable!()
    }
    fn submit(&self, _: &str, _: &str) -> Result<Result<bool, Rejection>, String> {
        unreachable!()
    }
    fn complete(&self, _: &Request) -> Result<Result<String, String>, String> {
        unreachable!()
    }
}

/// An agent, and the store of its conversations.
struct World {
    _tmp: tempfile::TempDir,
    source: PathBuf,
    store: PathBuf,
    windows: Vec<(String, Window)>,
}

/// A trajectory and the case that was made from it.
struct Made {
    trajectory: ArtifactRef,
    case: [ArtifactRef; 3],
}

impl World {
    fn new() -> World {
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
            "sample-failures",
            "sample-seeded",
            "fixture-chooses",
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
            windows: Vec::new(),
        }
    }

    /// The sampler of a recipe that names `name`, or none.
    fn sampler(&self, name: Option<&str>) -> Option<Sampler> {
        let manifest = "store = \"../store\"\n[plugins]\nmessages = \"context-basic\"\n\
             policies = [\"policy-base\"]\ntools = []\nmodels = [\"model-http\"]\n\
             [model]\nadapter = \"model-http\"\nname = \"scripted\"\n\
             url = \"http://127.0.0.1:9/v1/chat/completions\"\nmax_tokens = 256\n\
             context_tokens = 32000\n[budget]\nmodel_calls = 9\n";
        let answer = |argv: [&str; 2], when: Value, prints: &str| json!({"argv": argv, "when": when, "stdout": prints});
        let mut answers = vec![answer(["echo", "old"], json!({}), "old\n")];
        for n in ["0\n", "1\n", "2\n"] {
            answers.push(answer(["cat", "n.txt"], json!({"n.txt": n}), n));
        }
        let answers = Value::from(answers).to_string();
        let sampler = name.map_or(String::new(), |n| format!("sampler = \"plugins/{n}\"\n"));
        let recipe = format!(
            "[objective]\noutcomes = [\"denied_refused\"]\n[windows]\ndev = 1\ngate = 1\ntest = 1\n\
             [gate]\nrule = \"net_gain >= 1\"\nregressions = 0\nreproduce = 1\ncap = 1\nqueries = 1\n\
             [plugins]\nattributor = \"plugins/none\"\nsearch = \"plugins/none\"\n\
             resolver = \"plugins/resolve-first\"\ntask_verifier = \"plugins/grade-tests\"\n{sampler}\
             [fresh]\nprovider = \"fixture\"\n[fresh.runtimes]\n\
             \"fixture:answers.json@{}\" = [\"scripted\"]\n",
            line_digest(answers.as_bytes()).0
        );
        fs::write(self.answers(), answers).unwrap();
        fs::write(self.source.join("eft.toml"), manifest).unwrap();
        fs::write(self.source.join("train.toml"), recipe).unwrap();
        git(&self.source, &["add", "."]);
        git(
            &self.source,
            &["commit", "-q", "--allow-empty", "-m", "version"],
        );
        Sampler::open(&self.source).unwrap()
    }

    /// The file without which no workspace can be opened.
    fn answers(&self) -> PathBuf {
        self.source.join("answers.json")
    }

    fn registry(&self) -> Arc<Registry> {
        Arc::new(Registry::open(&self.store))
    }

    /// The conversation `c` in `window`, as a trajectory.
    fn conversation(&mut self, c: &str, window: Window) -> ArtifactRef {
        self.started_with(c, window, None)
    }

    /// The same, which started from the files of a commit.
    fn started_with(&mut self, c: &str, window: Window, commit: Option<Commit>) -> ArtifactRef {
        self.said(c, window, commit, &format!("said in {c}"))
    }

    /// The same, in which you said `text`.
    fn said(&mut self, c: &str, window: Window, commit: Option<Commit>, text: &str) -> ArtifactRef {
        let (id, log) = (ConversationId(c.into()), JsonlStore::new(&self.store));
        let message = LocalBlobStore::new(&self.store)
            .put(text.as_bytes())
            .unwrap();
        let started = ConversationStarted {
            workspace: format!("/w/{text}"),
            snapshot: commit.is_some().then(|| Snapshot {
                commit,
                ..Snapshot::default()
            }),
        };
        let fence = log.acquire(&id).unwrap();
        for body in [
            Body::ConversationStarted(started),
            Body::InputUser(InputBody { message }),
        ] {
            let draft = EventDraft {
                ts: Timestamp::from_ms(100),
                call: None,
                cand: None,
                by: By::Kernel,
                body,
            };
            log.append(&id, draft, fence).unwrap();
        }
        log.release(&id, fence).unwrap();
        self.windows.push((c.into(), window));
        self.registry().record(&id, 1, 2).unwrap()
    }

    /// Redacts the message of the conversation `c`.
    fn redact(&self, c: &str) {
        let (id, log) = (ConversationId(c.into()), JsonlStore::new(&self.store));
        let fence = log.acquire(&id).unwrap();
        let blob = line_digest(format!("said in {c}").as_bytes());
        LocalBlobStore::new(&self.store)
            .redact(&log, &id, fence, Timestamp::from_ms(200), &blob, "test")
            .unwrap();
        log.release(&id, fence).unwrap();
    }

    /// Adds an artifact to the family of `of`.
    fn add(
        &self,
        kind: ArtifactKind,
        of: &ArtifactRef,
        body: Value,
        files: &[(&str, &str)],
    ) -> ArtifactRef {
        let file = |(path, data): &(&str, &str)| NewFile {
            path: (*path).into(),
            data: (*data).into(),
            executable: false,
        };
        let draft = Draft {
            kind,
            schema: 1,
            body: body.to_string(),
            files: files.iter().map(file).collect(),
        };
        let origin = Origin::Parents(vec![of.clone()]);
        self.registry().add(draft, origin).unwrap()
    }

    /// The check that `n.txt` has `right` in it, for `task`.
    fn check(&self, task: &ArtifactRef, right: &str) -> ArtifactRef {
        let to = |n: u8| format!("--- a/n.txt\n+++ b/n.txt\n@@ -1 +1 @@\n-0\n+{n}\n");
        let body = json!({
            "task": task.digest, "commands": [["cat", "n.txt"], ["echo", "old"]],
            "prints": [right, "old\n"], "names": ["new", "old"],
            "reference": "reference.patch", "wrong": ["wrong.patch"],
        });
        let files = [("reference.patch", &*to(1)), ("wrong.patch", &*to(2))];
        self.add(Verifier, task, body, &files)
    }

    fn environment(&self, of: &ArtifactRef, requires: &str) -> ArtifactRef {
        let limits = json!({"seconds": 60, "memory_mb": 64});
        let body = json!({"requires": [requires], "limits": limits});
        self.add(Environment, of, body, &[("n.txt", "0\n")])
    }

    /// The conversation `c` in `window`, with a case that can be trusted.
    fn made(&mut self, c: &str, window: Window) -> Made {
        let trajectory = self.conversation(c, window);
        let body = json!({"prompt": format!("the task of {c}"), "needs": []});
        let task = self.add(Task, &trajectory, body, &[]);
        let environment = self.environment(&task, "scripted");
        let verifier = self.check(&task, "1\n");
        Made {
            trajectory,
            case: [task, environment, verifier],
        }
    }

    /// As a search reads them now, or as eft itself.
    fn access(&self, host: bool) -> Access {
        let placed = |(c, window): &(String, Window)| train::Placed {
            id: ConversationId(c.clone()),
            counts: true,
            window: *window,
            began: Timestamp::from_ms(100),
        };
        let placed: Vec<_> = self.windows.iter().map(placed).collect();
        let record = Record::open(&self.store);
        let held = record.hold().unwrap();
        let access = if host { Access::host } else { Access::search };
        access(&held, &placed).unwrap()
    }

    /// What a search finds now. `fresh` as if the recipe has `[fresh]`.
    fn index(&self, fresh: bool) -> Arc<Index> {
        let (search, host) = (self.access(false), self.access(true));
        let runs = fresh.then(|| Arc::new(Runs::open(&self.source).unwrap()));
        let contents = Arc::new(Contents::open(&self.source, Arc::new(Own)).unwrap());
        Arc::new(Index::open(self.registry(), search, host, runs, contents))
    }

    fn told(&self, fails: &[&str], does: &Value) -> Arc<Told> {
        let window = |(c, w): &(String, Window)| match w {
            Window::Train => Some((c.clone(), TRAIN)),
            Window::Dev => Some((c.clone(), DEV)),
            _ => None,
        };
        Arc::new(Told {
            windows: self.windows.iter().filter_map(window).collect(),
            fails: fails.iter().map(|c| (*c).into()).collect(),
            does: does.to_string(),
        })
    }

    /// What each of `steps` returned to `fixture-chooses`.
    fn says(&self, sampler: &Sampler, index: &Arc<Index>, steps: &Value) -> Vec<Value> {
        let told = self.told(&[], steps);
        match sampler.sample(told, index.clone(), TRAIN, 9, 1) {
            Err(Error::Samples(name, why)) => {
                assert_eq!(name, "fixture-chooses");
                serde_json::from_str(&why).unwrap()
            }
            other => panic!("{other:?}"),
        }
    }
}

fn run(case: &[ArtifactRef; 3]) -> RunCase {
    let [task, environment, verifier] = case;
    RunCase {
        task: task.into(),
        environment: environment.into(),
        verifier: verifier.into(),
    }
}

fn kind(r: &ArtifactRef) -> &'static str {
    match r.kind {
        Trajectory => "trajectory",
        Task => "task",
        Environment => "environment",
        Verifier => "verifier",
    }
}

fn step(name: &str, r: &ArtifactRef) -> Value {
    json!({"do": name, "of": [kind(r), r.digest], "path": "n.txt"})
}

/// All that the world of a sampler can list.
fn lists() -> Value {
    let kinds = ["trajectory", "task", "environment", "verifier"];
    let of = |window: &'static str| {
        let find = move |kind| json!({"do": "find", "window": window, "kind": kind});
        let cases = json!({"do": "cases", "window": window});
        kinds.into_iter().map(find).chain([cases])
    };
    of("train").chain(of("dev")).collect()
}

/// The names of what was chosen: that of a trajectory, or of a task.
fn names(chosen: &[Example]) -> Vec<&str> {
    let mut names = Vec::new();
    for example in chosen {
        names.push(match example {
            Example::Replay(r) => r.digest.as_str(),
            Example::Fresh(case) => case.task.digest.as_str(),
        });
    }
    names
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn two_samplers_choose_different_examples_through_one_interface() {
    let mut w = World::new();
    let fine = w.made("fine", Window::Train);
    let bad = w.made("bad", Window::Train);
    let worse = w.conversation("worse", Window::Train);
    for n in 0..6 {
        w.conversation(&format!("t{n}"), Window::Train);
    }
    w.made("dev", Window::Dev);
    // Nobody answered in one that is not recorded, whatever it says.
    let made = json!({"source": "fresh", "conversation": "worse"});
    let made = w.add(Trajectory, &worse, made, &[]);
    let fails = ["bad", "worse", "dev"];
    let choose = |name: &str, want: u32, seed: u64| {
        let sampler = w.sampler(Some(name)).unwrap();
        let sample = || {
            let told = w.told(&fails, &json!([]));
            sampler.sample(told, w.index(true), TRAIN, want, seed)
        };
        let chosen = sample().unwrap();
        // The same input and seed give the same answer.
        assert_eq!(chosen, sample().unwrap(), "{name}");
        chosen
    };

    let failed: BTreeSet<&str> = [&bad.trajectory, &bad.case[0], &worse]
        .map(|r| r.digest.0.as_str())
        .into();
    for seed in 0..3 {
        let chosen = choose("sample-failures", 3, seed);
        assert_eq!(BTreeSet::from_iter(names(&chosen)), failed, "{seed}");
    }
    let seeded = choose("sample-seeded", 3, 1);
    assert_eq!(seeded.len(), 3);
    assert_ne!(BTreeSet::from_iter(names(&seeded)), failed);
    assert_ne!(seeded, choose("sample-seeded", 3, 2));

    // Both take all that there is in the window, and nothing else.
    for name in ["sample-failures", "sample-seeded"] {
        let all = choose(name, 99, 1);
        assert_eq!(all.len(), 9 + 2, "{name}");
        assert!(all.contains(&Example::Fresh(run(&fine.case))), "{name}");
        assert!(!names(&all).contains(&made.digest.0.as_str()), "{name}");
    }
    assert!(w.sampler(None).is_none());
}

/// Of what is held back, of what was revoked and of what never was, a sampler
/// gets the same: nothing. It doesn't read how a result is checked either.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_is_private_looks_like_what_is_not_there() {
    let mut w = World::new();
    let sampler = w.sampler(Some("fixture-chooses")).unwrap();
    let shown = w.made("shown", Window::Train);
    let dev = w.made("dev", Window::Dev);
    let index = w.index(true);
    let before = w.says(&sampler, &index, &lists());
    let digests = |all: &[&ArtifactRef]| json!(all.iter().map(|r| &r.digest).collect::<Vec<_>>());
    let of = |m: &Made| {
        let [t, e, v] = &m.case;
        let each = [&m.trajectory, t, e, v].map(|r| digests(&[r]));
        each.into_iter().chain([json!([digests(&[t, e, v])])])
    };
    assert_eq!(before, of(&shown).chain(of(&dev)).collect::<Vec<_>>());

    let gate = w.made("gate", Window::Gate);
    let test = w.made("test", Window::Test);
    let gone = w.made("gone", Window::Train);
    let index = w.index(true);
    assert_eq!(index.cases(TRAIN).unwrap().len(), 2);
    let id = ConversationId("gone".into());
    w.registry().revoke(&id).unwrap();
    // Also what the index had admitted already.
    assert_eq!(w.says(&sampler, &index, &lists()), before);

    let never = |r: &ArtifactRef| ArtifactRef {
        kind: r.kind,
        digest: Digest(format!("sha256:{}", "0".repeat(64))),
    };
    let mut hidden = vec![shown.case[2].clone(), dev.case[2].clone()];
    for made in [&gate, &test, &gone] {
        hidden.push(made.trajectory.clone());
        hidden.extend(made.case.clone());
        assert!(index.case(&made.case).unwrap().is_none());
    }
    hidden.extend([&shown.trajectory, &shown.case[0], &shown.case[1]].map(never));
    let reads = ["get", "events", "files", "read"];
    let steps = hidden.iter().flat_map(|r| reads.map(|name| step(name, r)));
    let said = w.says(&sampler, &index, &steps.collect());
    assert_eq!(said, vec![Value::Null; 4 * hidden.len()]);

    // What it may read it does read, with the text of the messages.
    let [task, environment, _] = &shown.case;
    let steps = json!([
        step("get", task),
        step("events", &shown.trajectory),
        step("files", environment),
        step("read", environment),
    ]);
    let said = w.says(&sampler, &index, &steps);
    assert!(said[0].as_str().unwrap().contains("the task of shown"));
    assert!(said[1][1].as_str().unwrap().contains("said in shown"));
    assert_eq!(said[2..], [json!(["n.txt"]), json!("0\n")]);

    // Nor can it choose any of that, or what is no recorded trajectory.
    // Nothing says which it was.
    let fresh = json!({"source": "fresh", "conversation": "shown"});
    let fresh = w.add(Trajectory, &shown.trajectory, fresh, &[]);
    assert!(index.find(TRAIN, Trajectory).unwrap().contains(&fresh));
    let chooses = |examples: Vec<Vec<&ArtifactRef>>, want: u32| {
        let name = |r: &&ArtifactRef| json!([kind(r), r.digest]);
        let all: Vec<Value> = examples
            .iter()
            .map(|refs| refs.iter().map(name).collect())
            .collect();
        let told = w.told(&[], &json!([{"do": "choose", "all": all}]));
        sampler.sample(told, index.clone(), TRAIN, want, 1)
    };
    let good = vec![vec![&shown.trajectory], shown.case.iter().collect()];
    assert_eq!(chooses(good.clone(), 2).unwrap().len(), 2);
    let mixed = vec![&shown.case[0], &dev.case[1], &shown.case[2]];
    let nowhere = never(&shown.trajectory);
    let mut refused = BTreeSet::new();
    for bad in [
        vec![&dev.trajectory],
        vec![&gate.trajectory],
        vec![&gone.trajectory],
        vec![&nowhere],
        vec![&fresh],
        vec![&shown.case[2]],
        dev.case.iter().collect(),
        gate.case.iter().collect(),
        gone.case.iter().collect(),
        mixed,
    ] {
        // One that is wrong takes the others with it.
        let e = chooses(vec![good[0].clone(), bad], 9).unwrap_err();
        assert!(matches!(e, Error::Samples(..)), "{e}");
        refused.insert(e.to_string());
    }
    assert_eq!(refused.len(), 1, "{refused:?}");
    // Each would be paid for, and count, as often as it was chosen.
    for one in &good {
        let e = chooses(vec![one.clone(), one.clone()], 9).unwrap_err();
        assert!(e.to_string().contains("an example twice"), "{e}");
    }
    let e = chooses(good, 1).unwrap_err().to_string();
    assert!(e.contains("2 examples, and not 1"), "{e}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn only_a_case_whose_check_can_be_trusted_is_listed_and_it_is_tried_once() {
    let mut w = World::new();
    let sampler = w.sampler(Some("fixture-chooses")).unwrap();
    let good = w.made("a", Window::Train);
    let [task, environment, verifier] = &good.case;
    // It passes at the start, and it needs what no runtime has.
    let starts = w.check(task, "0\n");
    let other = w.environment(task, "python-3.13");
    let body = json!({"prompt": "another task", "needs": []});
    let second = w.add(Task, &good.trajectory, body, &[]);
    let own = w.check(&second, "1\n");

    let index = w.index(true);
    let is = |case: [&ArtifactRef; 3]| run(&case.map(Clone::clone));
    let cases = vec![
        is([task, environment, verifier]),
        is([&second, environment, &own]),
    ];
    assert_eq!(index.cases(TRAIN).unwrap(), cases);
    for left_out in [
        [task, environment, &starts],
        [task, &other, verifier],
        [&second, environment, verifier],
    ] {
        let case = left_out.map(Clone::clone);
        assert!(index.case(&case).unwrap().is_none());
    }

    // From now on no check can be tried. What was found out stays.
    fs::remove_file(w.answers()).unwrap();
    let twice = json!([{"do": "cases", "window": "train"}, {"do": "cases", "window": "train"}]);
    let said = w.says(&sampler, &index, &twice);
    assert_eq!(said[0].as_array().unwrap().len(), 2);
    assert_eq!(said[0], said[1]);
    assert_eq!(w.index(true).cases(TRAIN).unwrap(), []);
    // One that was left out is not tried again either.
    let late = w.index(true);
    assert_eq!(late.cases(TRAIN).unwrap(), []);
    w.sampler(Some("fixture-chooses"));
    assert_eq!(late.cases(TRAIN).unwrap(), []);
    assert_eq!(w.index(true).cases(TRAIN).unwrap(), cases);

    // Without a grader there is no case, and that is no error.
    let recipe = fs::read_to_string(w.source.join("train.toml")).unwrap();
    let grades = "task_verifier = \"plugins/grade-tests\"\n";
    assert!(recipe.contains(grades));
    fs::write(w.source.join("train.toml"), recipe.replace(grades, "")).unwrap();
    git(&w.source, &["commit", "-qam", "no grader"]);
    assert_eq!(w.index(true).cases(TRAIN).unwrap(), []);

    // Without `[fresh]` all is replay, and the rest is found as before.
    let replays = w.index(false);
    assert_eq!(replays.cases(TRAIN).unwrap(), []);
    assert_eq!(replays.find(TRAIN, Task).unwrap().len(), 2);
}

/// The one secret that there is, if `eft.toml` names it.
struct Own;

impl Secrets for Own {
    fn resolve(&self, name: &str) -> Option<Secret> {
        (name == "docs").then(|| Secret::new(OWN))
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

const OWN: &str = "own-docs-value";

/// The text of a file may be redacted in another conversation than the one
/// that has the file.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_case_with_a_file_that_was_redacted_is_gone_and_is_not_run() {
    let mut w = World::new();
    w.sampler(None);
    let files = w.store.join("files");
    fs::create_dir_all(&files).unwrap();
    fs::write(files.join("n.txt"), "0\n").unwrap();
    fs::write(files.join("notes.txt"), "said in held").unwrap();
    git(&files, &["init", "-q"]);
    git(&files, &["add", "."]);
    git(&files, &["commit", "-q", "-m", "x"]);
    let commit = Commit(git(&files, &["rev-parse", "HEAD"]));
    let to = w.store.join("snapshots.git");
    git(
        &files,
        &["clone", "-q", "--bare", ".", to.to_str().unwrap()],
    );

    let c = w.started_with("c", Window::Train, Some(commit));
    w.conversation("held", Window::Gate);
    let task = w.add(Task, &c, json!({"prompt": "a task", "needs": []}), &[]);
    let limits = json!({"seconds": 60, "memory_mb": 64});
    let body = json!({"requires": ["scripted"], "limits": limits, "files_from": c.digest});
    let case = [
        task.clone(),
        w.add(Environment, &c, body, &[]),
        w.check(&task, "1\n"),
    ];
    let index = w.index(true);
    assert_eq!(index.cases(TRAIN).unwrap(), [run(&case)]);
    let before = index.case(&case).unwrap().unwrap();
    let host = w.access(true);
    let read = [&case[0], &case[1]].map(|r| Input::stored(&w.registry(), &host, r).unwrap());

    w.redact("held");
    assert_eq!(index.cases(TRAIN).unwrap(), []);
    assert!(index.case(&case).unwrap().is_none());
    assert_eq!(w.index(true).cases(TRAIN).unwrap(), []);
    // Nor does one that was read before that get into a workspace.
    let runs = Runs::open(&w.source).unwrap();
    let agent = runs.agent(None, Arc::new(Own)).unwrap();
    let plan = runs.plan(&read[1]).unwrap();
    for refused in [
        runs.run(&agent, &plan, &read[0], &read[1]).err(),
        runs.measure(&agent, &before).err(),
    ] {
        let why = refused.unwrap().to_string();
        assert!(why.contains("`notes.txt` was redacted"), "{why}");
    }
}

/// The agent does not get what it is graded by, but a workspace does.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn no_result_is_graded_with_a_check_that_was_redacted() {
    let mut w = World::new();
    w.sampler(None);
    let made = w.made("a", Window::Train);
    w.conversation("held", Window::Gate);
    let [task, environment, verifier] = &made.case;
    let body = w.registry().get(&w.access(true), verifier).unwrap().body;
    let to = |n: u8| format!("--- a/n.txt\n+++ b/n.txt\n@@ -1 +1 @@\n-0\n+{n}\n");
    let files = [
        ("reference.patch", &*to(1)),
        ("wrong.patch", &*to(2)),
        ("notes.txt", "said in held"),
    ];
    let body = serde_json::from_str(&body).unwrap();
    let verifier = w.add(Verifier, task, body, &files);
    let case = [task.clone(), environment.clone(), verifier];
    let case = w.index(true).case(&case).unwrap().unwrap();
    w.redact("held");
    let runs = Runs::open(&w.source).unwrap();
    let agent = runs.agent(None, Arc::new(Own)).unwrap();
    let refused = runs.measure(&agent, &case).err();
    assert!(matches!(refused, Some(Error::Refused(_))), "{refused:?}");
}

/// A stand-in for Docker. With a file `fails` next to it, it goes away when
/// it is to make a container, and with `waits` it waits there. With `wrong` no
/// program prints what it should. It writes down each container in `made`.
const ENGINE: &str = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
if [ -e down ]; then echo "no daemon" >&2; exit 1; fi
case "$1" in
  version) echo "$(cat version) linux/any" ;;
  image) echo ;;
  create)
    if [ -e fails ]; then touch down; echo "no daemon" >&2; exit 1; fi
    echo >> made
    while [ -e waits ]; do sleep 0.05; done
    for arg; do case "$arg" in --workdir=*) dir="${arg#--workdir=}" ;; esac; done
    case "$*" in
      *memory.max*) echo 67108864 > "said.$$" ;;
      *" n.txt") if [ -e wrong ]; then echo 9; else cat "$dir/n.txt"; fi > "said.$$" ;;
      *) echo old > "said.$$" ;;
    esac
    echo $$ ;;
  start) cat "said.$4" ;;
  inspect) echo 2026 ;;
esac
"#;

/// An engine that goes away while a check is tried says nothing of the case,
/// and what was found out on one version of it says nothing of the next.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_case_is_left_out_for_its_check_and_not_for_the_engine() {
    use std::os::unix::fs::PermissionsExt;
    const NAME: &str = "a_case_is_left_out_for_its_check_and_not_for_the_engine";
    let Some(bin) = std::env::var_os("STAND_IN") else {
        // The stand-in is found by the PATH, which is the whole process's.
        let bin = tempfile::tempdir().unwrap();
        let docker = bin.path().join("docker");
        fs::write(&docker, ENGINE).unwrap();
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--include-ignored"])
            .env("STAND_IN", bin.path())
            .env("PATH", format!("{}:{path}", bin.path().display()))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        return;
    };
    let bin = PathBuf::from(bin);
    let mut w = World::new();
    w.sampler(None);
    let recipe = fs::read_to_string(w.source.join("train.toml")).unwrap();
    let (before, _) = recipe.split_once("[fresh]").unwrap();
    let recipe = format!(
        "{before}[fresh]\nprovider = \"container\"\n[fresh.runtimes]\n\
         \"oci:python@sha256:{}\" = [\"python-3.13\"]\n",
        "0".repeat(64)
    );
    fs::write(w.source.join("train.toml"), recipe).unwrap();
    git(&w.source, &["commit", "-qam", "containers"]);
    fs::write(bin.join("version"), "1").unwrap();
    let made = |w: &mut World, c: &str| {
        let from = w.conversation(c, Window::Train);
        let body = json!({"prompt": format!("the task of {c}"), "needs": []});
        let task = w.add(Task, &from, body, &[]);
        let (environment, verifier) = (w.environment(&task, "python-3.13"), w.check(&task, "1\n"));
        run(&[task, environment, verifier])
    };
    let cases = vec![made(&mut w, "a")];

    let index = w.index(true);
    fs::write(bin.join("fails"), "").unwrap();
    let e = index.cases(TRAIN).unwrap_err();
    assert!(e.contains("no daemon"), "{e}");
    for file in ["fails", "down"] {
        fs::remove_file(bin.join(file)).unwrap();
    }
    assert_eq!(index.cases(TRAIN).unwrap(), cases);

    // It is tried again on another version, and only there.
    fs::write(bin.join("wrong"), "").unwrap();
    assert_eq!(index.cases(TRAIN).unwrap(), cases);
    fs::write(bin.join("version"), "2").unwrap();
    assert_eq!(index.cases(TRAIN).unwrap(), []);
    fs::write(bin.join("version"), "1").unwrap();
    assert_eq!(index.cases(TRAIN).unwrap(), cases);

    // What is redacted while another case is tried is not tried any more,
    // though the call goes on.
    fs::remove_file(bin.join("wrong")).unwrap();
    made(&mut w, "b");
    let containers = || fs::read(bin.join("made")).map_or(0, |made| made.len());
    let count = |call: &dyn Fn()| {
        fs::remove_file(bin.join("made")).unwrap();
        call();
        containers()
    };
    let both = w.index(true);
    let during = count(&|| {
        fs::write(bin.join("waits"), "").unwrap();
        std::thread::scope(|s| {
            let listed = s.spawn(|| both.cases(TRAIN).unwrap());
            while containers() == 0 {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            w.redact("b");
            fs::remove_file(bin.join("waits")).unwrap();
            assert_eq!(listed.join().unwrap(), cases);
        });
    });
    let alone = count(&|| assert_eq!(w.index(true).cases(TRAIN).unwrap(), cases));
    assert_eq!(during, alone);
}

/// It gets the same as for what is not there, and is not told why.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_sampler_gets_nothing_that_has_a_secret_in_it() {
    let mut w = World::new();
    let sampler = w.sampler(Some("fixture-chooses")).unwrap();
    let token = format!("ghp_{}", "aB3dE6gH9".repeat(4));
    let files = w.store.join("files");
    fs::create_dir_all(&files).unwrap();
    fs::write(files.join("n.txt"), &token).unwrap();
    git(&files, &["init", "-q"]);
    git(&files, &["add", "."]);
    git(&files, &["commit", "-q", "-m", "x"]);
    let commit = Commit(git(&files, &["rev-parse", "HEAD"]));
    let to = w.store.join("snapshots.git");
    git(
        &files,
        &["clone", "-q", "--bare", ".", to.to_str().unwrap()],
    );
    let c = w.said("c", Window::Train, Some(commit), &token);
    let task = w.add(Task, &c, json!({"prompt": token, "needs": []}), &[]);
    let steps = json!([
        step("read", &c),
        step("events", &c),
        step("get", &task),
        step("files", &c)
    ]);
    // Nor is there a case of it: one with the text in the task, and one with
    // it in a file.
    let plain = w.add(Task, &c, json!({"prompt": "a task", "needs": []}), &[]);
    let fine = w.environment(&c, "scripted");
    let limits = json!({"seconds": 60, "memory_mb": 64});
    let body = json!({"requires": ["scripted"], "limits": limits, "files_from": c.digest});
    let has = w.add(Environment, &c, body, &[]);
    let good = [plain.clone(), fine.clone(), w.check(&plain, "1\n")];
    w.check(&task, "1\n");
    let cases = w.index(true).cases(TRAIN).unwrap();
    assert_eq!(cases, [run(&good)]);
    let bad = [plain, has, good[2].clone()];
    assert!(w.index(true).case(&bad).unwrap().is_none());

    let said = w.says(&sampler, &w.index(false), &steps);
    assert_eq!(said[0], Value::Null);
    let message: Value = serde_json::from_str(said[1][1].as_str().unwrap()).unwrap();
    assert_eq!(message["message"]["text"], Value::Null);
    assert_eq!(said[2], r#"{"needs":[],"prompt":null}"#);
    assert_eq!(said[3], json!(["n.txt"]));
    assert!(!json!(said).to_string().contains(&token));
}

/// Wherever it is in one of the three. Only the owner learns of it.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_case_with_a_secret_of_the_owner_is_left_out() {
    let mut w = World::new();
    w.sampler(None);
    let manifest = w.source.join("eft.toml");
    let docs = "[mcp.docs]\nurl = \"https://a.example/mcp\"\nkey = \"docs\"\n";
    let text = fs::read_to_string(&manifest).unwrap() + docs;
    fs::write(&manifest, text).unwrap();
    git(&w.source, &["commit", "-q", "-a", "-m", "docs"]);

    let of = w.conversation("c", Window::Train);
    let task = w.add(Task, &of, json!({"prompt": "a task", "needs": []}), &[]);
    let environment = w.environment(&of, "scripted");
    let good = [task.clone(), environment.clone(), w.check(&task, "1\n")];
    let index = w.index(true);
    assert!(index.case(&good).unwrap().is_some());
    assert_eq!(index.left_out(), None);

    let body = |r: &ArtifactRef| -> Value {
        let body = w.registry().get(&w.access(true), r).unwrap().body;
        serde_json::from_str(&body).unwrap()
    };
    let limits = json!({"seconds": 60, "memory_mb": 64});
    let named = json!({"task": task.digest, "commands": [["cat", "n.txt"]], "prints": ["1\n"],
        "names": [OWN], "reference": "reference.patch", "wrong": []});
    let patch = "--- a/n.txt\n+++ b/n.txt\n@@ -1 +1 @@\n-0\n+1\n";
    let with = |n: usize, r: ArtifactRef| {
        let mut case = good.clone();
        case[n] = r;
        case
    };
    let told = w.add(Task, &of, json!({"prompt": OWN, "needs": []}), &[]);
    let checks_told = w.check(&told, "1\n");
    let requires = json!({"requires": [OWN], "limits": limits});
    let has = json!({"requires": ["scripted"], "limits": limits});
    let extra = [("reference.patch", patch), ("notes", OWN)];
    let bad = [
        ("task", [told, environment, checks_told]),
        (
            "environment",
            with(1, w.add(Environment, &of, requires, &[])),
        ),
        (
            "environment",
            with(
                1,
                w.add(Environment, &of, has, &[("n.txt", "0\n"), ("a", OWN)]),
            ),
        ),
        (
            "verifier",
            with(
                2,
                w.add(Verifier, &task, named, &[("reference.patch", patch)]),
            ),
        ),
        (
            "verifier",
            with(2, w.add(Verifier, &task, body(&good[2]), &extra)),
        ),
    ];
    for (n, (what, case)) in bad.iter().enumerate() {
        let index = w.index(true);
        assert!(index.case(case).unwrap().is_none(), "{n}");
        let why = index.left_out().unwrap();
        assert!(why.starts_with(&format!("the {what} ")), "{n}: {why}");
        assert!(why.contains("your secret `docs`"), "{n}: {why}");
        assert!(!why.contains(OWN), "{n}: {why}");
    }
}
