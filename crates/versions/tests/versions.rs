//! `Versions` against a git repo made for each test: which commit a name
//! is, and that `eft.toml` and the plugins are those of the commit asked
//! for, not those of `HEAD` or of the files in the source.
//!
//! The plugins are the default ones, built by `plugins/build.sh`, which
//! the plugins CI job runs before the tests that need them.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use event_log::{JsonlStore, LocalBlobStore, Log, line_digest};
use host::{Host, Limits};
use types::Commit;
use versions::{Error, Versions};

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
    git(&source, &["init", "-q"]);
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

    // A `.git` that is no repo: git says so when it is first asked.
    let other = tempfile::tempdir().unwrap();
    fs::create_dir(other.path().join(".git")).unwrap();
    let versions = Versions::open(other.path()).unwrap();
    for _ in 0..2 {
        let e = versions.head().err().unwrap();
        assert!(
            matches!(&e, Error::Source(why) if why.contains("stopped: fatal: not a git repo")),
            "{e}"
        );
    }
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
    // A file of a commit is not a commit, and a leading `-` is never an
    // option of git: it would read the last of these as one.
    // Nor is a name with a line end two names.
    let option = "--show-object-format=storage";
    for name in [
        "nope",
        "",
        "HEAD:eft.toml",
        "-h",
        "--all",
        option,
        "HEAD\nHEAD~1",
    ] {
        let e = versions.resolve(name).err().unwrap().to_string();
        assert_eq!(e, format!("the source: `{name}` names no commit"));
        assert_eq!(versions.head().unwrap(), two);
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
    let e = versions.manifest(&Commit("nope".into())).err().unwrap();
    assert!(matches!(e, Error::Source(_)), "{e}");
    let e = versions.manifest(&Commit("-h".into())).err().unwrap();
    assert_eq!(e.to_string(), "the source: `-h` names no commit");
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
    let root = tmp.path().join("store");
    let log = Arc::new(Log::new(Arc::new(JsonlStore::new(&root))));
    let blobs = Arc::new(LocalBlobStore::new(&root));
    let limits = Limits {
        fuel: 1_000_000_000,
        time_ms: 5_000,
        memory_bytes: 64 << 20,
    };
    let host = Host::new(log, blobs, limits).unwrap();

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
        let plugins = versions.plugins(commit, &host).unwrap();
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

    // A name that is no file of the commit, and one that is no name.
    let e = versions.plugins(&commit(&source, &manifest("m", "\"gone\"")), &host);
    let e = e.err().unwrap();
    assert!(
        matches!(&e, Error::Source(why) if why.contains("plugins/gone.wasm")),
        "{e}"
    );
    for name in ["../eft", ".hidden", "a/b", ""] {
        let tools = format!("\"{name}\"");
        let e = versions.plugins(&commit(&source, &manifest("m", &tools)), &host);
        let e = e.err().unwrap();
        assert!(
            matches!(&e, Error::Manifest(why) if why.ends_with("is not a plugin name")),
            "{name}: {e}"
        );
    }
    // A plugin of another kind in the slot.
    write("tool", &built("context-basic"));
    let e = versions.plugins(&commit(&source, &manifest("m", "\"tool\"")), &host);
    assert!(matches!(e, Err(Error::Plugin(name, _)) if name == "tool"));
}
