//! The registry of training artifacts, on logs written by hand: what names
//! them, who may read them, and what a redaction or a deletion takes away.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use event_log::{BlobStore, EventDraft, JsonlStore, LocalBlobStore, LogStore, REGISTRY};
use kernel::Window;
use serde_json::{Value, json};
use train::{
    Access, ArtifactError, Draft, Files, Maker, Making, NewFile, Origin, Placed, Recipe, Record,
    Registry, run_store, windows,
};
use types::{
    Allow, ArtifactKind, ArtifactRef, Body, By, Commit, ConversationId, ConversationStarted,
    Digest, InputBody, Redacted, RunStarted, Snapshot, Timestamp,
};

use ArtifactKind::{Environment, Task, Trajectory, Verifier};
use Window::{Dev, Gate, Test, Train};

fn id(c: &str) -> ConversationId {
    ConversationId(c.into())
}

fn at(ms: u64) -> Timestamp {
    Timestamp::from_ms(ms)
}

/// A store in a directory of its own.
struct Store {
    dir: tempfile::TempDir,
}

impl Store {
    fn new() -> Store {
        let dir = tempfile::tempdir().unwrap();
        Store { dir }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    /// As another eft opens it, with nothing kept from before.
    fn registry(&self) -> Arc<Registry> {
        Arc::new(Registry::open(self.root()))
    }

    fn log(&self) -> JsonlStore {
        JsonlStore::new(self.root())
    }

    fn blobs(&self) -> LocalBlobStore {
        LocalBlobStore::new(self.root())
    }

    fn append(&self, c: &str, ms: u64, body: Body) {
        let draft = EventDraft {
            ts: at(ms),
            call: None,
            cand: None,
            by: By::Kernel,
            body,
        };
        let log = self.log();
        let fence = log.acquire(&id(c)).unwrap();
        log.append(&id(c), draft, fence).unwrap();
    }

    /// Conversation `c` begins at `ms`, with the files of `commit`, and has
    /// each of `messages`.
    fn conversation(&self, c: &str, ms: u64, commit: char, messages: &[&str]) {
        let commit = Commit(commit.to_string().repeat(40));
        let started = ConversationStarted {
            workspace: "/w".into(),
            snapshot: Some(Snapshot {
                commit: Some(commit),
                ..Snapshot::default()
            }),
        };
        self.append(c, ms, Body::ConversationStarted(started));
        for message in messages {
            let message = self.blobs().put(message.as_bytes()).unwrap();
            self.append(c, ms + 1, Body::InputUser(InputBody { message }));
        }
    }

    fn placed(all: &[(&str, u64, Window)]) -> Vec<Placed> {
        let placed = |(c, ms, window): &(&str, u64, Window)| Placed {
            id: id(c),
            counts: true,
            window: *window,
            began: at(*ms),
        };
        all.iter().map(placed).collect()
    }

    fn search(&self, all: &[(&str, u64, Window)]) -> Access {
        let record = Record::open(self.root());
        Access::search(&record.hold().unwrap(), &Self::placed(all)).unwrap()
    }

    fn host(&self, all: &[(&str, u64, Window)]) -> Access {
        let record = Record::open(self.root());
        Access::host(&record.hold().unwrap(), &Self::placed(all)).unwrap()
    }

    /// The lines of the registry.
    fn lines(&self) -> usize {
        let log = JsonlStore::registry(self.root());
        log.head(&id(REGISTRY)).unwrap() as usize
    }

    /// Every file of the registry's blobs.
    fn kept(&self) -> Vec<PathBuf> {
        files(&self.root().join("registry/blobs"))
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => all.extend(files(&path)),
            false => all.push(path),
        }
    }
    all
}

fn maker(seed: u64) -> Maker {
    Maker {
        plugin: "task-original".into(),
        artifact: Digest(format!("sha256:{}", "7".repeat(64))),
        config: json!({ "style": "short" }),
        seed,
    }
}

fn draft(kind: ArtifactKind, body: Value, files: &[(&str, &str)]) -> Draft {
    let file = |(path, data): &(&str, &str)| NewFile {
        path: path.to_string(),
        data: data.as_bytes().to_vec(),
        executable: false,
    };
    Draft {
        kind,
        schema: 1,
        body: body.to_string(),
        files: files.iter().map(file).collect(),
    }
}

fn task(prompt: &str) -> Draft {
    draft(Task, json!({ "prompt": prompt, "needs": [] }), &[])
}

/// A trajectory of all of `c`, with a task, an environment and a verifier
/// that plugins made of it.
struct Case {
    trajectory: ArtifactRef,
    task: ArtifactRef,
    environment: ArtifactRef,
    verifier: ArtifactRef,
}

impl Case {
    fn of(s: &Store, access: &Access, c: &str, prompt: &str) -> Case {
        let r = s.registry();
        let last = s.log().head(&id(c)).unwrap();
        let trajectory = r.record(&id(c), 1, last).unwrap();
        let make = |inputs: &[ArtifactRef], draft| {
            let call = r.making(access.clone(), maker(1), inputs).unwrap();
            let events = call.events(&trajectory, 2, 1);
            assert_eq!(events.is_ok(), inputs.contains(&trajectory));
            call.finish(vec![draft]).unwrap().remove(0)
        };
        let of = json!({ "files_from": trajectory.digest, "requires": [] });
        let environment = draft(Environment, of, &[("notes/a.md", "a note")]);
        let environment = make(std::slice::from_ref(&trajectory), environment);
        let task = make(std::slice::from_ref(&trajectory), task(prompt));
        let of = json!({ "task": task.digest, "commands": [["check"]] });
        let verifier = draft(Verifier, of, &[("tests/a.py", "assert fixed")]);
        let verifier = make(&[task.clone(), trajectory.clone()], verifier);
        Case {
            trajectory,
            task,
            environment,
            verifier,
        }
    }

    fn all(&self) -> [&ArtifactRef; 4] {
        [
            &self.trajectory,
            &self.task,
            &self.environment,
            &self.verifier,
        ]
    }

    fn case(&self) -> [&ArtifactRef; 3] {
        [&self.task, &self.environment, &self.verifier]
    }
}

/// What each way to read `r` says, in words, if none of them reads it.
fn refusals(r: &Arc<Registry>, access: &Access, it: &ArtifactRef) -> Vec<String> {
    let other = |kind| ArtifactRef {
        kind,
        digest: it.digest.clone(),
    };
    let call: Result<Making, _> = r.making(access.clone(), maker(1), std::slice::from_ref(it));
    let case = [Task, Environment, Verifier].map(other);
    vec![
        r.get(access, it).unwrap_err().to_string(),
        r.events(access, it, 1, 9).unwrap_err().to_string(),
        r.read_file(access, it, "notes/a.md", 0, 9)
            .unwrap_err()
            .to_string(),
        call.err().unwrap().to_string(),
        r.case(access, [&case[0], &case[1], &case[2]])
            .unwrap_err()
            .to_string(),
    ]
}

fn unknown(kind: ArtifactKind) -> ArtifactRef {
    let digest = Digest(format!("sha256:{}", "0".repeat(64)));
    ArtifactRef { kind, digest }
}

/// eft keeps the files of the start alone. The agent may have changed them
/// before a later event.
#[test]
fn a_later_part_of_a_conversation_does_not_say_that_it_has_the_files_of_the_start() {
    let s = Store::new();
    s.conversation("c", 100, '1', &["fix it", "no, that way"]);
    let access = s.host(&[("c", 100, Train)]);
    let r = s.registry();
    let files = |first| {
        let part = r.record(&id("c"), first, 3).unwrap();
        r.files(&access, &part).unwrap()
    };
    assert_eq!(files(1), Files::Snapshot(Commit("1".repeat(40))));
    assert_eq!(files(2), Files::Unknown);
}

#[test]
fn an_artifact_is_the_same_after_a_restart_and_says_what_it_was_made_from() {
    let s = Store::new();
    s.conversation("c", 100, '1', &["fix it", "no, that way"]);
    let access = s.host(&[("c", 100, Train)]);
    let made = Case::of(&s, &access, "c", "fix it");
    let lines = s.lines();

    let r = s.registry();
    let trajectory = r.get(&access, &made.trajectory).unwrap();
    let span = trajectory.manifest.recorded.unwrap();
    assert_eq!((span.first, span.last), (1, 3));
    assert_eq!(span.snapshot, Some(Commit("1".repeat(40))));
    assert_eq!(r.events(&access, &made.trajectory, 2, 9).unwrap().len(), 2);

    let task = r.get(&access, &made.task).unwrap();
    assert_eq!(
        task.body,
        json!({"prompt": "fix it", "needs": []}).to_string()
    );
    assert_eq!(task.manifest.maker, Some(maker(1)));
    assert_eq!(task.manifest.eft, env!("CARGO_PKG_VERSION"));
    // The one event that the call read, and not all that it could.
    let parents = |a: &ArtifactRef| r.get(&access, a).unwrap().manifest.parents;
    assert_eq!(parents(&made.task)[0].artifact, made.trajectory);
    assert_eq!(parents(&made.task)[0].events, Some((2, 2)));
    // It was given the task too, and read no event of that.
    let of = parents(&made.verifier);
    assert_eq!((&of[0].artifact, of[0].events), (&made.task, None));
    let part = r.read_file(&access, &made.environment, "notes/a.md", 2, 3);
    assert_eq!(part.unwrap(), b"not");
    for artifact in made.all() {
        r.verify(artifact).unwrap();
        let found = r.find(&access, Train, artifact.kind).unwrap();
        assert_eq!(found, std::slice::from_ref(artifact));
    }

    // The same call makes the same, and nothing new is written. Anything
    // else that it was made with makes another.
    let again = Case::of(&s, &access, "c", "fix it");
    assert_eq!(again.all(), made.all());
    assert_eq!(s.lines(), lines);
    let with = |maker, reads| {
        let inputs = std::slice::from_ref(&made.trajectory);
        let call = r.making(access.clone(), maker, inputs).unwrap();
        call.events(&made.trajectory, reads, 1).unwrap();
        call.finish(vec![self::task("fix it")]).unwrap().remove(0)
    };
    assert_eq!(with(maker(1), 2), made.task);
    let mut others = vec![with(maker(2), 2), with(maker(1), 3)];
    let mut built = maker(1);
    built.artifact = Digest(format!("sha256:{}", "8".repeat(64)));
    others.push(with(built, 2));
    let mut set = maker(1);
    set.config = json!({ "style": "long" });
    others.push(with(set, 2));
    others.push(made.task.clone());
    let digests: std::collections::HashSet<_> = others.iter().map(|a| &a.digest).collect();
    assert_eq!(digests.len(), others.len());
}

#[test]
fn a_changed_byte_is_found_wherever_it_is() {
    let s = Store::new();
    s.conversation("c", 100, '1', &["fix it"]);
    let place = [("c", 100, Train)];
    let host = s.host(&place);
    let made = Case::of(&s, &host, "c", "fix it");
    let search = s.search(&place);
    let r = s.registry();

    let mut at = s.kept();
    // A manifest and a body of each, and the two files.
    assert_eq!(at.len(), 4 * 2 + 2);
    at.extend(files(&s.root().join("blobs")));
    let logs = |dir: &str| {
        let mut logs = files(&s.root().join(dir));
        logs.retain(|f| f.extension().is_some_and(|e| e == "jsonl"));
        logs
    };
    at.extend(logs("conversations/c/log"));
    at.extend(logs("registry/log"));
    assert_eq!(at.len(), 10 + 1 + 1 + 1);
    for path in at {
        let was = fs::read(&path).unwrap();
        let mut bytes = was.clone();
        // A byte in the middle: a blob's text, or a value in a line.
        let i = was.len() / 2;
        bytes[i] = if was[i] == b'a' { b'b' } else { b'a' };
        fs::write(&path, bytes).unwrap();
        let wrong = made.all().iter().any(|a| r.verify(a).is_err());
        assert!(wrong, "{}", path.display());
        if !path.starts_with(s.root().join("registry/log")) {
            // A search learns no more than that it is not there.
            for a in made.all() {
                let read = [
                    r.get(&search, a).map(drop),
                    r.events(&search, a, 1, 9).map(drop),
                ];
                for e in read.into_iter().filter_map(Result::err) {
                    assert!(!matches!(e, ArtifactError::Changed(_)), "{e}");
                }
            }
        }
        fs::write(&path, was).unwrap();
        made.all().iter().for_each(|a| r.verify(a).unwrap());
    }
}

/// A line that is one still, and says something else.
#[test]
fn a_line_that_was_edited_is_found() {
    let s = Store::new();
    s.conversation("c", 100, '1', &["fix it"]);
    let made = Case::of(&s, &s.host(&[("c", 100, Train)]), "c", "fix it");
    let r = s.registry();
    for (dir, old, new) in [
        (
            "conversations/c",
            "\"workspace\":\"/w\"",
            "\"workspace\":\"/x\"",
        ),
        ("registry", "\"began\":\"1970", "\"began\":\"1960"),
    ] {
        let path = s.root().join(dir).join("log/00000000000000000001.jsonl");
        let was = fs::read_to_string(&path).unwrap();
        assert!(was.contains(old), "{was}");
        fs::write(&path, was.replacen(old, new, 1)).unwrap();
        let e = r.verify(&made.task).unwrap_err();
        assert!(matches!(e, ArtifactError::Changed(_)), "{e}");
        fs::write(&path, was).unwrap();
        r.verify(&made.task).unwrap();
    }
}

#[test]
fn what_a_search_may_not_read_looks_like_what_is_not_there() {
    let s = Store::new();
    let all = [("old", 100), ("gone", 200), ("gate", 300), ("test", 400)];
    for (c, ms) in all {
        s.conversation(c, ms, '1', &[c]);
    }
    let place = [
        ("old", 100, Train),
        ("gone", 200, Dev),
        ("gate", 300, Gate),
        ("test", 400, Test),
    ];
    let host = s.host(&place);
    let made = all.map(|(c, _)| Case::of(&s, &host, c, c));
    let [old, gone, gate, test] = &made;
    s.registry().revoke(&id("gone")).unwrap();

    let r = s.registry();
    let search = s.search(&place);
    for hidden in [gone, gate, test] {
        // Each is a derivative of the first, and the verifier of another.
        for artifact in hidden.all() {
            let nothing = refusals(&r, &search, &unknown(artifact.kind));
            assert_eq!(refusals(&r, &search, artifact), nothing);
            assert_eq!(nothing, vec!["there is no such artifact to read"; 5]);
        }
        let e = r.case(&search, hidden.case()).unwrap_err();
        assert!(matches!(e, ArtifactError::Unavailable), "{e}");
    }
    // Nor does a digest of another kind say that there is one, and nor does
    // what is no digest.
    let mut wrong = old.task.clone();
    wrong.kind = Trajectory;
    assert_eq!(
        refusals(&r, &search, &wrong)[0],
        refusals(&r, &search, &unknown(Task))[0]
    );
    wrong.digest = Digest("../../x".into());
    assert!(matches!(
        r.get(&search, &wrong),
        Err(ArtifactError::Unavailable)
    ));

    // A listing has what it may read, whatever window it asks for.
    let find = |access: &Access, w| r.find(access, w, Task).unwrap();
    assert_eq!(find(&search, Train), std::slice::from_ref(&old.task));
    for window in [Dev, Gate, Test] {
        assert!(find(&search, window).is_empty(), "{window:?}");
    }
    assert_eq!(find(&host, Gate), std::slice::from_ref(&gate.task));
    assert_eq!(r.case(&host, test.case()).unwrap(), Test);

    // A search may name a verifier, and not read it. What it asks for may.
    let verifiers = r.find(&search, Train, Verifier).unwrap();
    assert_eq!(verifiers, std::slice::from_ref(&old.verifier));
    assert_eq!(r.case(&search, old.case()).unwrap(), Train);
    assert!(r.get(&search, &old.task).is_ok());
    assert!(matches!(
        r.get(&search, &old.verifier),
        Err(ArtifactError::Unavailable)
    ));
    let as_task = ArtifactRef {
        kind: Task,
        ..old.verifier.clone()
    };
    assert_eq!(
        refusals(&r, &search, &as_task),
        refusals(&r, &search, &unknown(Task))
    );
    assert!(r.get(&host, &old.verifier).is_ok());
    let call = r.making(search, maker(1), std::slice::from_ref(&old.verifier));
    assert!(call.unwrap().get(&old.verifier).is_ok());
}

/// Broken bytes of what is held back are no way to tell that it is there.
#[test]
fn an_error_does_not_say_what_is_held_back() {
    let s = Store::new();
    s.conversation("gate", 300, '1', &["a"]);
    let place = [("gate", 300, Gate)];
    let made = Case::of(&s, &s.host(&place), "gate", "a");
    for path in s.kept() {
        fs::remove_file(&path).unwrap();
        // Not even to be read.
        fs::create_dir(&path).unwrap();
    }
    let r = s.registry();
    assert!(r.verify(&made.task).is_err());
    let search = s.search(&place);
    for artifact in made.all() {
        let nothing = refusals(&r, &search, &unknown(artifact.kind));
        assert_eq!(refusals(&r, &search, artifact), nothing);
    }
    assert!(r.find(&search, Gate, Task).unwrap().is_empty());
}

#[test]
fn a_plugin_does_not_say_where_its_artifacts_come_from() {
    let s = Store::new();
    s.conversation("c", 100, '1', &["fix it", "a secret of c"]);
    s.conversation("held", 200, '1', &["what is held back"]);
    let place = [("c", 100, Train), ("held", 200, Gate)];
    let host = s.host(&place);
    let held = Case::of(&s, &host, "held", "held");
    let r = s.registry();
    let input = r.record(&id("c"), 1, 3).unwrap();
    let lines = s.lines();
    let call = |reads: u32| {
        let inputs = std::slice::from_ref(&input);
        let call = r.making(host.clone(), maker(1), inputs).unwrap();
        call.events(&input, 1, reads).unwrap();
        // It reads its inputs and nothing else.
        for other in held.all() {
            assert!(matches!(call.get(other), Err(ArtifactError::Unavailable)));
            let events = call.events(other, 1, 9);
            assert!(matches!(events, Err(ArtifactError::Unavailable)));
        }
        call
    };
    let derived = |events: &[types::Event]| {
        draft(
            Trajectory,
            json!({"source": "derived", "events": events}),
            &[],
        )
    };
    let own = s.log().read(&id("c"), 1, 9).unwrap();
    let theirs = s.log().read(&id("held"), 1, 9).unwrap();
    let recorded = json!({"source": "recorded", "conversation": "held", "first": 1, "last": 2});
    let of = |field: &str, digest: &Digest| json!({ field: digest });
    let wrong = [
        draft(Trajectory, recorded, &[]),
        draft(Trajectory, json!({"source": "fresh", "events": []}), &[]),
        draft(Trajectory, json!({"source": "derived"}), &[]),
        draft(
            Trajectory,
            json!({"source": "derived", "events": [], "conversation": "held"}),
            &[],
        ),
        // What they refer to was not read: of another conversation, or of
        // its own input.
        derived(&theirs),
        derived(&own),
        // The third event was not read, and there is none with that number.
        derived(&[types::Event {
            seq: 3,
            ..own[1].clone()
        }]),
        derived(&[types::Event {
            conversation: id("held"),
            ..own[1].clone()
        }]),
        // A field that leads on does so in any kind.
        draft(Task, of("files_from", &held.trajectory.digest), &[]),
        draft(Environment, of("task", &held.task.digest), &[]),
        draft(Environment, json!({"files_from": 7}), &[]),
        draft(Verifier, json!({}), &[]),
        draft(Environment, json!({}), &[("a", ""), ("a/b", "")]),
        draft(Environment, json!({}), &[("a/b/c", ""), ("a", "")]),
        draft(Environment, json!({}), &[("sub/.Git/config", "")]),
        draft(Environment, of("files_from", &held.trajectory.digest), &[]),
        draft(Verifier, of("task", &held.task.digest), &[]),
        // A digest that there is not is refused with the same words.
        draft(Verifier, of("task", &unknown(Task).digest), &[]),
        draft(Verifier, of("task", &input.digest), &[]),
        draft(Task, json!("fix it"), &[]),
        draft(Environment, json!({}), &[("a/../../b", "")]),
        draft(Environment, json!({}), &[("/etc/x", "")]),
        draft(Environment, json!({}), &[("a/./b", "")]),
        draft(Environment, json!({}), &[("a", ""), ("a", "")]),
        Draft {
            schema: 2,
            ..task("fix it")
        },
    ];
    let mut said = Vec::new();
    for wrong in wrong {
        // One that is wrong takes the others with it.
        let made = call(2).finish(vec![task("fix it"), wrong.clone()]);
        let Err(ArtifactError::Refused(why)) = made else {
            panic!("{wrong:?}: {made:?}");
        };
        said.push(why);
    }
    let task_refused = "its `task` is nothing that it was made from";
    assert_eq!(said.iter().filter(|s| *s == task_refused).count(), 4);
    assert_eq!(s.lines(), lines);
    assert!(r.find(&host, Train, Task).unwrap().is_empty());

    // What it read it may use.
    let made = call(9).finish(vec![derived(&own)]).unwrap().remove(0);
    assert_eq!(r.events(&host, &made, 2, 1).unwrap(), own[1..2]);
    r.verify(&made).unwrap();
    // And nothing is made of two conversations, nor of nothing.
    for inputs in [&[made, held.task][..], &[]] {
        let call = r.making(host.clone(), maker(1), inputs);
        assert!(matches!(call, Err(ArtifactError::Refused(_))));
    }
}

/// If a draft could name a text, a search would learn from the artifact
/// whether some conversation has it.
#[test]
fn no_draft_names_a_blob_that_was_not_read() {
    let s = Store::new();
    s.conversation("c", 100, '1', &["fix it"]);
    s.conversation("held", 200, '1', &["what is held back"]);
    let search = s.search(&[("c", 100, Train), ("held", 200, Gate)]);
    let r = s.registry();
    let input = r.record(&id("c"), 1, 2).unwrap();
    let own = s.log().read(&id("c"), 2, 1).unwrap();
    let refused = |drafts: Vec<Draft>, of: &ArtifactRef| {
        let inputs = [input.clone(), of.clone()];
        let call = r.making(search.clone(), maker(1), &inputs).unwrap();
        call.events(&input, 1, 9).unwrap();
        call.get(of).unwrap();
        let made = call.finish(drafts);
        matches!(made, Err(ArtifactError::Refused(_)))
    };
    for text in ["what is held back", "what nobody said"] {
        let blob = event_log::line_digest(text.as_bytes());
        let with = |message: Value| {
            let mut event = serde_json::to_value(&own[0]).unwrap();
            event["body"]["message"] = message;
            json!({ "source": "derived", "prompt": "x", "events": [event] })
        };
        for kind in [Trajectory, Task, Environment, Verifier] {
            let body = with(json!({"blob": blob, "size": 17}));
            assert!(refused(vec![draft(kind, body, &[])], &input), "{kind:?}");
        }
        // A list reads as an object with these fields.
        let body = with(json!([blob, 17]));
        assert!(refused(vec![draft(Trajectory, body, &[])], &input));
    }

    // A task may have a field `events` too. It is not read as events, nor
    // does it say what a later call read.
    let blob = event_log::line_digest(b"what is held back");
    let mut event = serde_json::to_value(&own[0]).unwrap();
    event["body"]["message"] = json!([blob, 17]);
    let odd = draft(Task, json!({ "events": [event] }), &[]);
    let call = r.making(search.clone(), maker(1), std::slice::from_ref(&input));
    let task = call.unwrap().finish(vec![odd]).unwrap().remove(0);
    let events = r.events(&search, &task, 1, 9);
    assert!(matches!(events, Err(ArtifactError::Refused(_))));
    let later = json!({ "source": "derived", "events": [], "x": {"blob": blob} });
    assert!(refused(vec![draft(Trajectory, later, &[])], &task));
}

#[test]
fn what_is_kept_of_a_body_is_what_was_checked() {
    let s = Store::new();
    s.conversation("c", 100, '1', &["fix it"]);
    let host = s.host(&[("c", 100, Train)]);
    let r = s.registry();
    let input = r.record(&id("c"), 1, 2).unwrap();
    let call = r.making(host.clone(), maker(1), std::slice::from_ref(&input));
    let twice = Draft {
        body: r#"{"note": "not checked", "note": "x", "prompt": "p"}"#.into(),
        ..task("p")
    };
    let made = call.unwrap().finish(vec![twice]).unwrap().remove(0);
    let body = r.get(&host, &made).unwrap().body;
    assert_eq!(body, r#"{"note":"x","prompt":"p"}"#);
}

/// Two that you added can have events of the same number.
#[test]
fn what_a_draft_leaves_out_of_an_event_is_of_the_conversation_that_it_names() {
    let s = Store::new();
    for (c, ms) in [("x", 100), ("y", 200)] {
        s.conversation(c, ms, '1', &[]);
    }
    let r = s.registry();
    let add = |c: &str, origin| {
        let events = s.log().read(&id(c), 1, 1).unwrap();
        let body = json!({"source": "fresh", "events": events});
        r.add(draft(Trajectory, body, &[]), origin).unwrap()
    };
    let x = add("x", Origin::Window(Train));
    let y = add("y", Origin::Parents(vec![x.clone()]));
    let host = s.host(&[]);
    let inputs = [x, y];
    let call = r.making(host.clone(), maker(1), &inputs).unwrap();
    for input in &inputs {
        assert_eq!(call.shown(input, 1, 9, 99, &|_, _| false).unwrap().len(), 1);
    }
    let event = json!({"seq": 1, "conversation": "y"});
    let body = json!({"source": "derived", "events": [event]});
    let made = call.finish(vec![draft(Trajectory, body, &[])]).unwrap();
    let events = r.events(&host, &made[0], 1, 9).unwrap();
    assert_eq!(events, s.log().read(&id("y"), 1, 1).unwrap());
}

fn redact(s: &Store, c: &str, text: &str) {
    let blob = event_log::line_digest(text.as_bytes());
    let log = s.log();
    let fence = log.acquire(&id(c)).unwrap();
    s.blobs()
        .redact(&log, &id(c), fence, at(900), &blob, "a key")
        .unwrap();
}

#[test]
fn a_redaction_revokes_all_that_was_made_from_it() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train), ("c", 300, Train)];
    s.conversation("a", 100, '1', &["only a", "shared"]);
    s.conversation("b", 200, '1', &["only b", "shared"]);
    s.conversation("c", 300, '1', &["only c"]);
    let host = s.host(&place);
    let [a, b, c] = ["a", "b", "c"].map(|c| Case::of(&s, &host, c, c));
    let revoked = |made: &Case| {
        // Another eft, and nothing was told to it.
        let r = s.registry();
        for artifact in made.all() {
            assert_eq!(
                refusals(&r, &host, artifact),
                refusals(&r, &host, &unknown(artifact.kind))
            );
            assert!(
                r.find(&host, Train, artifact.kind)
                    .unwrap()
                    .iter()
                    .all(|f| f != artifact)
            );
            assert!(r.verify(artifact).is_err());
        }
    };

    // Another conversation had the same text.
    redact(&s, "b", "shared");
    revoked(&a);
    revoked(&b);
    let r = s.registry();
    r.verify(&c.verifier).unwrap();
    let again = r.record(&id("a"), 1, 3);
    assert!(matches!(again, Err(ArtifactError::Unavailable)));

    // eft was stopped after the line, and before the blob was deleted.
    let blob = event_log::line_digest(b"only c");
    let reason = "a key".into();
    s.append("c", 900, Body::Redacted(Redacted { blob, reason }));
    revoked(&c);

    // Their bytes go too, the next time that eft cleans up.
    assert!(!s.kept().is_empty());
    r.revoke(&id("none")).unwrap();
    assert_eq!(s.kept(), Vec::<PathBuf>::new());
    revoked(&a);
}

/// The text is in no conversation that the artifact was made from.
#[test]
fn a_file_with_a_text_that_was_redacted_is_neither_read_nor_made() {
    let s = Store::new();
    s.conversation("a", 100, '1', &["a"]);
    s.conversation("b", 200, '1', &["a key"]);
    let host = s.host(&[("a", 100, Train), ("b", 200, Train)]);
    let made = Case::of(&s, &host, "a", "a");
    let r = s.registry();
    let make = |seed| {
        let inputs = std::slice::from_ref(&made.trajectory);
        let call = r.making(host.clone(), maker(seed), inputs).unwrap();
        let files = [("key.txt", "a key")];
        call.finish(vec![draft(Environment, json!({}), &files)])
    };
    let environment = make(1).unwrap().remove(0);
    assert!(r.get(&host, &environment).is_ok());
    redact(&s, "b", "a key");
    let gone = r.get(&host, &environment);
    assert!(matches!(gone, Err(ArtifactError::Unavailable)));
    let lines = s.lines();
    assert!(matches!(make(2), Err(ArtifactError::Unavailable)));
    assert_eq!(s.lines(), lines);
    r.verify(&made.task).unwrap();
}

/// All is checked before the first byte is written, also of a draft that is
/// right itself.
#[test]
fn nothing_is_left_of_a_call_with_one_draft_that_is_refused() {
    let s = Store::new();
    s.conversation("a", 100, '1', &["a"]);
    s.conversation("b", 200, '1', &["a key"]);
    redact(&s, "b", "a key");
    let host = s.host(&[("a", 100, Train)]);
    let r = s.registry();
    let input = r.record(&id("a"), 1, 2).unwrap();
    let kept = s.kept();
    let call = r.making(host, maker(1), &[input]).unwrap();
    let files = [("ok.txt", "ok"), ("key.txt", "a key")];
    let made = call.finish(vec![task("p"), draft(Environment, json!({}), &files)]);
    assert!(matches!(made, Err(ArtifactError::Unavailable)));
    assert_eq!(s.kept(), kept);
}

#[test]
fn a_path_that_no_system_opens_is_refused() {
    let s = Store::new();
    let r = s.registry();
    let add = |path: String| {
        let files = [(&*path, "x")];
        let draft = draft(Environment, json!({}), &files);
        r.add(draft, Origin::Window(Train))
    };
    add("a/".repeat(2047) + "ab").unwrap();
    let long = add("a/".repeat(2047) + "abc");
    assert!(matches!(long, Err(ArtifactError::Refused(_))));
}

/// What eft fills in counts too: a draft of a few bytes can stand for a lot.
#[test]
fn a_short_draft_does_not_make_much() {
    let s = Store::new();
    for _ in 0..144 {
        let started = ConversationStarted {
            workspace: "w".repeat(128 << 10),
            snapshot: None,
        };
        s.append("c", 100, Body::ConversationStarted(started));
    }
    let host = s.host(&[("c", 100, Train)]);
    let r = s.registry();
    let input = r.record(&id("c"), 1, 144).unwrap();
    let make = |drafts: &[Value], files: &[NewFile]| {
        let inputs = std::slice::from_ref(&input);
        let call = r.making(host.clone(), maker(1), inputs).unwrap();
        call.events(&input, 1, 999).unwrap();
        let body = |events: &Value| json!({"source": "derived", "events": events});
        let draft = |events| draft(Trajectory, body(events), &[]);
        let mut drafts: Vec<_> = drafts.iter().map(draft).collect();
        drafts[0].files = files.to_vec();
        let made = call.finish(drafts);
        made.map_err(|e| e.to_string())
    };
    // 9 MiB each.
    let events = |all: std::ops::Range<u64>| all.map(|seq| json!({"seq": seq})).collect();
    let (one, two): (Value, Value) = (events(1..73), events(73..145));
    let large = NewFile {
        path: "f".into(),
        data: vec![0; 8 << 20],
        executable: false,
    };
    let first = std::slice::from_ref(&one);
    make(first, &[]).unwrap();
    assert!(make(first, &[large]).unwrap_err().contains("too much"));
    for drafts in [&[one, two][..], &[events(1..145)]] {
        assert!(make(drafts, &[]).unwrap_err().contains("too much"));
    }
    // Refused by its order, before a second one is filled in.
    let often = json!(vec![json!({"seq": 2}); 1000]);
    assert!(make(&[often], &[]).unwrap_err().contains("the order"));
    // Refused by its length, before it is parsed. All bodies count.
    let make = |prompts: &[usize]| {
        let call = r.making(host.clone(), maker(1), std::slice::from_ref(&input));
        let drafts = prompts.iter().map(|n| task(&"x".repeat(*n)));
        let made = call.unwrap().finish(drafts.collect());
        made.map(|_| ()).map_err(|e| e.to_string())
    };
    make(&[2000 << 10]).unwrap();
    let why = make(&[1200 << 10, 1200 << 10]).unwrap_err();
    assert!(why.contains("2 MiB"), "{why}");
}

/// An event of a later eft can have anything next to a hash.
#[test]
fn an_event_that_is_not_known_is_kept_as_it_is() {
    let s = Store::new();
    let [text, other] = ["text", "other"].map(|t| s.blobs().put(t.as_bytes()).unwrap().blob);
    let odd = json!({"a": {"blob": text, "size": "L"}, "b": {"blob": text, "size": 4},
                     "c": {"blob": other, "size": "M"}});
    let body = Body::Unknown {
        kind: "later.kind".into(),
        body: odd,
    };
    s.append("c", 100, body);
    let host = s.host(&[("c", 100, Train)]);
    let r = s.registry();
    let input = r.record(&id("c"), 1, 1).unwrap();
    let call = r.making(host.clone(), maker(1), std::slice::from_ref(&input));
    let call = call.unwrap();
    let own = call.events(&input, 1, 9).unwrap();
    let body = json!({"source": "derived", "events": [{"seq": 1}]});
    let made = call.finish(vec![draft(Trajectory, body, &[])]).unwrap();
    assert_eq!(r.events(&host, &made[0], 1, 9).unwrap(), own);
}

/// Whoever reads it sees by its size whether a text was cut.
#[test]
fn a_draft_does_not_say_how_large_a_blob_is() {
    let s = Store::new();
    s.conversation("c", 100, '1', &["fix it"]);
    let host = s.host(&[("c", 100, Train)]);
    let r = s.registry();
    let input = r.record(&id("c"), 1, 2).unwrap();
    let own = r.events(&host, &input, 2, 1).unwrap();
    let blob = event_log::line_digest(b"fix it");
    for message in [json!({"blob": blob, "size": 7}), json!([blob, 7])] {
        let inputs = std::slice::from_ref(&input);
        let call = r.making(host.clone(), maker(1), inputs).unwrap();
        call.events(&input, 1, 9).unwrap();
        let event = json!({"seq": 2, "body": {"message": message}});
        let body = json!({"source": "derived", "events": [event],
                          "about": {"blob": blob, "size": 7}});
        let made = call.finish(vec![draft(Trajectory, body, &[])]).unwrap();
        assert_eq!(r.events(&host, &made[0], 1, 9).unwrap(), own);
        let body: Value = serde_json::from_str(&r.get(&host, &made[0]).unwrap().body).unwrap();
        assert_eq!(body["about"]["size"], 6);
    }
}

#[test]
fn a_deletion_revokes_also_if_it_is_cut_short() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train)];
    s.conversation("a", 100, '1', &["a"]);
    s.conversation("b", 200, '1', &["b"]);
    // Nothing is made for a store that has no artifact.
    s.registry().revoke(&id("a")).unwrap();
    assert!(!s.root().join("registry").exists());

    let host = s.host(&place);
    let b = Case::of(&s, &host, "b", "same");
    let kept = s.kept();
    let a = Case::of(&s, &host, "a", "same");
    let r = s.registry();
    let call = r.making(host.clone(), maker(1), std::slice::from_ref(&a.task));
    let call = call.unwrap();
    // What a call left that was stopped before its line.
    let left = LocalBlobStore::new(s.root().join("registry"));
    left.put(b"no line names it").unwrap();

    // eft is stopped before the conversation itself is deleted.
    s.registry().revoke(&id("a")).unwrap();
    assert!(s.log().exists(&id("a")).unwrap());
    let r = s.registry();
    for artifact in a.all() {
        assert_eq!(
            refusals(&r, &host, artifact),
            refusals(&r, &host, &unknown(artifact.kind))
        );
    }
    // A call that was under way makes nothing, and no other begins.
    let made = call.finish(vec![task("more")]);
    assert!(matches!(made, Err(ArtifactError::Unavailable)));
    let again = r.record(&id("a"), 1, 2);
    assert!(matches!(again, Err(ArtifactError::Unavailable)));
    // What the other has stays, also what both had.
    let mut now = s.kept();
    now.sort();
    let mut kept = kept;
    kept.sort();
    assert_eq!(now, kept);
    b.all().iter().for_each(|a| r.verify(a).unwrap());

    // To delete it again ends it, and it says so once.
    let lines = s.lines();
    r.revoke(&id("a")).unwrap();
    s.log().delete(&id("a")).unwrap();
    assert_eq!(s.lines(), lines);

    // One that was deleted with no word to the registry is not read either.
    s.log().delete(&id("b")).unwrap();
    for artifact in b.all() {
        assert_eq!(
            refusals(&r, &host, artifact),
            refusals(&r, &host, &unknown(artifact.kind))
        );
    }
}

/// One conversation that can't be read stands in the way of no other.
#[test]
fn a_broken_log_does_not_stop_the_deletion_of_another() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train)];
    s.conversation("a", 100, '1', &["a"]);
    s.conversation("b", 200, '1', &["b"]);
    let host = s.host(&place);
    let a = Case::of(&s, &host, "a", "a");
    let kept = s.kept().len();
    let b = Case::of(&s, &host, "b", "b");
    let path = s
        .root()
        .join("conversations/a/log/00000000000000000001.jsonl");
    let was = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("garbage{was}")).unwrap();
    let r = s.registry();
    assert_eq!(
        r.find(&host, Train, Task).unwrap(),
        std::slice::from_ref(&b.task)
    );
    r.revoke(&id("b")).unwrap();
    s.log().delete(&id("b")).unwrap();
    // What the broken one has is there still, and so is what it had.
    assert_eq!(s.kept().len(), kept);
    fs::write(&path, was).unwrap();
    a.all().iter().for_each(|a| r.verify(a).unwrap());

    // An event of a later eft, whose `blob` is no digest.
    let body = json!({ "blob": "later" });
    let kind = "new.kind".to_string();
    s.append("a", 300, Body::Unknown { kind, body });
    let all = r.record(&id("a"), 1, 3).unwrap();
    assert_eq!(r.events(&host, &all, 3, 1).unwrap().len(), 1);
}

/// Then nothing says which bytes it still names.
#[test]
fn a_deletion_waits_for_an_artifact_that_can_not_be_read_now() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train)];
    s.conversation("a", 100, '1', &["a"]);
    s.conversation("b", 200, '1', &["b"]);
    let host = s.host(&place);
    let a = Case::of(&s, &host, "a", "a");
    Case::of(&s, &host, "b", "b");
    let name = a.environment.digest.0.strip_prefix("sha256:").unwrap();
    let kept = files(&s.root().join("registry/blobs"));
    let path = kept.iter().find(|p| p.ends_with(name)).unwrap();
    // A directory in its place is an error for every user.
    let aside = path.with_extension("aside");
    fs::rename(path, &aside).unwrap();
    fs::create_dir(path).unwrap();
    let r = s.registry();
    assert!(r.revoke(&id("b")).is_err());
    fs::remove_dir(path).unwrap();
    fs::rename(&aside, path).unwrap();
    assert!(r.revoke(&id("b")).unwrap());
    a.all().iter().for_each(|a| r.verify(a).unwrap());
}

/// What is only missing is not read, but was not revoked: it may come back.
#[test]
fn a_conversation_that_is_missing_now_loses_nothing_that_was_made_from_it() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train), ("c", 300, Train)];
    for (c, ms, _) in place {
        s.conversation(c, ms, '1', &[c]);
    }
    let host = s.host(&place);
    let (a, b) = (Case::of(&s, &host, "a", "a"), Case::of(&s, &host, "b", "b"));
    let r = s.registry();
    let all = |c: &str| s.root().join("conversations").join(c);
    let aside = s.root().join("aside");
    fs::rename(all("a"), &aside).unwrap();
    let log = files(&all("b").join("log"));
    let texts: Vec<_> = log.iter().map(|f| fs::read(f).unwrap()).collect();
    log.iter().for_each(|f| fs::write(f, "").unwrap());
    let kept = s.kept();
    r.revoke_after::<ArtifactError>(&id("c"), |gone| {
        for artifact in a.all().into_iter().chain(b.all()) {
            assert!(!gone(&artifact.digest));
            let unusable = r.unusable(&[&artifact.digest]).unwrap();
            assert_eq!(unusable, Some(&artifact.digest));
        }
        Ok(vec![])
    })
    .unwrap();
    assert_eq!(s.kept(), kept);
    fs::rename(&aside, all("a")).unwrap();
    log.iter()
        .zip(texts)
        .for_each(|(f, text)| fs::write(f, text).unwrap());
    for artifact in a.all().into_iter().chain(b.all()) {
        r.verify(artifact).unwrap();
    }

    // Nothing says of a manifest that is lost that it was revoked. That it was
    // is still said by the line of its conversation.
    let lost = |of: &ArtifactRef| {
        let name = of.digest.0.strip_prefix("sha256:").unwrap();
        let path = s.kept().into_iter().find(|p| p.ends_with(name)).unwrap();
        fs::remove_file(path).unwrap();
    };
    lost(&a.trajectory);
    lost(&b.task);
    let gone_with = |c: &str| {
        let mut all = Vec::new();
        r.revoke_after::<ArtifactError>(&id(c), |gone| {
            all.extend([&a.trajectory, &a.task, &b.task].map(|x| gone(&x.digest)));
            Ok(vec![])
        })
        .unwrap();
        all
    };
    assert_eq!(gone_with("c"), [false; 3]);
    assert_eq!(gone_with("a"), [true, true, false]);
}

/// A manifest says that what was made from it is revoked. So it goes last.
#[test]
fn a_redaction_that_was_cut_short_is_finished_by_the_next_deletion() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train)];
    s.conversation("a", 100, '1', &["a secret"]);
    s.conversation("b", 200, '1', &["b"]);
    let host = s.host(&place);
    let a = Case::of(&s, &host, "a", "its own words");
    redact(&s, "a", "a secret");
    let find = |of: &ArtifactRef| {
        let name = of.digest.0.strip_prefix("sha256:").unwrap();
        s.kept().into_iter().find(|p| p.ends_with(name))
    };
    // The task can't be removed now.
    let task = find(&a.task).unwrap();
    let mode = |mode| {
        let mode = fs::Permissions::from_mode(mode);
        fs::set_permissions(task.parent().unwrap(), mode).unwrap();
    };
    mode(0o555);
    assert!(s.registry().revoke(&id("b")).is_err());
    mode(0o755);
    assert!(find(&a.verifier).is_none());
    assert!(find(&a.task).is_some() && find(&a.trajectory).is_some());
    s.registry().revoke(&id("b")).unwrap();
    assert_eq!(s.kept(), Vec::<PathBuf>::new());
}

/// What could not be deleted elsewhere is still known as revoked later. Its
/// texts are not kept for that.
#[test]
fn what_was_left_of_a_redaction_is_gone_for_the_next_deletion_too() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train)];
    s.conversation("a", 100, '1', &["a secret"]);
    s.conversation("b", 200, '1', &["b"]);
    let a = Case::of(&s, &s.host(&place), "a", "its own words");
    redact(&s, "a", "a secret");
    let r = s.registry();
    let asked = |left: Vec<Digest>| {
        let mut said = false;
        let before = |gone: &mut dyn FnMut(&Digest) -> bool| {
            said = gone(&a.verifier.digest);
            Ok::<_, ArtifactError>(left)
        };
        r.revoke_after(&id("b"), before).unwrap();
        said
    };
    assert!(asked(vec![a.verifier.digest.clone()]));
    // Its manifest, and those of the trajectory and the task that it is of.
    assert_eq!(s.kept().len(), 3);
    assert!(asked(vec![]));
    assert!(s.kept().is_empty() && !asked(vec![]));
}

/// It says nothing of what it was made from, as one that is lost.
#[test]
fn a_damaged_manifest_of_what_was_left_holds_up_no_deletion() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train)];
    s.conversation("a", 100, '1', &["a secret"]);
    s.conversation("b", 200, '1', &["b"]);
    let a = Case::of(&s, &s.host(&place), "a", "its own words");
    redact(&s, "a", "a secret");
    let name = a.task.digest.0.strip_prefix("sha256:").unwrap();
    let task = s.kept().into_iter().find(|p| p.ends_with(name)).unwrap();
    fs::write(&task, "{}").unwrap();
    let left = vec![a.verifier.digest.clone()];
    let before = |_: &mut dyn FnMut(&Digest) -> bool| Ok::<_, ArtifactError>(left);
    s.registry().revoke_after(&id("b"), before).unwrap();
    let name = a.verifier.digest.0.strip_prefix("sha256:").unwrap();
    assert!(s.kept().iter().any(|p| p.ends_with(name)));
}

/// It is made from both, and is asked for the lost one first.
#[test]
fn what_is_made_of_something_lost_and_something_revoked_is_revoked() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train)];
    s.conversation("a", 100, '1', &["a secret"]);
    s.conversation("b", 200, '1', &["b"]);
    let a = Case::of(&s, &s.host(&place), "a", "its own words");
    let name = a.task.digest.0.strip_prefix("sha256:").unwrap();
    let task = s.kept().into_iter().find(|p| p.ends_with(name)).unwrap();
    fs::remove_file(task).unwrap();
    redact(&s, "a", "a secret");
    s.registry().revoke(&id("b")).unwrap();
    assert!(s.kept().is_empty());
}

/// A conversation that an older eft deleted left what was made from it.
#[test]
fn what_is_still_there_of_a_conversation_is_known() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train)];
    s.conversation("a", 100, '1', &["a"]);
    s.conversation("b", 200, '1', &["b"]);
    let a = Case::of(&s, &s.host(&place), "a", "a");
    s.log().delete(&id("a")).unwrap();
    let r = s.registry();
    assert!(r.holds(&id("a")).unwrap() && !r.holds(&id("b")).unwrap());
    // It is until the last of it is gone: the texts go before a manifest.
    let name = a.trajectory.digest.0.strip_prefix("sha256:").unwrap();
    let last = s.kept().into_iter().find(|p| p.ends_with(name)).unwrap();
    let mode = |mode| {
        let mode = fs::Permissions::from_mode(mode);
        fs::set_permissions(last.parent().unwrap(), mode).unwrap();
    };
    mode(0o555);
    assert!(r.revoke(&id("a")).is_err());
    mode(0o755);
    assert_eq!(s.kept(), [last]);
    assert!(r.holds(&id("a")).unwrap());
    r.revoke(&id("a")).unwrap();
    assert!(!r.holds(&id("a")).unwrap() && s.kept().is_empty());
}

/// The first artifact of a store can be made while its conversation is
/// being deleted: the first call finds no registry.
#[test]
fn what_is_made_during_a_deletion_goes_with_the_next_call() {
    let s = Store::new();
    s.conversation("a", 100, '1', &["a"]);
    let r = s.registry();
    assert!(!r.revoke(&id("a")).unwrap());
    let made = r.record(&id("a"), 1, 2).unwrap();
    s.log().delete(&id("a")).unwrap();
    assert!(!s.kept().is_empty());
    assert!(r.revoke(&id("a")).unwrap());
    assert!(s.kept().is_empty());
    assert!(r.verify(&made).is_err());
}

/// Each thread is an eft of its own. Half of them delete what they had.
#[test]
fn two_that_write_at_once_do_not_harm_each_other() {
    let s = Store::new();
    let names = ["a", "b", "c", "d", "e", "f"];
    for c in names {
        s.conversation(c, 100, '1', &[c, "all have this"]);
    }
    let place = names.map(|c| (c, 100, Train));
    let host = s.host(&place);
    let made = std::thread::scope(|scope| {
        let threads = names.map(|c| {
            let (s, host) = (&s, &host);
            scope.spawn(move || {
                let made = Case::of(s, host, c, "the same");
                if c < "d" {
                    s.registry().revoke(&id(c)).unwrap();
                    s.log().delete(&id(c)).unwrap();
                }
                made
            })
        });
        threads.map(|t| t.join().unwrap())
    });
    let r = s.registry();
    for (c, made) in names.iter().zip(&made) {
        for artifact in made.all() {
            assert_eq!(r.verify(artifact).is_ok(), *c >= "d", "{c}");
        }
    }
    let left: Vec<_> = made[3..].iter().map(|m| m.task.clone()).collect();
    let mut found = r.find(&host, Train, Task).unwrap();
    found.sort_by_key(|t| left.iter().position(|l| l == t));
    assert_eq!(found, left);
}

const RECIPE: &str = r#"
[objective]
outcomes = ["denied_refused"]
[windows]
dev = 1
gate = 1
test = TEST
[gate]
rule = "net_gain >= 1"
regressions = 0
reproduce = 1
cap = 1
queries = 1
"#;

/// The windows are those of the store, by the recipe, each time.
#[test]
fn all_variants_of_a_conversation_move_together_and_are_not_held_back_again() {
    let s = Store::new();
    let deny = |c: &str, ms| {
        use types::*;
        let args = s.blobs().put(b"{}").unwrap();
        let claims = Claims {
            reads: vec![],
            writes: vec![],
            risk: Risk::ReadOnly,
        };
        let tool = "shell".into();
        s.conversation(c, ms, '1', &[c]);
        let log = s.log();
        let fence = log.acquire(&id(c)).unwrap();
        let state = |state, reason: Option<&str>| {
            Body::CallState(CallStateChange {
                state,
                verdict: None,
                reason: reason.map(Into::into),
                deadline: None,
            })
        };
        for body in [
            Body::CallDeclared(CallDeclared { tool, claims, args }),
            state(CallState::Deciding, None),
            state(CallState::Asking, None),
            state(CallState::Refused, Some(kernel::DENIED_BY_YOU)),
        ] {
            let draft = EventDraft {
                ts: at(ms + 1),
                call: Some(CallId("1".into())),
                cand: None,
                by: By::Kernel,
                body,
            };
            log.append(&id(c), draft, fence).unwrap();
        }
    };
    let access = |test: u32, search: bool| {
        let recipe = Recipe::parse(&RECIPE.replace("TEST", &test.to_string())).unwrap();
        let record = Record::open(s.root());
        let held = record.hold().unwrap();
        let now = record.now(&recipe, &Commit("1".repeat(40))).unwrap();
        let log = s.log();
        let ids = log.conversations().unwrap();
        let placed = windows(&log, &ids, &recipe, &[], &now).unwrap();
        match search {
            true => Access::search(&held, &placed).unwrap(),
            false => Access::host(&held, &placed).unwrap(),
        }
    };
    deny("a", 100);
    deny("b", 200);
    let made = Case::of(&s, &access(1, false), "a", "one");
    let r = s.registry();
    let inputs = std::slice::from_ref(&made.trajectory);
    let call = r.making(access(1, false), maker(9), inputs).unwrap();
    let two = call.finish(vec![task("two"), task("three")]).unwrap();
    let tasks = [vec![made.task.clone()], two].concat();
    let whole = |access: &Access| {
        let found = [Train, Dev, Gate, Test].map(|w| r.find(access, w, Task).unwrap());
        // All of them are in one window, or in none.
        assert!(found.iter().all(|f| f.is_empty() || *f == tasks));
        found.iter().position(|f| !f.is_empty())
    };
    let gate = Some(2);
    assert_eq!(whole(&access(1, false)), gate);
    assert_eq!(whole(&access(1, true)), None);
    // One more conversation, and they are in dev: the same digests are read.
    deny("c", 300);
    assert_eq!(whole(&access(1, false)), Some(1));
    // They were not shown, so a larger test window still takes them back.
    assert_eq!(whole(&access(3, false)), Some(3));
    let search = access(1, true);
    assert_eq!(whole(&search), Some(1));
    assert!(r.get(&search, &tasks[1]).is_ok());
    // Now they were.
    assert_eq!(whole(&access(3, true)), Some(1));
}

#[test]
fn a_case_that_a_search_has_seen_is_in_no_window_that_is_held_back() {
    let s = Store::new();
    // The first two began with the same files, and ask for the same.
    s.conversation("a", 100, '1', &["fix it"]);
    s.conversation("b", 200, '1', &["fix it"]);
    s.conversation("c", 300, '2', &["fix it"]);
    let place = [("a", 100, Dev), ("b", 200, Gate), ("c", 300, Gate)];
    let host = s.host(&place);
    let [a, b, c] = ["a", "b", "c"].map(|c| Case::of(&s, &host, c, "fix it"));
    let r = s.registry();
    assert_ne!(a.task, b.task);
    assert_eq!(r.case(&host, a.case()).unwrap(), Dev);
    let seen = |access: &Access, case: &Case| {
        let case = r.case(access, case.case());
        matches!(case, Err(ArtifactError::Unavailable))
    };
    assert!(seen(&host, &b));
    // This one has other files.
    assert_eq!(r.case(&host, c.case()).unwrap(), Gate);
    // If neither was shown, neither is seen.
    let back = [("a", 100, Gate), ("b", 200, Gate)];
    assert!(!seen(&s.host(&back), &b));

    // A search reads it, and then it is deleted. It was seen all the same.
    s.search(&place);
    r.revoke(&id("a")).unwrap();
    s.log().delete(&id("a")).unwrap();
    assert!(seen(&s.host(&place[1..]), &b));

    // The three are of one conversation.
    let mixed = r.case(&host, [&b.task, &c.environment, &c.verifier]);
    assert!(matches!(mixed, Err(ArtifactError::Refused(_))));
}

#[test]
fn files_that_came_by_way_of_a_derived_trajectory_are_the_same_files() {
    let s = Store::new();
    s.conversation("a", 100, '1', &["a"]);
    s.conversation("b", 200, '1', &["b"]);
    let place = [("a", 100, Dev), ("b", 200, Gate)];
    let host = s.host(&place);
    let (f, g) = (&[("a.txt", "f")][..], &[("a.txt", "g")][..]);
    for (text, files) in [("without", [&[][..]; 2]), ("with", [f, f])] {
        let e = by_way_of_derived(&s, &host, text, files);
        assert!(matches!(e, Err(ArtifactError::Unavailable)), "{e:?}");
    }
    // Files of its own are the ones that count.
    let window = by_way_of_derived(&s, &host, "others", [f, g]);
    assert_eq!(window.unwrap(), Gate);
}

/// The window of a case of `b`, after the same case of `a`: each takes its
/// files from a derived trajectory, which has its `files` of its own.
fn by_way_of_derived(
    s: &Store,
    host: &Access,
    text: &str,
    files: [&[(&str, &str)]; 2],
) -> Result<Window, ArtifactError> {
    let r = s.registry();
    let [_, derived] = [("a", files[0]), ("b", files[1])].map(|(c, files)| {
        let made = Case::of(s, host, c, text);
        let inputs = std::slice::from_ref(&made.trajectory);
        let call = r.making(host.clone(), maker(1), inputs).unwrap();
        let some = call.events(&made.trajectory, 2, 1).unwrap();
        let body = json!({"source": "derived", "events": some});
        let derived = call.finish(vec![draft(Trajectory, body, files)]).unwrap();
        let call = r.making(host.clone(), maker(1), &derived).unwrap();
        let of = json!({ "files_from": derived[0].digest });
        let environment = call.finish(vec![draft(Environment, of, &[])]);
        Case {
            environment: environment.unwrap().remove(0),
            ..made
        }
    });
    r.case(host, derived.case())
}

#[test]
fn what_you_add_is_a_family_of_its_own_in_the_window_that_you_say() {
    let s = Store::new();
    let r = s.registry();
    let add = |draft, window| r.add(draft, Origin::Window(window));
    let root = add(task("fixture"), Gate).unwrap();
    assert_eq!(add(task("fixture"), Gate).unwrap(), root);
    let e = add(task("fixture"), Train).unwrap_err();
    assert!(matches!(e, ArtifactError::Refused(_)), "{e}");
    let of = |draft| r.add(draft, Origin::Parents(vec![root.clone()]));
    let environment = of(draft(Environment, json!({}), &[("a.txt", "a")])).unwrap();
    let check = json!({ "task": root.digest });
    let verifier = of(draft(Verifier, check, &[])).unwrap();
    let case = [&root, &environment, &verifier];
    let (host, search) = (s.host(&[]), s.search(&[]));
    assert_eq!(r.case(&host, case).unwrap(), Gate);
    let e = r.case(&search, case).unwrap_err();
    assert!(matches!(e, ArtifactError::Unavailable), "{e}");
    assert!(r.get(&search, &environment).is_err());
    r.verify(&verifier).unwrap();

    let other = add(task("another"), Train).unwrap();
    assert!(r.get(&search, &other).is_ok());
    let both = r.add(task("both"), Origin::Parents(vec![root, other]));
    assert!(matches!(both, Err(ArtifactError::Refused(_))));
    // Nor can you say that something was recorded.
    let recorded = draft(Trajectory, json!({ "source": "recorded" }), &[]);
    let e = add(recorded, Train).unwrap_err();
    assert!(matches!(e, ArtifactError::Refused(_)), "{e}");
}

/// Writes the log of a run of `case` in a store of its own, in which the agent
/// says each of `messages`. It has the plan too.
fn run_of(s: &Store, run: &str, case: [&ArtifactRef; 3], messages: &[&str]) {
    let root = run_store(s.root(), &id(run));
    let (log, blobs) = (JsonlStore::new(&root), LocalBlobStore::new(&root));
    let fence = log.acquire(&id(run)).unwrap();
    let began = RunStarted {
        task: case[0].digest.clone(),
        environment: case[1].digest.clone(),
        plan: blobs.put(b"the plan is private").unwrap(),
        commit: Commit("1".repeat(40)),
        allow: Allow::All,
    };
    let said = messages.iter().map(|m| {
        let message = blobs.put(m.as_bytes()).unwrap();
        Body::InputUser(InputBody { message })
    });
    for body in [Body::RunStarted(began)].into_iter().chain(said) {
        let draft = EventDraft {
            ts: at(500),
            call: None,
            cand: None,
            by: By::Kernel,
            body,
        };
        log.append(&id(run), draft, fence).unwrap();
    }
    log.release(&id(run), fence).unwrap();
}

#[test]
fn a_fresh_run_is_a_trajectory_of_the_family_of_its_case() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Gate)];
    s.conversation("a", 100, '1', &["a"]);
    s.conversation("b", 200, '1', &["b"]);
    let host = s.host(&place);
    let (a, b) = (Case::of(&s, &host, "a", "a"), Case::of(&s, &host, "b", "b"));
    run_of(&s, "r1", a.case(), &["the run says this"]);
    run_of(&s, "r2", a.case(), &["the run says this"]);
    run_of(&s, "r3", b.case(), &["held back"]);
    let r = s.registry();
    let ran = |run: &str, of: &Case| r.ran(&id(run), &of.case().map(Clone::clone), 7);

    // What each run did is a trajectory of its own, and in no other window
    // than its case.
    let (one, two, held) = (
        ran("r1", &a).unwrap(),
        ran("r2", &a).unwrap(),
        ran("r3", &b).unwrap(),
    );
    assert_ne!(one, two);
    assert_eq!(ran("r1", &a).unwrap(), one);
    let search = s.search(&place);
    let found = r.find(&search, Train, Trajectory).unwrap();
    assert_eq!(found, [a.trajectory.clone(), one.clone(), two.clone()]);
    let nothing = refusals(&r, &search, &unknown(Trajectory));
    assert_eq!(refusals(&r, &search, &held), nothing);
    r.verify(&one).unwrap();
    // Not one of another case, nor one that is not there.
    assert!(matches!(ran("r3", &a), Err(ArtifactError::Refused(_))));
    assert!(matches!(ran("r4", &a), Err(ArtifactError::Unavailable)));

    let read = r.get(&search, &one).unwrap();
    let body: Value = serde_json::from_str(&read.body).unwrap();
    let is = json!({"source": "fresh", "run": "r1", "first": 1, "last": 2, "seed": 7});
    assert_eq!(body, is);
    let of: Vec<_> = read.manifest.parents.iter().map(|p| &p.artifact).collect();
    assert_eq!(of, a.case());
    assert_eq!(r.events(&search, &one, 1, 9).unwrap().len(), 2);
    // Its environment says which files it started from.
    assert_eq!(r.files(&search, &one).unwrap(), Files::Unknown);

    // A plugin is shown what the run said, and of the plan the hash alone.
    let call = r.making(search.clone(), maker(1), std::slice::from_ref(&one));
    let call = call.unwrap();
    let shown = call.shown(&one, 1, 9, 1 << 20, &|_, _| false).unwrap();
    let shown: String = shown.into_iter().map(|(_, body)| body).collect();
    assert!(shown.contains("the run says this"), "{shown}");
    assert!(!shown.contains("the plan is private"), "{shown}");
    // What it makes of that refers to texts of the run.
    let cut = draft(
        Trajectory,
        json!({"source": "derived", "events": [{"seq": 2}]}),
        &[],
    );
    let cut = call.finish(vec![cut]).unwrap().remove(0);
    assert_eq!(r.events(&search, &cut, 1, 9).unwrap().len(), 1);
    r.verify(&cut).unwrap();
}

#[test]
fn a_fresh_run_goes_with_what_its_case_was_made_from() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train)];
    s.conversation("a", 100, '1', &["a secret"]);
    s.conversation("b", 200, '1', &["b"]);
    let host = s.host(&place);
    let (a, b) = (Case::of(&s, &host, "a", "a"), Case::of(&s, &host, "b", "b"));
    let r = s.registry();
    let ran = |run: &str, of: &Case| {
        run_of(&s, run, of.case(), &["it says"]);
        r.ran(&id(run), &of.case().map(Clone::clone), 7)
    };
    let (of_a, of_b) = (ran("r1", &a).unwrap(), ran("r2", &b).unwrap());
    let there = |it: &ArtifactRef| r.get(&host, it).is_ok();

    // With a redaction it can't be read any more, and nothing new is kept.
    redact(&s, "a", "a secret");
    assert_eq!((there(&of_a), there(&of_b)), (false, true));
    assert!(matches!(ran("r3", &a), Err(ArtifactError::Unavailable)));
    // The run was deleted first, as eft does it. Its manifest goes too.
    fs::remove_dir_all(run_store(s.root(), &id("r1"))).unwrap();
    r.revoke(&id("b")).unwrap();
    assert!(!there(&of_b));
    assert_eq!(s.kept(), Vec::<PathBuf>::new());
}

/// Each artifact here is made from both of the generation before, so there
/// are 2^40 ways up to the first.
#[test]
fn a_family_of_many_generations_is_read_in_no_time() {
    let s = Store::new();
    let place = [("a", 100, Train), ("b", 200, Train)];
    s.conversation("a", 100, '1', &["a"]);
    s.conversation("b", 200, '1', &["b"]);
    let host = s.host(&place);
    let r = s.registry();
    let first = r.record(&id("a"), 1, 2).unwrap();
    let mut last = vec![first.clone()];
    for i in 0..40 {
        let call = r.making(host.clone(), maker(1), &last).unwrap();
        let two = ["x", "y"].map(|x| task(&format!("{x}{i}")));
        last = call.finish(two.into()).unwrap();
    }
    last.push(first.clone());
    let call = r.making(host.clone(), maker(1), &last).unwrap();
    call.events(&first, 1, 9).unwrap();
    let body = json!({"source": "derived", "events": [{"seq": 2}]});
    let cut = call.finish(vec![draft(Trajectory, body, &[])]).unwrap();
    let cut = cut[0].clone();

    let (done, ended) = std::sync::mpsc::channel();
    let root = s.root().to_path_buf();
    std::thread::spawn(move || {
        assert_eq!(r.events(&host, &cut, 1, 9).unwrap().len(), 1);
        assert_eq!(
            r.events_shown(&host, &cut, 1, 9, 99, &|_, _| false)
                .unwrap()
                .len(),
            1
        );
        r.verify(&cut).unwrap();
        // What a deletion could not finish keeps all that it was made from.
        let left = |_: &mut dyn FnMut(&Digest) -> bool| Ok(vec![cut.digest.clone()]);
        r.revoke_after::<ArtifactError>(&id("b"), left).unwrap();
        assert!(r.get(&host, &cut).is_ok());
        // Nor is it looked for again on each way if the first is lost.
        let name = first.digest.0.strip_prefix("sha256:").unwrap();
        let kept = files(&root.join("registry/blobs"));
        fs::remove_file(kept.iter().find(|p| p.ends_with(name)).unwrap()).unwrap();
        assert!(r.get(&host, &cut).is_err());
        done.send(()).unwrap();
    });
    let ended = ended.recv_timeout(std::time::Duration::from_secs(60));
    ended.expect("it takes no time");
}
