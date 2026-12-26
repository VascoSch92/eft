//! The gateway against the issue's "done when": writes outside the claims
//! are refused, a stale write fails loudly, and no secret value appears in
//! any event or blob. Also: a listing and a search stay in the directory
//! they claim, and a claim to a directory reads no name that often holds
//! secrets.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use event_log::{BlobStore, EventDraft, JsonlStore, LocalBlobStore, LogStore};
use gateway::{
    CUT, CUT_HEADER, Command, DirEntry, EntryKind, Gateway, GatewayError, HttpRequest, LINE_LIMIT,
    Listing, Live, Match, OUTPUT_LIMIT, Piece, Pipe, Secret, SecretHeader, Secrets,
    UnconfinedBackend,
};
use kernel::{Action, Budget, Grant, Proposal, ToolOutput, Turn, TurnInput};
use types::{BlobRef, By, CallId, Claims, ConversationId, Decision, Digest, Retention, Risk};

const TS: &str = "2026-12-03T10:15:02.123Z";

struct Vault(HashMap<&'static str, &'static str>);

impl Secrets for Vault {
    fn resolve(&self, name: &str) -> Option<Secret> {
        self.0.get(name).map(|v| Secret::new(*v))
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

fn gateway() -> Gateway {
    let vault = Vault(HashMap::from([
        ("api", "s3cr3t-api-value"),
        ("model", "s3cr3t-model-key"),
    ]));
    Gateway::new(Box::new(UnconfinedBackend), Box::new(vault)).unwrap()
}

fn claims(reads: &[&str], writes: &[&str]) -> Claims {
    Claims {
        reads: reads.iter().map(|k| k.to_string()).collect(),
        writes: writes.iter().map(|k| k.to_string()).collect(),
        risk: Risk::Destructive,
    }
}

fn no_args() -> BlobRef {
    BlobRef {
        blob: Digest(format!("sha256:{}", "0".repeat(64))),
        size: 0,
    }
}

/// Drives `turn` until `call` runs, appending its events with `append`,
/// which returns each event's seq.
fn run(turn: &mut Turn, p: Proposal, mut append: impl FnMut(Action) -> u64) -> Grant {
    let mut actions = turn.on(TurnInput::Propose(vec![p])).unwrap();
    while !actions.is_empty() {
        let mut next = Vec::new();
        for a in actions {
            let input = match a {
                Action::Append { .. } => TurnInput::Durable(append(a)),
                Action::CollectVotes(id) => TurnInput::Voted(id, vec![]),
                Action::Run(g) => return g,
                Action::AskUser(_) => unreachable!("the base allows"),
            };
            next.extend(turn.on(input).unwrap());
        }
        actions = next;
    }
    unreachable!("the call was never granted")
}

fn limits() -> kernel::GateSettings {
    kernel::GateSettings {
        base: Decision::Allow,
        ask_ms: 1_000,
    }
}

/// A turn running one call with `claims`, and its grant.
fn grant(claims: Claims) -> (Turn, Grant) {
    grant_in(1, claims)
}

/// The same, in the turn that the event at `start` began.
fn grant_in(start: u64, claims: Claims) -> (Turn, Grant) {
    let mut turn = Turn::new(ConversationId("c".into()), start, limits(), 0);
    let p = Proposal {
        call: CallId("1".into()),
        tool: "t".into(),
        args: no_args(),
        claims: Some(claims),
    };
    let mut seq = start;
    let g = run(&mut turn, p, |_| {
        seq += 1;
        seq
    });
    (turn, g)
}

/// A canonical temporary directory, and a path in it.
fn dir() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let path = fs::canonicalize(d.path()).unwrap();
    (d, path)
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn file(p: &Path) -> String {
    format!("file:{}", s(p))
}

fn not_granted<T: std::fmt::Debug>(r: Result<T, GatewayError>) -> bool {
    matches!(r, Err(GatewayError::NotGranted(_)))
}

/// What a context plugin names is read with no grant, so the gateway alone
/// keeps it to files of the workspace that hold no secrets.
#[cfg(unix)]
#[test]
fn a_workspace_file_is_read_only_inside_it_and_never_a_secret_or_a_pipe() {
    use std::os::unix::fs::symlink;
    let gw = gateway();
    let (_d, dir) = dir();
    let work = dir.join("work");
    fs::create_dir_all(work.join("docs")).unwrap();
    fs::write(dir.join("outside.md"), "o").unwrap();
    fs::write(work.join("docs/a.md"), "0123456789").unwrap();
    fs::write(work.join(".env"), "KEY=1").unwrap();
    symlink("docs/a.md", work.join("AGENTS.md")).unwrap();
    symlink("../outside.md", work.join("out.md")).unwrap();
    symlink(".env", work.join("env.md")).unwrap();
    symlink("nothing", work.join("dangling.md")).unwrap();
    fs::create_dir(work.join(".eft")).unwrap();
    fs::write(work.join(".eft/log.jsonl"), "{}").unwrap();
    symlink(".eft/log.jsonl", work.join("log.md")).unwrap();
    let pipe = process::Command::new("mkfifo")
        .arg(work.join("pipe"))
        .status();
    assert!(pipe.unwrap().success());

    let read = |path: &str| gw.workspace_file(s(&work), path, 4);
    // The start of the file, and how much comes after it.
    for path in ["docs/a.md", "AGENTS.md"] {
        assert_eq!(read(path).unwrap(), Some((b"0123".to_vec(), 6)), "{path}");
    }
    for path in ["none.md", "none/a.md", "docs/a.md/b", "dangling.md"] {
        assert_eq!(read(path).unwrap(), None, "{path}");
    }
    let absolute = work.join("docs/a.md");
    let refused = [
        "",
        "../outside.md",
        "docs/../../outside.md",
        s(&absolute),
        "out.md",
        ".env",
        "env.md",
        "log.md",
        "docs",
        "pipe",
    ];
    for path in refused {
        assert!(not_granted(read(path)), "{path}");
    }
    // The tests run in the crate's directory, which has a Cargo.toml.
    for (root, path) in [("", "Cargo.toml"), (".", "Cargo.toml"), ("/", "etc/hosts")] {
        assert!(not_granted(gw.workspace_file(root, path, 4)), "{root}");
    }
    // A fresh run reads only below its own directory.
    let bound = gateway().with_bounds(s(&work), &[]);
    let read = |root: &Path, path: &str| bound.workspace_file(s(root), path, 4);
    assert!(read(&work, "AGENTS.md").unwrap().is_some());
    assert!(not_granted(read(&dir, "outside.md")));
}

/// The files that a context plugin's pattern matches: in the workspace, and
/// in the home folder only the skills, for a gateway that was given one.
#[cfg(unix)]
#[test]
fn a_pattern_matches_files_in_the_workspace_and_only_skills_at_home() {
    use std::os::unix::fs::symlink;
    let (_d, dir) = dir();
    let (work, home) = (dir.join("work"), dir.join("home"));
    let skill = |root: &Path, name: &str| {
        let at = root.join("skills").join(name);
        fs::create_dir_all(&at).unwrap();
        fs::write(at.join("SKILL.md"), format!("{name}, a skill")).unwrap();
    };
    for name in ["b", "a", ".trash"] {
        skill(&work, name);
    }
    fs::create_dir(work.join("skills/empty")).unwrap();
    fs::write(work.join("skills/README.md"), "r").unwrap();
    skill(&dir, "outside");
    symlink(dir.join("skills/outside"), work.join("skills/out")).unwrap();
    skill(&home, "h");
    skill(&home, "secrets");
    fs::write(home.join("diary.md"), "d").unwrap();
    symlink("h", home.join("skills/link")).unwrap();
    fs::create_dir(home.join("skills/trick")).unwrap();
    symlink("../../diary.md", home.join("skills/trick/SKILL.md")).unwrap();

    let gw = gateway().with_home(Some(&home));
    let find = |gw: &Gateway, pattern: &str, most: usize| {
        let found = gw.matching_files(s(&work), pattern, 4, most).unwrap();
        let of = found.files.into_iter().map(|f| {
            let read = f.read.map(|r| (r.real, r.data, r.left_out));
            (f.path, read.ok())
        });
        (of.collect::<Vec<_>>(), found.more)
    };
    let hit = |path: &str, real: &Path, data: &str, left_out: u64| {
        let read = (s(real).to_string(), data.as_bytes().to_vec(), left_out);
        (path.to_string(), Some(read))
    };
    let a = hit(
        "skills/a/SKILL.md",
        &work.join("skills/a/SKILL.md"),
        "a, a",
        6,
    );
    let b = hit(
        "skills/b/SKILL.md",
        &work.join("skills/b/SKILL.md"),
        "b, a",
        6,
    );
    let out = ("skills/out/SKILL.md".to_string(), None);
    let pattern = "skills/*/SKILL.md";
    assert_eq!(find(&gw, pattern, 9), (vec![a.clone(), b, out], false));
    assert_eq!(find(&gw, pattern, 1), (vec![a], true));
    assert_eq!(find(&gw, "none/*/SKILL.md", 9), (vec![], false));
    let readme = hit("skills/README.md", &work.join("skills/README.md"), "r", 0);
    assert_eq!(find(&gw, "*/README.md", 9), (vec![readme], false));

    let real = home.join("skills/h/SKILL.md");
    let at_home = vec![
        hit("~/skills/h/SKILL.md", &real, "h, a", 6),
        hit("~/skills/link/SKILL.md", &real, "h, a", 6),
        ("~/skills/secrets/SKILL.md".to_string(), None),
        ("~/skills/trick/SKILL.md".to_string(), None),
    ];
    assert_eq!(find(&gw, "~/skills/*/SKILL.md", 9), (at_home, false));
    // As in a fresh run.
    assert_eq!(find(&gateway(), "~/skills/*/SKILL.md", 9), (vec![], false));

    let refused = [
        "~/diary.md",
        "~/*",
        "~/../skills/*/SKILL.md",
        "../skills/*/SKILL.md",
        "*/*/SKILL.md",
    ];
    for pattern in refused {
        let found = gw.matching_files(s(&work), pattern, 4, 9);
        assert!(
            found.is_err_and(|e| matches!(e, GatewayError::NotGranted(_))),
            "{pattern}"
        );
    }
}

#[test]
fn writes_outside_the_claims_are_refused() {
    let gw = gateway();
    let (_d, dir) = dir();
    let (a, b) = (dir.join("a"), dir.join("b"));
    let sub = dir.join("sub");
    fs::create_dir(&sub).unwrap();

    // A claim on another file, or only to read this one.
    let (turn, g) = grant(claims(&[], &[&file(&a)]));
    assert!(not_granted(gw.write_file(&turn, &g, s(&b), b"x", None)));
    let (turn, g) = grant(claims(&[&file(&b)], &[]));
    assert!(not_granted(gw.write_file(&turn, &g, s(&b), b"x", None)));
    assert!(!b.exists());

    // A directory covers what is below it, and nothing beside it.
    let (turn, g) = grant(claims(&[], &[&format!("dir:{}/", s(&sub))]));
    assert!(not_granted(gw.write_file(&turn, &g, s(&b), b"x", None)));
    assert!(
        gw.write_file(&turn, &g, s(&sub.join("c")), b"x", None)
            .is_ok()
    );

    // A call that declared nothing can't write at all.
    let (turn, g) = grant(kernel::undeclared());
    assert!(not_granted(gw.write_file(&turn, &g, s(&b), b"x", None)));
    assert!(!b.exists());

    // The claimed file, and the workspace.
    let (turn, g) = grant(claims(&[], &[&file(&a)]));
    assert!(gw.write_file(&turn, &g, s(&a), b"x", None).is_ok());
    let (turn, g) = grant(claims(&[], &["workspace:*"]));
    assert!(gw.write_file(&turn, &g, s(&b), b"x", None).is_ok());
}

#[test]
fn reads_outside_the_claims_are_refused() {
    let gw = gateway();
    let (_d, dir) = dir();
    let (a, b) = (dir.join("a"), dir.join("b"));
    fs::write(&a, b"a").unwrap();
    fs::write(&b, b"b").unwrap();
    let (turn, g) = grant(claims(&[&file(&a)], &[]));
    assert!(not_granted(gw.read_file(&turn, &g, s(&b))));
    assert_eq!(gw.read_file(&turn, &g, s(&a)).unwrap().0, b"a");
    // A write claim covers a read.
    let (turn, g) = grant(claims(&[], &[&file(&b)]));
    assert_eq!(gw.read_file(&turn, &g, s(&b)).unwrap().0, b"b");
}

fn dir_key(p: &Path) -> String {
    format!("dir:{}/", s(p))
}

fn entry(name: &str, kind: EntryKind) -> DirEntry {
    DirEntry {
        name: name.into(),
        kind,
    }
}

fn found(path: &str, line: u64, text: &str) -> Match {
    Match {
        path: path.into(),
        line,
        text: text.into(),
    }
}

#[test]
fn a_listing_and_a_search_need_a_claim_to_read_their_directory() {
    let gw = gateway();
    let (_d, dir) = dir();
    let sub = dir.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("a"), "needle\n").unwrap();

    // No claim, or one on a file in it, a directory beside it or below it.
    for claim in [
        claims(&[], &[]),
        claims(&[&file(&sub.join("a"))], &[]),
        claims(&[&dir_key(&dir.join("other"))], &[]),
        claims(&[&dir_key(&sub.join("deep"))], &[]),
    ] {
        let (turn, g) = grant(claim.clone());
        assert!(not_granted(gw.list_dir(&turn, &g, s(&sub), 9)), "{claim:?}");
        let searched = gw.search_text(&turn, &g, s(&sub), "needle", 9);
        assert!(not_granted(searched), "{claim:?}");
    }
    // A claim on the directory or on one above it, to read or to write.
    for claim in [
        claims(&[&dir_key(&sub)], &[]),
        claims(&[&dir_key(&dir)], &[]),
        claims(&[], &[&dir_key(&sub)]),
        claims(&[], &["workspace:*"]),
    ] {
        let (turn, g) = grant(claim.clone());
        let listed = gw.list_dir(&turn, &g, s(&sub), 9).unwrap();
        assert_eq!(listed.entries, [entry("a", EntryKind::File)], "{claim:?}");
        let searched = gw.search_text(&turn, &g, s(&sub), "needle", 9).unwrap();
        assert_eq!(searched.matches, [found("a", 1, "needle")], "{claim:?}");
    }
    // After its call finished.
    let (mut turn, g) = grant(claims(&[&dir_key(&sub)], &[]));
    turn.on(TurnInput::Finished(g.call().clone(), Err("done".into())))
        .unwrap();
    assert!(not_granted(gw.list_dir(&turn, &g, s(&sub), 9)));
    assert!(not_granted(gw.search_text(&turn, &g, s(&sub), "needle", 9)));
}

#[test]
fn a_listing_leaves_out_secrets_and_names_a_link_without_following_it() {
    let gw = gateway();
    let (_d, dir) = dir();
    let (_o, outside) = self::dir();
    fs::create_dir(dir.join("a")).unwrap();
    fs::write(outside.join("far"), "far").unwrap();
    for name in ["b.txt", ".env", "ID_RSA", "tls.pem"] {
        fs::write(dir.join(name), "x").unwrap();
    }
    std::os::unix::fs::symlink(&outside, dir.join("out")).unwrap();
    std::os::unix::fs::symlink(outside.join("far"), dir.join("far")).unwrap();

    let (turn, g) = grant(claims(&[&dir_key(&dir)], &[]));
    let all = [
        entry("a", EntryKind::Dir),
        entry("b.txt", EntryKind::File),
        entry("far", EntryKind::Symlink),
        entry("out", EntryKind::Symlink),
    ];
    let listed = |path: &str, limit| gw.list_dir(&turn, &g, path, limit);
    assert_eq!(
        listed(s(&dir), 9).unwrap(),
        Listing {
            entries: all.to_vec(),
            more: 0,
            hidden: 3
        }
    );
    // A `/` at its end names the same directory.
    assert_eq!(listed(&format!("{}/", s(&dir)), 9).unwrap().entries, all);
    // The first by name, and how many come after them.
    assert_eq!(
        listed(s(&dir), 1).unwrap(),
        Listing {
            entries: all[..1].to_vec(),
            more: 3,
            hidden: 3
        }
    );
    // No path leads through a link, or anywhere that is not canonical.
    let (turn, g) = grant(claims(&[], &["workspace:*"]));
    for path in [
        s(&dir.join("out")).to_string(),
        format!("{}/a/..", s(&dir)),
        format!("{}/./a", s(&dir)),
        format!("{}//a", s(&dir)),
        "a".to_string(),
    ] {
        assert!(not_granted(gw.list_dir(&turn, &g, &path, 9)), "{path}");
        let searched = gw.search_text(&turn, &g, &path, "far", 9);
        assert!(not_granted(searched), "{path}");
    }
    // A file is not a directory, and nothing is not one either.
    for path in [dir.join("b.txt"), dir.join("none")] {
        let listed = gw.list_dir(&turn, &g, s(&path), 9);
        assert!(matches!(listed, Err(GatewayError::Failed(_))), "{path:?}");
    }
}

#[test]
fn a_search_stays_in_its_directory_and_skips_secrets_and_binary_files() {
    let gw = gateway();
    let (_d, dir) = dir();
    let (_o, outside) = self::dir();
    for sub in ["sub", ".ssh", "sub/secrets"] {
        fs::create_dir(dir.join(sub)).unwrap();
    }
    let long = "x".repeat(LINE_LIMIT - 1);
    let files: [(&str, &[u8]); 9] = [
        ("a.txt", b"needle one\nnothing\nthe needle"),
        ("sub/b.txt", b"x\r\ntwo needles: needle\r\n"),
        // Not UTF-8, and a line too long to return whole.
        ("sub/c.txt", b"caf\xe9 needle\n"),
        (
            "sub/d.txt",
            &[long.as_bytes(), "\u{e9} needle\n".as_bytes()].concat(),
        ),
        // Binary: a NUL near its start.
        ("e.bin", b"\0needle\n"),
        // Names that often hold secrets, a file and what is in a directory.
        (".env", b"needle\n"),
        (".ssh/config", b"needle\n"),
        ("sub/secrets/x.txt", b"needle\n"),
        ("sub/server.KEY", b"needle\n"),
    ];
    for (path, content) in files {
        fs::write(dir.join(path), content).unwrap();
    }
    // Links to a file and to a directory outside, and to a `.gitignore`
    // there that would hide `a.txt`.
    fs::write(outside.join("far.txt"), "needle\n").unwrap();
    fs::write(outside.join("ignore"), "a.txt\n").unwrap();
    std::os::unix::fs::symlink(outside.join("far.txt"), dir.join("far.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("sub/out")).unwrap();
    std::os::unix::fs::symlink(outside.join("ignore"), dir.join(".gitignore")).unwrap();

    let (turn, g) = grant(claims(&[&dir_key(&dir)], &[]));
    let all = [
        found("a.txt", 1, "needle one"),
        found("a.txt", 3, "the needle"),
        found("sub/b.txt", 2, "two needles: needle"),
        found("sub/c.txt", 1, "caf\u{fffd} needle"),
        // Cut before the character that doesn't fit whole.
        found("sub/d.txt", 1, &long),
    ];
    let search = |text: &str, limit| gw.search_text(&turn, &g, s(&dir), text, limit);
    let m = search("needle", 9).unwrap();
    assert_eq!(m.matches, all);
    assert_eq!((m.cut, m.hidden), (false, 4));
    // Case counts, and the text is no pattern.
    assert_eq!(search("Needle", 9).unwrap().matches, []);
    assert_eq!(search(".eedle", 9).unwrap().matches, []);
    // At the limit the search stops and says there is more.
    let m = search("needle", 2).unwrap();
    assert_eq!(m.matches, all[..2]);
    assert!(m.cut);
    assert!(!search("needle", 5).unwrap().cut);
    // Below a directory, paths are given from it.
    let (turn, g) = grant(claims(&[&dir_key(&dir.join("sub"))], &[]));
    let m = gw.search_text(&turn, &g, s(&dir.join("sub")), "two", 9);
    assert_eq!(
        m.unwrap().matches,
        [found("b.txt", 2, "two needles: needle")]
    );
    for text in ["", "a\nb"] {
        let m = gw.search_text(&turn, &g, s(&dir.join("sub")), text, 9);
        assert!(matches!(m, Err(GatewayError::Failed(_))), "{text:?}");
    }
}

/// What git prints for `args` in `dir`, given `input`, with no settings
/// but the repository's own, and with `core.ignoreCase` off: git turns it
/// on where the file system ignores case, and a search never ignores it.
fn git(dir: &Path, args: &[&str], input: &[u8]) -> Vec<u8> {
    let mut child = process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.excludesFile=", "-c", "core.ignoreCase=false"])
        .args(args)
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(process::Stdio::piped())
        .stdout(process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    // `check-ignore` exits with 1 when it names nothing.
    assert!(
        matches!(out.status.code(), Some(0 | 1)),
        "{args:?}: {out:?}"
    );
    out.stdout
}

#[test]
fn a_search_skips_what_gitignore_names_as_git_does() {
    let gw = gateway();
    let (_d, dir) = dir();
    let ignores = [
        (
            ".gitignore",
            "# a comment\n\
             *.log\n!keep.log\n\
             build/\n!build/keep.txt\nonly_dir/\n\
             /doc/*.txt\n\
             tmp[0-9]\ntmp[!0-9A-Z]\nfile?.dat\n*.py[co]\n[]x]y\n\
             a\\ b\n\\#hash\n\\!bang\ntrail.txt   \n   \n\
             deep/**/leaf\nvendor/**\nfoo/**/baz\n**/three.txt\nq**z\n\
             src/gen/*\n!src/gen/keep.rs\n\
             mid/dle\n",
        ),
        ("sub/.gitignore", "!b.log\n/c.tmp\n*.md\n"),
        ("sub/inner/.gitignore", "!keep.md\n"),
    ];
    let files = [
        "a.log",
        "keep.log",
        "b.txt",
        "build/keep.txt",
        "build/out.txt",
        "src/build/x.rs",
        "only_dir",
        "nested/only_dir/f",
        "doc/a.txt",
        "doc/sub/a.txt",
        "x/doc/a.txt",
        "tmp1",
        "tmpA",
        "tmp-",
        "file1.dat",
        "file10.dat",
        "lib/x.py",
        "lib/x.pyc",
        "lib/x.pyo",
        "]y",
        "xy",
        "zy",
        "a b",
        "#hash",
        "!bang",
        "trail.txt",
        "deep/leaf",
        "deep/a/b/c/leaf",
        "other/deep/leaf",
        "vendor/x/y",
        "foo/baz",
        "foo/bar/baz",
        "bar/baz",
        "one/three.txt",
        "one/two/three.txt",
        "qqz",
        "q/z",
        "src/main.rs",
        "src/gen/a.rs",
        "src/gen/keep.rs",
        "src/gen/deep/b.rs",
        "mid/dle",
        "up/mid/dle",
        "sub/a.log",
        "sub/b.log",
        "sub/c.tmp",
        "sub/a.md",
        "sub/inner/c.tmp",
        "sub/inner/a.md",
        "sub/inner/keep.md",
    ];
    for path in files {
        fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
        fs::write(dir.join(path), "needle\n").unwrap();
    }
    for (path, lines) in ignores {
        fs::write(dir.join(path), lines).unwrap();
    }
    git(&dir, &["init", "-q"], b"");
    let ignored = git(
        &dir,
        &["check-ignore", "--no-index", "-z", "--stdin"],
        files.join("\0").as_bytes(),
    );
    let ignored: BTreeSet<&str> = std::str::from_utf8(&ignored)
        .unwrap()
        .split_terminator('\0')
        .collect();
    let kept: BTreeSet<&str> = files.into_iter().filter(|f| !ignored.contains(f)).collect();
    // git ignores some of them and keeps the others.
    assert!(ignored.len() > 20 && kept.len() > 15, "{ignored:?}");

    let (turn, g) = grant(claims(&[&dir_key(&dir)], &[]));
    let m = gw.search_text(&turn, &g, s(&dir), "needle", 99).unwrap();
    let searched: BTreeSet<&str> = m.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(searched, kept);
    // `.git` is not searched, for its name.
    assert_eq!((m.cut, m.hidden), (false, 1));

    // A `.gitignore` above the directory searched is not read: the claim
    // doesn't cover it.
    let (turn, g) = grant(claims(&[&dir_key(&dir.join("lib"))], &[]));
    let m = gw.search_text(&turn, &g, s(&dir.join("lib")), "needle", 99);
    let searched: Vec<String> = m.unwrap().matches.into_iter().map(|m| m.path).collect();
    assert_eq!(searched, ["x.py", "x.pyc", "x.pyo"]);
}

#[test]
fn a_claim_to_a_directory_reads_no_name_that_often_holds_secrets() {
    let gw = gateway();
    let (_d, dir) = dir();
    for sub in ["sub", ".ssh"] {
        fs::create_dir(dir.join(sub)).unwrap();
    }
    for path in ["a", ".env", "sub/.env", ".ssh/config", ".ssh/id_rsa"] {
        fs::write(dir.join(path), path).unwrap();
    }
    let at = |path: &str| dir.join(path);
    let read = |claim: Claims, path: &str| {
        let (turn, g) = grant(claim);
        gw.read_file(&turn, &g, s(&at(path))).map(|(data, _)| data)
    };

    // A claim to the directory, to read or to write it: its plain files.
    for claim in [
        claims(&[&dir_key(&dir)], &[]),
        claims(&[], &[&dir_key(&dir)]),
        claims(&[&dir_key(&dir), &file(&at("a"))], &[]),
    ] {
        assert_eq!(read(claim.clone(), "a").unwrap(), b"a");
        for path in [".env", "sub/.env", ".ssh/config", ".ssh/id_rsa"] {
            assert!(not_granted(read(claim.clone(), path)), "{claim:?} {path}");
        }
        // Nor is such a directory listed or searched.
        let (turn, g) = grant(claim);
        assert!(not_granted(gw.list_dir(&turn, &g, s(&at(".ssh")), 9)));
        let searched = gw.search_text(&turn, &g, s(&at(".ssh")), "config", 9);
        assert!(not_granted(searched));
    }
    // A claim that names the file, or everything, reads it as before.
    for claim in [
        claims(&[&file(&at(".env"))], &[]),
        claims(&[&dir_key(&dir), &file(&at(".env"))], &[]),
        claims(&[], &["workspace:*"]),
    ] {
        assert_eq!(read(claim, ".env").unwrap(), b".env");
    }
    // A claim that names the directory reads what is in it, but for the
    // names in it that often hold secrets.
    let ssh = claims(&[&dir_key(&at(".ssh"))], &[]);
    assert_eq!(read(ssh.clone(), ".ssh/config").unwrap(), b".ssh/config");
    assert!(not_granted(read(ssh.clone(), ".ssh/id_rsa")));
    let (turn, g) = grant(ssh);
    assert_eq!(
        gw.list_dir(&turn, &g, s(&at(".ssh")), 9).unwrap(),
        Listing {
            entries: vec![entry("config", EntryKind::File)],
            more: 0,
            hidden: 1
        }
    );
}

/// A grant that is live for its first checks only, as if its call was
/// stopped then.
struct LiveFor {
    checks: usize,
    made: AtomicUsize,
}

impl Live for LiveFor {
    fn live(&self, _: &Grant) -> bool {
        self.made.fetch_add(1, Ordering::SeqCst) < self.checks
    }
}

#[test]
fn a_search_ends_when_its_call_stops() {
    let gw = gateway();
    let (_d, dir) = dir();
    for i in 0..20 {
        fs::write(dir.join(format!("f{i:02}")), "needle\n").unwrap();
    }
    let (_turn, g) = grant(claims(&[&dir_key(&dir)], &[]));
    let search = |checks| {
        let live = LiveFor {
            checks,
            made: AtomicUsize::new(0),
        };
        gw.search_text(&live, &g, s(&dir), "needle", 99)
    };
    assert_eq!(search(99).unwrap().matches.len(), 20);
    assert!(not_granted(search(5)));
}

/// A grant that stays live and does `act` at one of its checks: something
/// that happens to the files while a search runs.
struct Meanwhile<F> {
    at: usize,
    made: AtomicUsize,
    act: F,
}

impl<F: Fn() + Send + Sync> Live for Meanwhile<F> {
    fn live(&self, _: &Grant) -> bool {
        if self.made.fetch_add(1, Ordering::SeqCst) + 1 == self.at {
            (self.act)();
        }
        true
    }
}

/// What a search of `dir` for "needle" finds if `act` happens at its last
/// check of the grant: after the last entry was listed as what it was,
/// and before it is opened.
fn search_while(gw: &Gateway, dir: &Path, act: impl Fn() + Send + Sync) -> Vec<Match> {
    let (_turn, g) = grant(claims(&[&dir_key(dir)], &[]));
    let count = Meanwhile {
        at: 0,
        made: AtomicUsize::new(0),
        act: || (),
    };
    gw.search_text(&count, &g, s(dir), "needle", 99).unwrap();
    let live = Meanwhile {
        at: count.made.load(Ordering::SeqCst),
        made: AtomicUsize::new(0),
        act,
    };
    let found = gw.search_text(&live, &g, s(dir), "needle", 99).unwrap();
    assert!(live.made.load(Ordering::SeqCst) >= live.at, "it happened");
    found.matches
}

#[test]
fn a_search_follows_no_link_put_there_while_it_runs() {
    let gw = gateway();
    let (_o, outside) = self::dir();
    fs::write(outside.join("far.txt"), "needle outside\n").unwrap();
    fs::write(outside.join("2.txt"), "needle outside\n").unwrap();
    let link = |to: &Path, at: &Path| std::os::unix::fs::symlink(to, at).unwrap();

    // A directory is replaced by a link to one outside.
    let (_d, dir) = self::dir();
    for sub in ["a", "z"] {
        fs::create_dir(dir.join(sub)).unwrap();
    }
    fs::write(dir.join("a/x.txt"), "needle inside\n").unwrap();
    let found = search_while(&gw, &dir, || {
        fs::remove_dir(dir.join("z")).unwrap();
        link(&outside, &dir.join("z"));
    });
    assert_eq!(found, [self::found("a/x.txt", 1, "needle inside")]);

    // A file is replaced by a link to one outside.
    let (_d, dir) = self::dir();
    for name in ["a.txt", "b.txt"] {
        fs::write(dir.join(name), "needle inside\n").unwrap();
    }
    let found = search_while(&gw, &dir, || {
        fs::remove_file(dir.join("b.txt")).unwrap();
        link(&outside.join("far.txt"), &dir.join("b.txt"));
    });
    assert_eq!(found, [self::found("a.txt", 1, "needle inside")]);

    // The directory being read is moved away, and a link to one outside
    // takes its place: the rest of it is still read where it is.
    let (_d, dir) = self::dir();
    fs::create_dir(dir.join("a")).unwrap();
    for name in ["1.txt", "2.txt"] {
        fs::write(dir.join("a").join(name), "needle inside\n").unwrap();
    }
    let found = search_while(&gw, &dir, || {
        fs::rename(dir.join("a"), dir.join("moved")).unwrap();
        link(&outside, &dir.join("a"));
    });
    assert_eq!(
        found,
        [
            self::found("a/1.txt", 1, "needle inside"),
            self::found("a/2.txt", 1, "needle inside")
        ]
    );
}

#[test]
fn a_search_does_not_wait_for_a_fifo_put_there_while_it_runs() {
    let (_d, dir) = dir();
    for name in ["a.txt", "b.txt"] {
        fs::write(dir.join(name), "needle inside\n").unwrap();
    }
    let fifo = dir.join("b.txt");
    let (tx, rx) = mpsc::channel();
    let searching = {
        let (dir, fifo) = (dir.clone(), fifo.clone());
        thread::spawn(move || {
            let found = search_while(&gateway(), &dir, || {
                fs::remove_file(&fifo).unwrap();
                let made = process::Command::new("mkfifo").arg(&fifo).status();
                assert!(made.unwrap().success());
            });
            tx.send(found).unwrap();
        })
    };
    let found = rx.recv_timeout(Duration::from_secs(10));
    if found.is_err() {
        // Opening it to write lets the search go on, so the test can end.
        fs::OpenOptions::new().write(true).open(&fifo).unwrap();
    }
    searching.join().unwrap();
    assert_eq!(
        found.expect("the search waited for a writer"),
        [self::found("a.txt", 1, "needle inside")]
    );
}

#[test]
fn a_search_goes_a_hundred_directories_deep_and_no_deeper() {
    let gw = gateway();
    let (_d, dir) = dir();
    let deep = |levels: usize| dir.join(vec!["d"; levels].join("/"));
    fs::create_dir_all(deep(101)).unwrap();
    for levels in [100, 101] {
        fs::write(deep(levels).join("f"), "needle\n").unwrap();
    }
    let (turn, g) = grant(claims(&[&dir_key(&dir)], &[]));
    let m = gw.search_text(&turn, &g, s(&dir), "needle", 9).unwrap();
    let at_100 = format!("{}/f", vec!["d"; 100].join("/"));
    assert_eq!(m.matches, [found(&at_100, 1, "needle")]);
}

#[test]
fn a_path_no_claim_covers_is_refused_the_same_whether_it_is_there_or_not() {
    let gw = gateway();
    let (_d, dir) = dir();
    let (_o, other) = self::dir();
    fs::write(other.join("file"), "x").unwrap();
    std::os::unix::fs::symlink(&other, other.join("link")).unwrap();
    for claim in [claims(&[], &[]), claims(&[&dir_key(&dir)], &[])] {
        let (turn, g) = grant(claim.clone());
        for path in [
            other.clone(),
            other.join("file"),
            other.join("link"),
            other.join("none"),
            PathBuf::from("/no/such/dir"),
        ] {
            // The answer names the key and says nothing of what is there.
            let no = Err(GatewayError::NotGranted(dir_key(&path)));
            let listed = gw.list_dir(&turn, &g, s(&path), 9);
            assert_eq!(listed, no.clone().map(|()| Listing::default()));
            let searched = gw.search_text(&turn, &g, s(&path), "x", 9);
            assert_eq!(searched.map(|m| m.matches), no.map(|()| vec![]));
        }
    }
}

#[test]
fn a_search_ends_inside_a_file_when_its_call_stops() {
    let gw = gateway();
    let (_d, small) = dir();
    let (_b, big) = self::dir();
    fs::write(small.join("f"), "x\n").unwrap();
    fs::write(big.join("f"), "x\n".repeat(2 << 20)).unwrap();
    let search = |dir: &Path, checks| {
        let (_turn, g) = grant(claims(&[&dir_key(dir)], &[]));
        let live = LiveFor {
            checks,
            made: AtomicUsize::new(0),
        };
        let found = gw.search_text(&live, &g, s(dir), "needle", 9);
        (found, live.made.load(Ordering::SeqCst))
    };
    // A search of one small file checks the grant this many times.
    let (found, checks) = search(&small, 99);
    assert!(found.is_ok());
    // One of a file of 4 MB checks it again while it reads the file.
    let (found, made) = search(&big, checks);
    assert!(not_granted(found), "after {made} checks");
}

#[test]
fn a_search_text_has_a_longest_length() {
    let gw = gateway();
    let (_d, dir) = dir();
    let longest = "x".repeat(1 << 10);
    fs::write(dir.join("f"), format!("a {longest} b\n")).unwrap();
    let (turn, g) = grant(claims(&[&dir_key(&dir)], &[]));
    let m = gw.search_text(&turn, &g, s(&dir), &longest, 9).unwrap();
    assert_eq!(m.matches.len(), 1);
    let longer = gw.search_text(&turn, &g, s(&dir), &format!("{longest}x"), 9);
    assert!(matches!(longer, Err(GatewayError::Failed(_))), "{longer:?}");
}

#[test]
fn a_line_longer_than_a_piece_is_searched_whole_and_shown_from_its_start() {
    let gw = gateway();
    let (_d, dir) = dir();
    let piece = 1 << 20;
    let run = |c: char, n: usize| c.to_string().repeat(n);
    let lines = [
        // The text is in the third piece of the line.
        format!("{}needle", run('a', 2 * piece + 10)),
        // It lies across two pieces.
        format!("{}needle", run('b', piece - 3)),
        // A character lies across two pieces, before the text.
        format!("{}\u{e9}needle", run('c', piece - 1)),
        // After long lines, the line numbers are still right.
        "a short needle".to_string(),
        // Twice in one line, in two pieces: found once.
        format!("needle{}needle", run('d', piece)),
        "another short needle".to_string(),
        // What is shown ends before a character that doesn't fit whole.
        format!(
            "{}\u{10348}{}needle",
            run('e', LINE_LIMIT - 3),
            run('f', piece)
        ),
    ];
    fs::write(dir.join("f"), lines.join("\n")).unwrap();
    let (turn, g) = grant(claims(&[&dir_key(&dir)], &[]));
    let m = gw.search_text(&turn, &g, s(&dir), "needle", 9).unwrap();
    let shown: Vec<(u64, &str)> = m.matches.iter().map(|m| (m.line, &m.text[..])).collect();
    assert_eq!(
        shown,
        [
            (1, &run('a', LINE_LIMIT)[..]),
            (2, &run('b', LINE_LIMIT)[..]),
            (3, &run('c', LINE_LIMIT)[..]),
            (4, "a short needle"),
            (5, &format!("needle{}", run('d', LINE_LIMIT - 6))[..]),
            (6, "another short needle"),
            (7, &run('e', LINE_LIMIT - 3)[..]),
        ]
    );
}

#[test]
fn a_limit_too_high_counts_as_the_most_the_gateway_returns() {
    let gw = gateway();
    let (_d, dir) = dir();
    for i in 0..10_001 {
        fs::write(dir.join(format!("f{i:05}")), "").unwrap();
    }
    fs::write(dir.join("many"), "needle\n".repeat(1_001)).unwrap();
    let (turn, g) = grant(claims(&[&dir_key(&dir)], &[]));
    let listed = gw.list_dir(&turn, &g, s(&dir), u32::MAX).unwrap();
    assert_eq!((listed.entries.len(), listed.more), (10_000, 2));
    let m = gw.search_text(&turn, &g, s(&dir), "needle", u32::MAX);
    let m = m.unwrap();
    assert_eq!((m.matches.len(), m.cut), (1_000, true));
}

#[test]
fn a_grant_that_is_not_live_acts_on_nothing() {
    let gw = gateway();
    let (_d, dir) = dir();
    let a = dir.join("a");
    let all = claims(&["host:127.0.0.1"], &["workspace:*"]);
    let cmd = Command {
        argv: vec!["touch".into(), s(&a).into()],
        cwd: s(&dir).into(),
        stdin: vec![],
        secrets: vec![],
    };

    // Checked against another turn, running a call with the same id.
    let (_turn, g) = grant(all.clone());
    let (other, _) = grant_in(9, all.clone());
    assert!(not_granted(gw.write_file(&other, &g, s(&a), b"x", None)));
    assert!(not_granted(gw.exec(&other, &g, &cmd)));

    // After its call finished.
    let (mut turn, g) = grant(all);
    turn.on(TurnInput::Finished(g.call().clone(), Err("done".into())))
        .unwrap();
    assert!(not_granted(gw.write_file(&turn, &g, s(&a), b"x", None)));
    assert!(not_granted(gw.read_file(&turn, &g, s(&dir))));
    assert!(not_granted(gw.exec(&turn, &g, &cmd)));
    let req = HttpRequest {
        method: "GET".into(),
        url: "http://127.0.0.1:9/".into(),
        headers: vec![],
        body: vec![],
    };
    assert!(not_granted(gw.fetch(&turn, &g, req)));
    assert!(!a.exists());
}

#[test]
fn a_path_that_is_not_canonical_is_refused() {
    let gw = gateway();
    let (_d, dir) = dir();
    let (_o, outside) = self::dir();
    let target = outside.join("target");
    fs::write(&target, b"keep").unwrap();
    let link = dir.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let dangling = dir.join("dangling");
    std::os::unix::fs::symlink(outside.join("new"), &dangling).unwrap();
    let linked_dir = dir.join("linked");
    std::os::unix::fs::symlink(&outside, &linked_dir).unwrap();

    let (turn, g) = grant(claims(&[], &["workspace:*"]));
    for path in [
        s(&link).to_string(),
        s(&dangling).to_string(),
        // A new file in a directory reached through a symlink.
        s(&linked_dir.join("new")).to_string(),
        format!(
            "{}/../{}/target",
            s(&dir),
            outside.file_name().unwrap().to_str().unwrap()
        ),
        format!("{}/./a", s(&dir)),
        "a".to_string(),
    ] {
        assert!(
            not_granted(gw.write_file(&turn, &g, &path, b"x", None)),
            "{path}"
        );
    }
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    assert!(!outside.join("new").exists());
}

/// Even with a grant for everything, as a recipe that allows all gives.
#[test]
fn a_fresh_run_touches_its_workspace_and_its_hosts_and_gets_no_secret() {
    let (_d, dir) = dir();
    let (work, beside) = (dir.join("work"), dir.join("work-2"));
    for of in [&work, &beside] {
        fs::create_dir(of).unwrap();
        fs::write(of.join("a"), b"a").unwrap();
    }
    std::os::unix::fs::symlink(&beside, work.join("link")).unwrap();
    let pipe = std::ffi::CString::new(s(&work.join("pipe"))).unwrap();
    // SAFETY: `pipe` is a string that ends in a NUL.
    assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
    let gw = gateway().with_bounds(s(&work), &["localhost".into()]);
    let all = [
        "workspace:*",
        "secret:api",
        "host:127.0.0.1",
        "host:localhost",
    ];
    let (turn, g) = grant(claims(&[&dir_key(&dir)], &all));

    assert_eq!(gw.read_file(&turn, &g, s(&work.join("a"))).unwrap().0, b"a");
    assert!(
        gw.write_file(&turn, &g, s(&work.join("b")), b"b", None)
            .is_ok()
    );
    assert!(gw.list_dir(&turn, &g, s(&work), 9).is_ok());
    for path in ["work-2/a", "work/../work-2/a", "work/link/a", "work/pipe"] {
        let path = dir.join(path);
        assert!(not_granted(gw.read_file(&turn, &g, s(&path))), "{path:?}");
        let write = gw.write_file(&turn, &g, s(&path), b"x", None);
        assert!(not_granted(write), "{path:?}");
    }
    assert!(not_granted(gw.list_dir(&turn, &g, s(&beside), 9)));
    // It takes no space, and would take all of eft's memory.
    let vast = work.join("vast");
    let sparse = fs::File::create(&vast).unwrap();
    sparse.set_len(gateway::FILE_LIMIT + 1).unwrap();
    assert!(not_granted(gw.read_file(&turn, &g, s(&vast))));
    let write = gw.write_file(&turn, &g, s(&vast), b"x", None);
    assert!(not_granted(write));
    fs::remove_file(&vast).unwrap();
    assert!(not_granted(gw.search_text(&turn, &g, s(&beside), "a", 9)));
    assert_eq!(fs::read(beside.join("a")).unwrap(), b"a");

    let (port, server) = serve(1, "200 OK");
    assert!(not_granted(gw.fetch(&turn, &g, get(port, "/"))));
    let mut allowed = get(port, "/");
    allowed.url = allowed.url.replace("127.0.0.1", "localhost");
    let secret = SecretHeader {
        secret: "api".into(),
        header: "x-key".into(),
        prefix: String::new(),
    };
    assert!(not_granted(gw.fetch_with_secrets(
        &turn,
        &g,
        allowed.clone(),
        &[secret]
    )));
    assert_eq!(gw.fetch(&turn, &g, allowed).unwrap().status, 200);
    server.join().unwrap();

    let secret = sh(&work, "echo $KEY", &[("KEY", "api")]);
    let refused = gw.exec(&turn, &g, &secret);
    assert!(matches!(refused, Err(GatewayError::SandboxRefused(_))));
    assert!(gw.exec(&turn, &g, &sh(&work, "true", &[])).is_ok());
}

#[test]
fn a_stale_write_fails_loudly() {
    let gw = gateway();
    let (_d, dir) = dir();
    let a = dir.join("a");
    fs::write(&a, b"one").unwrap();
    let (turn, g) = grant(claims(&[], &[&file(&a)]));

    let (_, v1) = gw.read_file(&turn, &g, s(&a)).unwrap();
    fs::write(&a, b"two").unwrap();
    let (_, v2) = gw.read_file(&turn, &g, s(&a)).unwrap();
    assert_ne!(v1, v2);

    // Written since it was read, or never read at all.
    assert_eq!(
        gw.write_file(&turn, &g, s(&a), b"three", Some(v1)),
        Err(GatewayError::StaleVersion(v2))
    );
    assert_eq!(
        gw.write_file(&turn, &g, s(&a), b"three", None),
        Err(GatewayError::StaleVersion(v2))
    );
    assert_eq!(fs::read(&a).unwrap(), b"two");

    // Deleted since it was read.
    let b = dir.join("b");
    let (turn, g) = grant(claims(&[], &[&file(&b)]));
    assert_eq!(
        gw.write_file(&turn, &g, s(&b), b"x", Some(v2)),
        Err(GatewayError::StaleVersion(0))
    );

    // Up to date.
    let (turn, g) = grant(claims(&[], &[&file(&a)]));
    let v3 = gw.write_file(&turn, &g, s(&a), b"three", Some(v2)).unwrap();
    assert_eq!(
        gw.read_file(&turn, &g, s(&a)).unwrap(),
        (b"three".to_vec(), v3)
    );
}

#[test]
fn a_write_replaces_the_file_and_leaves_a_hard_link_alone() {
    let gw = gateway();
    let (_d, dir) = dir();
    let (_o, outside) = self::dir();
    let target = outside.join("target");
    fs::write(&target, b"keep").unwrap();
    let a = dir.join("a");
    fs::hard_link(&target, &a).unwrap();
    let (turn, g) = grant(claims(&[], &[&file(&a)]));

    let (_, v) = gw.read_file(&turn, &g, s(&a)).unwrap();
    gw.write_file(&turn, &g, s(&a), b"new", Some(v)).unwrap();
    assert_eq!(fs::read(&a).unwrap(), b"new");
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    // No temporary file is left behind.
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
}

#[test]
fn exec_needs_a_claim_to_write_the_workspace() {
    let gw = gateway();
    let (_d, dir) = dir();
    let x = dir.join("x");
    let touch = Command {
        argv: vec!["touch".into(), s(&x).into()],
        cwd: s(&dir).into(),
        stdin: vec![],
        secrets: vec![],
    };
    for narrower in [
        claims(&["workspace:*"], &[]),
        claims(&[], &[&format!("dir:{}/", s(&dir))]),
        claims(&[], &[&file(&x)]),
    ] {
        let (turn, g) = grant(narrower);
        assert!(not_granted(gw.exec(&turn, &g, &touch)));
        assert!(!x.exists());
    }

    let (turn, g) = grant(claims(&[], &["workspace:*"]));
    assert_eq!(gw.exec(&turn, &g, &touch).unwrap().exit_code, 0);
    assert!(x.exists());
    let cat = Command {
        argv: vec!["cat".into()],
        cwd: s(&dir).into(),
        stdin: b"hello".to_vec(),
        secrets: vec![],
    };
    assert_eq!(gw.exec(&turn, &g, &cat).unwrap().stdout, b"hello");
}

/// `sh -c script` in `dir`, with `secrets`.
fn sh(dir: &Path, script: &str, secrets: &[(&str, &str)]) -> Command {
    Command {
        argv: vec!["sh".into(), "-c".into(), script.into()],
        cwd: s(dir).into(),
        stdin: vec![],
        secrets: secrets
            .iter()
            .map(|(var, name)| (var.to_string(), name.to_string()))
            .collect(),
    }
}

#[test]
fn a_command_gets_only_the_secrets_its_call_claims() {
    let gw = gateway();
    let (_d, dir) = dir();
    let print = |name| sh(&dir, "printf %s \"$K\" > out", &[("K", name)]);

    // The model's key, or any secret, without a claim to read it.
    let (turn, g) = grant(claims(&[], &["workspace:*"]));
    assert!(not_granted(gw.exec(&turn, &g, &print("model"))));
    let (turn, g) = grant(claims(&["secret:api"], &["workspace:*"]));
    assert!(not_granted(gw.exec(&turn, &g, &print("model"))));
    assert!(!dir.join("out").exists());

    let report = gw.exec(&turn, &g, &print("api")).unwrap();
    assert_eq!(report.exit_code, 0);
    assert_eq!(fs::read(dir.join("out")).unwrap(), b"s3cr3t-api-value");
}

#[test]
fn a_tap_sees_what_a_command_prints_unless_it_gets_a_secret() {
    type Seen = Arc<Mutex<Vec<(CallId, Pipe, Vec<u8>)>>>;
    let seen: Seen = Arc::default();
    let tapped = seen.clone();
    let gw = gateway().with_tap(Box::new(move |call, pipe, bytes| {
        tapped
            .lock()
            .unwrap()
            .push((call.clone(), pipe, bytes.to_vec()))
    }));
    let (_d, dir) = dir();
    let (turn, g) = grant(claims(&["secret:api"], &["workspace:*"]));
    let script = "echo one; sleep 0.2; echo two; echo err >&2";
    let report = gw.exec(&turn, &g, &sh(&dir, script, &[])).unwrap();
    let got = std::mem::take(&mut *seen.lock().unwrap());
    assert!(got.iter().all(|(call, _, _)| call == g.call()));
    let joined = |pipe| -> Vec<u8> {
        got.iter()
            .filter(|(_, p, _)| *p == pipe)
            .flat_map(|(_, _, b)| b.clone())
            .collect()
    };
    assert_eq!(joined(Pipe::Stdout), report.stdout);
    assert_eq!(joined(Pipe::Stderr), report.stderr);
    assert_eq!(report.stdout, b"one\ntwo\n");
    // `one` came while the command ran, before `two`.
    assert!(got.len() >= 3, "{got:?}");

    let secret = sh(&dir, "printf %s \"$K\"", &[("K", "api")]);
    assert_eq!(gw.exec(&turn, &g, &secret).unwrap().stdout, b"***");
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_command_is_killed_when_its_call_stops_or_it_times_out() {
    let (_d, dir) = dir();
    let late = dir.join("late");
    let script = format!("sleep 1; touch {}", s(&late));

    let (turn, g) = grant(claims(&[], &["workspace:*"]));
    let turn = Arc::new(Mutex::new(turn));
    let stopper = {
        let turn = turn.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            turn.lock().unwrap().on(kernel::TurnInput::Stop).unwrap();
        })
    };
    let start = Instant::now();
    let r = gateway().exec(&*turn, &g, &sh(&dir, &script, &[]));
    stopper.join().unwrap();
    assert!(
        matches!(&r, Err(GatewayError::Failed(why)) if why.contains("killed")),
        "{r:?}"
    );
    assert!(start.elapsed() < Duration::from_millis(900));

    let (turn, g) = grant(claims(&[], &["workspace:*"]));
    let gw = gateway().with_exec_timeout(Duration::from_millis(200));
    let r = gw.exec(&turn, &g, &sh(&dir, &script, &[]));
    assert!(
        matches!(&r, Err(GatewayError::Failed(why)) if why.contains("timed out")),
        "{r:?}"
    );

    thread::sleep(Duration::from_millis(1_500));
    assert!(!late.exists());
}

#[test]
fn nothing_a_command_starts_outlives_it() {
    let gw = gateway();
    let (_d, dir) = dir();
    let late = dir.join("late");
    let script = format!("(sleep 1; touch {}) &", s(&late));
    let (turn, g) = grant(claims(&[], &["workspace:*"]));
    let start = Instant::now();
    assert_eq!(
        gw.exec(&turn, &g, &sh(&dir, &script, &[]))
            .unwrap()
            .exit_code,
        0
    );
    assert!(start.elapsed() < Duration::from_millis(900));
    thread::sleep(Duration::from_millis(1_500));
    assert!(!late.exists());
}

/// A process that leaves the command's group escapes the kill and keeps
/// its stdin, stdout and stderr open. Exec still returns soon after the
/// command exits, with what the command printed.
#[test]
fn a_process_that_leaves_the_group_does_not_hold_exec() {
    if process::Command::new("perl")
        .args(["-MPOSIX", "-e", "1"])
        .status()
        .map_or(true, |s| !s.success())
    {
        eprintln!("skipped: no perl with POSIX");
        return;
    }
    let (_d, dir) = dir();
    // The child forks a grandchild that calls setsid and sleeps, and exits
    // without reading its input, more than a pipe holds.
    let script = "$| = 1; print qq(hi\\n); if (!fork) { POSIX::setsid(); sleep 5; exit }";
    let cmd = Command {
        argv: ["perl", "-MPOSIX", "-e", script].map(String::from).to_vec(),
        cwd: s(&dir).into(),
        stdin: vec![b'x'; 1 << 20],
        secrets: vec![],
    };
    let (turn, g) = grant(claims(&[], &["workspace:*"]));
    let start = Instant::now();
    let report = gateway().exec(&turn, &g, &cmd).unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(report.exit_code, 0);
    assert_eq!(report.stdout, b"hi\n");
}

/// Prints `n` bytes of `x` with `sh`.
fn xs(n: usize) -> String {
    format!("head -c {n} /dev/zero | tr '\\0' x")
}

#[test]
fn command_output_is_cut_at_the_limit() {
    let gw = gateway();
    let (_d, dir) = dir();
    let (turn, g) = grant(claims(&["secret:api"], &["workspace:*"]));

    let exact = gw
        .exec(&turn, &g, &sh(&dir, &xs(OUTPUT_LIMIT), &[]))
        .unwrap();
    assert_eq!(exact.stdout.len(), OUTPUT_LIMIT);

    let script = format!("{}; echo err >&2", xs(OUTPUT_LIMIT + 1000));
    let over = gw.exec(&turn, &g, &sh(&dir, &script, &[])).unwrap();
    assert_eq!(over.exit_code, 0);
    assert_eq!(over.stdout.len(), OUTPUT_LIMIT + CUT.len());
    assert!(over.stdout.ends_with(CUT.as_bytes()));
    assert_eq!(over.stderr, b"err\n");

    // A secret cut in two is masked too.
    let script = format!("{}; printf %s \"$K\"; {}", xs(OUTPUT_LIMIT - 5), xs(9));
    let split = gw
        .exec(&turn, &g, &sh(&dir, &script, &[("K", "api")]))
        .unwrap();
    let kept = split.stdout.strip_suffix(CUT.as_bytes()).unwrap();
    assert!(kept.ends_with(b"x***"));
    assert!(!kept.windows(5).any(|w| w == b"s3cr3"));
}

/// Serves `n` HTTP requests on 127.0.0.1, answering each with `status` and
/// the request's head as the body. Returns the port, and the heads.
fn serve(n: usize, status: &'static str) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let mut heads = Vec::new();
        for stream in listener.incoming().take(n) {
            let mut stream = stream.unwrap();
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            while !buf.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                buf.push(byte[0]);
            }
            let head = String::from_utf8(buf).unwrap();
            let reply = format!(
                "HTTP/1.1 {status}\r\nlocation: http://localhost:1/\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{head}",
                head.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            heads.push(head);
        }
        heads
    });
    (port, server)
}

/// Reads a reply that must not come as a stream.
fn unread(_: Vec<String>) -> Result<Piece, String> {
    panic!("the reply was read as a stream")
}

/// Serves one request with an event stream: `first`, then `rest` once
/// the returned sender sends or is dropped.
fn stream(first: &'static str, rest: Vec<u8>) -> (u16, mpsc::Sender<()>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (release, hold) = mpsc::channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            buf.push(byte[0]);
        }
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\n\
                    connection: close\r\n\r\n";
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(first.as_bytes()).unwrap();
        stream.flush().unwrap();
        let _ = hold.recv_timeout(Duration::from_secs(30));
        // The reader may have given up: then the write fails.
        let _ = stream.write_all(&rest);
    });
    (port, release, server)
}

#[test]
fn a_streamed_model_reply_is_read_and_tapped_as_it_arrives() {
    type Seen = Arc<Mutex<Vec<(CallId, Pipe, String)>>>;
    let seen: Seen = Arc::default();
    let tapped = seen.clone();
    let gw = gateway().with_tap(Box::new(move |call, pipe, bytes| {
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        tapped.lock().unwrap().push((call.clone(), pipe, text))
    }));
    // The key in an event is masked before anything sees it.
    let rest = ": still here\n\ndata: two s3cr3t-model-key\n\ndata: [DONE]\n\n";
    let (port, release, server) = stream("data: one\n\n", rest.into());
    let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));

    let batches: Mutex<Vec<Vec<String>>> = Mutex::default();
    let read = |events: Vec<String>| {
        batches.lock().unwrap().push(events.clone());
        // The first event is read while the server still holds the rest.
        let _ = release.send(());
        Ok(Piece {
            text: events.join("+"),
            reasoning: if events[0] == "one" {
                "hm".into()
            } else {
                String::new()
            },
            // Nothing is kept of the first.
            keep: if events[0] == "one" {
                String::new()
            } else {
                format!("kept {}", events.join("+"))
            },
        })
    };
    let resp = gw
        .model(&turn, &g, &budget(5), get(port, "/"), Some(&key()), &read)
        .unwrap();
    server.join().unwrap();

    let batches = batches.into_inner().unwrap();
    assert_eq!(batches[0], ["one"], "{batches:?}");
    assert_eq!(batches.concat(), ["one", "two ***", "[DONE]"]);
    // What the reader keeps is the body, a line each.
    let body = String::from_utf8(resp.body).unwrap();
    assert!(body.lines().all(|l| l.starts_with("kept ")), "{body}");
    let kept = body.replace("kept ", "").replace('\n', "+");
    assert_eq!(kept, "two ***+[DONE]+", "{body}");
    assert!(resp.headers.iter().any(|(n, _)| n == "content-type"));

    let got = std::mem::take(&mut *seen.lock().unwrap());
    assert!(got.iter().all(|(call, _, _)| call == g.call()));
    assert_eq!(got[0], (g.call().clone(), Pipe::Reasoning, "hm".into()));
    assert_eq!(got[1], (g.call().clone(), Pipe::Text, "one".into()));
    let text: String = got[1..].iter().map(|(_, _, t)| t.as_str()).collect();
    assert!(got[1..].iter().all(|(_, pipe, _)| *pipe == Pipe::Text));
    assert_eq!(text.replace('+', ""), "onetwo ***[DONE]", "{got:?}");
}

#[test]
fn a_streamed_reply_its_reader_refuses_fails_and_one_too_long_is_cut() {
    let gw = gateway();
    let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));
    let (port, release, server) = stream("data: one\n\n", b"data: two\n\n".to_vec());
    let refuse = |_: Vec<String>| Err("not an event I know".to_string());
    let r = gw.model(&turn, &g, &budget(5), get(port, "/"), None, &refuse);
    drop(release);
    assert!(
        matches!(&r, Err(GatewayError::Failed(why)) if why == "not an event I know"),
        "{r:?}"
    );
    server.join().unwrap();

    // What is kept is cut like any other body.
    let events = "data: x\n\n".repeat(10);
    let (port, release, server) = stream("", events.into());
    drop(release);
    let keep = |events: Vec<String>| {
        Ok(Piece {
            keep: "k".repeat(events.len() << 20),
            ..Piece::default()
        })
    };
    let resp = gw
        .model(&turn, &g, &budget(5), get(port, "/"), None, &keep)
        .unwrap();
    server.join().unwrap();
    assert_eq!(resp.body.len(), OUTPUT_LIMIT);
    let cut = (CUT_HEADER.to_string(), OUTPUT_LIMIT.to_string());
    assert!(resp.headers.contains(&cut), "{:?}", resp.headers);

    // An event that never ends is not read for ever.
    let (port, release, server) = stream("data: ", vec![b'x'; OUTPUT_LIMIT + (1 << 20)]);
    drop(release);
    let r = gw.model(&turn, &g, &budget(5), get(port, "/"), None, &unread);
    assert!(
        matches!(&r, Err(GatewayError::Failed(why)) if why.starts_with("an event of the stream is over ")),
        "{r:?}"
    );
    server.join().unwrap();
}

fn get(port: u16, path: &str) -> HttpRequest {
    HttpRequest {
        method: "GET".into(),
        url: format!("http://127.0.0.1:{port}{path}"),
        headers: vec![],
        body: vec![],
    }
}

#[test]
fn fetch_reaches_only_claimed_hosts() {
    let gw = gateway();
    let (port, server) = serve(2, "302 Found");

    let (turn, g) = grant(claims(&["host:example.com"], &["workspace:*"]));
    assert!(not_granted(gw.fetch(&turn, &g, get(port, "/refused"))));
    let mut file = get(port, "/");
    file.url = "file:///etc/hosts".into();
    assert!(not_granted(gw.fetch(&turn, &g, file)));

    let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));
    let resp = gw.fetch(&turn, &g, get(port, "/one")).unwrap();
    // A redirect comes back as it is, never followed to another host.
    assert_eq!(resp.status, 302);
    gw.fetch(&turn, &g, get(port, "/two")).unwrap();

    // The host is the URL's: a Host header could reach another site on
    // the same server.
    let mut fronted = get(port, "/fronted");
    fronted.headers.push(("HOST".into(), "evil.example".into()));
    assert!(not_granted(gw.fetch(&turn, &g, fronted)));

    let heads = server.join().unwrap();
    assert!(heads[0].starts_with("GET /one "), "{heads:?}");
    assert!(heads[1].starts_with("GET /two "), "{heads:?}");
}

#[test]
fn a_secret_in_a_fetch_is_claimed_and_never_seen_nor_sent_in_the_clear() {
    let gw = gateway();
    let secret = |name: &str| SecretHeader {
        secret: name.into(),
        header: "authorization".into(),
        prefix: "Bearer ".into(),
    };
    let (port, server) = serve(1, "200 OK");
    let (turn, g) = grant(claims(&["host:127.0.0.1", "secret:api"], &[]));
    let mut req = get(port, "/");
    req.headers.push(("Authorization".into(), "mine".into()));
    let resp = gw
        .fetch_with_secrets(&turn, &g, req, &[secret("api")])
        .unwrap();
    // The server got it once, and what it says of it is masked.
    let head = &server.join().unwrap()[0];
    assert!(
        head.contains("authorization: Bearer s3cr3t-api-value\r\n") && !head.contains("mine"),
        "{head}"
    );
    let body = String::from_utf8(resp.body).unwrap();
    assert!(body.contains("authorization: Bearer ***\r\n"), "{body}");

    // None of these gets to a server.
    let other = gw.fetch_with_secrets(&turn, &g, get(port, "/"), &[secret("model")]);
    assert!(not_granted(other));
    let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));
    let unclaimed = gw.fetch_with_secrets(&turn, &g, get(port, "/"), &[secret("api")]);
    assert!(not_granted(unclaimed));
    let (turn, g) = grant(claims(&["host:mcp.example", "secret:api"], &[]));
    let mut clear = get(port, "/");
    clear.url = "http://mcp.example/".into();
    assert!(not_granted(gw.fetch_with_secrets(
        &turn,
        &g,
        clear,
        &[secret("api")]
    )));
}

#[test]
fn an_http_body_is_cut_at_the_limit() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        for len in [OUTPUT_LIMIT, OUTPUT_LIMIT + 1000] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let reply =
                format!("HTTP/1.1 200 OK\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n");
            // The gateway may hang up before the rest of an overlong body.
            let _ = stream
                .write_all(reply.as_bytes())
                .and_then(|()| stream.write_all(&vec![b'x'; len]));
        }
    });
    let gw = gateway();
    let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));
    let cut = |headers: &[(String, String)]| headers.iter().any(|(n, _)| n == CUT_HEADER);

    let exact = gw.fetch(&turn, &g, get(port, "/exact")).unwrap();
    assert_eq!(exact.body.len(), OUTPUT_LIMIT);
    assert!(!cut(&exact.headers));
    let over = gw.fetch(&turn, &g, get(port, "/over")).unwrap();
    assert_eq!(over.body.len(), OUTPUT_LIMIT);
    assert!(cut(&over.headers), "{:?}", over.headers);
    server.join().unwrap();
}

#[test]
fn an_http_request_times_out_after_the_gateways_limit() {
    // Takes connections, through the backlog, and never answers.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let gw = gateway().with_http_timeout(Duration::from_millis(300));
    let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));
    let start = Instant::now();
    let r = gw.fetch(&turn, &g, get(port, "/stalls"));
    assert!(matches!(r, Err(GatewayError::Failed(_))), "{r:?}");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    drop(listener);
}

/// A server that sends this often, and never ends, does not hold the call.
#[test]
fn an_http_request_that_never_ends_times_out_too() {
    let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));
    let gw = gateway().with_http_timeout(Duration::from_millis(500));
    for model in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert!(stream.read(&mut [0; 4096]).unwrap() > 0);
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
            stream.write_all(head.as_bytes()).unwrap();
            // Until the gateway leaves, or else for 20 s.
            for _ in 0..400 {
                if stream.write_all(b": ping\n\n").is_err() {
                    return true;
                }
                thread::sleep(Duration::from_millis(50));
            }
            false
        });
        let r = match model {
            true => gw.model(&turn, &g, &budget(5), get(port, "/"), None, &unread),
            false => gw.fetch(&turn, &g, get(port, "/")),
        };
        assert!(
            matches!(&r, Err(GatewayError::Failed(why)) if why.starts_with("timed out")),
            "{r:?}"
        );
        assert!(server.join().unwrap(), "the server ended it");
    }
}

/// So that a status that passes is tried again, whatever its body is.
#[test]
fn an_error_has_its_status_also_if_its_body_breaks_off_or_is_a_stream() {
    let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));
    for (answer, body) in [
        ("content-length: 5\r\n\r\nab", "ab"),
        (
            "content-type: text/event-stream\r\ncontent-length: 10\r\n\r\ndata: no\n\n",
            "data: no\n\n",
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert!(stream.read(&mut [0; 4096]).unwrap() > 0);
            let answer = format!("HTTP/1.1 503 X\r\n{answer}");
            stream.write_all(answer.as_bytes()).unwrap();
        });
        let r = gateway().model(&turn, &g, &budget(5), get(port, "/"), None, &unread);
        server.join().unwrap();
        let r = r.unwrap();
        assert_eq!((r.status, &*r.body), (503, body.as_bytes()));
    }
}

#[test]
fn a_connection_that_fails_before_the_response_is_told_from_one_that_fails_in_it() {
    let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));
    let gw = gateway();
    // It closes the connection after this much of an answer.
    for (answer, responded) in [
        ("", false),
        ("HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nab", true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert!(stream.read(&mut [0; 4096]).unwrap() > 0);
            stream.write_all(answer.as_bytes()).unwrap();
        });
        let r = gw.model(&turn, &g, &budget(5), get(port, "/"), None, &unread);
        server.join().unwrap();
        match r {
            Err(GatewayError::NoResponse(_)) => assert!(!responded),
            Err(GatewayError::BrokeOff(_)) => assert!(responded),
            r => panic!("{r:?}"),
        }
    }
    // Nothing listens, and a request that can't be sent at all.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let r = gw.model(&turn, &g, &budget(5), get(port, "/"), None, &unread);
    assert!(matches!(r, Err(GatewayError::NoResponse(_))), "{r:?}");
    let mut wrong = get(port, "/");
    wrong.headers.push(("a header".into(), "x".into()));
    let r = gw.model(&turn, &g, &budget(5), wrong, None, &unread);
    assert!(matches!(r, Err(GatewayError::Failed(_))), "{r:?}");
}

fn key() -> SecretHeader {
    SecretHeader {
        secret: "model".into(),
        header: "authorization".into(),
        prefix: "Bearer ".into(),
    }
}

fn budget(model_calls: u64) -> Budget {
    Budget {
        tokens: u64::MAX,
        cost_micro_usd: u64::MAX,
        model_calls,
        wall_ms: u64::MAX,
    }
}

#[test]
fn a_model_call_needs_its_host_and_budget_and_gets_the_key() {
    let gw = gateway();
    let (port, server) = serve(1, "200 OK");

    let (turn, g) = grant(claims(&["host:example.com"], &[]));
    let r = gw.model(
        &turn,
        &g,
        &budget(5),
        get(port, "/refused"),
        Some(&key()),
        &unread,
    );
    assert!(not_granted(r));
    // Plain http to another machine would send the key in the clear.
    let mut clear = get(port, "/");
    clear.url = "http://example.com/v1".into();
    assert!(not_granted(gw.model(
        &turn,
        &g,
        &budget(5),
        clear,
        Some(&key()),
        &unread
    )));

    let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));
    let r = gw.model(
        &turn,
        &g,
        &budget(0),
        get(port, "/spent"),
        Some(&key()),
        &unread,
    );
    assert!(matches!(r, Err(GatewayError::Failed(_))));

    // The adapter can't choose the key header's value.
    let mut req = get(port, "/ok");
    req.headers
        .push(("Authorization".into(), "Bearer forged".into()));
    let resp = gw
        .model(&turn, &g, &budget(5), req, Some(&key()), &unread)
        .unwrap();
    let echoed = String::from_utf8(resp.body).unwrap();
    assert!(echoed.contains("authorization: Bearer ***"), "{echoed}");
    assert!(!echoed.contains("forged"), "{echoed}");

    let heads = server.join().unwrap();
    assert!(heads[0].starts_with("GET /ok "), "{heads:?}");
    assert!(
        heads[0].contains("authorization: Bearer s3cr3t-model-key"),
        "{heads:?}"
    );
}

#[test]
fn a_model_call_without_a_key_adds_no_header_and_reads_no_secret() {
    struct NoSecrets;
    impl Secrets for NoSecrets {
        fn resolve(&self, name: &str) -> Option<Secret> {
            panic!("resolved `{name}`")
        }

        fn any_in(&self, _: &[u8]) -> bool {
            false
        }
    }
    let gw = Gateway::new(Box::new(UnconfinedBackend), Box::new(NoSecrets)).unwrap();
    let (port, server) = serve(1, "200 OK");
    let (turn, g) = grant(claims(&["host:127.0.0.1", "host:example.com"], &[]));

    // Still only https or this machine: the request holds the conversation.
    let mut clear = get(port, "/");
    clear.url = "http://example.com/v1".into();
    assert!(not_granted(gw.model(
        &turn,
        &g,
        &budget(5),
        clear,
        None,
        &unread
    )));

    let resp = gw.model(&turn, &g, &budget(5), get(port, "/ok"), None, &unread);
    assert_eq!(resp.unwrap().status, 200);
    let heads = server.join().unwrap();
    assert!(heads[0].starts_with("GET /ok "), "{heads:?}");
    assert!(
        !heads[0].to_lowercase().contains("authorization"),
        "{heads:?}"
    );
}

/// Every file under `root`, recursively.
fn files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// One call through a real log and blob store: it runs a command that
/// prints its secret, calls a model that echoes its key, and fails a
/// command whose secret doesn't exist. Its output goes to a blob and its
/// events to the log, as the loop will do. No file of the store holds
/// either secret value.
#[test]
fn no_secret_value_appears_in_any_event_or_blob() {
    let gw = gateway();
    let (_d, root) = dir();
    let (_w, work) = self::dir();
    let store = JsonlStore::new(&root);
    let blobs = LocalBlobStore::new(&root);
    let c = ConversationId("c".into());
    let fence = store.acquire(&c).unwrap();
    let mut append = |a: Action| match a {
        Action::Append { call, body } => {
            let draft = EventDraft {
                ts: TS.parse().unwrap(),
                call: Some(call),
                cand: None,
                by: By::Kernel,
                body,
            };
            store.append(&c, draft, fence).unwrap().seq
        }
        _ => unreachable!(),
    };

    // The arguments name the secrets; they never hold their values.
    let args = r#"{"cmd":"echo $TOKEN","secrets":{"TOKEN":"api"},"model":"model"}"#;
    let mut turn = Turn::new(c.clone(), 1, limits(), 0);
    let p = Proposal {
        call: CallId("1".into()),
        tool: "t".into(),
        args: blobs.put(args.as_bytes()).unwrap(),
        claims: Some(claims(
            &["host:127.0.0.1", "secret:api", "secret:nope"],
            &["workspace:*"],
        )),
    };
    let g = run(&mut turn, p, &mut append);

    let echo = Command {
        argv: ["sh", "-c", "echo \"token=$TOKEN\"; echo \"$TOKEN\" >&2"]
            .map(String::from)
            .to_vec(),
        cwd: s(&work).into(),
        stdin: vec![],
        secrets: vec![("TOKEN".into(), "api".into())],
    };
    let report = gw.exec(&turn, &g, &echo).unwrap();
    let (port, server) = serve(1, "200 OK");
    let resp = gw
        .model(&turn, &g, &budget(5), get(port, "/"), Some(&key()), &unread)
        .unwrap();
    server.join().unwrap();
    let mut missing = echo.clone();
    missing.secrets = vec![("TOKEN".into(), "nope".into())];
    let error = gw.exec(&turn, &g, &missing).unwrap_err().to_string();

    let output = [report.stdout, report.stderr, resp.body, error.into_bytes()].concat();
    let text = String::from_utf8_lossy(&output).into_owned();
    assert!(
        text.contains("token=***") && text.contains("Bearer ***"),
        "{text}"
    );
    let out = ToolOutput {
        output: blobs.put(&output).unwrap(),
        retention: Retention::Pinned,
    };
    for a in turn
        .on(TurnInput::Finished(g.call().clone(), Ok(out)))
        .unwrap()
    {
        append(a);
    }
    assert!(store.head(&c).unwrap() > 5);

    let stored = files(&root);
    assert!(stored.len() >= 3, "{stored:?}");
    for path in stored {
        let bytes = fs::read(&path).unwrap();
        for value in ["s3cr3t-api-value", "s3cr3t-model-key"] {
            let found = bytes.windows(value.len()).any(|w| w == value.as_bytes());
            assert!(!found, "{value} in {}", path.display());
        }
    }
}
