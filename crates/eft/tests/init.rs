//! `eft init`, run as the real binary with its own `HOME` in a temp dir,
//! so the real `~/.eft` and git config are never used. The source it makes
//! is loaded with `Harness::load`. eft embeds the default plugins when it
//! is built, so most tests need `plugins/build.sh` run first, as the
//! plugins CI job does.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use eft::Harness;
use gateway::{Secret, Secrets};
use tempfile::TempDir;
use types::Commit;

/// No secret: loading reads none.
struct NoSecrets;

impl Secrets for NoSecrets {
    fn resolve(&self, name: &str) -> Option<Secret> {
        panic!("resolved `{name}`")
    }
}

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

/// Loads the source at `home`, checks it is the commit at its `HEAD` and
/// that nothing is left uncommitted, and returns its `eft.toml`.
fn load(home: &Path) -> String {
    let source = home.join(".eft/source");
    let h = Harness::load(&source, None, Arc::new(NoSecrets)).unwrap();
    assert_eq!(*h.version(), Commit(git(&source, &["rev-parse", "HEAD"])));
    assert_eq!(git(&source, &["status", "--porcelain"]), "");
    fs::read_to_string(source.join("eft.toml")).unwrap()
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
    assert!(manifest.contains("\ncontext = [] "), "{manifest}");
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

/// The source holds what a plugin written later is built with, as eft's
/// own repo has it, and a crate in it is built.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn init_writes_what_a_crate_is_built_with() {
    let (_tmp, home) = home();
    let logs = home.join("logs");
    init(&home, &["--store", logs.to_str().unwrap()]);
    let manifest = load(&home);
    let source = home.join(".eft/source");
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let wit = |dir: PathBuf| {
        let file = |f: std::io::Result<fs::DirEntry>| {
            let f = f.unwrap();
            (f.file_name(), fs::read(f.path()).unwrap())
        };
        let mut files: Vec<_> = fs::read_dir(dir).unwrap().map(file).collect();
        files.sort();
        files
    };
    assert_eq!(wit(source.join("wit")), wit(repo.join("wit")));
    let pin = "rust-toolchain.toml";
    assert_eq!(
        fs::read(source.join(pin)).unwrap(),
        fs::read(repo.join(pin)).unwrap()
    );
    // They are part of the commit.
    let tracked = git(&source, &["ls-files", "wit", pin]);
    assert_eq!(tracked.lines().count(), wit(repo.join("wit")).len() + 1);

    // A crate with no dependency is built with them, and kept with the
    // log. It fills no slot, so it is no plugin.
    let dir = source.join("plugins/bare");
    fs::create_dir_all(dir.join("src")).unwrap();
    let package = "[package]\nname = \"bare\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                   [lib]\ncrate-type = [\"cdylib\"]\n\n[workspace]\n";
    fs::write(dir.join("Cargo.toml"), package).unwrap();
    let lock = "version = 4\n\n[[package]]\nname = \"bare\"\nversion = \"0.1.0\"\n";
    fs::write(dir.join("Cargo.lock"), lock).unwrap();
    fs::write(dir.join("src/lib.rs"), "").unwrap();
    let bound = manifest.replace("\ncontext = [] ", "\ncontext = [\"bare\"] ");
    assert_ne!(bound, manifest);
    fs::write(source.join("eft.toml"), bound).unwrap();
    git(&source, &["add", "."]);
    // As on a machine where git knows no name of yours.
    let me = ["-c", "user.name=t", "-c", "user.email=t@t"];
    let commit = [
        "-c",
        "commit.gpgSign=false",
        "commit",
        "-q",
        "-m",
        "A crate",
    ];
    git(&source, &[&me[..], &commit].concat());
    let e = Harness::load(&source, None, Arc::new(NoSecrets))
        .err()
        .unwrap();
    assert!(
        matches!(&e, eft::Error::Plugin(name, _) if name == "bare"),
        "{e}"
    );
    assert_eq!(fs::read_dir(logs.join("artifacts")).unwrap().count(), 1);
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
