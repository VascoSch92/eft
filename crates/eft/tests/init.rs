//! `eft init`, run as the real binary with its own `HOME` in a temp dir,
//! so the real `~/.eft` and git config are never used. The source it makes
//! is loaded by `eft run` with that `HOME` too: loading keeps the plugins'
//! components in the store, and `Harness::load` here would keep them in
//! yours. eft embeds the default plugins when it is built, so most tests
//! need `plugins/build.sh` run first, as the plugins CI job does.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use event_log::{JsonlStore, LocalBlobStore, Log};
use host::{Host, Limits};
use tempfile::TempDir;
use types::Commit;
use versions::Versions;

/// A temp dir to be `HOME`, as a canonical path.
fn home() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let path = fs::canonicalize(tmp.path()).unwrap();
    (tmp, path)
}

fn eft(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.args(args)
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME");
    cmd
}

fn init(home: &Path, args: &[&str]) -> Output {
    let out = eft(home, &[&["init"], args].concat()).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    out
}

/// Where `plugins/build.sh` leaves the components.
fn repo_components() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/target/components")
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// `eft run` at `home` with nothing to read, and a `rustc` that leaves
/// `home/built` and fails: a build asks it first where the compiler is.
fn run(home: &Path) -> Output {
    failing(&home.join("bin/rustc"), &home.join("built"));
    let path = std::env::var("PATH").unwrap();
    eft(home, &["run", "--plain"])
        .env("PATH", format!("{}:{path}", home.join("bin").display()))
        .current_dir(home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Loads the source at `home`, checks that no plugin was built for it,
/// that it is one commit and that nothing is left uncommitted, and returns
/// its `eft.toml`.
fn load(home: &Path) -> String {
    let source = home.join(".eft/source");
    let out = run(home);
    // It loaded: it goes on to the model's key, or to a conversation.
    let key = "the model's key, the secret `openai`, is not set";
    assert!(
        out.status.success() || stderr(&out).contains(key),
        "{out:?}"
    );
    assert!(!home.join("built").exists());
    assert_eq!(git(&source, &["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(git(&source, &["status", "--porcelain"]), "");
    fs::read_to_string(source.join("eft.toml")).unwrap()
}

/// The files below `dir`, each with its path in it. What a build, a
/// Finder or an editor leaves in a crate of eft's own repo is none of them.
fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn below(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if name == "target" || name.to_string_lossy().starts_with('.') {
                continue;
            }
            match entry.path() {
                path if path.is_dir() => below(&path, files),
                path => files.push(path),
            }
        }
    }
    let mut found = Vec::new();
    below(dir, &mut found);
    found.sort();
    let file = |f: PathBuf| {
        (
            f.strip_prefix(dir).unwrap().to_owned(),
            fs::read(&f).unwrap(),
        )
    };
    found.into_iter().map(file).collect()
}

/// Writes `$HOME/.gitconfig`.
fn gitconfig(home: &Path, config: &str) {
    fs::write(home.join(".gitconfig"), config).unwrap();
}

/// A script that leaves `marker` and fails.
fn failing(path: &Path, marker: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let script = format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display());
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn init_makes_a_source_that_loads_and_the_store() {
    let (_tmp, home) = home();
    let out = init(&home, &[]);
    assert!(out.stdout.is_empty());
    let said = stderr(&out);
    assert!(said.contains("eft secret set openai"), "{said}");
    assert!(said.contains("eft run"), "{said}");

    let manifest = load(&home);
    assert!(manifest.contains(r#"secret = "openai""#), "{manifest}");
    assert!(
        manifest.contains("\nmessages = \"context-basic\" "),
        "{manifest}"
    );
    assert!(
        manifest.contains("\ncontext = [\"context-agents-md\"] "),
        "{manifest}"
    );
    assert!(!manifest.contains("url ="), "{manifest}");
    assert!(
        manifest.contains("\nadapter = \"model-responses\" "),
        "{manifest}"
    );
    assert!(!manifest.contains("store ="), "{manifest}");
    // The token budget lets a turn make all its requests with a full context.
    let t: toml::Table = manifest.parse().unwrap();
    let n = |table: &str, key: &str| t[table][key].as_integer().unwrap();
    let request = n("model", "context_tokens") + n("model", "max_tokens");
    assert!(n("budget", "tokens") >= n("budget", "model_calls") * request);
    let dir = home.join(".eft");
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(dir.join("store").is_dir());
    let mut names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["source", "store"]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_second_init_is_refused_and_changes_nothing() {
    let (_tmp, home) = home();
    init(&home, &[]);
    let source = home.join(".eft/source");
    let head = git(&source, &["rev-parse", "HEAD"]);
    let manifest = fs::read(source.join("eft.toml")).unwrap();

    let out = eft(&home, &["init", "--model", "other"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("exists already"), "{out:?}");
    assert_eq!(git(&source, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read(source.join("eft.toml")).unwrap(), manifest);
    assert_eq!(fs::read_dir(home.join(".eft")).unwrap().count(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_failed_init_leaves_no_source() {
    let (_tmp, home) = home();
    // No git to run: init fails after it has written the files.
    let out = eft(&home, &["init"]).env("PATH", "").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("git"), "{out:?}");
    let names: Vec<_> = fs::read_dir(home.join(".eft"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["store"]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn init_needs_no_git_identity() {
    let (_tmp, home) = home();
    // git guesses no name or email from the machine.
    gitconfig(&home, "[user]\n\tuseConfigOnly = true\n");
    init(&home, &[]);
    load(&home);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn init_signs_nothing_with_signing_turned_on() {
    let (_tmp, home) = home();
    let (gpg, signed) = (home.join("gpg"), home.join("signed"));
    failing(&gpg, &signed);
    gitconfig(
        &home,
        &format!(
            "[commit]\n\tgpgSign = true\n[gpg]\n\tprogram = {}\n",
            gpg.display()
        ),
    );
    init(&home, &[]);
    load(&home);
    assert!(!signed.exists());
    let commit = git(&home.join(".eft/source"), &["cat-file", "commit", "HEAD"]);
    assert!(!commit.contains("gpgsig"), "{commit}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn init_runs_none_of_your_hooks_or_templates() {
    let (_tmp, home) = home();
    let ran = home.join("ran");
    for hook in ["pre-commit", "commit-msg", "post-commit"] {
        failing(&home.join("hooks").join(hook), &ran);
        failing(&home.join("template/hooks").join(hook), &ran);
    }
    fs::write(home.join("template/description"), "from the template").unwrap();
    gitconfig(
        &home,
        &format!(
            "[core]\n\thooksPath = {}\n[init]\n\ttemplateDir = {}\n",
            home.join("hooks").display(),
            home.join("template").display()
        ),
    );
    init(&home, &[]);
    load(&home);
    assert!(!ran.exists());
    let git_dir = home.join(".eft/source/.git");
    assert!(!git_dir.join("hooks").exists());
    assert!(!git_dir.join("description").exists());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn init_ignores_git_dir() {
    let (_tmp, home) = home();
    let other = home.join("other");
    fs::create_dir(&other).unwrap();
    git(&other, &["init", "-q"]);
    let out = eft(&home, &["init"])
        .env("GIT_DIR", other.join(".git"))
        .env("GIT_WORK_TREE", &other)
        .env("GIT_INDEX_FILE", other.join(".git/index"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    load(&home);
    // The other repo has no commit and nothing added.
    let head = Command::new("git")
        .arg("-C")
        .arg(&other)
        .args(["rev-parse", "--verify", "-q", "HEAD"])
        .output()
        .unwrap();
    assert!(!head.status.success());
    assert!(!other.join(".git/index").exists());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_local_url_writes_no_key() {
    let (_tmp, home) = home();
    let url = "http://localhost:11434/v1/chat/completions";
    let out = init(&home, &["--model", "llama3.2", "--url", url]);
    assert!(!stderr(&out).contains("eft secret"), "{out:?}");
    let manifest = load(&home);
    assert!(manifest.contains(r#"name = "llama3.2""#), "{manifest}");
    assert!(manifest.contains(&format!("url = \"{url}\"")), "{manifest}");
    assert!(!manifest.contains("key ="), "{manifest}");
    assert!(
        manifest.contains("\nadapter = \"model-http\" "),
        "{manifest}"
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_store_elsewhere_is_written_in_the_manifest() {
    let (_tmp, home) = home();
    let logs = home.join("logs");
    init(&home, &["--store", logs.to_str().unwrap()]);
    let manifest = load(&home);
    assert!(
        manifest.contains(&format!("store = \"{}\"", logs.display())),
        "{manifest}"
    );
    assert!(logs.is_dir());
    assert!(!home.join(".eft/store").exists());
}

/// The default plugins.
const DEFAULTS: &[&str] = &[
    "attrib-trace",
    "context-agents-md",
    "context-basic",
    "context-skills",
    "env-snapshot",
    "grade-tests",
    "model-http",
    "model-responses",
    "policy-base",
    "resolve-first",
    "sample-failures",
    "search-policy",
    "task-original",
    "tool-agent",
    "tool-fetch",
    "tool-fs",
    "tool-mcp",
    "tool-shell",
    "verify-tests",
];

/// The source holds each default plugin as its crate and what a crate is
/// built with, all as eft's own repo has them, and no built file.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn init_writes_the_plugins_as_crates_and_what_a_crate_is_built_with() {
    let (_tmp, home) = home();
    init(&home, &[]);
    let source = home.join(".eft/source");
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let pin = "rust-toolchain.toml";
    let mut whole = vec![".gitignore".into(), "eft.toml".into(), pin.to_string()];
    for name in DEFAULTS {
        let krate = files(&repo.join("plugins").join(name));
        assert!(krate.iter().any(|(f, _)| f.ends_with("Cargo.lock")));
        assert_eq!(files(&source.join("plugins").join(name)), krate, "{name}");
        let file = |(f, _): &(PathBuf, _)| format!("plugins/{name}/{}", f.display());
        whole.extend(krate.iter().map(file));
    }
    let wit = files(&repo.join("wit"));
    assert_eq!(files(&source.join("wit")), wit);
    whole.extend(wit.iter().map(|(f, _)| format!("wit/{}", f.display())));
    assert_eq!(
        fs::read(source.join(pin)).unwrap(),
        fs::read(repo.join(pin)).unwrap()
    );
    // That is the whole commit: no built file is in it.
    whole.sort();
    let tracked = git(&source, &["ls-files"]);
    assert_eq!(tracked.lines().collect::<Vec<_>>(), whole);
}

/// A default plugin is not built while it is as eft ships it: eft keeps
/// the component it has. One that you changed is built.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_default_plugin_is_built_only_once_it_is_changed() {
    let (_tmp, home) = home();
    init(&home, &[]);
    load(&home);
    let kept = home.join(".eft/store/artifacts");
    // One component for each plugin that `eft.toml` binds, each as
    // `plugins/build.sh` built it.
    let shipped = files(&repo_components());
    let components = files(&kept);
    assert_eq!(components.len(), 7);
    for (_, component) in &components {
        assert!(shipped.iter().any(|(_, s)| s == component));
    }

    let source = home.join(".eft/source");
    let lib = source.join("plugins/policy-base/src/lib.rs");
    let mut text = fs::read_to_string(&lib).unwrap();
    text.push_str("// Changed.\n");
    fs::write(&lib, text).unwrap();
    let commit = ["commit.gpgSign=false", "commit", "-qam", "Change a plugin"];
    git(
        &source,
        &[
            &["-c", "user.name=t", "-c", "user.email=t@t", "-c"],
            &commit[..],
        ]
        .concat(),
    );
    let out = run(&home);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("plugin `policy-base` was not built"),
        "{out:?}"
    );
    assert!(home.join("built").exists());
}

/// What eft ships for a default plugin is what its crate in the source
/// builds into, byte for byte: a source is the same agent with the
/// component eft has and with the one built from it.
#[test]
#[ignore = "needs the components from plugins/build.sh, and builds each default plugin"]
fn the_source_that_init_writes_builds_into_what_eft_ships() {
    let (_tmp, home) = home();
    init(&home, &[]);
    // Both model adapters, the skills, the MCP tool and the
    // sub-agents, so that every plugin is loaded
    // but those that train the agent.
    let source = home.join(".eft/source");
    let manifest = fs::read_to_string(source.join("eft.toml")).unwrap();
    let mut all = manifest;
    for (from, to) in [
        (
            "\nmodels = [\"model-responses\"]",
            "\nmodels = [\"model-responses\", \"model-http\"]",
        ),
        (
            "[\"context-agents-md\"]",
            "[\"context-agents-md\", \"context-skills\"]",
        ),
        (
            "\"tool-fetch\"]",
            "\"tool-fetch\", \"tool-mcp\", \"tool-agent\"]",
        ),
    ] {
        assert!(all.contains(from), "{all}");
        all = all.replace(from, to);
    }
    fs::write(source.join("eft.toml"), all).unwrap();
    let commit = ["commit.gpgSign=false", "commit", "-qam", "Every plugin"];
    git(
        &source,
        &[
            &["-c", "user.name=t", "-c", "user.email=t@t", "-c"],
            &commit[..],
        ]
        .concat(),
    );

    // What eft keeps without a build.
    let out = run(&home);
    assert!(stderr(&out).contains("is not set"), "{out:?}");
    assert!(!home.join("built").exists());
    let shipped = files(&home.join(".eft/store/artifacts"));
    assert_eq!(shipped.len(), DEFAULTS.len() - 8);

    // What the source builds into, when nothing is shipped.
    let root = home.join("logs");
    let log = Arc::new(Log::new(Arc::new(JsonlStore::new(&root))));
    let limits = Limits {
        fuel: 1_000_000_000,
        time_ms: 5_000,
        memory_bytes: 64 << 20,
    };
    let host = Host::new(log, Arc::new(LocalBlobStore::new(&root)), limits).unwrap();
    let head = Commit(git(&source, &["rev-parse", "HEAD"]));
    let versions = Versions::open(&source).unwrap();
    let built = home.join("from-source");
    versions.plugins(&head, &host, &built, &[]).unwrap();
    assert!(
        files(&built) == shipped,
        "a build differs from what eft ships"
    );
    let components = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/target/components");
    for name in [
        "attrib-trace",
        "grade-tests",
        "resolve-first",
        "sample-failures",
        "search-policy",
        "verify-tests",
    ] {
        let (_, bytes) = versions.plugin(&head, name, &built, &[]).unwrap();
        let ships = fs::read(components.join(format!("{}.wasm", name.replace('-', "_"))));
        assert!(bytes == ships.unwrap(), "{name}");
    }
}

#[test]
fn a_url_neither_https_nor_local_is_a_usage_error() {
    let (_tmp, home) = home();
    let out = eft(&home, &["init", "--url", "http://example.com/v1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("use https, or http to this machine"),
        "{out:?}"
    );
    assert!(!home.join(".eft").exists());
}

#[test]
fn a_url_needs_a_model() {
    let (_tmp, home) = home();
    let out = eft(&home, &["init", "--url", "https://example.com/v1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("--model <NAME>"), "{out:?}");
    assert!(!home.join(".eft").exists());
}

#[test]
fn without_the_plugins_init_says_how_to_get_them() {
    // eft embeds the plugins it found when it was built; this checks the
    // build without them.
    let built = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../plugins/target/components"
    );
    if Path::new(built).exists() {
        return;
    }
    let (_tmp, home) = home();
    let out = eft(&home, &["init"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("run plugins/build.sh"), "{out:?}");
    assert!(!home.join(".eft").exists());
}
