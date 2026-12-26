//! `eft secret set`, `list` and `rm`, run as the real binary with its own
//! `HOME` in a temp dir, and `FileSecrets` over the file they write.

#![cfg(unix)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use gateway::{Gateway, GatewayError, Secrets, UnconfinedBackend};
use harness::FileSecrets;
use kernel::{Action, Grant, Proposal, Turn, TurnInput};
use tempfile::TempDir;
use types::{BlobRef, CallId, Claims, ConversationId, Decision, Digest, Risk};

fn eft(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.env("HOME", home).args(args);
    cmd
}

/// Runs `eft` with `input` on stdin.
fn run(home: &Path, args: &[&str], input: &str) -> Output {
    let mut child = eft(home, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A command that doesn't read stdin may exit before it is written.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn set(home: &Path, name: &str, input: &str) -> Output {
    let out = run(home, &["secret", "set", name], input);
    assert!(out.status.success(), "{out:?}");
    out
}

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&[&out.stdout[..], &out.stderr[..]].concat()).into_owned()
}

fn dir(home: &Path) -> PathBuf {
    home.join(".eft")
}

fn file(home: &Path) -> PathBuf {
    dir(home).join("secrets.toml")
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn resolve(home: &Path, name: &str) -> Option<String> {
    let secrets = FileSecrets::open(&file(home)).unwrap();
    secrets.resolve(name).map(|s| s.expose().to_owned())
}

#[test]
fn set_list_and_rm_never_show_a_value() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    let mut outputs = vec![
        set(home, "openai", "s3cr3t-openai\n"),
        set(home, "gh.token", "s3cr3t-gh"),
    ];
    // The directory is made for the first secret.
    assert_eq!(mode(&dir(home)), 0o700);
    assert_eq!(mode(&file(home)), 0o600);

    let list = run(home, &["secret", "list"], "");
    assert!(list.status.success(), "{list:?}");
    assert_eq!(String::from_utf8_lossy(&list.stdout), "gh.token\nopenai\n");
    outputs.push(list);

    // A value is never an argument.
    let usage = run(home, &["secret", "set", "openai", "s3cr3t-arg"], "");
    assert_eq!(usage.status.code(), Some(2));
    assert_eq!(resolve(home, "openai").unwrap(), "s3cr3t-openai");

    outputs.push(run(home, &["secret", "rm", "openai"], ""));
    assert!(outputs.last().unwrap().status.success());
    assert_eq!(resolve(home, "openai"), None);
    let missing = run(home, &["secret", "rm", "openai"], "");
    assert_eq!(missing.status.code(), Some(1));
    assert!(text(&missing).contains("no secret `openai`"), "{missing:?}");
    outputs.push(missing);
    // A changed file is still only yours, and no temp file is left.
    assert_eq!(mode(&file(home)), 0o600);
    assert_eq!(fs::read_dir(dir(home)).unwrap().count(), 1);

    for out in &outputs {
        let shown = text(out);
        assert!(!shown.contains("s3cr3t"), "{shown}");
    }
}

#[test]
fn values_with_newlines_and_quotes_are_kept_exactly() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    let values = [
        ("quotes", "a \"b\" 'c' '''d''' \"\"\"e\"\"\""),
        ("lines", "one\ntwo\r\nthree\n"),
        ("escapes", "back\\slash \\n \\u0041 \t tab"),
        ("utf-8", "clé 🔑 = \"x\""),
        ("spaces", "  padded  "),
    ];
    for (name, value) in values {
        // stdin loses one trailing newline, and only one.
        set(home, name, &format!("{value}\n"));
    }
    for (name, value) in values {
        assert_eq!(resolve(home, name).unwrap(), value, "{name}");
    }
}

/// What a secret is for is kept beside its value, which reaches a call as
/// before. A new value leaves it, and with it gone the line is plain again.
#[test]
fn a_secret_may_say_what_it_is_for() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    for name in ["a", "b.c", "d"] {
        set(home, name, "one");
    }
    let (path, about) = (file(home), "To \"open\" pull requests");
    assert!(FileSecrets::describe(&path, "b.c", about).unwrap());
    assert!(!FileSecrets::describe(&path, "none", about).unwrap());
    set(home, "b.c", "two");
    let secrets = FileSecrets::open(&path).unwrap();
    assert_eq!((secrets.about("b.c"), secrets.about("a")), (about, ""));
    assert_eq!(resolve(home, "b.c").as_deref(), Some("two"));
    assert_eq!(resolve(home, "d").as_deref(), Some("one"));
    assert_eq!(text(&run(home, &["secret", "list"], "")), "a\nb.c\nd\n");
    assert_eq!(mode(&path), 0o600);
    assert!(FileSecrets::describe(&path, "b.c", "").unwrap());
    let kept = fs::read_to_string(&path).unwrap();
    assert_eq!(kept, "a = \"one\"\n\"b.c\" = \"two\"\nd = \"one\"\n");
    // Anything else in its table is refused, and no value is said.
    for table in ["value = \"sk-1\"", "value = \"sk-1\"\nabout = \"\"\nx = 1"] {
        fs::write(&path, format!("[a]\n{table}\n")).unwrap();
        let e = FileSecrets::open(&path).err().unwrap().to_string();
        assert!(
            e.contains("`a` is not a string") && !e.contains("sk-1"),
            "{e}"
        );
    }
}

#[test]
fn a_missing_file_holds_no_secrets() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    let list = run(home, &["secret", "list"], "");
    assert!(list.status.success(), "{list:?}");
    assert!(list.stdout.is_empty() && list.stderr.is_empty(), "{list:?}");
    assert_eq!(FileSecrets::open(&file(home)).unwrap().names().count(), 0);
    let rm = run(home, &["secret", "rm", "x"], "");
    assert_eq!(rm.status.code(), Some(1));
    assert!(text(&rm).contains("no secret `x`"), "{rm:?}");
    // Nothing was made.
    assert!(!dir(home).exists());
}

#[test]
fn a_file_or_directory_open_to_others_is_refused() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    set(home, "openai", "s3cr3t-openai");
    let refused = |fix: &str| {
        let fix = format!("chmod {fix}");
        assert!(FileSecrets::open(&file(home)).is_err());
        for args in [&["secret", "list"][..], &["secret", "set", "other"]] {
            let out = run(home, args, "s3cr3t-other");
            assert_eq!(out.status.code(), Some(1), "{args:?}");
            let err = text(&out);
            assert!(err.contains(&fix), "{err}");
            assert!(!err.contains("s3cr3t"), "{err}");
        }
    };

    chmod(&file(home), 0o644);
    refused(&format!("600 {}", file(home).display()));
    chmod(&file(home), 0o620);
    refused(&format!("600 {}", file(home).display()));
    chmod(&file(home), 0o600);
    chmod(&dir(home), 0o755);
    refused(&format!("700 {}", dir(home).display()));
    chmod(&dir(home), 0o700);

    // Nothing the refused commands were given was written.
    assert_eq!(resolve(home, "other"), None);
    assert_eq!(resolve(home, "openai").unwrap(), "s3cr3t-openai");
}

#[test]
fn a_directory_open_to_others_is_refused_before_the_first_secret() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    fs::create_dir(dir(home)).unwrap();
    chmod(&dir(home), 0o755);
    let out = run(home, &["secret", "set", "openai"], "s3cr3t-openai");
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("chmod 700"), "{out:?}");
    assert!(!file(home).exists());
}

#[test]
fn a_symlink_is_refused() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    set(home, "openai", "s3cr3t-openai");
    let elsewhere = dir(home).join("real.toml");
    fs::rename(file(home), &elsewhere).unwrap();
    symlink(&elsewhere, file(home)).unwrap();
    assert!(FileSecrets::open(&file(home)).is_err());
    let out = run(home, &["secret", "list"], "");
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("is a symlink"), "{out:?}");
}

#[test]
fn a_file_that_does_not_parse_is_refused_without_quoting_it() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    set(home, "openai", "s3cr3t-openai");
    for (line, says) in [
        ("broken = \"s3cr3t-unterminated\n", "line 2"),
        ("pin = 3141592653\n", "`pin` is not a string"),
        ("list = [\"s3cr3t-in-a-list\"]\n", "`list` is not a string"),
        (
            "\"bad name\" = \"s3cr3t-x\"\n",
            "`bad name` is not a secret name",
        ),
        ("openai = \"s3cr3t-twice\"\n", "line 2"),
    ] {
        let path = file(home);
        let good = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{good}{line}")).unwrap();
        let out = run(home, &["secret", "list"], "");
        assert_eq!(out.status.code(), Some(1), "{line}");
        let err = text(&out);
        assert!(err.contains(says), "{line}: {err}");
        assert!(!err.contains("s3cr3t") && !err.contains("3141"), "{err}");
        let e = FileSecrets::open(&path).err().unwrap().to_string();
        assert!(!e.contains("s3cr3t") && !e.contains("3141"), "{e}");
        fs::write(&path, good).unwrap();
    }
}

#[test]
fn sets_at_once_lose_no_secret() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    let children: Vec<_> = (0..16)
        .map(|i| {
            let mut child = eft(home, &["secret", "set", &format!("k{i:02}")])
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(b"v").unwrap();
            child
        })
        .collect();
    for child in children {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let names: Vec<String> = FileSecrets::open(&file(home))
        .unwrap()
        .names()
        .map(String::from)
        .collect();
    let want: Vec<String> = (0..16).map(|i| format!("k{i:02}")).collect();
    assert_eq!(names, want);
}

#[test]
fn list_ends_quietly_when_stdout_is_closed() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    for i in 0..100 {
        set(home, &format!("k{i}"), "v");
    }
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = eft(home, &["secret", "list"])
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty(), "{out:?}");
}

/// A pseudo-terminal: its controller and the terminal end.
fn pty() -> (File, File) {
    let (mut controller, mut terminal) = (0, 0);
    use std::ptr::null_mut;
    // SAFETY: two out-pointers; no name, settings or window size.
    let r = unsafe {
        libc::openpty(
            &mut controller,
            &mut terminal,
            null_mut(),
            null_mut(),
            null_mut(),
        )
    };
    assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
    // Not inherited, so a child never holds the controller open: once the
    // test is gone, a child still reading the terminal reads its end.
    for fd in [controller, terminal] {
        // SAFETY: sets a flag on an fd openpty just opened.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    // SAFETY: openpty opened both, and nothing else owns them.
    unsafe { (File::from_raw_fd(controller), File::from_raw_fd(terminal)) }
}

fn echoes(terminal: &File) -> bool {
    // SAFETY: tcgetattr fills the termios when it returns 0.
    let term = unsafe {
        let mut term = std::mem::MaybeUninit::<libc::termios>::uninit();
        assert_eq!(libc::tcgetattr(terminal.as_raw_fd(), term.as_mut_ptr()), 0);
        term.assume_init()
    };
    term.c_lflag & libc::ECHO != 0
}

/// `eft secret set NAME` on the terminal, once it shows its prompt.
fn prompted(home: &Path, terminal: &File) -> std::process::Child {
    let mut child = eft(home, &["secret", "set", "typed"])
        .stdin(terminal.try_clone().unwrap())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = child.stderr.take().unwrap();
    let mut shown = Vec::new();
    let mut buf = [0; 256];
    while !String::from_utf8_lossy(&shown).contains("Value of `typed`: ") {
        let n = err.read(&mut buf).unwrap();
        assert!(n > 0, "{}", String::from_utf8_lossy(&shown));
        shown.extend_from_slice(&buf[..n]);
    }
    child
}

#[test]
fn a_terminal_prompt_does_not_echo_the_value() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    let (mut controller, terminal) = pty();
    assert!(echoes(&terminal));
    let child = prompted(home, &terminal);
    assert!(!echoes(&terminal));
    controller.write_all(b"s3cr3t-typed\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!text(&out).contains("s3cr3t"), "{out:?}");
    assert!(echoes(&terminal));
    assert_eq!(resolve(home, "typed").unwrap(), "s3cr3t-typed");

    // What the terminal shows: the newline, not the value.
    // SAFETY: sets a flag on an fd this test owns.
    unsafe {
        let fd = controller.as_raw_fd();
        libc::fcntl(
            fd,
            libc::F_SETFL,
            libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK,
        );
    }
    let mut screen = Vec::new();
    let _ = controller.read_to_end(&mut screen);
    let screen = String::from_utf8_lossy(&screen);
    assert!(!screen.contains("s3cr3t"), "{screen:?}");
}

#[test]
fn ctrl_c_at_the_prompt_turns_echo_back_on() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    let (_controller, terminal) = pty();
    let mut child = prompted(home, &terminal);
    assert!(!echoes(&terminal));
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    // SAFETY: kill takes no pointers; the pid is our running child's.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
    assert!(echoes(&terminal));
    assert!(!file(home).exists());
}

/// A turn running one call that claims to read `reads`, and its grant.
fn grant(reads: &[&str]) -> (Turn, Grant) {
    let gate = kernel::GateSettings {
        base: Decision::Allow,
        ask_ms: 1_000,
    };
    let mut turn = Turn::new(ConversationId("c".into()), 1, gate, 0);
    let p = Proposal {
        call: CallId("1".into()),
        tool: "t".into(),
        args: BlobRef {
            blob: Digest(format!("sha256:{}", "0".repeat(64))),
            size: 0,
        },
        claims: Some(Claims {
            reads: reads.iter().map(|k| k.to_string()).collect(),
            writes: vec!["workspace:*".into()],
            risk: Risk::Destructive,
        }),
    };
    let mut seq = 1;
    let mut actions = turn.on(TurnInput::Propose(vec![p])).unwrap();
    loop {
        let mut next = Vec::new();
        for a in actions {
            let input = match a {
                Action::Append { .. } => {
                    seq += 1;
                    TurnInput::Durable(seq)
                }
                Action::CollectVotes(id) => TurnInput::Voted(id, vec![]),
                Action::Run(g) => return (turn, g),
                Action::AskUser(_) => unreachable!("the base allows"),
            };
            next.extend(turn.on(input).unwrap());
        }
        actions = next;
    }
}

#[test]
fn a_secret_set_with_the_cli_reaches_only_a_call_that_claims_it() {
    let home = TempDir::new().unwrap();
    let home = home.path();
    set(home, "api", "s3cr3t-api\n");
    set(home, "other", "s3cr3t-other\n");
    let secrets = FileSecrets::open(&file(home)).unwrap();
    let gw = Gateway::new(Box::new(UnconfinedBackend), Box::new(secrets)).unwrap();
    let work = TempDir::new().unwrap();
    let work = fs::canonicalize(work.path()).unwrap();
    let print = |name: &str| gateway::Command {
        argv: ["sh", "-c", "printf %s \"$K\" > out"]
            .map(String::from)
            .to_vec(),
        cwd: work.to_str().unwrap().into(),
        stdin: vec![],
        secrets: vec![("K".into(), name.into())],
    };
    let refused = |r: gateway::Result<_>| matches!(r, Err(GatewayError::NotGranted(_)));

    let (turn, g) = grant(&[]);
    assert!(refused(gw.exec(&turn, &g, &print("api"))));
    let (turn, g) = grant(&["secret:api"]);
    assert!(refused(gw.exec(&turn, &g, &print("other"))));
    assert!(!work.join("out").exists());

    let report = gw.exec(&turn, &g, &print("api")).unwrap();
    assert_eq!(report.exit_code, 0);
    assert_eq!(fs::read(work.join("out")).unwrap(), b"s3cr3t-api");
}
