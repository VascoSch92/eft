//! Candidates, the gate, promotion, rollback and the version bump,
//! against a git repo made for each test.
//!
//! A candidate that passes needs plugins that load: the default ones, as
//! `plugins/build.sh` built them. What the gate refuses before it loads
//! anything is tested without them, with a crate that has no dependency
//! and fills no slot.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use event_log::{EventDraft, Integrity, JsonlStore, LEDGER, LocalBlobStore, Log, LogStore};
use host::{Host, Limits};
use kernel::{CandStep, Judged, Lists, Param, Verdict, cand_next};
use types::CandState::{self, *};
use types::{Body, By, CandId, CandStateChange, Commit, ConversationId, PluginKind, Timestamp};
use versions::{
    Candidate, Error, Ledger, Rejected, Rules, SUPERSEDED, Shipped, Upstream, Versions,
};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"])
        .arg("commit.gpgsign=false")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Commits everything in `dir` and returns the commit.
fn commit(dir: &Path) -> Commit {
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "change"]);
    Commit(git(dir, &["rev-parse", "HEAD"]))
}

/// A host that logs under `root`.
fn host(root: &Path) -> Host {
    let log = Arc::new(Log::new(Arc::new(JsonlStore::new(root))));
    let blobs = Arc::new(LocalBlobStore::new(root));
    let limits = Limits {
        fuel: 1_000_000_000,
        time_ms: 5_000,
        memory_bytes: 64 << 20,
    };
    Host::new(log, blobs, limits).unwrap()
}

/// What a test works in: the source, on `main`, and where candidates and
/// components go.
struct World {
    _tmp: tempfile::TempDir,
    source: PathBuf,
    cands: PathBuf,
    kept: PathBuf,
    host: Host,
    /// In the store of `host`.
    ledger: Ledger,
    versions: Versions,
}

/// Whatever a test did, its ledger is as it was written, and each run of
/// each candidate is steps of the state machine: from a draft, and with
/// nothing after its end (V4).
impl Drop for World {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        use CandStep as S;
        let steps = [
            S::Submit,
            S::Build,
            S::Pass,
            S::Fail,
            S::Supersede,
            S::Rebase,
            S::Stop,
            S::Defer,
            S::Resume,
            S::Ask,
            S::Allow,
            S::Deny,
            S::Edit,
            S::Expire,
        ];
        let lines = self.ledger.entries().unwrap();
        let head = lines.len() as u64;
        let intact = Integrity::Intact {
            head,
            anchored: head,
        };
        assert_eq!(self.ledger.verify().unwrap(), intact);
        let mut at = std::collections::HashMap::new();
        for line in lines {
            let now = line.change.state;
            let over = |was: CandState| was.is_final() || was == Accepted;
            let step = match at.insert(line.id.clone(), now) {
                // A run starts as a draft, once the one before is over. One
                // that is changed during your review is a draft again (V3).
                None => now == Draft,
                Some(was) if now == Draft => over(was) || was == Asking,
                Some(was) => steps.iter().any(|step| cand_next(was, *step) == Some(now)),
            };
            assert!(step, "{}: a step to {now:?} that there is not", line.id.0);
            assert!(line.change.commit.is_some() && line.change.main.is_some());
        }
    }
}

/// The plugins that the tests take for eft's own.
const UPSTREAM: &[&str] = &["bare", "context-basic", "model-http", "tool-fs"];

impl World {
    /// A source with `wit/`, the pin and no commit yet.
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        fs::create_dir_all(&source).unwrap();
        git(&source, &["init", "-q", "-b", "main"]);
        // As with a git of yours that signs its tags. The editor that it
        // would ask for a message fails.
        git(&source, &["config", "tag.gpgSign", "true"]);
        git(&source, &["config", "core.editor", "false"]);
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        fs::create_dir_all(source.join("wit")).unwrap();
        for file in fs::read_dir(repo.join("wit")).unwrap() {
            let file = file.unwrap();
            fs::copy(file.path(), source.join("wit").join(file.file_name())).unwrap();
        }
        let pin = "rust-toolchain.toml";
        fs::copy(repo.join(pin), source.join(pin)).unwrap();
        World {
            cands: tmp.path().join("candidates"),
            kept: tmp.path().join("kept"),
            host: host(&tmp.path().join("store")),
            ledger: Ledger::open(&tmp.path().join("store")),
            versions: Versions::open(&source).unwrap(),
            source,
            _tmp: tmp,
        }
    }

    /// A source whose messages come from the crate `bare`, which fills no
    /// slot, and that binds the policy `p`.
    fn bare() -> World {
        let w = World::new();
        krate(&w.source, "bare", "");
        fs::write(w.source.join("eft.toml"), BARE).unwrap();
        commit(&w.source);
        w
    }

    /// A source with the default plugins that a conversation needs, as
    /// built files, and the file tools not bound.
    fn built() -> World {
        let w = World::new();
        fs::create_dir_all(w.source.join("plugins")).unwrap();
        for name in ["context-basic", "model-http", "tool-fs"] {
            let from = format!(
                "{}/../../plugins/target/components/{}.wasm",
                env!("CARGO_MANIFEST_DIR"),
                name.replace('-', "_")
            );
            let to = w.source.join(format!("plugins/{name}.wasm"));
            fs::copy(from, to).expect("run plugins/build.sh first");
        }
        fs::write(w.source.join("eft.toml"), manifest("")).unwrap();
        commit(&w.source);
        w
    }

    /// A new candidate, and the directory its files are in.
    fn candidate(&self) -> (CandId, PathBuf) {
        let cand = self.versions.new_candidate(Some(&self.cands), &self.ledger);
        let cand = cand.unwrap();
        (cand.id, cand.dir.unwrap())
    }

    /// A new candidate that binds the file tools in main's `eft.toml` as
    /// it is now, which is all it changes.
    fn binds_tools(&self) -> (CandId, Commit) {
        let (id, dir) = self.candidate();
        let now = fs::read_to_string(dir.join("eft.toml")).unwrap();
        let bound = now.replace("tools = []", "tools = [\"tool-fs\"]");
        assert_ne!(bound, now);
        fs::write(dir.join("eft.toml"), bound).unwrap();
        (id, commit(&dir))
    }

    fn gate(&self, id: &CandId) -> Result<versions::Passed, Error> {
        self.gate_with(id, Lists::default())
    }

    /// The gate, with these lists for `[params]` of the recipe.
    fn gate_with(&self, id: &CandId, params: Lists<'_>) -> Result<versions::Passed, Error> {
        self.gate_by(id, params, &[])
    }

    /// The gate, with the validators of `main` that have these names.
    fn gate_by(
        &self,
        id: &CandId,
        params: Lists<'_>,
        validators: &[&str],
    ) -> Result<versions::Passed, Error> {
        let main = self.main();
        let names: Vec<String> = validators.iter().map(|n| n.to_string()).collect();
        let (host, kept) = (&self.host, &self.kept);
        let validators = self.versions.validators(&main, &names, host, kept)?;
        let rules = Rules {
            main: &main,
            upstream: UPSTREAM,
            params,
            validators: &validators,
            trainers: &["trains".to_string()],
        };
        let (ledger, host) = (&self.ledger, &self.host);
        self.versions.gate(id, ledger, host, &self.kept, &[], rules)
    }

    /// Why the gate does not pass `id`.
    fn refused(&self, id: &CandId) -> Rejected {
        match self.gate(id) {
            Err(Error::Rejected(of, why)) if &of == id => why,
            other => panic!("{other:?}"),
        }
    }

    fn found(&self, id: &CandId) -> Candidate {
        let all = self.versions.candidates(&self.ledger).unwrap();
        all.into_iter().find(|c| &c.id == id).unwrap()
    }

    fn main(&self) -> Commit {
        self.versions.resolve("main").unwrap()
    }

    /// The ledger once more, as another eft has it.
    fn ledger(&self) -> Ledger {
        Ledger::open(&self._tmp.path().join("store"))
    }

    /// The states that the ledger has for `id`, oldest first.
    fn states(&self, id: &CandId) -> Vec<CandState> {
        let lines = self.ledger.history(id).unwrap();
        lines.into_iter().map(|line| line.change.state).collect()
    }

    /// A commit of yours on `main`: another budget.
    fn you_commit(&self, calls: u32) -> Commit {
        let file = self.source.join("eft.toml");
        let text = fs::read_to_string(&file).unwrap();
        let (rest, _) = text.split_once("model_calls").unwrap();
        fs::write(file, format!("{rest}model_calls = {calls}\n")).unwrap();
        commit(&self.source)
    }
}

const BARE: &str = "[plugins]\nmessages = \"bare\"\npolicies = [\"p\"]\nmodels = [\"m\"]\n\n\
    [model]\nadapter = \"m\"\nname = \"x\"\nmax_tokens = 1\ncontext_tokens = 1000\n\n\
    [budget]\nmodel_calls = 1\n";

/// An `eft.toml` that binds the default plugins of [`World::built`], and
/// these tools.
fn manifest(tools: &str) -> String {
    format!(
        "[plugins]\nmessages = \"context-basic\"\ntools = [{tools}]\nmodels = [\"model-http\"]\n\n\
         [model]\nadapter = \"model-http\"\nname = \"m\"\nmax_tokens = 1\n\
         context_tokens = 1000\n\n[budget]\nmodel_calls = 1\n"
    )
}

/// Writes the crate `plugins/<name>/` in `dir`: one function with this
/// body, and no dependency.
fn krate(dir: &Path, name: &str, body: &str) {
    let dir = dir.join("plugins").join(name);
    fs::create_dir_all(dir.join("src")).unwrap();
    let manifest = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [lib]\ncrate-type = [\"cdylib\"]\n\n[workspace]\n"
    );
    fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    let lock = format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    fs::write(dir.join("Cargo.lock"), lock).unwrap();
    let lib = format!("#[unsafe(no_mangle)]\npub extern \"C\" fn f() {{{body}}}\n");
    fs::write(dir.join("src/lib.rs"), lib).unwrap();
}

/// Writes the `plugin.toml` of the crate `plugins/<name>/` in `dir`: its
/// kind, its tier, and whatever more `rest` has.
fn says(dir: &Path, name: &str, kind: &str, tier: &str, rest: &str) {
    let text = format!("kind = \"{kind}\"\ntier = \"{tier}\"\n{rest}");
    fs::write(dir.join("plugins").join(name).join("plugin.toml"), text).unwrap();
}

/// Commits a file named `path` in `dir` without writing it there: the
/// file system here may not hold the name, or may hold it as another.
/// With the mode `160000` it is a submodule.
#[cfg(unix)]
fn plant(dir: &Path, mode: &str, path: &[u8]) -> Commit {
    use std::os::unix::ffi::OsStringExt;
    let what = if mode == "160000" {
        "HEAD"
    } else {
        "HEAD:eft.toml"
    };
    let mut entry = format!("{mode},{},", git(dir, &["rev-parse", what])).into_bytes();
    entry.extend_from_slice(path);
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["update-index", "--add", "--cacheinfo"])
        .arg(std::ffi::OsString::from_vec(entry))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    git(dir, &["commit", "-q", "-m", "change"]);
    Commit(git(dir, &["rev-parse", "HEAD"]))
}

/// The files of the directory `dir`, each by its path in it, but for what
/// a build left there.
fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, at: &str, all: &mut Vec<(String, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let path = format!("{at}{name}");
            if entry.path().is_dir() && name != "target" {
                walk(&entry.path(), &format!("{path}/"), all);
            } else if entry.path().is_file() {
                all.push((path, fs::read(entry.path()).unwrap()));
            }
        }
    }
    let mut all = Vec::new();
    walk(dir, "", &mut all);
    all.sort();
    all
}

/// `files`, as eft ships them.
fn lent(files: &[(String, Vec<u8>)]) -> Vec<(&str, &[u8])> {
    files.iter().map(|(p, b)| (&p[..], &b[..])).collect()
}

/// The files in `kept`, by name.
fn kept(kept: &Path) -> Vec<String> {
    let Ok(dir) = fs::read_dir(kept) else {
        return Vec::new();
    };
    let mut names: Vec<_> = dir
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_candidate_is_a_branch_at_main_with_a_directory_of_its_own() {
    let w = World::bare();
    let main = w.main();
    assert!(w.versions.candidates(&w.ledger).unwrap().is_empty());
    let (id, dir) = w.candidate();

    // Its branch starts at main, and its files are main's, elsewhere.
    let branch = format!("cand/{}", id.0);
    assert_eq!(w.versions.resolve(&branch).unwrap(), main);
    assert_eq!(dir.parent().unwrap(), w.cands);
    assert_eq!(fs::read_to_string(dir.join("eft.toml")).unwrap(), BARE);
    let found = w.found(&id);
    assert_eq!((&found.commit, found.superseded), (&main, 0));
    assert_eq!((found.state, w.states(&id)), (Draft, vec![Draft]));
    assert_eq!(
        found.dir.unwrap().canonicalize().unwrap(),
        dir.canonicalize().unwrap()
    );
    // With nothing on it, there is nothing to gate: it is not taken up.
    assert_eq!(w.refused(&id), Rejected::Empty);
    assert_eq!(w.states(&id), [Draft]);

    // A commit on it moves neither main nor what runs.
    fs::write(dir.join("eft.toml"), BARE.replace("\"p\"", "\"p\", \"q\"")).unwrap();
    let tip = commit(&dir);
    assert_eq!(w.found(&id).commit, tip);
    assert_eq!(w.main(), main);
    assert_eq!(w.versions.head().unwrap(), main);
    assert_eq!(fs::read_to_string(w.source.join("eft.toml")).unwrap(), BARE);
    assert_eq!(git(&w.source, &["status", "--porcelain"]), "");

    // It is not dropped with a change that is not committed.
    fs::write(dir.join("eft.toml"), "changed").unwrap();
    let e = w
        .versions
        .drop_candidate(&id, &w.ledger)
        .err()
        .unwrap()
        .to_string();
    assert!(e.contains("worktree remove"), "{e}");
    assert!(dir.exists());
    assert_eq!(w.states(&id), [Draft]);
    git(&dir, &["checkout", "-q", "."]);
    // Removed, it is cancelled, and the ledger still has it.
    w.versions.drop_candidate(&id, &w.ledger).unwrap();
    assert!(!dir.exists());
    assert_eq!(w.states(&id), [Draft, Cancelled]);
    assert!(w.versions.candidates(&w.ledger).unwrap().is_empty());
    assert!(w.versions.resolve(&branch).is_err());
    let none = CandId("none".into());
    assert!(matches!(w.gate(&none), Err(Error::Source(_))));
    assert!(matches!(
        w.versions.drop_candidate(&none, &w.ledger),
        Err(Error::Source(_))
    ));
    assert!(w.states(&none).is_empty());
}

#[test]
fn the_ledger_has_each_step_of_a_candidate_and_the_one_end_of_each_run() {
    let w = World::bare();
    let main = w.main();
    // One more policy, which is no plugin: it is built, and does not load.
    let binds = |dir: &Path| {
        let now = fs::read_to_string(dir.join("eft.toml")).unwrap();
        let more = now.replace("[\"p\"]", "[\"p\", \"q\"]");
        fs::write(dir.join("eft.toml"), more).unwrap();
        commit(dir)
    };
    let last = |id: &CandId| w.ledger.history(id).unwrap().pop().unwrap().change;

    // Made at main, it is a draft.
    let (id, dir) = w.candidate();
    let made = last(&id);
    assert_eq!((made.commit, made.main), (Some(main.clone()), Some(main)));
    // Refused before anything is built: rejected, and the ledger says why.
    krate(&dir, "mine", "");
    let tip = commit(&dir);
    assert_eq!(w.refused(&id), Rejected::Unbound("mine".into()));
    let run = [Draft, Submitted, Building, Rejected];
    assert_eq!(w.states(&id), run);
    let (end, found) = (last(&id), w.found(&id));
    assert_eq!(end.commit, Some(tip));
    assert!(
        end.reason.as_ref().unwrap().contains("plugins/mine/"),
        "{end:?}"
    );
    assert_eq!((found.state, found.rejected), (Rejected, end.reason));
    // Submitted again as it is, it is checked again: a run more, with an
    // end of its own.
    assert_eq!(w.refused(&id), Rejected::Unbound("mine".into()));
    assert_eq!(w.states(&id), [run, run].concat());
    // Changed since, it is a draft again (V3). The ledger has that once
    // the gate takes it up.
    let tip = binds(&dir);
    assert_eq!((w.found(&id).state, w.found(&id).rejected), (Draft, None));
    assert_eq!(w.states(&id).len(), 8);
    assert_eq!(w.refused(&id), Rejected::Unbound("mine".into()));
    assert_eq!(w.states(&id), [run, run, run].concat());
    assert_eq!(last(&id).commit, Some(tip));
    // Removed after its end, it has no other end.
    w.versions.drop_candidate(&id, &w.ledger).unwrap();
    assert_eq!(w.states(&id), [run, run, run].concat());

    // One whose plugins do not load was built: it fails the check of
    // what was built.
    let (loads, dir) = w.candidate();
    binds(&dir);
    assert!(matches!(w.refused(&loads), Rejected::Load(_)));
    let run = [Draft, Submitted, Building, Mechanical, Rejected];
    assert_eq!(w.states(&loads), run);
    assert!(last(&loads).reason.is_some());

    // `main` moves under one: superseded, once for each commit of main.
    let (old, dir) = w.candidate();
    binds(&dir);
    w.you_commit(2);
    for _ in 0..2 {
        assert_eq!(w.refused(&old), Rejected::Superseded);
        assert_eq!(w.states(&old), [Draft, Submitted, Superseded]);
    }
    let moved = w.you_commit(3);
    assert_eq!(w.refused(&old), Rejected::Superseded);
    assert_eq!(w.states(&old), [Draft, Submitted, Superseded, Superseded]);
    assert_eq!(last(&old).main, Some(moved));
    let found = w.found(&old);
    assert_eq!((found.state, found.superseded), (Superseded, 2));
    // Rebased, it is built again: the same run goes on.
    git(&dir, &["rebase", "-q", "-X", "theirs", "main"]);
    assert!(matches!(w.refused(&old), Rejected::Load(_)));
    assert_eq!(w.states(&old)[4..], [Building, Mechanical, Rejected]);

    // A stop ends one that waits for a rebase, and no line follows.
    let (gone, dir) = w.candidate();
    binds(&dir);
    w.you_commit(4);
    assert_eq!(w.refused(&gone), Rejected::Superseded);
    w.versions.drop_candidate(&gone, &w.ledger).unwrap();
    assert_eq!(w.states(&gone), [Draft, Submitted, Superseded, Cancelled]);

    // One that was made before there was a ledger has no line. It is a
    // draft, and has its lines from when it is submitted.
    let at = w.cands.join("before");
    let branch = ["worktree", "add", "-q", "-b", "cand/before"];
    git(
        &w.source,
        &[&branch[..], &[at.to_str().unwrap(), "main"]].concat(),
    );
    let before = CandId("before".into());
    binds(&at);
    assert_eq!((w.found(&before).state, w.states(&before)), (Draft, vec![]));
    assert!(matches!(w.refused(&before), Rejected::Load(_)));
    assert_eq!(w.states(&before), run);

    // Each run of each of them came to one end, as its last line.
    for id in [&id, &loads, &old, &gone, &before] {
        let states = w.states(id);
        for run in states.split_inclusive(|state| state.is_final()) {
            let ends = run.iter().filter(|state| state.is_final()).count();
            assert_eq!((run[0], ends), (Draft, 1), "{}: {run:?}", id.0);
        }
        assert!(states.last().unwrap().is_final());
    }
}

#[test]
fn a_stop_is_of_where_a_submit_that_runs_has_the_candidate() {
    let w = World::bare();
    let (id, dir) = w.candidate();
    fs::write(dir.join("eft.toml"), BARE.replace("= 1000", "= 2000")).unwrap();
    let tip = commit(&dir);
    // A submit that runs: it has the ledger for its next step when the
    // stop comes, which has read where the candidate was before.
    let store = JsonlStore::ledger(w._tmp.path().join("store"));
    let stream = ConversationId(LEDGER.into());
    let fence = store.acquire(&stream).unwrap();
    let step = |state| {
        let change = CandStateChange {
            state,
            commit: Some(tip.clone()),
            main: Some(w.main()),
            reason: None,
            deadline: None,
        };
        let draft = EventDraft {
            ts: Timestamp::from_ms(0),
            call: None,
            cand: Some(id.clone()),
            by: By::Kernel,
            body: Body::CandidateState(change),
        };
        store.append(&stream, draft, fence).unwrap();
    };
    step(Submitted);
    step(Building);
    let (versions, ledger) = (Versions::open(&w.source).unwrap(), w.ledger());
    let stopped = id.clone();
    let stop = std::thread::spawn(move || versions.drop_candidate(&stopped, &ledger));
    std::thread::sleep(std::time::Duration::from_millis(500));
    step(Mechanical);
    store.release(&stream, fence).unwrap();
    stop.join().unwrap().unwrap();
    // It is stopped where it was, and the submit takes no step more.
    let run = [Draft, Submitted, Building, Mechanical, Cancelled];
    assert_eq!(w.states(&id), run);
    assert!(!dir.exists() && w.versions.candidates(&w.ledger).unwrap().is_empty());
}

#[test]
fn a_ledger_that_takes_no_line_leaves_the_candidates_as_they_are() {
    let w = World::bare();
    let (id, dir) = w.candidate();
    let branches = || git(&w.source, &["branch", "--list", "cand/*"]);
    let had = branches();
    // The last line is not as it was written: the ledger takes no line.
    let log = w._tmp.path().join("store/ledger/log");
    let file = fs::read_dir(&log).unwrap().map(|f| f.unwrap().path());
    let file = file
        .into_iter()
        .find(|f| f.extension().is_some_and(|e| e == "jsonl"));
    let file = file.unwrap();
    let written = fs::read_to_string(&file).unwrap();
    fs::write(&file, format!("{} \n", written.trim_end())).unwrap();

    // No candidate is made that the ledger does not have.
    let e = w
        .versions
        .new_candidate(Some(&w.cands), &w.ledger)
        .err()
        .unwrap();
    assert!(matches!(e, Error::Ledger(_)), "{e}");
    assert_eq!(branches(), had);
    assert_eq!(fs::read_dir(&w.cands).unwrap().count(), 1);
    // And none is removed that it does not have as stopped.
    let e = w.versions.drop_candidate(&id, &w.ledger).err().unwrap();
    assert!(matches!(e, Error::Ledger(_)), "{e}");
    assert_eq!(branches(), had);
    assert!(dir.join("eft.toml").is_file());

    fs::write(&file, written).unwrap();
    w.versions.drop_candidate(&id, &w.ledger).unwrap();
    assert_eq!(w.states(&id), [Draft, Cancelled]);
    assert!(branches().is_empty() && !dir.exists());
}

#[test]
fn no_commit_of_a_candidate_changes_the_recipe() {
    let w = World::bare();
    let recipe = "train.toml";
    fs::write(w.source.join(recipe), "yours\n").unwrap();
    commit(&w.source);
    let yours = w.versions.recipe_file(&w.main()).unwrap().changed;
    // It writes another, or takes yours away, and then puts yours back.
    // Its files are main's with a crate more: only its commits tell.
    for theirs in [Some("theirs\n"), None] {
        let (id, dir) = w.candidate();
        krate(&dir, "mine", "");
        match theirs {
            Some(text) => fs::write(dir.join(recipe), text).unwrap(),
            None => fs::remove_file(dir.join(recipe)).unwrap(),
        }
        commit(&dir);
        assert_eq!(w.refused(&id), Rejected::Path(recipe.into()));
        fs::write(dir.join(recipe), "yours\n").unwrap();
        commit(&dir);
        assert_eq!(w.refused(&id), Rejected::Path(recipe.into()));
        w.versions.drop_candidate(&id, &w.ledger).unwrap();
    }
    // One that leaves the recipe alone gets as far as its crate.
    let (id, dir) = w.candidate();
    krate(&dir, "mine", "");
    commit(&dir);
    assert_eq!(w.refused(&id), Rejected::Unbound("mine".into()));
    assert_eq!(w.versions.recipe_file(&w.main()).unwrap().changed, yours);
}

#[test]
fn a_candidate_changes_only_what_is_the_loops() {
    let w = World::bare();
    // A path that is not the loop's: the kernel, the interfaces, the pin,
    // a plugin that eft ships, a built file, your checks and your recipe
    // for training (C4), anything else.
    let paths = [
        "kernel/pin",
        "wit/agent.wit",
        "rust-toolchain.toml",
        "plugins/bare/src/lib.rs",
        "plugins/mine.wasm",
        "evals/one.toml",
        "train.toml",
        ".gitignore",
    ];
    for path in paths {
        let (id, dir) = w.candidate();
        // With it, a crate that leaves a mark when it is built.
        krate(&dir, "mine", "");
        let mark = w.source.join("built");
        let script = format!("fn main() {{ std::fs::write({mark:?}, \"\").unwrap(); }}\n");
        fs::write(dir.join("plugins/mine/build.rs"), script).unwrap();
        fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        fs::write(dir.join(path), "changed").unwrap();
        let tip = commit(&dir);
        assert_eq!(w.refused(&id), Rejected::Path(path.into()));
        // Nothing of it was built, and why is noted with the commit.
        assert!(!mark.exists() && kept(&w.kept).is_empty(), "{path}");
        let found = w.found(&id);
        let why = found.rejected.unwrap();
        assert!(why.starts_with(&format!("it changes {path}:")), "{why}");
        assert_eq!(found.commit, tip);
        // A commit more is another candidate to the gate: no verdict yet.
        fs::write(dir.join(path), "again").unwrap();
        commit(&dir);
        assert_eq!(w.found(&id).rejected, None);
        w.versions.drop_candidate(&id, &w.ledger).unwrap();
    }

    // In eft.toml, only [plugins], and no policy out of it.
    let frozen = [
        (
            BARE.replace("model_calls = 1", "model_calls = 2"),
            "eft.toml outside [plugins]",
        ),
        (
            BARE.replace("name = \"x\"", "name = \"y\""),
            "eft.toml outside [plugins]",
        ),
        (format!("ask_ms = 1\n{BARE}"), "eft.toml outside [plugins]"),
        (
            format!("allow = \"all\"\n{BARE}"),
            "eft.toml outside [plugins]",
        ),
        (
            BARE.replace("[\"p\"]", "[\"q\"]"),
            "the policies: it takes `p` out",
        ),
        (
            BARE.replace("policies = [\"p\"]\n", ""),
            "the policies: it takes `p` out",
        ),
    ];
    for (manifest, what) in frozen {
        let (id, dir) = w.candidate();
        fs::write(dir.join("eft.toml"), manifest).unwrap();
        commit(&dir);
        assert_eq!(w.refused(&id), Rejected::Frozen(what.into()));
        w.versions.drop_candidate(&id, &w.ledger).unwrap();
    }
    // Nor the crate of a policy that main binds, which may then refuse
    // less, nor the one that says where the model's key goes.
    let crates = [("p", "the policy `p`"), ("m", "the model's adapter `m`")];
    for (name, what) in crates {
        let (id, dir) = w.candidate();
        krate(&dir, name, "");
        commit(&dir);
        assert_eq!(w.refused(&id), Rejected::Frozen(what.into()));
        w.versions.drop_candidate(&id, &w.ledger).unwrap();
    }
    // An eft.toml that is none.
    let (id, dir) = w.candidate();
    fs::write(dir.join("eft.toml"), "[plugins]\n").unwrap();
    commit(&dir);
    assert!(matches!(w.refused(&id), Rejected::Load(why) if why.starts_with("eft.toml:")));
    assert!(kept(&w.kept).is_empty());
}

#[test]
#[cfg(unix)]
fn a_candidate_changes_no_path_that_may_be_taken_for_another() {
    let w = World::bare();
    // What git holds as a path, and a file system or a terminal may not:
    // another case of a plugin that eft ships, a tab before the name, a
    // line end or bytes that are no text in it, what a terminal obeys.
    // And a submodule, which is no file.
    let paths: [(&str, &[u8], &str); 8] = [
        (
            "100644",
            b"plugins/Bare/src/lib.rs",
            "plugins/Bare/src/lib.rs",
        ),
        ("100644", b"\teft.toml", "\\teft.toml"),
        (
            "100644",
            b"plugins/a\nb/Cargo.toml",
            "plugins/a\\nb/Cargo.toml",
        ),
        ("100644", b"plugins/mine/a\tb", "plugins/mine/a\\tb"),
        (
            "100644",
            b"plugins/\xff/build.rs",
            "plugins/\\u{fffd}/build.rs",
        ),
        ("100644", b"plugins/mine/\xff", "plugins/mine/\\u{fffd}"),
        ("100644", b"wit/\x1b[2Kpassed", "wit/\\u{1b}[2Kpassed"),
        ("160000", b"evil", "evil"),
    ];
    for (mode, path, shown) in paths {
        let (id, dir) = w.candidate();
        plant(&dir, mode, path);
        assert_eq!(w.refused(&id), Rejected::Path(shown.into()));
        let why = w.found(&id).rejected.unwrap();
        assert!(why.starts_with(&format!("it changes {shown}:")), "{why}");
    }

    // A plugin of yours, and one of a candidate with its name but for the
    // case: where the two are one directory, it would write into yours.
    fs::create_dir_all(w.source.join("plugins/Yours")).unwrap();
    fs::write(w.source.join("plugins/Yours/file"), "").unwrap();
    commit(&w.source);
    let (id, dir) = w.candidate();
    plant(&dir, "100644", b"plugins/yours/file");
    let why = w.refused(&id);
    assert_eq!(why, Rejected::Name("yours".into(), "Yours".into()));
    assert!(kept(&w.kept).is_empty());
}

#[test]
fn a_crate_of_a_candidate_builds_into_one_file() {
    let w = World::bare();
    // `bare` fills no slot, so a candidate here gets as far as loading.
    let loads = |why: Rejected| matches!(&why, Rejected::Load(e) if e.contains("plugin `bare`"));
    w.versions
        .plugins(&w.main(), &w.host, &w.kept, &[])
        .err()
        .unwrap();
    let base = kept(&w.kept);
    assert_eq!(base.len(), 1);

    // A crate that no slot is bound to, and one that does not compile.
    let (id, dir) = w.candidate();
    krate(&dir, "mine", "");
    commit(&dir);
    assert_eq!(w.refused(&id), Rejected::Unbound("mine".into()));
    let bound = BARE.replace("[\"p\"]", "[\"p\", \"mine\"]");
    fs::write(dir.join("eft.toml"), &bound).unwrap();
    krate(&dir, "mine", "nothing");
    says(&dir, "mine", "policy", "free", "");
    commit(&dir);
    assert!(matches!(w.refused(&id), Rejected::Build(name, _) if name == "mine"));
    assert_eq!(kept(&w.kept), base);
    // What is noted is the error, not what cargo said it compiles.
    let why = w.found(&id).rejected.unwrap();
    assert!(
        why.starts_with("plugin `mine` was not built: error"),
        "{why}"
    );

    // One that builds: it is kept, built twice to see that it is one file.
    krate(&dir, "mine", "");
    commit(&dir);
    assert!(loads(w.refused(&id)));
    let with = kept(&w.kept);
    let [mine] = &with
        .iter()
        .filter(|f| !base.contains(f))
        .collect::<Vec<_>>()[..]
    else {
        panic!("{with:?}");
    };
    // What is kept for it is not what it builds into: refused, and left.
    let mine = w.kept.join(mine);
    let component = fs::read(&mine).unwrap();
    fs::write(&mine, b"another").unwrap();
    assert_eq!(w.refused(&id), Rejected::Hash("mine".into()));
    assert_eq!(fs::read(&mine).unwrap(), b"another");
    fs::write(&mine, &component).unwrap();
    assert!(loads(w.refused(&id)));

    // A crate that builds into another file each time.
    let script = "fn main() {\n    let now = std::time::SystemTime::now();\n    \
        let n = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();\n    \
        let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
        std::fs::write(format!(\"{out}/n.rs\"), format!(\"{n}\")).unwrap();\n}\n";
    fs::write(dir.join("plugins/mine/build.rs"), script).unwrap();
    let lib = "#[unsafe(no_mangle)]\npub extern \"C\" fn f() -> u64 {\n    \
        (include!(concat!(env!(\"OUT_DIR\"), \"/n.rs\")) as u128 % 1_000_000_007) as u64\n}\n";
    fs::write(dir.join("plugins/mine/src/lib.rs"), lib).unwrap();
    commit(&dir);
    assert_eq!(w.refused(&id), Rejected::Hash("mine".into()));
    assert_eq!(kept(&w.kept), with);

    // Taking the crate out again is a change like another.
    fs::remove_dir_all(dir.join("plugins/mine")).unwrap();
    fs::write(
        dir.join("eft.toml"),
        BARE.replace("[\"p\"]", "[\"p\", \"q\"]"),
    )
    .unwrap();
    commit(&dir);
    assert!(loads(w.refused(&id)));
}

#[test]
fn the_candidate_that_main_moved_under_often_goes_first() {
    let w = World::bare();
    // One more policy, in main's eft.toml as it is now.
    let binds = |w: &World| {
        let (id, dir) = w.candidate();
        let now = fs::read_to_string(dir.join("eft.toml")).unwrap();
        let more = now.replace("[\"p\"]", "[\"p\", \"q\"]");
        fs::write(dir.join("eft.toml"), more).unwrap();
        commit(&dir);
        (id, dir)
    };
    let waits = |w: &World, id: &CandId| matches!(w.refused(id), Rejected::Waits(_));
    // One that does not start at main, though main never moved, is not
    // counted, however often it is submitted.
    let (off, off_dir) = w.candidate();
    git(&off_dir, &["commit", "-q", "--amend", "-m", "another"]);
    for _ in 0..=SUPERSEDED {
        assert_eq!(w.refused(&off), Rejected::Superseded);
    }
    assert_eq!(w.found(&off).superseded, 0);
    w.versions.drop_candidate(&off, &w.ledger).unwrap();

    let (old, dir) = binds(&w);
    // You commit on main: the candidate was made for another main.
    for n in 1..=SUPERSEDED {
        w.you_commit(n + 1);
        // One made now is not held up, as long as the old one may wait.
        let (new, _) = binds(&w);
        assert!(matches!(w.refused(&new), Rejected::Load(_)), "{n}");
        w.versions.drop_candidate(&new, &w.ledger).unwrap();
        assert_eq!(w.refused(&old), Rejected::Superseded);
        let found = w.found(&old);
        assert_eq!((found.superseded, found.rejected), (n, None));
    }
    // Now the others wait for it, and it does not wait for them.
    let (new, _) = binds(&w);
    assert_eq!(w.refused(&new), Rejected::Waits(old.clone()));
    assert_eq!(w.found(&new).rejected, None);
    // Submitted again on the same main, it is not counted again.
    assert_eq!(w.refused(&old), Rejected::Superseded);
    assert_eq!(w.found(&old).superseded, SUPERSEDED);

    // Rebased onto main, it is gated as any other: here, up to loading.
    let rebase = ["rebase", "-q", "-X", "theirs", "main"];
    git(&dir, &rebase);
    assert!(matches!(w.refused(&old), Rejected::Load(_)));
    assert!(waits(&w, &new));
    // Once it is gone, the others go on.
    w.versions.drop_candidate(&old, &w.ledger).unwrap();
    let why = w.refused(&new);
    assert!(matches!(why, Rejected::Load(_)), "{why:?}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_passes_lands_on_main_as_it_was_checked() {
    let w = World::built();
    let base = w.main();
    let (id, tip) = w.binds_tools();
    let dir = w.found(&id).dir.unwrap();
    let passed = w.gate(&id).unwrap();
    assert_eq!(passed.commit(), &tip);
    assert_eq!(w.found(&id).rejected, None);
    // It built and loads: it is at the gate of training.
    let run = [Draft, Submitted, Building, Mechanical, Validating, Gating];
    assert_eq!((w.found(&id).state, w.states(&id)), (Gating, run.to_vec()));
    // Passing moves nothing.
    assert_eq!((w.main(), w.versions.head().unwrap()), (base.clone(), base));

    // Promoted, main is that commit, and so is what runs. It has a tag,
    // the files of the source are its files, and the candidate is gone.
    let tag = w.versions.promote(passed, None, &w.ledger).unwrap();
    let (day, n) = tag.strip_prefix("h/").unwrap().split_once('.').unwrap();
    assert!(
        day.len() == 10 && day.bytes().filter(|b| *b == b'-').count() == 2,
        "{tag}"
    );
    assert_eq!(n, "1");
    assert_eq!(w.versions.resolve(&tag).unwrap(), tip);
    assert_eq!(git(&w.source, &["cat-file", "-t", &tag]), "commit");
    assert_eq!(
        (w.main(), w.versions.head().unwrap()),
        (tip.clone(), tip.clone())
    );
    assert_eq!(git(&w.source, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(git(&w.source, &["status", "--porcelain"]), "");
    let bound = fs::read_to_string(w.source.join("eft.toml")).unwrap();
    assert_eq!(bound, manifest("\"tool-fs\""));
    assert!(w.versions.candidates(&w.ledger).unwrap().is_empty() && !dir.exists());
    // It is accepted, at that commit, and the ledger keeps it.
    assert_eq!(w.states(&id), [&run[..], &[Accepted]].concat());
    let end = w.ledger.history(&id).unwrap().pop().unwrap().change;
    assert_eq!(
        (end.commit, end.main),
        (Some(tip.clone()), Some(tip.clone()))
    );
    let plugins = w.versions.plugins(&tip, &w.host, &w.kept, &[]).unwrap();
    assert_eq!(plugins.tools.len(), 1);

    // The next one of the day is the second. A change that came after
    // it passed stays, with its candidate.
    let (id, dir) = w.candidate();
    fs::write(dir.join("eft.toml"), manifest("")).unwrap();
    let second = commit(&dir);
    let passed = w.gate(&id).unwrap();
    fs::write(dir.join("eft.toml"), manifest("\"tool-fs\"")).unwrap();
    let later = commit(&dir);
    assert_eq!(
        w.versions.promote(passed, None, &w.ledger).unwrap(),
        format!("h/{day}.2")
    );
    assert_eq!(w.main(), second);
    assert_eq!(w.found(&id).commit, later);
    // What it has more is a draft, of a run of its own.
    assert_eq!(w.states(&id), [&run[..], &[Accepted]].concat());
    assert_eq!(w.found(&id).state, Draft);

    // A tag that can't be made does not undo what landed, and the error
    // says that it landed.
    let lock = w.source.join(format!(".git/refs/tags/h/{day}.3.lock"));
    fs::write(&lock, "").unwrap();
    let e = w
        .versions
        .promote(w.gate(&id).unwrap(), None, &w.ledger)
        .err()
        .unwrap();
    let e = e.to_string();
    assert!(
        e.contains("is on main") && e.contains("without a tag"),
        "{e}"
    );
    assert_eq!(
        (w.main(), w.versions.head().unwrap()),
        (later.clone(), later)
    );
    assert!(w.versions.candidates(&w.ledger).unwrap().is_empty());
    let twice = [&run[..], &[Accepted], &run[..], &[Accepted]].concat();
    assert_eq!(w.states(&id), twice);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stop_ends_a_candidate_that_is_at_the_gate() {
    let w = World::built();
    let base = w.main();
    let run = [Draft, Submitted, Building, Mechanical, Validating, Gating];
    let (id, _) = w.binds_tools();
    let passed = w.gate(&id).unwrap();
    assert_eq!(w.states(&id), run);
    // Stopped there, it is cancelled, and what passed does not land.
    w.versions.drop_candidate(&id, &w.ledger).unwrap();
    assert_eq!(w.states(&id), [&run[..], &[Cancelled]].concat());
    let e = w.versions.promote(passed, None, &w.ledger).err().unwrap();
    assert!(matches!(e, Error::Ledger(_)), "{e}");
    assert_eq!(w.main(), base);
    assert!(git(&w.source, &["tag", "-l"]).is_empty());
    assert_eq!(w.states(&id), [&run[..], &[Cancelled]].concat());

    // Submitted again while it is at the gate, it goes on from there. One
    // of the two submits lands it, and the other does nothing.
    let (id, tip) = w.binds_tools();
    let first = w.gate(&id).unwrap();
    let second = w.gate(&id).unwrap();
    assert_eq!((w.main(), w.states(&id)), (base, run.to_vec()));
    w.versions.promote(second, None, &w.ledger).unwrap();
    let landed = [&run[..], &[Accepted]].concat();
    assert_eq!((w.main(), w.states(&id)), (tip.clone(), landed.clone()));
    let e = w.versions.may_land(&first, &w.ledger).unwrap_err();
    assert!(matches!(e, Error::Ledger(_)), "{e}");
    let e = w.versions.promote(first, None, &w.ledger).err().unwrap();
    assert!(matches!(e, Error::Ledger(_)), "{e}");
    assert_eq!((w.main(), w.states(&id)), (tip, landed));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_may_not_land_any_more_is_known_before_it_is_measured() {
    let w = World::built();
    let run = [Draft, Submitted, Building, Mechanical, Validating, Gating];
    let asks = |passed: &versions::Passed| w.versions.may_land(passed, &w.ledger);

    // As it was left, it may land, and no line is written.
    let (id, _) = w.binds_tools();
    let passed = w.gate(&id).unwrap();
    asks(&passed).unwrap();
    assert_eq!(w.states(&id), run);
    // Stopped, it may not.
    w.versions.drop_candidate(&id, &w.ledger).unwrap();
    assert!(matches!(asks(&passed), Err(Error::Ledger(_))));
    assert_eq!(w.states(&id), [&run[..], &[Cancelled]].concat());

    // `main` moved: superseded, and that counts for W5, however often it
    // is asked and also if it was deferred.
    for deferred in [false, true] {
        let (id, _) = w.binds_tools();
        let mut passed = w.gate(&id).unwrap();
        let mut states = run.to_vec();
        if deferred {
            let judged = judged(&passed, Verdict::Defer);
            let e = w.versions.promote(passed, judged, &w.ledger);
            assert!(matches!(e, Err(Error::Rejected(_, Rejected::Deferred))));
            passed = w.gate(&id).unwrap();
            states.push(Deferred);
        }
        w.you_commit(2 + u32::from(deferred));
        let e = asks(&passed).unwrap_err();
        assert!(matches!(e, Error::Rejected(_, Rejected::Superseded)), "{e}");
        states.push(Superseded);
        assert_eq!((w.states(&id), w.found(&id).superseded), (states, 1));
        w.versions.drop_candidate(&id, &w.ledger).unwrap();
    }

    // It landed, and the eft that landed it was stopped before the ledger
    // had it: it is not superseded.
    let (id, tip) = w.binds_tools();
    let passed = w.gate(&id).unwrap();
    git(&w.source, &["merge", "-q", "--ff-only", &tip.0]);
    let e = asks(&passed).unwrap_err();
    assert!(matches!(e, Error::Rejected(_, Rejected::Empty)), "{e}");
    assert_eq!(w.states(&id), run);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn one_that_is_left_at_the_gate_keeps_its_turn() {
    let w = World::built();
    let (id, dir) = w.candidate();
    fs::write(dir.join("eft.toml"), manifest("\"tool-fs\"")).unwrap();
    commit(&dir);
    for calls in 2..1 + SUPERSEDED {
        w.you_commit(calls);
        assert_eq!(w.refused(&id), Rejected::Superseded);
    }
    // Another passes, and only then does `main` count as moved under the
    // first once more. The other waits, which is known before anything is
    // spent on it, and stays where it is.
    w.you_commit(1 + SUPERSEDED);
    let (other, _) = w.binds_tools();
    let passed = w.gate(&other).unwrap();
    w.versions.may_land(&passed, &w.ledger).unwrap();
    assert_eq!(w.refused(&id), Rejected::Superseded);
    let e = w.versions.may_land(&passed, &w.ledger).unwrap_err();
    let waits = Rejected::Waits(id.clone());
    assert!(matches!(e, Error::Rejected(_, why) if why == waits));
    assert_eq!(w.found(&other).state, Gating);
    git(&dir, &["rebase", "-q", "-X", "theirs", "main"]);
    // At the gate, and left there: another eft was at it, or git refused.
    // The others wait for it still, and it goes on with no new line.
    w.gate(&id).unwrap();
    let states = w.states(&id);
    assert_eq!(states.last(), Some(&Gating));
    let passed = w.gate(&id).unwrap();
    assert_eq!(w.states(&id), states);
    assert_eq!(w.found(&id).superseded, SUPERSEDED);
    assert_eq!(w.refused(&other), waits);
    w.versions.may_land(&passed, &w.ledger).unwrap();
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_candidate_that_landed_without_its_line_is_accepted_and_never_cancelled() {
    let run = [Draft, Submitted, Building, Mechanical, Validating, Gating];
    let landed = [&run[..], &[Accepted]].concat();
    // An eft that is stopped between `main` and the ledger: `main` has
    // the candidate, and the ledger has it at the gate.
    let left = || {
        let w = World::built();
        let (id, tip) = w.binds_tools();
        w.gate(&id).unwrap();
        git(&w.source, &["merge", "-q", "--ff-only", &tip.0]);
        assert_eq!((w.main(), w.states(&id)), (tip.clone(), run.to_vec()));
        (w, id, tip)
    };
    let line = |w: &World, id: &CandId, n: usize| {
        let line = w.ledger.history(id).unwrap().swap_remove(n).change;
        (line.state, line.commit.unwrap(), line.main.unwrap())
    };

    // Removed, it is not cancelled: it landed.
    let (w, id, tip) = left();
    w.versions.drop_candidate(&id, &w.ledger).unwrap();
    assert_eq!(w.states(&id), landed);
    assert_eq!(line(&w, &id, 6), (Accepted, tip.clone(), tip));

    // Submitted again, it has nothing more to land.
    let (w, id, tip) = left();
    assert!(matches!(w.refused(&id), Rejected::Empty));
    assert_eq!(w.states(&id), landed);

    // With a commit more, that is another run, and the first is no run
    // that an eft left on the way.
    let (w, id, tip) = (w, id, tip);
    let dir = w.found(&id).dir.unwrap();
    fs::write(dir.join("eft.toml"), manifest("")).unwrap();
    let more = commit(&dir);
    w.gate(&id).unwrap();
    assert_eq!(w.states(&id), [&landed[..], &run[..]].concat());
    assert_eq!(line(&w, &id, 6), (Accepted, tip.clone(), tip));
    assert_eq!(line(&w, &id, 12).1, more);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn nothing_lands_on_a_main_that_moved_since_the_gate() {
    let w = World::built();
    let (id, _) = w.binds_tools();
    let passed = w.gate(&id).unwrap();
    let yours = w.you_commit(2);
    let e = w.versions.promote(passed, None, &w.ledger).err().unwrap();
    assert!(
        matches!(&e, Error::Rejected(of, Rejected::Superseded) if of == &id),
        "{e}"
    );
    assert_eq!(w.main(), yours);
    assert_eq!(w.found(&id).superseded, 1);
    assert_eq!(w.states(&id)[5..], [Gating, Superseded]);
    assert!(git(&w.source, &["tag", "-l"]).is_empty());
    // And nothing passes on it before it is rebased. That main moved
    // under it is counted once.
    assert_eq!(w.refused(&id), Rejected::Superseded);
    assert_eq!(w.found(&id).superseded, 1);

    // One that passed does not land before the one the others wait for:
    // main moves under that one twice more.
    let dir = w.found(&id).dir.unwrap();
    let (other, _) = w.binds_tools();
    let passed = w.gate(&other).unwrap();
    let mut yours = yours;
    for calls in [3, 4] {
        yours = w.you_commit(calls);
        assert_eq!(w.refused(&id), Rejected::Superseded);
    }
    assert_eq!(w.found(&id).superseded, SUPERSEDED);
    let e = w.versions.promote(passed, None, &w.ledger).err().unwrap();
    assert!(
        matches!(&e, Error::Rejected(_, Rejected::Waits(first)) if first == &id),
        "{e}"
    );
    assert_eq!(w.main(), yours);
    // It may land later as it is: it is at the gate still.
    assert_eq!(w.found(&other).state, Gating);
    git(&dir, &["rebase", "-q", "-X", "theirs", "main"]);
    // With a file that is not committed, its directory stays when it
    // lands. Then nobody waits for it: it landed (W5).
    fs::write(dir.join("note"), "").unwrap();
    let tag = w
        .versions
        .promote(w.gate(&id).unwrap(), None, &w.ledger)
        .unwrap();
    assert_eq!(w.main(), w.versions.resolve(&tag).unwrap());
    assert!(w.found(&id).superseded == 0 && dir.join("note").exists());
    assert_eq!(w.refused(&id), Rejected::Empty);
    // The other was made for the main before that.
    assert_eq!(w.refused(&other), Rejected::Superseded);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn what_passes_can_start_a_loop() {
    let w = World::built();
    // Plugins that load, and that no loop starts with: one tool twice.
    let (id, dir) = w.candidate();
    let twice = manifest("\"tool-fs\", \"tool-fs\"");
    fs::write(dir.join("eft.toml"), twice).unwrap();
    commit(&dir);
    let refused = w.refused(&id);
    assert!(
        matches!(&refused, Rejected::Load(e) if e.contains("two tools are named")),
        "{refused:?}"
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_rollback_runs_an_earlier_commit_and_main_keeps_the_later_ones() {
    let w = World::built();
    let zero = w.main();
    let (id, one) = w.binds_tools();
    let first = w
        .versions
        .promote(w.gate(&id).unwrap(), None, &w.ledger)
        .unwrap();
    let two = w.you_commit(2);

    // Back to the tag: that commit runs, its files are in the source, and
    // main is where it was.
    assert_eq!(w.versions.rollback(&first).unwrap(), one);
    assert_eq!(w.versions.head().unwrap(), one);
    assert_eq!(w.main(), two);
    let bound = fs::read_to_string(w.source.join("eft.toml")).unwrap();
    assert_eq!(bound, manifest("\"tool-fs\""));
    assert_eq!(git(&w.source, &["status", "--porcelain"]), "");
    // Any commit that main has, by any name.
    assert_eq!(w.versions.rollback(&zero.0[..12]).unwrap(), zero);
    assert_eq!(w.versions.head().unwrap(), zero);

    // What lands while it is rolled back lands on main, and does not run.
    let (id, dir) = w.candidate();
    let unbound = manifest("").replace("model_calls = 1", "model_calls = 2");
    fs::write(dir.join("eft.toml"), unbound).unwrap();
    let three = commit(&dir);
    w.versions
        .promote(w.gate(&id).unwrap(), None, &w.ledger)
        .unwrap();
    assert_eq!(
        (w.main(), w.versions.head().unwrap()),
        (three.clone(), zero)
    );
    // Forward again, on main.
    assert_eq!(w.versions.rollback("main").unwrap(), three);
    assert_eq!(w.versions.head().unwrap(), three);
    assert_eq!(git(&w.source, &["symbolic-ref", "HEAD"]), "refs/heads/main");

    // No commit that main lacks, and no file of yours is written over.
    let (_, dir) = w.candidate();
    fs::write(dir.join("eft.toml"), manifest("")).unwrap();
    let off = commit(&dir);
    let e = w.versions.rollback(&off.0).err().unwrap().to_string();
    assert!(e.contains("is no commit that main has"), "{e}");
    assert!(w.versions.rollback("nothing").is_err());
    fs::write(w.source.join("eft.toml"), "yours").unwrap();
    assert!(w.versions.rollback(&first).is_err());
    assert_eq!(w.versions.head().unwrap(), three);
    assert_eq!(
        fs::read_to_string(w.source.join("eft.toml")).unwrap(),
        "yours"
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_bump_is_one_commit_and_a_plugin_that_no_longer_works_is_unbound() {
    let w = World::built();
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let said = |args: &[&str]| git(&w.source, args);
    // Yours: a policy, the default one as a crate of another name, and a
    // plugin for the messages that builds and is none.
    for (path, bytes) in files(&repo.join("plugins/policy-base")) {
        let to = w.source.join("plugins/my-policy").join(path);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::write(to, bytes).unwrap();
    }
    krate(&w.source, "mine", "");
    let bound = manifest("")
        .replace("\"context-basic\"", "\"mine\"")
        .replace("models =", "policies = [\"my-policy\"]\nmodels =");
    fs::write(w.source.join("eft.toml"), format!("# yours\n{bound}")).unwrap();
    let zero = commit(&w.source);

    // What an eft ships: the pin and `wit/` that the source has, and the
    // plugin for the messages as a crate, built already.
    let pin = fs::read(w.source.join("rust-toolchain.toml")).unwrap();
    let wit = files(&w.source.join("wit"));
    let context = files(&repo.join("plugins/context-basic"));
    let built = repo.join("plugins/target/components/context_basic.wasm");
    let built = fs::read(built).unwrap();
    let (wit_lent, context_lent) = (lent(&wit), lent(&context));
    let plugins = [("context-basic", &context_lent[..])];
    let first = Upstream {
        by: "eft 9",
        toolchain: &pin,
        wit: &wit_lent,
        plugins: &plugins,
        messages: "context-basic",
    };
    let shipped = [Shipped {
        toolchain: &pin,
        wit: &wit_lent,
        krate: &context_lent,
        component: &built,
    }];
    let bump = |up: &Upstream, shipped: &[Shipped]| w.versions.bump(up, &w.host, &w.kept, shipped);

    // One commit on main. The plugin for the messages that is none is
    // bound no more, and eft's own has its slot. The policy still works.
    let bumped = bump(&first, &shipped).unwrap().unwrap();
    let [(name, why)] = &bumped.unbound[..] else {
        panic!("{:?}", bumped.unbound);
    };
    assert!(name == "mine" && why.contains("plugin `mine`"), "{why}");
    let one = bumped.commit;
    assert_eq!(
        (w.main(), w.versions.head().unwrap()),
        (one.clone(), one.clone())
    );
    assert_eq!(said(&["rev-parse", &format!("{}^", one.0)]), zero.0);
    let message = said(&["log", "-1", "--format=%B"]);
    assert!(
        message.starts_with("Take what eft 9 ships\n\nUnbound `mine`: "),
        "{message}"
    );
    // Your eft.toml is yours but for that: its comment is still there.
    let text = fs::read_to_string(w.source.join("eft.toml")).unwrap();
    assert!(
        text.starts_with("# yours\n[plugins]\nmessages = \"context-basic\"\n"),
        "{text}"
    );
    assert!(text.contains("policies = [\"my-policy\"]\n"), "{text}");
    // The crate has the place of the file that was built from it.
    assert!(w.source.join("plugins/context-basic/Cargo.toml").is_file());
    assert!(!w.source.join("plugins/context-basic.wasm").exists());
    assert_eq!(said(&["status", "--porcelain"]), "");
    let loaded = |commit: &Commit, shipped: &[Shipped]| {
        let plugins = w.versions.plugins(commit, &w.host, &w.kept, shipped);
        plugins.unwrap().policies.len()
    };
    assert_eq!(loaded(&one, &shipped), 1);
    // The source has it all now: there is nothing to take.
    assert!(bump(&first, &shipped).unwrap().is_none());
    assert_eq!(w.main(), one);

    // The next eft has another interface for a policy. Yours no longer
    // builds with it, and is bound no more.
    let mut next = wit.clone();
    for (path, bytes) in &mut next {
        if path == "agent.wit" {
            let text = String::from_utf8(bytes.clone()).unwrap();
            let other = text.replace("world policy {", "world policy-next {");
            assert_ne!(other, text);
            *bytes = other.into_bytes();
        }
    }
    let next_lent = lent(&next);
    let second = Upstream {
        by: "eft 10",
        wit: &next_lent,
        ..first
    };
    let shipped_next = [Shipped {
        toolchain: &pin,
        wit: &next_lent,
        krate: &context_lent,
        component: &built,
    }];
    let bumped = bump(&second, &shipped_next).unwrap().unwrap();
    let [(name, why)] = &bumped.unbound[..] else {
        panic!("{:?}", bumped.unbound);
    };
    // Why is the line of the build that says what failed.
    assert!(name == "my-policy" && why.starts_with("error"), "{why}");
    let two = bumped.commit;
    assert_eq!(w.main(), two);
    assert_eq!(said(&["rev-parse", &format!("{}^", two.0)]), one.0);
    let text = fs::read_to_string(w.source.join("eft.toml")).unwrap();
    assert!(
        text.starts_with("# yours\n") && text.contains("policies = []\n"),
        "{text}"
    );
    assert_eq!(loaded(&two, &shipped_next), 0);
    // The commit before is what it was, and still loads with the policy.
    assert_eq!(loaded(&one, &shipped), 1);

    // A plugin of eft's own that does not load is not unbound: that eft
    // is not taken, and nothing moves.
    krate(&w.cands, "tool-none", "");
    let none = files(&w.cands.join("plugins/tool-none"));
    let none_lent = lent(&none);
    let with = [plugins[0], ("tool-none", &none_lent[..])];
    let broken = Upstream {
        by: "eft 11",
        plugins: &with,
        ..first
    };
    fs::write(
        w.source.join("eft.toml"),
        text.replace("tools = []", "tools = [\"tool-none\"]"),
    )
    .unwrap();
    let bound = commit(&w.source);
    let e = bump(&broken, &shipped).err().unwrap();
    assert!(
        matches!(&e, Error::Plugin(name, _) if name == "tool-none"),
        "{e}"
    );
    assert_eq!(w.main(), bound);
    assert!(!w.source.join("plugins/tool-none").exists());

    // A build that fails, but not because the compiler refused the
    // crate, may be this machine's. Nothing is unbound on it, and nothing
    // moves.
    krate(&w.source, "odd", "");
    let odd = w.source.join("plugins/odd/Cargo.toml");
    let module = "[lib]\ncrate-type = [\"cdylib\"]\n\n";
    let library = fs::read_to_string(&odd).unwrap().replace(module, "");
    fs::write(&odd, library).unwrap();
    fs::write(
        w.source.join("eft.toml"),
        text.replace("tools = []", "tools = [\"odd\"]"),
    )
    .unwrap();
    let bound = commit(&w.source);
    let e = bump(&first, &shipped).err().unwrap();
    let not_built = |why: &str| why.contains("does not build one .wasm file");
    assert!(
        matches!(&e, Error::Build(name, why) if name == "odd" && not_built(why)),
        "{e}"
    );
    assert_eq!(w.main(), bound);

    // The model's adapter is yours to choose. An eft that it does not
    // work with moves nothing, and says so.
    krate(&w.source, "adapter", "");
    let yours = text
        .replace("models = [\"model-http\"]", "models = [\"adapter\"]")
        .replace("adapter = \"model-http\"", "adapter = \"adapter\"");
    assert_ne!(yours, text);
    fs::write(w.source.join("eft.toml"), yours).unwrap();
    let three = commit(&w.source);
    let e = bump(&first, &shipped).err().unwrap().to_string();
    assert!(
        e.contains("the model's adapter `adapter` does not work"),
        "{e}"
    );
    assert_eq!(w.main(), three);
    assert_eq!(said(&["status", "--porcelain"]), "");
}

/// What the gate of training says of what passed.
fn judged(passed: &versions::Passed, verdict: Verdict) -> Option<Judged> {
    Some(Judged {
        verdict,
        commit: passed.commit().clone(),
        main: passed.main().clone(),
    })
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn only_an_accept_of_the_gate_of_training_lands_where_there_is_a_recipe() {
    let w = World::built();
    fs::write(w.source.join("train.toml"), "").unwrap();
    let base = commit(&w.source);
    let run = [Draft, Submitted, Building, Mechanical, Validating, Gating];
    let (id, tip) = w.binds_tools();
    let promote = |verdict: Option<Verdict>| {
        let passed = w.gate(&id).unwrap();
        assert_eq!(passed.main(), &w.main());
        let judged = verdict.and_then(|verdict| judged(&passed, verdict));
        w.versions.promote(passed, judged, &w.ledger)
    };
    let why = |verdict| match promote(Some(verdict)) {
        Err(Error::Rejected(of, why)) if of == id => why,
        other => panic!("{other:?}"),
    };

    // With no verdict nothing lands.
    let e = promote(None).err().unwrap().to_string();
    assert!(e.contains("was not at the gate of training"), "{e}");
    // Nor with one of another commit, or on another `main`.
    let other = Commit("0".repeat(40));
    for (commit, main) in [(&other, &base), (&tip, &other)] {
        let passed = w.gate(&id).unwrap();
        let judged = Judged {
            verdict: Verdict::Accept,
            commit: commit.clone(),
            main: main.clone(),
        };
        let e = w.versions.promote(passed, Some(judged), &w.ledger);
        let e = e.unwrap_err().to_string();
        assert!(e.contains("judged another commit"), "{e}");
    }
    assert_eq!((w.main(), w.states(&id)), (base.clone(), run.to_vec()));

    // One bit: no reason, neither in the error nor in the ledger. It goes
    // on from the gate, where it was left.
    assert_eq!(why(Verdict::Reject), Rejected::Gate);
    assert_eq!(Rejected::Gate.to_string(), "rejected");
    let mut states = [&run[..], &[Rejected]].concat();
    assert_eq!(w.states(&id), states);
    let end = w.ledger.history(&id).unwrap().pop().unwrap().change;
    assert_eq!(end.reason, None);
    assert_eq!(w.found(&id).rejected, None);

    // Deferred, it waits as it is: once more takes no step.
    assert_eq!(why(Verdict::Defer), Rejected::Deferred);
    states.extend([&run[..], &[Deferred]].concat());
    assert_eq!(w.states(&id), states);
    assert_eq!(why(Verdict::Defer), Rejected::Deferred);
    assert_eq!(w.states(&id), states);
    // The next window rejects it, and that is a run that ended.
    assert_eq!(why(Verdict::Reject), Rejected::Gate);
    states.extend([Gating, Rejected]);
    assert_eq!(w.states(&id), states);
    assert_eq!(w.main(), base);

    // Deferred, and `main` moves: superseded, in the same run, and the
    // count of W5 goes on. Rebased, it is built and checked again.
    assert_eq!(why(Verdict::Defer), Rejected::Deferred);
    w.you_commit(7);
    assert_eq!(w.refused(&id), Rejected::Superseded);
    states.extend([&run[..], &[Deferred, Superseded]].concat());
    assert_eq!(
        (w.states(&id), w.found(&id).superseded),
        (states.clone(), 1)
    );
    git(&w.found(&id).dir.unwrap(), &["rebase", "-q", "main"]);
    assert_eq!(why(Verdict::Defer), Rejected::Deferred);
    states.extend([Building, Mechanical, Validating, Gating, Deferred]);
    assert_eq!(w.states(&id), states);

    // Changed while it was deferred, it is decided again from the start.
    let dir = w.found(&id).dir.unwrap();
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "more"]);
    let more = w.found(&id).commit;
    assert_ne!(more, tip);
    assert_eq!(why(Verdict::Defer), Rejected::Deferred);
    states.extend([&[Cancelled], &run[..], &[Deferred]].concat());
    assert_eq!(w.states(&id), states);

    // Accepted from where it waited.
    promote(Some(Verdict::Accept)).unwrap();
    states.extend([Gating, Accepted]);
    assert_eq!((w.main(), w.states(&id)), (more, states));
}

/// [`BARE`] with its policies and `more` after them.
fn binds(policies: &str, more: &str) -> String {
    let all = format!("policies = [{policies}]\n{more}");
    BARE.replace("policies = [\"p\"]\n", &all)
}

#[test]
fn a_crate_is_bound_only_in_a_slot_of_its_kind_and_tier() {
    let w = World::bare();
    // What `plugin.toml` says of `mine`, which is bound as a policy or as
    // a tool, and what is wrong with it.
    let (policy, tool) = (
        binds("\"p\", \"mine\"", ""),
        binds("\"p\"", "tools = [\"mine\"]\n"),
    );
    let refusals = [
        // Another kind.
        (
            &policy,
            "kind = \"tool\"\ntier = \"free\"",
            "`policies` binds it, which takes a plugin of the kind policy, and its plugin.toml says tool",
        ),
        (
            &tool,
            "kind = \"policy\"\ntier = \"free\"",
            "takes a plugin of the kind tool, and its plugin.toml says policy",
        ),
        // Another tier.
        (
            &policy,
            "kind = \"policy\"\ntier = \"gated\"",
            "takes a plugin of the tier kernel or free, and its plugin.toml says gated",
        ),
        (
            &tool,
            "kind = \"tool\"\ntier = \"kernel\"",
            "takes a plugin of the tier free, and its plugin.toml says kernel",
        ),
        // A file that says neither, or what eft does not read.
        (&tool, "kind = \"tool\"", "missing field `tier`"),
        (&tool, "tier = \"free\"", "missing field `kind`"),
        (
            &tool,
            "kind = \"driver\"\ntier = \"free\"",
            "unknown variant `driver`",
        ),
        (
            &tool,
            "kind = \"tool\"\ntier = \"free\"\nfills = []",
            "unknown field `fills`",
        ),
        // A learned plugin names its conversations and says why.
        (
            &tool,
            "kind = \"tool\"\ntier = \"free\"\nlearned_from = [\"conv_1\"]",
            "no signal",
        ),
        (
            &tool,
            "kind = \"tool\"\ntier = \"free\"\nsignal = \"x\"",
            "no learned_from",
        ),
        (
            &tool,
            "kind = \"tool\"\ntier = \"free\"\nlearned_from = [\" \"]\nsignal = \"x\"",
            "with no id",
        ),
        (
            &tool,
            "kind = \"tool\"\ntier = \"free\"\nlearned_from = [\"conv_1\"]\nsignal = \" \"",
            "signal says nothing",
        ),
    ];
    for (manifest, says, what) in refusals {
        let (id, dir) = w.candidate();
        krate(&dir, "mine", "");
        fs::write(dir.join("eft.toml"), manifest).unwrap();
        fs::write(dir.join("plugins/mine/plugin.toml"), says).unwrap();
        commit(&dir);
        let why = w.refused(&id);
        assert!(matches!(&why, Rejected::PluginFile(name, _) if name == "mine"));
        assert!(why.to_string().contains(what), "{why}");
        // It is refused before any build, and the ledger says why.
        assert_eq!(w.states(&id), [Draft, Submitted, Building, Rejected]);
        assert_eq!(w.found(&id).rejected, Some(why.to_string()));
        w.versions.drop_candidate(&id, &w.ledger).unwrap();
    }
    assert!(kept(&w.kept).is_empty());
}

#[test]
fn a_crate_with_no_plugin_toml_stays_and_is_not_changed_without_one() {
    let w = World::bare();
    // A source from before there was the file: a tool of yours that main
    // binds, one that it does not, and the crate `bare` of eft's own.
    krate(&w.source, "bound", "");
    krate(&w.source, "spare", "");
    let yours = binds("\"p\"", "tools = [\"bound\"]\n");
    fs::write(w.source.join("eft.toml"), &yours).unwrap();
    commit(&w.source);
    let gate = |tools: &str, change: &dyn Fn(&Path)| {
        let (id, dir) = w.candidate();
        let manifest = binds("\"p\"", &format!("tools = [{tools}]\n"));
        fs::write(dir.join("eft.toml"), manifest).unwrap();
        change(&dir);
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "change"]);
        let why = w.refused(&id);
        w.versions.drop_candidate(&id, &w.ledger).unwrap();
        why
    };
    let lacks = |why: &Rejected, name: &str| matches!(why, Rejected::PluginFile(of, why) if of == name && why.contains("no plugin.toml"));
    // What a candidate leaves alone holds nothing up: it gets as far as
    // loading, where `bare` fails.
    let loads = |why: &Rejected| matches!(why, Rejected::Load(_));
    let why = gate("\"bound\"", &|_| {});
    assert!(loads(&why), "{why}");
    // What it changes, or binds anew, needs one.
    let why = gate("\"bound\"", &|dir| krate(dir, "bound", " "));
    assert!(lacks(&why, "bound"), "{why}");
    let why = gate("\"bound\", \"spare\"", &|_| {});
    assert!(lacks(&why, "spare"), "{why}");
    let why = gate("\"bound\", \"spare\"", &|dir| {
        says(dir, "spare", "tool", "free", "")
    });
    assert!(loads(&why), "{why}");
    // A policy that says no tier is the kernel's, as a built file is one.
    fs::write(w.source.join("plugins/old.wasm"), "").unwrap();
    commit(&w.source);
    let why = gate("\"bound\"", &|dir| {
        let more = yours.replace("[\"p\"]", "[\"p\", \"old\"]");
        fs::write(dir.join("eft.toml"), more).unwrap();
    });
    let what = "the policy `old` of the kernel tier";
    assert_eq!(why, Rejected::Frozen(what.into()));
    // It may take one out.
    let why = gate("", &|_| {});
    assert!(loads(&why), "{why}");
    // A candidate can't write the file of a crate that eft ships.
    let why = gate("\"bound\", \"bare\"", &|_| {});
    assert!(loads(&why), "{why}");
}

#[test]
fn a_candidate_changes_nothing_that_is_frozen() {
    let w = World::bare();
    krate(&w.source, "mine", "");
    says(&w.source, "mine", "tool", "free", "");
    // A policy that no slot binds: one that says it is the kernel's.
    krate(&w.source, "strict", "");
    says(&w.source, "strict", "policy", "kernel", "");
    let bound = binds("\"p\"", "tools = [\"mine\"]\n");
    fs::write(w.source.join("eft.toml"), &bound).unwrap();
    commit(&w.source);

    let param = |text: &str| vec![Param::parse(text).unwrap()];
    let gate = |lists: Lists<'_>, change: &dyn Fn(&Path)| {
        let (id, dir) = w.candidate();
        change(&dir);
        commit(&dir);
        let Err(Error::Rejected(_, why)) = w.gate_with(&id, lists) else {
            panic!("it passed");
        };
        if matches!(why, Rejected::Frozen(_)) {
            assert_eq!(w.states(&id), [Draft, Submitted, Building, Rejected]);
        }
        w.versions.drop_candidate(&id, &w.ledger).unwrap();
        why
    };
    let lists = |trainable, frozen| Lists { trainable, frozen };
    let free = Lists::default();
    let changes = |dir: &Path| krate(dir, "mine", " ");
    let removes = |dir: &Path| {
        fs::remove_dir_all(dir.join("plugins/mine")).unwrap();
        fs::write(dir.join("eft.toml"), BARE).unwrap();
    };
    let unbinds = |dir: &Path| fs::write(dir.join("eft.toml"), BARE).unwrap();
    let (mine, tools, policies) = (param("tool.mine"), param("tool.*"), param("policy.*"));
    let ways: [&dyn Fn(&Path); 3] = [&changes, &removes, &unbinds];
    for change in ways {
        // The recipe freezes it, by its name or its kind.
        for frozen in [&mine, &tools] {
            let why = gate(lists(Some(&tools), frozen), change);
            let what = "the tool `mine`, frozen by train.toml";
            assert_eq!(why, Rejected::Frozen(what.into()));
        }
        // Or it trains only others.
        let why = gate(lists(Some(&policies), &[]), change);
        let what = "the tool `mine`, not trainable by train.toml";
        assert_eq!(why, Rejected::Frozen(what.into()));
        // Not frozen, it gets as far as loading.
        for lists in [free, lists(Some(&tools), &policies)] {
            let why = gate(lists, change);
            assert!(matches!(why, Rejected::Load(_)), "{why}");
        }
    }

    // The kernel tier is no candidate's, whatever the recipe trains (T1),
    // and a candidate that says otherwise of it frees nothing.
    let trains = lists(Some(&policies), &[]);
    let kernel = Rejected::Frozen("the policy `strict` of the kernel tier".into());
    let strict = binds("\"p\", \"strict\"", "tools = [\"mine\"]\n");
    let binds_it = |dir: &Path| fs::write(dir.join("eft.toml"), &strict).unwrap();
    assert_eq!(gate(trains, &binds_it), kernel);
    let frees = |dir: &Path| {
        binds_it(dir);
        says(dir, "strict", "policy", "free", "");
    };
    assert_eq!(gate(trains, &frees), kernel);
    let new = |dir: &Path| {
        krate(dir, "new", "");
        says(dir, "new", "policy", "kernel", "");
        fs::write(dir.join("eft.toml"), strict.replace("strict", "new")).unwrap();
    };
    let what = "the policy `new` of the kernel tier";
    assert_eq!(gate(trains, &new), Rejected::Frozen(what.into()));
    // What the gate keeps for you stays so, whatever the recipe trains.
    let adapters = param("model-adapter.*");
    let adapter = |dir: &Path| krate(dir, "m", "");
    let what = "the model's adapter `m`";
    let why = gate(lists(Some(&adapters), &[]), &adapter);
    assert_eq!(why, Rejected::Frozen(what.into()));
    let why = gate(trains, &|dir| krate(dir, "p", ""));
    assert_eq!(why, Rejected::Frozen("the policy `p`".into()));
}

impl World {
    /// What the gate says of a new candidate that `change` changed, with
    /// these lists. A candidate here never loads, as `bare` fills no slot:
    /// `None` is one that got that far.
    fn tries(&self, params: Lists<'_>, change: impl Fn(&Path)) -> Option<Rejected> {
        let (id, dir) = self.candidate();
        change(&dir);
        commit(&dir);
        let Err(Error::Rejected(_, why)) = self.gate_with(&id, params) else {
            panic!("it passed, or the gate failed");
        };
        self.versions.drop_candidate(&id, &self.ledger).unwrap();
        (!matches!(why, Rejected::Load(_))).then_some(why)
    }
}

fn param(text: &str) -> Param {
    Param::parse(text).unwrap()
}

fn frozen_by(frozen: &[Param]) -> Lists<'_> {
    Lists {
        trainable: None,
        frozen,
    }
}

#[test]
fn the_frozen_plugins_of_a_slot_stay_in_their_order() {
    let w = World::bare();
    for (name, kind, tier) in [
        ("a", "tool", "free"),
        ("b", "tool", "free"),
        ("new", "tool", "free"),
        ("k1", "policy", "kernel"),
        ("k2", "policy", "kernel"),
        ("more", "policy", "free"),
    ] {
        krate(&w.source, name, "");
        says(&w.source, name, kind, tier, "");
    }
    let tools = |list: &str| binds("\"k1\", \"k2\"", &format!("tools = [{list}]\n"));
    fs::write(w.source.join("eft.toml"), tools("\"a\", \"b\"")).unwrap();
    commit(&w.source);
    let writes = |text: String| move |dir: &Path| fs::write(dir.join("eft.toml"), &text).unwrap();

    let held = [param("tool.a"), param("tool.b")];
    let lists = frozen_by(&held);
    let order = "the order of `tools`: it moves the tool `a`, frozen by train.toml";
    let twice = "the tool `a`, frozen by train.toml";
    for (list, what) in [
        ("\"b\", \"a\"", order),
        ("\"b\", \"new\", \"a\"", order),
        ("\"a\", \"b\", \"a\"", twice),
        ("\"b\"", twice),
    ] {
        let why = w.tries(lists, writes(tools(list)));
        assert_eq!(why, Some(Rejected::Frozen(what.into())), "{list}");
    }
    // One that is not frozen comes in anywhere between them, and without
    // lists all may move.
    for list in [
        "\"a\", \"b\", \"new\"",
        "\"a\", \"new\", \"b\"",
        "\"new\", \"a\", \"b\"",
    ] {
        assert_eq!(w.tries(lists, writes(tools(list))), None, "{list}");
    }
    let swapped = w.tries(Lists::default(), writes(tools("\"b\", \"a\"")));
    assert_eq!(swapped, None);
    // With one of the two frozen, the other may move around it.
    let one = [param("tool.a")];
    let moved = w.tries(frozen_by(&one), writes(tools("\"b\", \"a\"")));
    assert_eq!(moved, None);

    // A policy comes next to those of the kernel tier, which stay.
    let policies = |list: &str| writes(binds(list, "tools = [\"a\", \"b\"]\n"));
    for list in [
        "\"k1\", \"k2\", \"more\"",
        "\"more\", \"k1\", \"k2\"",
        "\"k1\", \"more\", \"k2\"",
    ] {
        assert_eq!(w.tries(Lists::default(), policies(list)), None, "{list}");
    }
    let what = "the order of `policies`: it moves the policy `k1` of the kernel tier";
    let why = w.tries(Lists::default(), policies("\"k2\", \"k1\""));
    assert_eq!(why, Some(Rejected::Frozen(what.into())));
}

#[test]
fn a_crate_whose_kind_main_does_not_say_is_frozen_if_it_may_be() {
    let w = World::bare();
    krate(&w.source, "strict", "");
    commit(&w.source);
    let as_policy = |name: &'static str| {
        move |dir: &Path| {
            krate(dir, name, " ");
            says(dir, name, "policy", "free", "");
            let bound = binds(&format!("\"p\", \"{name}\""), "");
            fs::write(dir.join("eft.toml"), bound).unwrap();
        }
    };
    let as_tool = |dir: &Path| {
        says(dir, "strict", "tool", "free", "");
        let bound = binds("\"p\"", "tools = [\"strict\"]\n");
        fs::write(dir.join("eft.toml"), bound).unwrap();
    };
    let removes = |dir: &Path| fs::remove_dir_all(dir.join("plugins/strict")).unwrap();

    // It may be a policy of yours, of the kernel tier. A new one is not.
    let what = "the policy `strict` of the kernel tier";
    let why = w.tries(Lists::default(), as_policy("strict"));
    assert_eq!(why, Some(Rejected::Frozen(what.into())));
    assert_eq!(w.tries(Lists::default(), as_policy("new")), None);
    // Without lists it may go, or be a tool.
    assert_eq!(w.tries(Lists::default(), removes), None);
    assert_eq!(w.tries(Lists::default(), as_tool), None);
    // The lists name it by its name, whatever kind they say.
    let what = "the plugin `strict`, which says no kind on main, frozen by train.toml";
    for name in ["policy.strict", "tool.strict"] {
        let held = [param(name)];
        let why = w.tries(frozen_by(&held), removes);
        assert_eq!(why, Some(Rejected::Frozen(what.into())), "{name}");
    }
    // They hold no new crate that they do not name.
    let held = [param("tool.*")];
    assert_eq!(w.tries(frozen_by(&held), as_policy("new")), None);
}

#[test]
fn a_plugin_toml_of_main_that_is_not_right_is_mains_to_fix() {
    let w = World::bare();
    krate(&w.source, "typo", "");
    let bound = binds("\"p\"", "tools = [\"typo\"]\n");
    fs::write(w.source.join("eft.toml"), &bound).unwrap();
    let file = "plugins/typo/plugin.toml";
    let good = "kind = \"tool\"\ntier = \"free\"\n";
    for (text, what) in [
        (
            "kind = \"tool\"\ntier = \"gated\"\n",
            "of the tier free, and its plugin.toml says gated",
        ),
        (
            "kind = \"projection\"\ntier = \"gated\"\n",
            "of the kind tool, and its plugin.toml says projection",
        ),
        (
            "kind = \"tool\"\ntier = \"free\"\nfills = []\n",
            "unknown field `fills`",
        ),
    ] {
        fs::write(w.source.join(file), text).unwrap();
        commit(&w.source);
        // One that has nothing to do with it, and one that would fix it.
        let other = |dir: &Path| krate(dir, "new", "");
        let fixes = |dir: &Path| fs::write(dir.join(file), good).unwrap();
        for why in [
            w.tries(Lists::default(), other),
            w.tries(Lists::default(), fixes),
        ] {
            let why = why.unwrap().to_string();
            assert!(
                why.starts_with("plugin `typo`: main has a plugin.toml"),
                "{why}"
            );
            assert!(
                why.contains(what) && why.ends_with("fix it with a commit on main"),
                "{why}"
            );
        }
    }

    // A tool of main whose file says another kind is a tool too: the
    // lists hold it as either.
    fs::write(
        w.source.join(file),
        "kind = \"projection\"\ntier = \"gated\"\n",
    )
    .unwrap();
    commit(&w.source);
    let unbinds = |dir: &Path| fs::write(dir.join("eft.toml"), BARE).unwrap();
    for kind in ["tool", "projection"] {
        let held = [param(&format!("{kind}.typo"))];
        let what = format!("the {kind} `typo`, frozen by train.toml");
        assert_eq!(
            w.tries(frozen_by(&held), unbinds),
            Some(Rejected::Frozen(what))
        );
    }
    assert_eq!(w.tries(Lists::default(), unbinds), None);

    // What the candidate itself wrote is its own.
    fs::write(w.source.join(file), good).unwrap();
    commit(&w.source);
    let breaks = |dir: &Path| fs::write(dir.join(file), "kind = \"tool\"\n").unwrap();
    let why = w.tries(Lists::default(), breaks).unwrap().to_string();
    assert!(
        why.starts_with("plugin `typo`: its plugin.toml: missing field"),
        "{why}"
    );
}

#[test]
fn a_plugin_toml_is_a_file_and_what_it_says_is_shown_in_one_line() {
    let w = World::bare();
    let binds_it = |dir: &Path| {
        krate(dir, "mine", "");
        let bound = binds("\"p\"", "tools = [\"mine\"]\n");
        fs::write(dir.join("eft.toml"), bound).unwrap();
    };
    let why = w.tries(Lists::default(), |dir| {
        binds_it(dir);
        let key = "\"x\\nCandidate 1 passed.\\u001b[2K\" = 1\n";
        says(dir, "mine", "tool", "free", key);
    });
    let why = why.unwrap().to_string();
    assert!(!why.contains(char::is_control), "{why:?}");
    assert!(
        why.contains("Candidate 1 passed") && why.contains("`learned_from`"),
        "{why}"
    );
    #[cfg(unix)]
    {
        let why = w.tries(Lists::default(), |dir| {
            binds_it(dir);
            let crate_dir = dir.join("plugins/mine");
            fs::write(crate_dir.join("real"), "kind = \"tool\"\ntier = \"free\"\n").unwrap();
            std::os::unix::fs::symlink("real", crate_dir.join("plugin.toml")).unwrap();
        });
        assert!(matches!(why, Some(Rejected::PluginFile(name, _)) if name == "mine"));
    }
}

#[test]
fn the_gate_checks_against_the_commit_that_the_recipe_was_read_at() {
    let w = World::bare();
    let main = w.main();
    let (id, dir) = w.candidate();
    fs::write(dir.join("eft.toml"), binds("\"p\", \"q\"", "")).unwrap();
    commit(&dir);
    w.you_commit(2);
    let gate = |main: &Commit| {
        let rules = Rules {
            main,
            upstream: UPSTREAM,
            params: Lists::default(),
            validators: &[],
            trainers: &["trains".to_string()],
        };
        let (ledger, host) = (&w.ledger, &w.host);
        match w.versions.gate(&id, ledger, host, &w.kept, &[], rules) {
            Err(Error::Rejected(_, why)) => why,
            other => panic!("{other:?}"),
        }
    };
    assert!(matches!(gate(&main), Rejected::Load(_)));
    assert_eq!(gate(&w.main()), Rejected::Superseded);
}

#[test]
fn the_names_of_the_recipe_that_no_plugin_has_are_told() {
    let w = World::bare();
    for (name, file) in [("mine", true), ("spare", false)] {
        krate(&w.source, name, "");
        if file {
            says(&w.source, name, "tool", "free", "");
        }
    }
    commit(&w.source);
    let names = [
        "tool.mine",
        "policy.mine",
        "policy.later",
        "tool.*",
        "tool.spare",
        "messages.bare",
    ];
    let names = names.map(param);
    let none = |lists| w.versions.unmatched(&w.main(), lists).unwrap();
    assert_eq!(none(frozen_by(&names)), ["policy.mine", "policy.later"]);
    let trainable = Lists {
        trainable: Some(&names),
        frozen: &[],
    };
    assert_eq!(none(trainable), ["policy.mine", "policy.later"]);

    // The text of the recipe: none, or one that is no text.
    assert_eq!(w.versions.recipe_text(&w.main()).unwrap(), None);
    fs::write(w.source.join("train.toml"), b"\xff").unwrap();
    let e = w.versions.recipe_text(&commit(&w.source)).unwrap_err();
    assert!(
        matches!(&e, Error::Source(why) if why.starts_with("train.toml: ")),
        "{e}"
    );
}

/// A validator that runs `run`, which leaves a verdict: the one at 32 is a
/// pass, and the one at 48 refuses with "no keys here", in two lines.
fn validator(run: &str) -> Vec<u8> {
    let mut resolve = wit_parser::Resolve::default();
    let wit = concat!(env!("CARGO_MANIFEST_DIR"), "/../../wit");
    let (pkg, _) = resolve.push_dir(wit).unwrap();
    let world = resolve.select_world(&[pkg], Some("validator")).unwrap();
    let module = format!(
        r#"(module (memory (export "memory") 1)
        (global $bump (mut i32) (i32.const 4096))
        (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
          (local $p i32)
          (local.set $p (global.get $bump))
          (global.set $bump (i32.add (global.get $bump) (local.get 3)))
          (local.get $p))
        (data (i32.const 48) "\01\00\00\00\40\00\00\00\0c\00\00\00")
        (data (i32.const 64) "no keys\0ahere")
        (func (export "harness:api/check@0.1.0#check")
          (param i32 i32 i32 i32) (result i32) {run}))"#
    );
    let mut module = wat::parse_str(module).unwrap();
    let utf8 = wit_component::StringEncoding::UTF8;
    wit_component::embed_component_metadata(&mut module, &resolve, world, utf8, false).unwrap();
    versions::component(&module).unwrap()
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_validator_of_yours_refuses_a_candidate_and_so_does_one_that_does_not_answer() {
    let w = World::built();
    fs::create_dir_all(w.source.join("validators")).unwrap();
    for (name, run) in [
        ("yes", "(i32.const 32)"),
        ("no", "(i32.const 48)"),
        ("never", "(loop $l (br $l)) unreachable"),
    ] {
        let file = w.source.join(format!("validators/{name}.wasm"));
        fs::write(file, validator(run)).unwrap();
    }
    commit(&w.source);
    let run = [Draft, Submitted, Building, Mechanical, Validating];
    let by = |id: &CandId, names: &[&str]| w.gate_by(id, Lists::default(), names);
    // Refused, it says why in full, and so do the ledger and the list: it
    // read nothing that the search may not see (V6).
    for (names, why) in [
        (&["yes", "no"][..], "validator `no`: no keys\\nhere"),
        (&["never", "yes"], "validator `never`: it did not answer"),
    ] {
        let (id, _) = w.binds_tools();
        let e = by(&id, names).unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
        assert_eq!(w.states(&id), [&run[..], &[Rejected]].concat());
        assert!(w.found(&id).rejected.unwrap().starts_with(why));
    }
    // Passed by all, it is at the gate of training.
    let (id, _) = w.binds_tools();
    by(&id, &["yes"]).unwrap();
    assert_eq!(w.states(&id), [&run[..], &[Gating]].concat());

    // One that `main` does not have is `main`'s to fix: no step is taken.
    let (id, dir) = w.candidate();
    let e = by(&id, &["gone"]).unwrap_err();
    assert!(matches!(e, Error::Source(_)), "{e}");
    assert_eq!(w.states(&id), [Draft]);
    // No candidate changes one (C4).
    fs::remove_file(dir.join("validators/no.wasm")).unwrap();
    commit(&dir);
    assert_eq!(w.refused(&id), Rejected::Path("validators/no.wasm".into()));
}

impl World {
    /// [`World::built`], with another model's adapter that is not bound.
    fn two_models() -> World {
        let w = World::built();
        let plugins = w.source.join("plugins");
        fs::copy(plugins.join("model-http.wasm"), plugins.join("other.wasm")).unwrap();
        commit(&w.source);
        w
    }

    /// A candidate that binds it, which changes a gated slot, and that
    /// came as far as your review.
    fn asks(&self) -> (CandId, PathBuf, Commit) {
        let (id, dir) = self.candidate();
        let now = fs::read_to_string(dir.join("eft.toml")).unwrap();
        let two = now.replace("[\"model-http\"]", "[\"model-http\", \"other\"]");
        assert_ne!(two, now);
        fs::write(dir.join("eft.toml"), two).unwrap();
        let tip = commit(&dir);
        self.to_review(&id);
        (id, dir, tip)
    }

    /// Brings a candidate to your review.
    fn to_review(&self, id: &CandId) {
        let main = self.main();
        let passed = self.gate(id).unwrap();
        let e = self.versions.promote(passed, None, &self.ledger);
        assert!(matches!(e, Err(Error::Rejected(_, Rejected::Review))));
        assert_eq!((self.main(), self.found(id).state), (main, Asking));
    }

    /// Writes that the candidate, which is at the gate of training, asks
    /// for your review, until `deadline`.
    fn asks_until(&self, id: &CandId, tip: &Commit, deadline: Timestamp) {
        self.writes(id, tip, &[Asking], deadline);
    }

    /// Writes that the candidate came to these states.
    fn writes(&self, id: &CandId, tip: &Commit, states: &[CandState], deadline: Timestamp) {
        let store = JsonlStore::ledger(self._tmp.path().join("store"));
        let stream = ConversationId(LEDGER.into());
        let fence = store.acquire(&stream).unwrap();
        for state in states {
            let change = CandStateChange {
                state: *state,
                commit: Some(tip.clone()),
                main: Some(self.main()),
                reason: None,
                deadline: (*state == Asking).then_some(deadline),
            };
            let draft = EventDraft {
                ts: Timestamp::from_ms(0),
                call: None,
                cand: Some(id.clone()),
                by: By::Kernel,
                body: Body::CandidateState(change),
            };
            store.append(&stream, draft, fence).unwrap();
        }
        store.release(&stream, fence).unwrap();
    }
}

/// The time now, and `ms` more.
fn in_ms(ms: u64) -> Timestamp {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    Timestamp::from_ms(now.unwrap().as_millis() as u64 + ms)
}

const TO_REVIEW: [CandState; 7] = [
    Draft, Submitted, Building, Mechanical, Validating, Gating, Asking,
];

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_change_to_a_gated_plugin_lands_only_with_your_yes() {
    let w = World::two_models();
    let (id, _, tip) = w.asks();
    assert_eq!(w.states(&id), TO_REVIEW);
    let asked = w.ledger.history(&id).unwrap().pop().unwrap();
    let week = 7 * 24 * 60 * 60 * 1000;
    let deadline = asked.change.deadline.unwrap().as_ms();
    assert_eq!(deadline, asked.at.as_ms() + week);
    // Submitted again it waits as it does, and no line is written.
    assert_eq!(w.refused(&id), Rejected::Review);
    assert_eq!(w.states(&id), TO_REVIEW);

    let review = w.versions.review(&id, &w.ledger).unwrap();
    assert!(
        review
            .diff
            .contains("\n+models = [\"model-http\", \"other\"]\n")
    );
    let again = w.versions.review(&id, &w.ledger).unwrap();
    let tag = w.versions.answer(review, true, &w.ledger).unwrap();
    assert_eq!(w.versions.resolve(&tag.unwrap()).unwrap(), tip);
    assert_eq!((w.main(), w.states(&id).pop()), (tip, Some(Accepted)));
    // One answer: the candidate waits no more.
    let e = w.versions.answer(again, false, &w.ledger).unwrap_err();
    assert!(matches!(e, Error::Ledger(_)), "{e}");

    // A no rejects it, with nothing said of why (V6).
    let (id, dir) = w.candidate();
    fs::write(dir.join("eft.toml"), manifest("")).unwrap();
    commit(&dir);
    // Also one that was at the gate already, and goes on from there.
    w.gate(&id).unwrap();
    w.to_review(&id);
    let main = w.main();
    let review = w.versions.review(&id, &w.ledger).unwrap();
    assert_eq!(w.versions.answer(review, false, &w.ledger).unwrap(), None);
    assert_eq!(w.states(&id), [&TO_REVIEW[..], &[Rejected]].concat());
    assert_eq!((w.main(), w.found(&id).rejected), (main, None));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_answer_for_a_candidate_that_is_not_asking_is_an_error() {
    let w = World::two_models();
    let not = |id: &CandId, state: &str| {
        let lines = w.states(id);
        let e = w.versions.review(id, &w.ledger).unwrap_err().to_string();
        assert!(
            e.contains(&format!("does not wait for your review: it is {state}")),
            "{e}"
        );
        assert_eq!(w.states(id), lines);
    };
    let (id, _) = w.binds_tools();
    not(&id, "draft");
    w.gate(&id).unwrap();
    not(&id, "gating");
    let gone = CandId("gone".into());
    assert!(w.versions.review(&gone, &w.ledger).is_err());

    // What you were shown is not what waits any more: it was removed, or
    // it changed.
    let (id, _, _) = w.asks();
    let review = w.versions.review(&id, &w.ledger).unwrap();
    w.versions.drop_candidate(&id, &w.ledger).unwrap();
    let main = w.main();
    assert!(w.versions.answer(review, true, &w.ledger).is_err());
    assert_eq!(w.states(&id), [&TO_REVIEW[..], &[Cancelled]].concat());

    let (id, dir, _) = w.asks();
    let review = w.versions.review(&id, &w.ledger).unwrap();
    git(&dir, &["commit", "-q", "--allow-empty", "-m", "more"]);
    let e = w.versions.review(&id, &w.ledger).unwrap_err().to_string();
    assert!(e.contains("has changed since"), "{e}");
    // Submitted again it is a draft once more, of the same run (V3).
    w.to_review(&id);
    assert_eq!(w.states(&id), [&TO_REVIEW[..], &TO_REVIEW[..]].concat());
    assert!(w.versions.answer(review, true, &w.ledger).is_err());
    assert_eq!(w.main(), main);

    // `main` moved under it: there is nothing to answer, and the next
    // submit says so.
    let review = w.versions.review(&id, &w.ledger).unwrap();
    w.you_commit(9);
    let e = w.versions.review(&id, &w.ledger).unwrap_err().to_string();
    assert!(e.contains("main moved"), "{e}");
    let e = w.versions.answer(review, true, &w.ledger).unwrap_err();
    assert!(matches!(e, Error::Rejected(_, Rejected::Superseded)), "{e}");
    assert_eq!(
        (w.states(&id).pop(), w.found(&id).superseded),
        (Some(Superseded), 1)
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_review_that_nobody_answers_ends_as_rejected() {
    let w = World::two_models();
    let main = w.main();
    let gating = |tools: &str| {
        let (id, dir) = w.candidate();
        fs::write(dir.join("eft.toml"), manifest(tools)).unwrap();
        git(
            &dir,
            &["commit", "-q", "--allow-empty", "-a", "-m", "change"],
        );
        w.gate(&id).unwrap();
        (id.clone(), w.found(&id).commit)
    };
    // Nobody looked at it in time. It ends once, when eft next looks.
    let (id, tip) = gating("");
    w.asks_until(&id, &tip, in_ms(0));
    let ended = [&TO_REVIEW[..], &[Rejected]].concat();
    for _ in 0..2 {
        w.versions.expire(&w.ledger).unwrap();
        assert_eq!(w.states(&id), ended);
    }
    let e = w.versions.review(&id, &w.ledger).unwrap_err().to_string();
    assert!(e.contains("it is rejected"), "{e}");

    // The answer came too late: a yes lands nothing.
    let (id, tip) = gating("\"tool-fs\"");
    w.asks_until(&id, &tip, in_ms(1_500));
    let late = [(); 2].map(|()| w.versions.review(&id, &w.ledger).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(1_600));
    for (review, yes) in late.into_iter().zip([true, false]) {
        let e = w.versions.answer(review, yes, &w.ledger).unwrap_err();
        assert!(matches!(e, Error::Rejected(_, Rejected::Expired)), "{e}");
    }
    w.versions.expire(&w.ledger).unwrap();
    assert_eq!((w.main(), w.states(&id)), (main, ended));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_yes_that_landed_without_its_line_is_accepted() {
    let w = World::two_models();
    let (id, _, tip) = w.asks();
    git(&w.source, &["merge", "-q", "--ff-only", &tip.0]);
    assert_eq!(w.refused(&id), Rejected::Empty);
    assert_eq!(w.states(&id), [&TO_REVIEW[..], &[Accepted]].concat());

    // Also if the time for the review is over by then: it is on main.
    let (id, dir) = w.candidate();
    fs::write(dir.join("eft.toml"), manifest("")).unwrap();
    let tip = commit(&dir);
    w.gate(&id).unwrap();
    w.asks_until(&id, &tip, in_ms(0));
    git(&w.source, &["merge", "-q", "--ff-only", &tip.0]);
    assert_eq!(w.refused(&id), Rejected::Empty);
    assert_eq!(w.states(&id), [&TO_REVIEW[..], &[Accepted]].concat());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_review_that_ended_holds_no_other_candidate_up() {
    let w = World::two_models();
    // Main moved under it three times, so the others wait for it (W5).
    let (first, dir) = w.candidate();
    let now = fs::read_to_string(dir.join("eft.toml")).unwrap();
    let two = now.replace("[\"model-http\"]", "[\"model-http\", \"other\"]");
    fs::write(dir.join("eft.toml"), two).unwrap();
    commit(&dir);
    for n in 0..3 {
        w.you_commit(n);
        assert_eq!(w.refused(&first), Rejected::Superseded);
    }
    git(&dir, &["rebase", "-q", "main"]);
    w.to_review(&first);
    let (other, _) = w.binds_tools();
    assert_eq!(w.refused(&other), Rejected::Waits(first.clone()));
    let review = w.versions.review(&first, &w.ledger).unwrap();
    w.versions.answer(review, false, &w.ledger).unwrap();
    w.gate(&other).unwrap();
}

#[test]
fn a_review_shows_every_file_as_text() {
    let w = World::bare();
    let (id, dir) = w.candidate();
    // What would make git say no more than that the file differs.
    krate(&dir, "mine", "");
    fs::write(dir.join("plugins/mine/.gitattributes"), "* -diff\n").unwrap();
    fs::write(
        dir.join("plugins/mine/src/lib.rs"),
        "// \u{1b}[2J hidden\0\n",
    )
    .unwrap();
    fs::write(dir.join("plugins/mine/data"), [0xff, b'\n']).unwrap();
    fs::write(w.source.join(".git/info/attributes"), "* -diff\n").unwrap();
    git(&w.source, &["config", "diff.external", "false"]);
    git(&w.source, &["config", "color.diff", "always"]);
    git(&w.source, &["config", "diff.noprefix", "true"]);
    let tip = commit(&dir);
    w.writes(&id, &tip, &TO_REVIEW[1..], in_ms(60_000));
    let review = w.versions.review(&id, &w.ledger).unwrap();
    assert!(review.files.contains("A  plugins/mine/src/lib.rs"));
    let diff = review.diff;
    assert!(diff.contains("\n+++ b/plugins/mine/src/lib.rs\n"));
    assert!(diff.contains("\n+\\xff\n"), "{diff}");
    assert!(diff.contains("\n+// \\u{1b}[2J hidden\\u{0}\n"), "{diff}");
    assert!(!diff.contains('\u{1b}'));
    w.versions.drop_candidate(&id, &w.ledger).unwrap();
}

/// A crate that you, or a bump, unbound is bound again when a search writes
/// in it, and one that is bound is not bound twice. A name that was a file
/// can be a directory.
#[test]
fn a_learned_crate_that_main_does_not_bind_is_bound() {
    let w = World::bare();
    krate(&w.source, "loose", "");
    let base = commit(&w.source);
    let learn = |name: &str| {
        let cand = w.versions.new_candidate(None, &w.ledger).unwrap();
        let files = ["x", "x/y"].map(|path| (path.to_string(), "z".to_string()));
        let plugin = (PluginKind::Policy, name);
        let learned = w
            .versions
            .learn(&cand.id, &base, plugin, &files.into(), "Learn it");
        w.versions
            .manifest(&learned.unwrap())
            .unwrap()
            .plugins
            .policies
    };
    assert_eq!(learn("loose"), ["p", "loose"]);
    assert_eq!(learn("p"), ["p"]);
}
