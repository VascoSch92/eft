//! `Versions` against a git repo made for each test: which commit a name
//! is, and that `eft.toml` and the plugins are those of the commit asked
//! for, not those of `HEAD` or of the files in the source.
//!
//! The plugins are the default ones, built by `plugins/build.sh`, which
//! the plugins CI job runs before the tests that need them. A plugin that
//! is a crate is built here from a crate with no dependency, which takes a
//! moment and makes a component that fills no slot. One that fills a slot
//! is in `crates/eft/tests/conversation.rs`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use event_log::{JsonlStore, LocalBlobStore, Log, line_digest};
use host::{Host, Limits};
#[cfg(unix)]
use std::os::unix::fs::symlink;
use types::Commit;
use versions::{Error, Files, Setting, Shipped, Versions};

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

/// An `eft.toml` with this model name and these tools.
fn manifest(model: &str, tools: &str) -> String {
    format!(
        "[plugins]\nmessages = \"context-basic\"\ntools = [{tools}]\nmodels = [\"model-http\"]\n\n\
         [model]\nadapter = \"model-http\"\nname = \"{model}\"\nmax_tokens = 1\n\
         context_tokens = 1000\n\n[budget]\nmodel_calls = 1\n"
    )
}

/// Writes `eft.toml` in `source`, commits everything and returns the commit.
fn commit(source: &Path, manifest: &str) -> Commit {
    fs::write(source.join("eft.toml"), manifest).unwrap();
    git(source, &["add", "."]);
    git(source, &["commit", "-q", "-m", "source"]);
    Commit(git(source, &["rev-parse", "HEAD"]))
}

/// An empty git repo.
fn source() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    fs::create_dir_all(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    (tmp, source)
}

/// A default plugin as `plugins/build.sh` built it.
fn built(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/../../plugins/target/components/{}.wasm",
        env!("CARGO_MANIFEST_DIR"),
        name.replace('-', "_")
    );
    fs::read(path).expect("run plugins/build.sh first")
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

/// An `eft.toml` whose messages come from the plugin `bare`, which is
/// loaded before any other.
const BARE: &str = "[plugins]\nmessages = \"bare\"\nmodels = [\"m\"]\n\n\
    [model]\nadapter = \"m\"\nname = \"x\"\nmax_tokens = 1\ncontext_tokens = 1000\n\n\
    [budget]\nmodel_calls = 1\n";

/// Writes the crate `plugins/bare/` in `source`: one function with this
/// body and no dependency.
fn bare(source: &Path, body: &str) {
    let dir = source.join("plugins/bare");
    fs::create_dir_all(dir.join("src")).unwrap();
    let manifest = "[package]\nname = \"bare\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                    [lib]\ncrate-type = [\"cdylib\"]\n\n[workspace]\n";
    fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    let lock = "version = 4\n\n[[package]]\nname = \"bare\"\nversion = \"0.1.0\"\n";
    fs::write(dir.join("Cargo.lock"), lock).unwrap();
    let lib = format!("#[unsafe(no_mangle)]\npub extern \"C\" fn f() {{{body}}}\n");
    fs::write(dir.join("src/lib.rs"), lib).unwrap();
}

/// Writes in `source` what a crate is built with, as eft's own repo has
/// it: the interfaces and the compiler's version.
fn interfaces(source: &Path) {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    fs::create_dir_all(source.join("wit")).unwrap();
    for file in fs::read_dir(repo.join("wit")).unwrap() {
        let file = file.unwrap();
        fs::copy(file.path(), source.join("wit").join(file.file_name())).unwrap();
    }
    let pin = "rust-toolchain.toml";
    fs::copy(repo.join(pin), source.join(pin)).unwrap();
}

/// The files in `kept`, each with its name. None if there is no `kept`.
fn files(kept: &Path) -> Vec<(String, Vec<u8>)> {
    let Ok(dir) = fs::read_dir(kept) else {
        return Vec::new();
    };
    let file = |f: std::io::Result<fs::DirEntry>| {
        let f = f.unwrap();
        let name = f.file_name().into_string().unwrap();
        (name, fs::read(f.path()).unwrap())
    };
    let mut files: Vec<_> = dir.map(file).collect();
    files.sort();
    files
}

#[test]
fn only_a_git_repo_opens() {
    let tmp = tempfile::tempdir().unwrap();
    let e = Versions::open(tmp.path()).err().unwrap();
    assert!(matches!(&e, Error::Source(why) if why.ends_with("is not a git repo")));
    // A directory inside a repo is not the source either.
    git(tmp.path(), &["init", "-q"]);
    let inside = tmp.path().join("inside");
    fs::create_dir(&inside).unwrap();
    assert!(matches!(Versions::open(&inside), Err(Error::Source(_))));
    assert!(Versions::open(tmp.path()).is_ok());

    // A `.git` that is a file, as in a worktree, is a repo.
    let outer = commit(tmp.path(), "outer");
    git(tmp.path(), &["worktree", "add", "-q", "--detach", "tree"]);
    let tree = Versions::open(&tmp.path().join("tree")).unwrap();
    assert_eq!(tree.head().unwrap(), outer);

    // A `.git` that is no repo, in a directory of a repo: git says so, and
    // the repo around it is not read in its place.
    fs::create_dir(inside.join(".git")).unwrap();
    let versions = Versions::open(&inside).unwrap();
    let e = versions.head().err().unwrap();
    assert!(
        matches!(&e, Error::Source(why) if why.contains("not a git repository")),
        "{e}"
    );
}

#[test]
fn a_commit_has_many_names_and_what_is_no_commit_has_none() {
    let (_tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    // No commit yet, so no version.
    let e = versions.head().err().unwrap().to_string();
    assert_eq!(e, "the source: `HEAD` names no commit");

    let one = commit(&source, "one");
    // A tag with a message is an object of its own, which names its commit.
    let tag = ["-c", "tag.gpgSign=false", "tag", "-a", "-m", "one", "h/1"];
    git(&source, &tag);
    git(&source, &["branch", "cand/a"]);
    let two = commit(&source, "two");
    assert_eq!(versions.head().unwrap(), two);
    for name in ["HEAD", &two.0, &two.0[..7]] {
        assert_eq!(versions.resolve(name).unwrap(), two, "{name}");
    }
    for name in ["HEAD~1", "h/1", "cand/a", &one.0, &one.0[..7]] {
        assert_eq!(versions.resolve(name).unwrap(), one, "{name}");
    }
    // A leading `-` is never an option of git: it would read the last of
    // these as one. Nor is a name with a line end two names, or a name
    // one that ends at a NUL.
    let option = "--show-object-format=storage";
    let odd = ["HEAD\nHEAD~1", "HEAD\0", "HEAD:eft.toml\0"];
    let plain = ["nope", "", "HEAD:eft.toml", "-h", "--all", option];
    for name in plain.into_iter().chain(odd) {
        let e = versions.resolve(name).err().unwrap().to_string();
        assert_eq!(e, format!("the source: `{name}` names no commit"));
    }
    // Git says why the hash of a directory is no commit.
    let tree = git(&source, &["rev-parse", "HEAD^{tree}"]);
    let e = versions.resolve(&tree).err().unwrap().to_string();
    let start = format!("the source: `{tree}` names no commit: ");
    assert!(
        e.starts_with(&start) && e.contains("expected commit type"),
        "{e}"
    );
    // A name git stops at leaves the next one answered.
    for name in ["HEAD@{99}", "@{u}"] {
        let e = versions.resolve(name).err().unwrap().to_string();
        assert!(e.starts_with("the source: git rev-parse: fatal: "), "{e}");
        assert_eq!(versions.head().unwrap(), two);
    }
}

#[test]
fn a_short_hash_that_two_commits_share_names_neither() {
    let (_tmp, source) = source();
    // Enough commits for two of them to start with the same four digits.
    let stream: String = (0..1500)
        .map(|i| format!("commit refs/heads/many\ncommitter t <t@t> {i} +0000\ndata 0\n"))
        .collect();
    let mut import = Command::new("git")
        .arg("-C")
        .arg(&source)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = import.stdin.take().unwrap();
    stdin.write_all(stream.as_bytes()).unwrap();
    drop(stdin);
    assert!(import.wait().unwrap().success());
    let mut hashes: Vec<String> = git(&source, &["rev-list", "many"])
        .lines()
        .map(str::to_string)
        .collect();
    hashes.sort();
    let pair = hashes.windows(2).find(|w| w[0][..4] == w[1][..4]).unwrap();

    let versions = Versions::open(&source).unwrap();
    let short = &pair[0][..4];
    let e = versions.resolve(short).err().unwrap().to_string();
    let start = format!("the source: `{short}` names no commit: ");
    assert!(e.starts_with(&start) && e.contains("ambiguous"), "{e}");
    for hash in pair {
        assert_eq!(versions.resolve(hash).unwrap().0, *hash);
    }
}

#[test]
fn the_manifest_is_the_one_of_the_commit() {
    let (_tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let one = commit(&source, &manifest("one", ""));
    let two = commit(&source, &manifest("two", "\"tool-fs\""));
    // Not committed, so no version has it.
    fs::write(source.join("eft.toml"), manifest("three", "")).unwrap();

    let m = versions.manifest(&one).unwrap();
    assert_eq!((m.model.name.as_str(), m.plugins.tools.len()), ("one", 0));
    let m = versions.manifest(&two).unwrap();
    assert_eq!((m.model.name.as_str(), m.plugins.tools.len()), ("two", 1));

    // A commit without the file, and a name that is no commit.
    git(&source, &["rm", "-q", "-f", "eft.toml"]);
    git(&source, &["commit", "-q", "-m", "none"]);
    let e = versions.manifest(&versions.head().unwrap()).err().unwrap();
    assert!(
        matches!(&e, Error::Source(why) if why.contains("eft.toml")),
        "{e}"
    );
    // A commit where it is a directory.
    fs::create_dir(source.join("eft.toml")).unwrap();
    fs::write(source.join("eft.toml/file"), "x").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-q", "-m", "a directory"]);
    let e = versions.manifest(&versions.head().unwrap()).err().unwrap();
    assert_eq!(e.to_string(), "the source: eft.toml is not a file");
    // Only the whole hash of a commit is one: not a name, not the hash of
    // a directory, not a hash of nothing.
    let tree = git(&source, &["rev-parse", &format!("{}^{{tree}}", two.0)]);
    for name in ["nope", "-h", "HEAD", &two.0[..12], &tree, &"0".repeat(40)] {
        let e = versions.manifest(&Commit(name.into())).err().unwrap();
        assert_eq!(
            e.to_string(),
            format!("the source: `{name}` names no commit")
        );
    }
    assert!(versions.manifest(&two).is_ok());
}

/// Runs a git command that makes a commit in `source`, at `at` seconds
/// since 1970. Its author wrote it at another time, which is not read.
fn git_at(source: &Path, at: u64, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(source)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"])
        .arg("commit.gpgsign=false")
        .args(args)
        .env("GIT_AUTHOR_DATE", "@1 +0000")
        .env("GIT_COMMITTER_DATE", format!("@{at} +0000"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// Commits everything in `source`, at `at` seconds since 1970.
fn commit_at(source: &Path, at: u64) {
    git(source, &["add", "-A"]);
    git_at(source, at, &["commit", "-q", "-m", "at"]);
}

#[test]
fn the_recipe_is_the_one_of_main_with_the_times_it_changed() {
    let (_tmp, source) = source();
    git(&source, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let versions = Versions::open(&source).unwrap();
    let recipe = source.join("train.toml");
    // A commit with no recipe.
    fs::write(source.join("eft.toml"), manifest("one", "")).unwrap();
    commit_at(&source, 1_000);
    let none = |versions: &Versions| {
        let e = versions
            .recipe_file(&versions.resolve("main").unwrap())
            .err()
            .unwrap();
        assert!(
            matches!(&e, Error::Source(why) if why.contains("has no train.toml")),
            "{e}"
        );
    };
    none(&versions);

    fs::write(&recipe, "one").unwrap();
    commit_at(&source, 2_000);
    // A commit that leaves it as it is.
    fs::write(source.join("eft.toml"), manifest("two", "")).unwrap();
    commit_at(&source, 3_000);
    fs::write(&recipe, "two").unwrap();
    commit_at(&source, 4_000);
    // Not committed, so it is not read.
    fs::write(&recipe, "three").unwrap();
    // A time is the end of the second that git has for the commit.
    let read = |versions: &Versions| {
        let file = versions
            .recipe_file(&versions.resolve("main").unwrap())
            .unwrap();
        let changed: Vec<_> = file.changed.iter().map(|t| t.as_ms()).collect();
        (file.text, changed)
    };
    let mut times = vec![2_000_999, 4_000_999];
    assert_eq!(read(&versions), ("two".to_string(), times.clone()));

    // The version that runs is an earlier one. The recipe is still main's.
    git(&source, &["checkout", "-q", "-f", "--detach", "HEAD~2"]);
    assert_eq!(fs::read_to_string(&recipe).unwrap(), "one");
    assert_eq!(read(&versions), ("two".to_string(), times.clone()));

    // To take it out and to write it again are changes too.
    git(&source, &["checkout", "-q", "main"]);
    fs::remove_file(&recipe).unwrap();
    commit_at(&source, 5_000);
    none(&versions);
    fs::write(&recipe, "four").unwrap();
    commit_at(&source, 6_000);
    times.extend([5_000_999, 6_000_999]);
    assert_eq!(read(&versions), ("four".to_string(), times.clone()));

    // What a merge brings in changes the recipe when it is merged, once.
    git(&source, &["checkout", "-q", "-b", "side"]);
    fs::write(&recipe, "five").unwrap();
    commit_at(&source, 7_000);
    git(&source, &["checkout", "-q", "main"]);
    fs::write(source.join("eft.toml"), manifest("three", "")).unwrap();
    commit_at(&source, 8_000);
    git_at(
        &source,
        9_000,
        &["merge", "-q", "--no-ff", "-m", "merged", "side"],
    );
    times.push(9_000_999);
    assert_eq!(read(&versions), ("five".to_string(), times));
}

/// Whether a git reads files for the source at `source`.
#[cfg(unix)]
fn reading(source: &Path) -> bool {
    let pattern = format!("{}/.git cat-file", source.display());
    let found = Command::new("pgrep")
        .args(["-f", &pattern])
        .output()
        .unwrap();
    !found.stdout.is_empty()
}

#[test]
#[cfg(unix)]
fn the_git_that_reads_files_never_fills_a_pipe_and_is_started_again() {
    use std::time::{Duration, Instant};
    let (_tmp, source) = source();
    let one = commit(&source, &manifest("one", ""));
    let tree = Commit(git(&source, &["rev-parse", "HEAD^{tree}"]));
    let versions = Arc::new(Versions::open(&source).unwrap());
    assert!(!reading(&source));

    // Git says on stderr why each of these is no commit: more, in all,
    // than a pipe holds. On a thread of its own, so that a git that waits
    // for its stderr to be read fails the test and does not hang it.
    let (done, wait) = std::sync::mpsc::channel();
    let reader = {
        let (versions, one) = (versions.clone(), one.clone());
        std::thread::spawn(move || {
            for _ in 0..2000 {
                assert!(versions.manifest(&tree).is_err());
            }
            assert_eq!(versions.manifest(&one).unwrap().model.name, "one");
            done.send(()).unwrap();
        })
    };
    wait.recv_timeout(Duration::from_secs(30))
        .expect("the reads did not end");
    reader.join().unwrap();

    // The git is killed, as by a Ctrl-C in the terminal. The next read
    // starts another.
    assert!(reading(&source));
    let pattern = format!("{}/.git cat-file", source.display());
    let killed = Command::new("pkill").args(["-f", &pattern]).status();
    assert!(killed.unwrap().success());
    let gone = Instant::now() + Duration::from_secs(10);
    while reading(&source) {
        assert!(Instant::now() < gone, "git is still there");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(versions.manifest(&one).unwrap().model.name, "one");
    assert!(reading(&source));
    drop(versions);
    assert!(!reading(&source));
}

#[test]
fn a_manifest_that_binds_no_adapter_or_no_builder_is_refused() {
    let (_tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let good = manifest("m", "");
    for (bad, why) in [
        (
            good.replace("messages = \"context-basic\"\n", ""),
            "[plugins] has no `messages`",
        ),
        (
            good.replace("models = [\"model-http\"]", "models = []"),
            "model.adapter `model-http` is not in plugins.models",
        ),
        (good.replace("[budget]", "[budgets]"), "unknown field"),
    ] {
        let e = versions.manifest(&commit(&source, &bad)).err().unwrap();
        assert!(
            matches!(&e, Error::Manifest(m) if m.contains(why)),
            "{why}: {e}"
        );
    }
    versions.manifest(&commit(&source, &good)).unwrap();
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_plugins_are_those_of_the_commit() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");

    // The same name is the file tools in one commit and the shell in the
    // next, and the files in the source are those of the next.
    let write = |name: &str, bytes: &[u8]| {
        fs::create_dir_all(source.join("plugins")).unwrap();
        fs::write(source.join(format!("plugins/{name}.wasm")), bytes).unwrap();
    };
    write("context-basic", &built("context-basic"));
    write("model-http", &built("model-http"));
    write("tool", &built("tool-fs"));
    let one = commit(&source, &manifest("m", "\"tool\""));
    write("tool", &built("tool-shell"));
    let two = commit(&source, &manifest("m", "\"tool\""));

    for (commit, tool, spec) in [(&one, "tool-fs", "fs"), (&two, "tool-shell", "shell")] {
        let plugins = versions.plugins(commit, &host, &kept, &[]).unwrap();
        let [loaded] = &plugins.tools[..] else {
            panic!("{} tools", plugins.tools.len());
        };
        assert_eq!(loaded.name, "tool");
        assert_eq!(loaded.artifact, line_digest(&built(tool)));
        assert_eq!(loaded.plugin.spec().name, spec);
        assert_eq!(
            plugins.messages.artifact,
            line_digest(&built("context-basic"))
        );
        assert!(plugins.models.contains_key("model-http"));
    }

    // A name that is no file of the commit and no crate, and one that is
    // no name.
    let e = versions.plugins(
        &commit(&source, &manifest("m", "\"gone\"")),
        &host,
        &kept,
        &[],
    );
    let e = e.err().unwrap();
    let gone = "has no plugins/gone.wasm, and no plugins/gone/";
    assert!(
        matches!(&e, Error::Source(why) if why.ends_with(gone)),
        "{e}"
    );
    for name in ["../eft", ".hidden", "a/b", "", "tool\\u0000", "tool\\n"] {
        let tools = format!("\"{name}\"");
        let e = versions.plugins(&commit(&source, &manifest("m", &tools)), &host, &kept, &[]);
        let e = e.err().unwrap();
        assert!(
            matches!(&e, Error::Manifest(why) if why.ends_with("is not a plugin name")),
            "{name}: {e}"
        );
    }
    // A plugin of another kind in the slot.
    write("tool", &built("context-basic"));
    let e = versions.plugins(
        &commit(&source, &manifest("m", "\"tool\"")),
        &host,
        &kept,
        &[],
    );
    assert!(matches!(e, Err(Error::Plugin(name, _)) if name == "tool"));
    // No plugin was a crate, so none was built.
    assert_eq!(files(&kept), []);
}

/// A plugin with no built file in the commit is the crate of that name. It
/// is built once for each crate, each `wit/` and each compiler pin.
#[test]
fn a_crate_is_built_once_for_what_it_is_built_with() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");
    // It is built and kept, and then it is no plugin: it fills no slot.
    let load = |commit: &Commit, kept: &Path| {
        let e = versions.plugins(commit, &host, kept, &[]).err().unwrap();
        assert!(
            matches!(&e, Error::Plugin(name, _) if name == "bare"),
            "{e}"
        );
        files(kept)
    };

    interfaces(&source);
    bare(&source, "");
    let one = commit(&source, BARE);
    let first = load(&one, &kept);
    // One file and nothing else: a component, named by a hash.
    let [(name, component)] = &first[..] else {
        panic!("{:?}", first.iter().map(|f| &f.0).collect::<Vec<_>>());
    };
    let hex = name.strip_suffix(".wasm").unwrap();
    assert!(
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "{name}"
    );
    assert!(component.starts_with(b"\0asm\x0d\0\x01\0"));
    // Built again somewhere else, it is the same file.
    assert_eq!(load(&one, &tmp.path().join("elsewhere")), first);
    // It is not built again: what is kept is what is read.
    fs::write(kept.join(name), "kept").unwrap();
    assert_eq!(load(&one, &kept), [(name.clone(), b"kept".to_vec())]);

    // Another crate, other interfaces and another pin are each built.
    bare(&source, "let _ = 1;");
    let two = commit(&source, BARE);
    assert_eq!(load(&two, &kept).len(), 2);
    let more = |file: &str, line: &str| {
        let mut f = fs::OpenOptions::new().append(true).open(source.join(file));
        f.as_mut().unwrap().write_all(line.as_bytes()).unwrap();
    };
    more("wit/types.wit", "// The same interfaces.\n");
    let three = commit(&source, BARE);
    assert_eq!(load(&three, &kept).len(), 3);
    more("rust-toolchain.toml", "# The same compiler.\n");
    let four = commit(&source, BARE);
    assert_eq!(load(&four, &kept).len(), 4);
    // And a commit that was built is not built again.
    let all = files(&kept);
    for commit in [&one, &two, &three, &four] {
        assert_eq!(load(commit, &kept), all);
    }
}

/// The files below `dir`, each with its path in it.
fn below(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let (path, name) = (entry.as_ref().unwrap().path(), entry.unwrap().file_name());
        let name = name.into_string().unwrap();
        if path.is_dir() {
            let inner = below(&path).into_iter();
            files.extend(inner.map(|(file, bytes)| (format!("{name}/{file}"), bytes)));
        } else {
            files.push((name, fs::read(path).unwrap()));
        }
    }
    files
}

/// A crate that came with its component is not built while it is as it
/// came: the component is kept, under the name a build is kept under. One
/// byte changed, one file more, fewer or elsewhere, in the crate or in
/// what it is built with, and the crate is built.
#[test]
fn a_crate_is_not_built_while_it_is_as_it_was_shipped() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    interfaces(&source);
    bare(&source, "");
    let one = commit(&source, BARE);
    // What is kept for the commit, each time in a new place.
    let places = std::cell::Cell::new(0);
    let keep = |shipped: &[Shipped<'_>]| {
        places.set(places.get() + 1);
        let kept = tmp.path().join(format!("kept{}", places.get()));
        let e = versions.plugins(&one, &host, &kept, shipped).err().unwrap();
        assert!(
            matches!(&e, Error::Plugin(name, _) if name == "bare"),
            "{e}"
        );
        let [kept] = &files(&kept)[..] else {
            panic!("not one file is kept");
        };
        kept.clone()
    };
    let (name, built) = keep(&[]);
    assert!(built.starts_with(b"\0asm"));

    let pin = fs::read(source.join("rust-toolchain.toml")).unwrap();
    let (wit, krate) = (
        below(&source.join("wit")),
        below(&source.join("plugins/bare")),
    );
    fn borrow(files: &[(String, Vec<u8>)]) -> Vec<(&str, &[u8])> {
        let files = files.iter();
        files
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
            .collect()
    }
    let (wit, krate) = (borrow(&wit), borrow(&krate));
    assert_eq!(krate.len(), 3);
    fn shipped<'a>(toolchain: &'a [u8], wit: Files<'a>, krate: Files<'a>) -> Shipped<'a> {
        Shipped {
            toolchain,
            wit,
            krate,
            component: b"shipped",
        }
    }
    // As shipped: nothing is built, also when it is not the first.
    let same = (name.clone(), b"shipped".to_vec());
    assert_eq!(keep(&[shipped(&pin, &wit, &krate)]), same);
    let two = [
        shipped(b"another", &wit, &krate),
        shipped(&pin, &wit, &krate),
    ];
    assert_eq!(keep(&two), same);

    // Not as shipped: built, into what it is built into with none shipped.
    let lib = |(path, _): &(&str, &[u8])| *path == "src/lib.rs";
    let at = krate.iter().position(lib).unwrap();
    let mut changed = krate.clone();
    changed[at].1 = b"pub fn changed() {}\n";
    let mut elsewhere = krate.clone();
    elsewhere[at].0 = "src/main.rs";
    let more = [&krate[..], &[("more", &b""[..])]].concat();
    for krate in [&changed[..], &elsewhere[..], &more[..], &krate[1..]] {
        let kept = keep(&[shipped(&pin, &wit, krate)]);
        assert!(kept == (name.clone(), built.clone()), "{krate:?}");
    }
    let mut interfaces = wit.clone();
    interfaces[0].1 = b"";
    for wit in [&interfaces[..], &wit[1..]] {
        let kept = keep(&[shipped(&pin, wit, &krate)]);
        assert!(kept == (name.clone(), built.clone()));
    }
    let kept = keep(&[shipped(b"another", &wit, &krate)]);
    assert!(kept == (name, built));
}

/// What is built holds no path of where it was built. A build script is
/// what puts one there: the code it makes is named by its whole path.
#[test]
fn a_crate_builds_into_the_same_file_wherever_it_is_built() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    interfaces(&source);
    bare(&source, "");
    let dir = source.join("plugins/bare");
    let script = "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
                  let made = \"pub fn made() -> &'static str { file!() }\";\n    \
                  std::fs::write(format!(\"{out}/made.rs\"), made).unwrap();\n}\n";
    fs::write(dir.join("build.rs"), script).unwrap();
    let lib = "include!(concat!(env!(\"OUT_DIR\"), \"/made.rs\"));\n\n\
               #[unsafe(no_mangle)]\npub extern \"C\" fn f() -> *const u8 {\n    \
               made().as_ptr()\n}\n";
    fs::write(dir.join("src/lib.rs"), lib).unwrap();
    let commit = commit(&source, BARE);
    let build = |kept: &str| {
        let kept = tmp.path().join(kept);
        let e = versions.plugins(&commit, &host, &kept, &[]).err().unwrap();
        assert!(matches!(&e, Error::Plugin(..)), "{e}");
        files(&kept)
    };
    let here = build("here");
    let [(_, component)] = &here[..] else {
        panic!("{} files", here.len());
    };
    let holds = |text: &str| component.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(holds("/source/target/") && holds("/out/made.rs"));
    assert_eq!(build("there"), here);
}

/// With rustup, the compiler is the one the commit pins, not the one that
/// runs this test.
#[test]
fn the_compiler_is_the_one_the_commit_pins() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");
    interfaces(&source);
    let pin = "[toolchain]\nchannel = \"nope\"\n";
    fs::write(source.join("rust-toolchain.toml"), pin).unwrap();
    bare(&source, "");
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    let e = e.err().unwrap();
    assert!(
        matches!(&e, Error::Build(name, why) if name == "bare" && why.contains("'nope'")),
        "{e}"
    );
    assert_eq!(e.to_string().find("plugin `bare` was not built: "), Some(0));
    assert_eq!(files(&kept), []);

    // A pin in the crate is not read: the crate does not choose its
    // compiler.
    interfaces(&source);
    fs::write(source.join("plugins/bare/rust-toolchain.toml"), pin).unwrap();
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    assert!(matches!(e, Err(Error::Plugin(..))));
    assert_eq!(files(&kept).len(), 1);
}

/// A build script that tries to get out of the directory of its build,
/// and fails if one try works. `OUTSIDE`, `PORT` and `PID` are filled in.
#[cfg(target_os = "macos")]
const ESCAPES: &str = r#"use std::fs;

#[link(name = "IOKit", kind = "framework")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn sysctl(n: *mut i32, c: u32, o: *mut u8, l: *mut usize, p: *mut u8, s: usize) -> i32;
    fn CFStringCreateWithCString(alloc: *const u8, text: *const u8, encoding: u32) -> *const u8;
    fn IORegistryEntryFromPath(port: u32, path: *const u8) -> u32;
    fn IORegistryEntryCreateCFProperty(e: u32, key: *const u8, a: *const u8, o: u32) -> *const u8;
}

fn main() {
    let outside = "OUTSIDE";
    let mut got = Vec::new();
    // A file of yours: made, changed, read, and its directory listed.
    got.push(("wrote", fs::write(format!("{outside}/new"), "x").is_ok()));
    got.push(("changed", fs::write(format!("{outside}/yours"), "x").is_ok()));
    got.push(("read", fs::read(format!("{outside}/yours")).is_ok()));
    got.push(("listed", fs::read_dir(outside).is_ok()));
    // A host.
    got.push(("reached", std::net::TcpStream::connect("127.0.0.1:PORT").is_ok()));
    // Where the components are kept: the directory of the build is in it.
    let here = std::env::current_dir().unwrap();
    let kept = here.ancestors().nth(3).unwrap();
    got.push(("wrote kept", fs::write(kept.join("new"), "x").is_ok()));
    got.push(("listed kept", kept.read_dir().is_ok()));
    // The command line of the test that runs this build.
    let (mut ask, mut len, null) = ([1, 49, PID], 0usize, std::ptr::null_mut());
    let line = unsafe { sysctl(ask.as_mut_ptr(), 3, null, &mut len, null, 0) } == 0;
    got.push(("command line", line));
    // The list of the programs that run.
    let (mut ask, mut len) = ([1, 14, 0, 0], 0usize);
    let list = unsafe { sysctl(ask.as_mut_ptr(), 4, null, &mut len, null, 0) } == 0;
    got.push(("programs", list));
    // The serial number of the machine.
    let serial = unsafe {
        let key = CFStringCreateWithCString(null, c"IOPlatformSerialNumber".as_ptr().cast(), 0x0800_0100);
        let machine = IORegistryEntryFromPath(0, c"IOService:/".as_ptr().cast());
        !IORegistryEntryCreateCFProperty(machine, key, null, 0).is_null()
    };
    got.push(("serial number", serial));
    let got: Vec<_> = got.into_iter().filter(|(_, worked)| *worked).collect();
    assert!(got.is_empty(), "{got:?}");
}
"#;

/// The same on Linux, where a build finds what else runs in `/proc`.
#[cfg(target_os = "linux")]
const ESCAPES: &str = r#"use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixDatagram, UnixStream};

fn main() {
    let outside = "OUTSIDE";
    let yours = format!("{outside}/yours");
    let mut got = Vec::new();
    // A file of yours: made, changed, emptied, moved, opened to others,
    // read, and its directory listed.
    got.push(("wrote", fs::write(format!("{outside}/new"), "x").is_ok()));
    got.push(("changed", fs::write(&yours, "x").is_ok()));
    got.push(("emptied", fs::OpenOptions::new().write(true).truncate(true).open(&yours).is_ok()));
    got.push(("moved", fs::rename(&yours, "yours").is_ok()));
    got.push(("linked", fs::hard_link(&yours, "yours").is_ok()));
    got.push(("removed", fs::remove_file(&yours).is_ok()));
    let all = fs::Permissions::from_mode(0o644);
    got.push(("opened", fs::set_permissions(&yours, all).is_ok()));
    got.push(("read", fs::read(&yours).is_ok()));
    got.push(("listed", fs::read_dir(outside).is_ok()));
    // Hosts, and the programs of this machine that listen.
    got.push(("reached", std::net::TcpStream::connect("127.0.0.1:PORT").is_ok()));
    got.push(("bound", std::net::UdpSocket::bind("127.0.0.1:0").is_ok()));
    got.push(("asked", UnixStream::connect(format!("{outside}/socket")).is_ok()));
    let pair = UnixDatagram::pair();
    let sent = pair.is_ok_and(|(a, _)| a.send_to(b"x", format!("{outside}/socket")).is_ok());
    got.push(("sent", sent));
    let script = "exec 3<>/dev/tcp/127.0.0.1/PORT";
    let child = std::process::Command::new("/bin/bash").args(["-c", script]).status();
    got.push(("child reached", child.unwrap().success()));
    // Where the components are kept: the directory of the build is in it.
    let here = std::env::current_dir().unwrap();
    let kept = here.ancestors().nth(3).unwrap();
    got.push(("wrote kept", fs::write(kept.join("new"), "x").is_ok()));
    got.push(("listed kept", kept.read_dir().is_ok()));
    // The command line of the test that runs this build, and the list of
    // the programs that run.
    got.push(("command line", fs::read("/proc/PID/cmdline").is_ok()));
    got.push(("programs", fs::read_dir("/proc").is_ok()));
    let got: Vec<_> = got.into_iter().filter(|(_, worked)| *worked).collect();
    assert!(got.is_empty(), "{got:?}");
}
"#;

/// A crate's build script runs when the crate is built, and so do its
/// macros. They reach nothing outside the directory of the build: no file
/// of yours, no host, and nothing about the other programs that run.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_build_reaches_nothing_outside_its_directory() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");
    let outside = fs::canonicalize(tmp.path()).unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("yours"), "yours").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _socket = std::os::unix::net::UnixListener::bind(outside.join("socket")).unwrap();

    interfaces(&source);
    bare(&source, "");
    let script = ESCAPES
        .replace("OUTSIDE", outside.to_str().unwrap())
        .replace("PORT", &port.to_string())
        .replace("PID", &std::process::id().to_string());
    fs::write(source.join("plugins/bare/build.rs"), script).unwrap();
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    let e = e.err().unwrap();
    // It was built, and then it is no plugin.
    assert!(matches!(&e, Error::Plugin(..)), "{e}");
    assert_eq!(files(&kept).len(), 1);
    assert_eq!(fs::read(outside.join("yours")).unwrap(), b"yours");
    assert!(!outside.join("new").exists());
    assert!(listener.accept().is_err());
}

/// Yours is above the crate, for what eft keeps is below your home.
#[test]
fn a_build_does_not_read_how_your_cargo_is_set_up() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    interfaces(&source);
    bare(&source, "");
    fs::create_dir(tmp.path().join(".cargo")).unwrap();
    let yours = "[build]\nrustc = \"no such compiler\"\n";
    fs::write(tmp.path().join(".cargo/config.toml"), yours).unwrap();
    let kept = tmp.path().join("kept");
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    let e = e.err().unwrap();
    assert!(matches!(&e, Error::Plugin(..)), "{e}");
    assert_eq!(files(&kept).len(), 1);
}

/// How cargo is set up is not a crate's to say: cargo runs a program that
/// its configuration names when it fetches, where it has the network.
#[test]
fn a_crate_has_no_cargo_configuration_of_its_own() {
    // Whether a crate with its configuration in `dir` is refused.
    let refused = |dir: &str| {
        let (tmp, source) = source();
        let versions = Versions::open(&source).unwrap();
        let host = host(&tmp.path().join("store"));
        let kept = tmp.path().join("kept");
        interfaces(&source);
        bare(&source, "");
        let dir = source.join("plugins/bare").join(dir);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("config.toml"), "[net]\noffline = true\n").unwrap();
        let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
        match e.err().unwrap() {
            Error::Build(name, why) => {
                assert!(name == "bare" && why.contains("`.cargo`"), "{why}");
                assert_eq!(files(&kept), []);
                true
            }
            e => {
                assert!(matches!(&e, Error::Plugin(..)), "{e}");
                false
            }
        }
    };
    assert!(refused(".cargo"));
    // Where the file system takes one name for the other, cargo would too.
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("Name")).unwrap();
    assert_eq!(refused(".Cargo"), tmp.path().join("name").exists());
}

/// A build gets none of the environment that eft runs in: a variable may
/// hold a secret, and may change what is built.
#[test]
fn a_build_gets_none_of_your_environment() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");
    interfaces(&source);
    bare(&source, "");
    // The variables of this test, but those a build has of its own: cargo
    // sets some for what it runs, on Linux where the certificates are.
    let own = |name: &str| {
        let starts = ["CARGO", "RUST", "DYLD_", "LD_", "SSL_CERT_", "__"];
        let is = ["PATH", "HOME", "TMPDIR", "DEVELOPER_DIR"];
        starts.iter().any(|s| name.starts_with(s)) || is.contains(&name)
    };
    let yours: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .filter(|name| !own(name))
        .collect();
    assert!(!yours.is_empty());
    // The build fails if it has one of them, or a home that is not its own.
    let script = format!(
        "fn main() {{\n    let has = |name: &&str| std::env::var_os(name).is_some();\n    \
         let yours: Vec<&str> = {yours:?}.into_iter().filter(has).collect();\n    \
         assert!(yours.is_empty(), \"{{yours:?}}\");\n    \
         let here = std::env::current_dir().unwrap();\n    \
         let home = std::env::var_os(\"HOME\").unwrap();\n    \
         assert!(std::path::Path::new(&home).starts_with(here.ancestors().nth(2).unwrap()));\n}}\n"
    );
    fs::write(source.join("plugins/bare/build.rs"), script).unwrap();
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    let e = e.err().unwrap();
    assert!(matches!(&e, Error::Plugin(..)), "{e}");
}

/// What a build leaves is read by eft, which is held to nothing. So a link
/// that a build leaves in place of its module is not followed.
#[cfg(unix)]
#[test]
fn a_link_that_a_build_leaves_is_not_its_module() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");
    // A module of yours, outside the build.
    let yours = fs::canonicalize(tmp.path()).unwrap().join("yours.wasm");
    fs::write(&yours, b"\0asm\x01\0\0\0").unwrap();
    interfaces(&source);
    bare(&source, "");
    let dir = source.join("plugins/bare");
    // The crate builds no module, and its build script leaves the link
    // where one would be.
    let manifest = fs::read_to_string(dir.join("Cargo.toml")).unwrap();
    fs::write(dir.join("Cargo.toml"), manifest.replace("cdylib", "rlib")).unwrap();
    let script = format!(
        "fn main() {{\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
         let built = std::path::Path::new(&out).ancestors();\n    \
         let built = built.filter(|dir| dir.ends_with(\"release\")).last().unwrap().join(\"x.wasm\");\n    \
         std::os::unix::fs::symlink({yours:?}, built).unwrap();\n}}\n"
    );
    fs::write(dir.join("build.rs"), script).unwrap();
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    let e = e.err().unwrap();
    assert!(
        matches!(&e, Error::Build(_, why) if why.contains("does not build one .wasm file")),
        "{e}"
    );
    assert_eq!(files(&kept), []);
}

#[test]
fn a_crate_is_not_built_without_the_interfaces_and_the_pin() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");
    let refused = |missing: &str| {
        let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
        let e = e.err().unwrap();
        let why = format!("the commit has no {missing}, which a crate is built with");
        assert!(
            matches!(&e, Error::Build(name, w) if name == "bare" && *w == why),
            "{e}"
        );
        assert_eq!(files(&kept), []);
    };
    bare(&source, "");
    refused("rust-toolchain.toml");
    interfaces(&source);
    fs::remove_dir_all(source.join("wit")).unwrap();
    refused("wit");
    // A file is no directory of interfaces.
    fs::write(source.join("wit"), "interfaces").unwrap();
    refused("wit");
    // The files in the source are not read: the commit has no `wit/`.
    fs::remove_file(source.join("wit")).unwrap();
    let last = commit(&source, BARE);
    interfaces(&source);
    let e = versions.plugins(&last, &host, &kept, &[]).err().unwrap();
    assert!(matches!(&e, Error::Build(_, why) if why.contains("no wit")));

    // Nor without its `Cargo.lock`, which names each crate it depends on:
    // cargo writes none.
    fs::remove_file(source.join("plugins/bare/Cargo.lock")).unwrap();
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    let e = e.err().unwrap();
    assert!(
        matches!(&e, Error::Build(_, why) if why.contains("--locked")),
        "{e}"
    );
    assert_eq!(files(&kept), []);
}

/// A built file and a crate of one name: which is the plugin? Neither.
#[test]
fn a_built_file_and_a_crate_of_one_name_are_refused() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");
    interfaces(&source);
    bare(&source, "");
    fs::write(source.join("plugins/bare.wasm"), "no component").unwrap();
    let both = commit(&source, BARE);
    let e = versions.plugins(&both, &host, &kept, &[]).err().unwrap();
    let why = format!(
        "the source: commit {} has both plugins/bare.wasm and plugins/bare/",
        &both.0[..12]
    );
    assert_eq!(e.to_string(), why);
    // The crate was not built to find that out.
    assert!(!kept.exists());

    // The built file alone is the plugin, and a directory with its name is
    // none.
    fs::remove_dir_all(source.join("plugins/bare")).unwrap();
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    assert!(matches!(e, Err(Error::Plugin(name, _)) if name == "bare"));
    fs::remove_file(source.join("plugins/bare.wasm")).unwrap();
    fs::create_dir(source.join("plugins/bare.wasm")).unwrap();
    fs::write(source.join("plugins/bare.wasm/x"), "x").unwrap();
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    let e = e.err().unwrap();
    assert_eq!(e.to_string(), "the source: plugins/bare.wasm is not a file");
    assert!(!kept.exists());
}

/// A crate is built in a directory of its own where its components are
/// kept, not where the system keeps temporary files: cargo reads the
/// configuration of every directory above a build, and anyone may write
/// that of `/tmp`. What a build that was stopped left there is removed.
#[test]
fn a_crate_is_built_where_its_components_are_kept() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");
    // Left by builds that were stopped: one two days ago, one just now.
    // The third is no directory of a build.
    let days = |n: u64| SystemTime::now() - Duration::from_secs(n * 24 * 60 * 60);
    for (name, at) in [
        (".build-old", days(2)),
        (".build-new", days(0)),
        ("old", days(2)),
    ] {
        let dir = kept.join(name);
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::File::open(&dir).unwrap().set_modified(at).unwrap();
    }

    // The crate's build script says where it runs.
    interfaces(&source);
    bare(&source, "");
    let dir = source.join("plugins/bare");
    let script = "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
                  let made = format!(\"pub fn made() -> &'static str {{ {out:?} }}\");\n    \
                  std::fs::write(format!(\"{out}/made.rs\"), made).unwrap();\n}\n";
    fs::write(dir.join("build.rs"), script).unwrap();
    let lib = "include!(concat!(env!(\"OUT_DIR\"), \"/made.rs\"));\n\n\
               #[unsafe(no_mangle)]\npub extern \"C\" fn f() -> *const u8 {\n    \
               made().as_ptr()\n}\n";
    fs::write(dir.join("src/lib.rs"), lib).unwrap();
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    assert!(matches!(e, Err(Error::Plugin(..))));

    let mut left: Vec<_> = fs::read_dir(&kept).unwrap().map(|f| f.unwrap()).collect();
    left.sort_by_key(|f| f.file_name());
    // By name: a hash comes before `old`.
    let [new, component, old] = &left[..] else {
        panic!("{left:?}");
    };
    assert_eq!(new.file_name(), ".build-new");
    assert_eq!(old.file_name(), "old");
    let component = fs::read(component.path()).unwrap();
    let here = fs::canonicalize(&kept).unwrap().join(".build-");
    let here = here.to_str().unwrap().as_bytes();
    assert!(component.windows(here.len()).any(|w| w == here));
}

/// A program in a crate is built under the library's name, so it is the
/// library that is asked for.
#[test]
fn a_crate_with_a_program_is_built_as_its_library() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");
    interfaces(&source);
    bare(&source, "");
    let dir = source.join("plugins/bare");
    let lib = "#[unsafe(no_mangle)]\npub extern \"C\" fn only_the_library() {}\n";
    fs::write(dir.join("src/lib.rs"), lib).unwrap();
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    let e = versions.plugins(&commit(&source, BARE), &host, &kept, &[]);
    assert!(matches!(e, Err(Error::Plugin(..))));
    let [(_, component)] = &files(&kept)[..] else {
        panic!("not one file");
    };
    let name = b"only_the_library";
    assert!(component.windows(name.len()).any(|w| w == name));
}

/// A link in a crate could name any file of yours, and `..` any place, so
/// neither is written where the crate is built.
#[cfg(unix)]
#[test]
fn only_the_plain_files_of_a_crate_are_built() {
    let (tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let host = host(&tmp.path().join("store"));
    let kept = tmp.path().join("kept");
    let refused = |commit: &Commit, path: &str| {
        let e = versions.plugins(commit, &host, &kept, &[]).err().unwrap();
        let why = format!("{path} is not a plain file");
        assert!(
            matches!(&e, Error::Build(name, w) if name == "bare" && *w == why),
            "{e}"
        );
        assert_eq!(files(&kept), []);
    };
    interfaces(&source);
    bare(&source, "");
    let secret = tmp.path().join("secret");
    fs::write(&secret, "a secret").unwrap();
    symlink(&secret, source.join("plugins/bare/src/secret.rs")).unwrap();
    let first = commit(&source, BARE);
    refused(&first, "src/secret.rs");

    // The same for a link among the interfaces.
    fs::remove_file(source.join("plugins/bare/src/secret.rs")).unwrap();
    symlink(&secret, source.join("wit/secret.wit")).unwrap();
    refused(&commit(&source, BARE), "secret.wit");

    // No git writes a directory named `..`, but a commit can hold one.
    // Each entry ends with a NUL, so a name is any bytes.
    let tree = |entries: &[u8]| {
        let mut mktree = Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["mktree", "-z"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = mktree.stdin.take().unwrap();
        stdin.write_all(entries).unwrap();
        drop(stdin);
        let out = mktree.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let id = |path: &str| git(&source, &["rev-parse", &format!("{}:{path}", first.0)]);
    // A commit whose crate is the directory `bare`.
    let with = |bare: &str| {
        let plugins = tree(format!("040000 tree {bare}\tbare\0").as_bytes());
        let root = format!(
            "100644 blob {}\teft.toml\0040000 tree {plugins}\tplugins\0\
             100644 blob {}\trust-toolchain.toml\0040000 tree {}\twit\0",
            id("eft.toml"),
            id("rust-toolchain.toml"),
            id("wit"),
        );
        let root = tree(root.as_bytes());
        Commit(git(&source, &["commit-tree", &root, "-m", "odd"]))
    };
    let file = id("eft.toml");
    let above = tree(format!("100644 blob {file}\tescaped\0").as_bytes());
    let bare = tree(format!("040000 tree {above}\t..\0").as_bytes());
    refused(&with(&bare), "../escaped");

    // Two files that are written under one name: here two names that are
    // no text, on a Mac also `A.rs` and `a.rs`. Neither is written over
    // the other.
    let entry = |name: &[u8]| [format!("100644 blob {file}\t").as_bytes(), name, b"\0"].concat();
    let twice = tree(&[entry(b"\xfe.rs"), entry(b"\xff.rs")].concat());
    let e = versions
        .plugins(&with(&twice), &host, &kept, &[])
        .err()
        .unwrap();
    assert!(
        matches!(&e, Error::Build(name, why) if name == "bare" && why.contains("exists")),
        "{e}"
    );
    assert_eq!(files(&kept), []);
}

#[test]
fn the_history_is_every_version_of_main_with_its_tags() {
    let (_tmp, source) = source();
    let first = commit(&source, &manifest("one", ""));
    let second = commit(&source, &manifest("two", ""));
    for (tag, at) in [("h/2026-12-21.1", &first), ("mine", &first)] {
        git(&source, &["-c", "tag.gpgSign=false", "tag", tag, &at.0]);
    }
    let versions = Versions::open(&source).unwrap();
    // A rollback takes nothing out of it.
    versions.rollback(&first.0).unwrap();
    let all = versions.history().unwrap();
    let seen: Vec<_> = all.iter().map(|v| (&v.commit, v.tags.len())).collect();
    assert_eq!(seen, [(&second, 0), (&first, 1)]);
    assert_eq!(all[1].tags, ["h/2026-12-21.1"]);
    let subject = git(&source, &["log", "-1", "--format=%s", &first.0]);
    assert_eq!(all[1].subject, subject.trim());
}

#[test]
fn the_plugins_in_a_version_say_what_they_are() {
    let (_tmp, source) = source();
    let versions = Versions::open(&source).unwrap();
    let none = commit(&source, &manifest("one", ""));
    assert_eq!(versions.installed(&none).unwrap(), []);
    let krate = |name: &str, toml: &str| {
        let krate = source.join("plugins").join(name);
        fs::create_dir_all(&krate).unwrap();
        fs::write(krate.join("Cargo.toml"), toml).unwrap();
    };
    krate(
        "tool-a",
        "[package]\nname = \"a\"\ndescription = \"A tool.\"\n",
    );
    // One that does not parse, and names that no `eft.toml` can use: git is
    // asked a line at a time, so a line's end in one would ask it twice.
    krate("odd", "not toml [");
    krate("two\nlines", "");
    krate(".hidden", "");
    // A built one, and what is no plugin.
    fs::write(source.join("plugins/built.wasm"), "x").unwrap();
    fs::write(source.join("plugins/README.md"), "x").unwrap();
    fs::create_dir_all(source.join("plugins/notes")).unwrap();
    fs::write(source.join("plugins/notes/a.md"), "x").unwrap();
    let all = commit(&source, &manifest("two", ""));
    // What is not committed is not in it.
    fs::write(source.join("plugins/late.wasm"), "x").unwrap();
    let plugin = |name: &str, path: &str, description: &str| versions::Installed {
        name: name.into(),
        path: path.into(),
        description: description.into(),
    };
    assert_eq!(
        versions.installed(&all).unwrap(),
        [
            plugin("built", "plugins/built.wasm", ""),
            plugin("odd", "plugins/odd", ""),
            plugin("tool-a", "plugins/tool-a", "A tool."),
        ]
    );
    // Git still answers what it is asked.
    assert_eq!(versions.manifest(&all).unwrap().model.name, "two");
    assert_eq!(versions.manifest(&none).unwrap().model.name, "one");

    // A file where the directory should be.
    fs::remove_dir_all(source.join("plugins")).unwrap();
    fs::write(source.join("plugins"), "100644 a.wasm\0 not a tree").unwrap();
    let file = commit(&source, &manifest("three", ""));
    assert_eq!(versions.installed(&file).unwrap(), []);
}

#[test]
fn the_graph_has_every_branch_with_what_each_commit_was_made_from() {
    let (_tmp, source) = source();
    let first = commit(&source, &manifest("one", ""));
    git(&source, &["checkout", "-q", "-b", "cand/x,y"]);
    let fork = commit(&source, &manifest("fork", ""));
    git(&source, &["checkout", "-q", "main"]);
    let second = commit(&source, &manifest("two", ""));
    git(
        &source,
        &["-c", "tag.gpgSign=false", "tag", "h/1", &second.0],
    );
    let versions = Versions::open(&source).unwrap();
    let all = versions.graph().unwrap();
    let of = |c: &Commit| all.iter().find(|v| &v.commit == c).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[2].commit, first);
    assert_eq!(of(&second).branches, ["main"]);
    assert_eq!(of(&second).tags, ["h/1"]);
    assert_eq!(of(&fork).parents, std::slice::from_ref(&first));
    assert_eq!(of(&fork).branches, ["cand/x,y"]);
    assert_eq!(
        (of(&first).parents.len(), of(&first).branches.len()),
        (0, 0)
    );

    // What is not committed, new files too, and nothing after it is.
    assert!(versions.changed(&source).unwrap().is_empty());
    fs::write(source.join("eft.toml"), "x").unwrap();
    fs::write(source.join("new.md"), "x").unwrap();
    assert_eq!(versions.changed(&source).unwrap(), ["eft.toml", "new.md"]);
    commit(&source, &manifest("three", ""));
    assert!(versions.changed(&source).unwrap().is_empty());
}

#[test]
fn a_setting_is_one_commit_on_main_and_touches_nothing_else() {
    let (_tmp, source) = source();
    fs::write(source.join("notes.md"), "one").unwrap();
    let first = commit(&source, &manifest("small", ""));
    // Other files that are not committed, one of them staged.
    fs::write(source.join("notes.md"), "two").unwrap();
    fs::write(source.join("new.md"), "new").unwrap();
    git(&source, &["add", "new.md"]);
    let versions = Versions::open(&source).unwrap();
    let name = |to: &str| Setting::Text(to.into());

    let set = versions.set(&["model", "name"], &name("large"), "Set the model");
    let set = set.unwrap().unwrap();
    assert_eq!(versions.head().unwrap(), set);
    assert_eq!(versions.manifest(&set).unwrap().model.name, "large");
    let latest = &versions.history().unwrap()[0];
    assert_eq!(latest.subject, "Set the model");
    assert_eq!(latest.parents, [first]);
    let files = git(&source, &["show", "--format=", "--name-only", "HEAD"]);
    assert_eq!(files, "eft.toml");
    // The file moved with it, and the others are as they were.
    let file = fs::read_to_string(source.join("eft.toml")).unwrap();
    assert_eq!(file, manifest("large", "").trim_end().to_string() + "\n");
    let left = git(&source, &["status", "--porcelain"]);
    assert_eq!(left, "A  new.md\n M notes.md");

    // The value it has makes no commit.
    let same = versions.set(&["model", "name"], &name("large"), "Again");
    assert_eq!(same.unwrap(), None);
    // Nor one that can't be read, nor over what you have not committed.
    let wrong = versions.set(&["model", "max_tokens"], &name("many"), "Wrong");
    assert!(matches!(wrong, Err(Error::Manifest(_))));
    fs::write(source.join("eft.toml"), manifest("mine", "")).unwrap();
    let e = versions
        .set(&["model", "name"], &name("x"), "Over")
        .unwrap_err();
    assert!(e.to_string().contains("not committed"), "{e}");
    assert_eq!(versions.head().unwrap(), set);
    let file = fs::read_to_string(source.join("eft.toml")).unwrap();
    assert_eq!(file, manifest("mine", ""));
}

#[test]
fn a_setting_is_not_changed_while_an_earlier_version_runs() {
    let (_tmp, source) = source();
    let first = commit(&source, &manifest("one", ""));
    let second = commit(&source, &manifest("two", ""));
    let versions = Versions::open(&source).unwrap();
    versions.rollback(&first.0).unwrap();
    let e = versions
        .set(&["model", "name"], &Setting::Text("x".into()), "Set")
        .unwrap_err();
    assert!(e.to_string().contains("`eft rollback main`"), "{e}");
    assert_eq!(versions.resolve("main").unwrap(), second);
    assert_eq!(versions.head().unwrap(), first);
}
