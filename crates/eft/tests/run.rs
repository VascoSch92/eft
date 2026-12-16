//! `eft run`, the real binary, against the issue's "done when": read a
//! file, propose a write, ask, and write it once you allow it. Also: an
//! edit, deny, text typed before an ask, no terminal, Ctrl-C, escaping,
//! and resuming.
//!
//! The binary gets its own `HOME`, holding `~/.eft/source` with the default
//! plugins, built by `plugins/build.sh`, and `~/.eft/secrets.toml`. The
//! model is a local HTTP server that replays chat completions. Where asks
//! matter, it runs in a pseudo-terminal, and the tests type into it.

#![cfg(unix)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a test waits for what it expects before it fails.
const WAIT: Duration = Duration::from_secs(30);

const CHOOSE: &str = "allow, deny or edit? ";

/// One reply of the scripted model; a held one waits until `release`.
struct Step {
    reply: String,
    hold: Option<Receiver<()>>,
}

fn now(reply: String) -> Step {
    Step { reply, hold: None }
}

/// A reply that waits until the returned sender sends or is dropped.
fn held(reply: String) -> (Step, Sender<()>) {
    let (release, hold) = mpsc::channel();
    let step = Step {
        reply,
        hold: Some(hold),
    };
    (step, release)
}

/// A scripted model: serves one chat completion per request, in order.
/// Returns its port, a channel that gets each request as it arrives, and
/// the request bodies once it is done.
fn serve(steps: Vec<Step>) -> (u16, Receiver<()>, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (arrived, arrivals) = mpsc::channel();
    let server = thread::spawn(move || {
        let mut bodies = Vec::new();
        for step in steps {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            assert!(head.contains("authorization: bearer test-key"), "{head}");
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let mut body = vec![0; len];
            stream.read_exact(&mut body).unwrap();
            bodies.push(String::from_utf8(body).unwrap());
            let _ = arrived.send(());
            if let Some(hold) = step.hold {
                let _ = hold.recv();
            }
            let out = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                step.reply.len(),
                step.reply
            );
            // The client may be gone, as after a second Ctrl-C.
            let _ = stream.write_all(out.as_bytes());
        }
        bodies
    });
    (port, arrivals, server)
}

/// A chat completion with `content` and these tool calls.
fn reply(content: &str, calls: &[(&str, Value)]) -> String {
    let calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (tool, args))| {
            json!({"id": format!("x{i}"), "type": "function",
                   "function": {"name": tool, "arguments": args.to_string()}})
        })
        .collect();
    let mut message = json!({"content": content});
    if !calls.is_empty() {
        message["tool_calls"] = Value::from(calls);
    }
    json!({"choices": [{"message": message}],
           "usage": {"prompt_tokens": 10, "completion_tokens": 5}})
    .to_string()
}

fn read(path: &Path) -> (&'static str, Value) {
    ("fs", json!({"op": "read_file", "path": path}))
}

fn write(path: &Path, content: &str) -> (&'static str, Value) {
    (
        "fs",
        json!({"op": "write_file", "path": path, "content": content}),
    )
}

fn edit(path: &Path, old: &str, new: &str) -> (&'static str, Value) {
    (
        "fs",
        json!({"op": "edit_file", "path": path, "old_text": old, "new_text": new}),
    )
}

fn shell(work: &Path, command: &str) -> (&'static str, Value) {
    ("shell", json!({"command": command, "cwd": work}))
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"])
        .arg("commit.gpgsign=false")
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// A `HOME` for the binary, and a workspace: canonical paths.
struct Home {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
}

/// An empty `HOME` and a workspace.
fn home() -> Home {
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let (home, work) = (base.join("home"), base.join("work"));
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&work).unwrap();
    Home {
        _tmp: tmp,
        home,
        work,
    }
}

/// Gives `h` a source whose model is served on `port`, and the model's key.
fn source(h: &Home, port: u16, ask_ms: u64) {
    let eft = h.home.join(".eft");
    let source = eft.join("source");
    fs::create_dir_all(source.join("plugins")).unwrap();
    let built = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../plugins/target/components"
    );
    for name in [
        "context-basic",
        "policy-base",
        "tool-fs",
        "tool-shell",
        "model-http",
    ] {
        let from = format!("{built}/{}.wasm", name.replace('-', "_"));
        fs::copy(&from, source.join(format!("plugins/{name}.wasm")))
            .expect("run plugins/build.sh first");
    }
    let manifest = format!(
        r#"ask_ms = {ask_ms}

[plugins]
context = ["context-basic"]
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
    fs::write(source.join("eft.toml"), manifest).unwrap();
    git(&source, &["init", "-q"]);
    git(&source, &["add", "."]);
    git(&source, &["commit", "-q", "-m", "source"]);
    // Only you may enter it, or the secrets in it are not read.
    fs::set_permissions(&eft, fs::Permissions::from_mode(0o700)).unwrap();
    eft::FileSecrets::set(&eft.join("secrets.toml"), "model", "test-key").unwrap();
}

/// `eft run` with `args`, in the workspace, with its own `HOME`.
fn eft(h: &Home, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.arg("run")
        .args(args)
        .current_dir(&h.work)
        .env("HOME", &h.home);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    cmd
}

/// Runs `cmd` without a terminal: `input` on stdin, then its end. Kills
/// it if it does not end.
fn piped(mut cmd: Command, input: &str) -> Output {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let pid = child.id() as libc::pid_t;
    let (done, output) = mpsc::channel();
    thread::spawn(move || done.send(child.wait_with_output().unwrap()));
    output.recv_timeout(WAIT).unwrap_or_else(|_| {
        // SAFETY: kill takes no pointers; the child is not reaped yet.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        panic!("eft run did not end");
    })
}

/// What a pseudo-terminal shows, and whether the program has closed it.
type Screen = Arc<(Mutex<(Vec<u8>, bool)>, Condvar)>;

/// `eft run` in a pseudo-terminal, as you would use it. Dropping it kills
/// the program if it still runs, as after a failed test.
struct Session {
    child: Child,
    master: File,
    screen: Screen,
    /// Where the next `expect` starts to look.
    from: usize,
}

impl Session {
    fn start(h: &Home, args: &[&str]) -> Session {
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty fills two fds; no name, settings or size.
        let made = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(made, 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: both fds were just opened and are owned here.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let mut cmd = eft(h, args);
        cmd.stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        // SAFETY: setsid and ioctl are async-signal-safe. The terminal
        // becomes the child's, so Ctrl-C typed into it is SIGINT.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        // The child's copies of the terminal are the only ones left, so it
        // reads as closed once the child is gone.
        drop(cmd);
        let screen: Screen = Arc::default();
        let (shown, mut reader) = (screen.clone(), master.try_clone().unwrap());
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                let n = reader.read(&mut buf).unwrap_or(0);
                let mut s = shown.0.lock().unwrap();
                if n == 0 {
                    s.1 = true;
                } else {
                    s.0.extend_from_slice(&buf[..n]);
                }
                shown.1.notify_all();
                if n == 0 {
                    return;
                }
            }
        });
        Session {
            child,
            master,
            screen,
            from: 0,
        }
    }

    /// Everything shown so far, with the terminal's line ends as `\n`.
    fn shown(&self) -> String {
        let s = self.screen.0.lock().unwrap();
        String::from_utf8_lossy(&s.0).replace("\r\n", "\n")
    }

    /// Waits until `text` is shown after what earlier expects found.
    fn expect(&mut self, text: &str) {
        let deadline = Instant::now() + WAIT;
        let mut s = self.screen.0.lock().unwrap();
        loop {
            let shown = String::from_utf8_lossy(&s.0).replace("\r\n", "\n");
            if let Some(k) = shown.get(self.from..).and_then(|rest| rest.find(text)) {
                self.from += k + text.len();
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero() && !s.1,
                "never shown: {text:?}\n--- the screen ---\n{shown}"
            );
            s = self.screen.1.wait_timeout(s, left).unwrap().0;
        }
    }

    fn send(&mut self, text: &str) {
        self.master.write_all(text.as_bytes()).unwrap();
    }

    /// Waits for the program to end, and returns its exit code and the
    /// whole screen.
    fn end(&mut self) -> (i32, String) {
        let deadline = Instant::now() + WAIT;
        let mut s = self.screen.0.lock().unwrap();
        while !s.1 {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "eft run did not end");
            s = self.screen.1.wait_timeout(s, left).unwrap().0;
        }
        drop(s);
        let status = self.child.wait().unwrap();
        (status.code().unwrap_or(-1), self.shown())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The id in the hint `eft run` leaves on the way out.
fn resume_id(text: &str) -> String {
    let at = text.find("eft run --resume ").expect(text) + "eft run --resume ".len();
    text[at..].split_whitespace().next().unwrap().to_string()
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_file_is_read_then_written_after_you_allow_it() {
    let h = home();
    let (a, b) = (h.work.join("a.txt"), h.work.join("b.txt"));
    fs::write(&a, "hello\n").unwrap();
    let (port, _, server) = serve(vec![
        now(reply("", &[read(&a)])),
        now(reply("", &[write(&b, "HELLO\n")])),
        now(reply("I wrote b.txt.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &[]);
    s.expect("conversation  conv_");
    s.expect(&format!("workspace     {}\n", h.work.display()));
    s.expect("model         scripted\n");
    s.expect("> ");
    s.send("Copy a.txt to b.txt, in capitals.\n");
    s.expect(&format!("- fs read {}\n", a.display()));
    s.expect(&format!("- fs write {}\n", b.display()));
    s.expect(&format!(
        "ask: fs would write {}, a new file, 6 bytes:\n    HELLO\n",
        b.display()
    ));
    s.expect(&format!(
        "  claims: writes file:{}; reversible\n",
        b.display()
    ));
    s.expect("  expires in ");
    s.expect(CHOOSE);
    s.send("allow\n");
    s.expect("I wrote b.txt.\n");
    s.expect("> ");
    s.send("\x04");
    s.expect("to go on: eft run --resume conv_");
    let (code, screen) = s.end();
    println!("{screen}");
    assert_eq!(code, 0, "{screen}");
    assert_eq!(fs::read_to_string(&b).unwrap(), "HELLO\n");
    let bodies = server.join().unwrap();
    // The model saw what the read returned.
    assert!(bodies[1].contains("hello"), "{}", bodies[1]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_edit_shows_the_old_and_the_new_text_and_waits_for_you() {
    let h = home();
    let a = h.work.join("a.txt");
    fs::write(&a, "one\ntwo\nthree\n").unwrap();
    let (port, _, server) = serve(vec![
        now(reply("", &[edit(&a, "two\n", "2\x1b[2J\nand a half\n")])),
        now(reply("Edited.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &[]);
    s.expect("> ");
    s.send("Change two to 2.\n");
    s.expect(&format!("- fs edit {}\n", a.display()));
    s.expect(&format!(
        "ask: fs would edit {}, replacing:\n    two\n  with:\n    2\\x1b[2J\n    and a half\n",
        a.display()
    ));
    s.expect(&format!(
        "  claims: writes file:{}; reversible\n",
        a.display()
    ));
    s.expect(CHOOSE);
    s.send("allow\n");
    s.expect("Edited.\n");
    s.expect("> ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert!(!screen.contains('\x1b'), "{screen}");
    assert_eq!(
        fs::read_to_string(&a).unwrap(),
        "one\n2\x1b[2J\nand a half\nthree\n"
    );
    let bodies = server.join().unwrap();
    // The model saw where the edit was.
    assert!(
        bodies[1].contains("Replaced the text at line 2 of "),
        "{}",
        bodies[1]
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn only_an_explicit_allow_allows_and_deny_refuses() {
    let h = home();
    let b = h.work.join("b.txt");
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&b, "x")])),
        now(reply("Not written.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &[]);
    s.expect("> ");
    s.send("Write b.txt.\n");
    s.expect(CHOOSE);
    // An empty line, or anything else, asks again.
    for typed in ["\n", "yes\n", "allow it\n"] {
        s.send(typed);
        s.expect(typed);
        s.expect(CHOOSE);
    }
    s.send("deny\n");
    s.expect("  refused: denied by you\n");
    s.expect("Not written.\n");
    s.expect("> ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert!(!b.exists());
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn edit_runs_the_call_with_the_arguments_you_type() {
    let h = home();
    let b = h.work.join("b.txt");
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&b, "theirs")])),
        now(reply("Written.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &[]);
    s.expect("> ");
    s.send("Write b.txt.\n");
    s.expect(CHOOSE);
    s.send("edit\n");
    let shown = json!({"op": "write_file", "path": b, "content": "theirs"});
    s.expect(&format!("the arguments now:\n    {shown}\n"));
    s.expect("new arguments");
    s.send("nope\n");
    s.expect("not JSON");
    let mine = json!({"op": "write_file", "path": b, "content": "mine"});
    s.send(&format!("{mine}\n"));
    // Decided again, so asked again, about the new arguments.
    s.expect("a new file, 4 bytes:\n    mine\n");
    s.expect(CHOOSE);
    s.send("allow\n");
    s.expect("Written.\n");
    s.expect("> ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert_eq!(fs::read_to_string(&b).unwrap(), "mine");
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_failed_turn_shows_its_error() {
    let h = home();
    let (port, _, server) = serve(vec![now("{}".into())]);
    source(&h, port, 60_000);

    let out = piped(eft(&h, &[]), "Hello.\n");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("the turn failed: "), "{stderr}");
    assert!(out.stdout.is_empty());
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn text_typed_before_an_ask_does_not_answer_it() {
    let h = home();
    let b = h.work.join("b.txt");
    let (first, release) = held(reply("", &[write(&b, "x")]));
    let (port, arrivals, server) = serve(vec![first, now(reply("Not written.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &[]);
    s.expect("> ");
    s.send("Write b.txt.\n");
    arrivals.recv_timeout(WAIT).unwrap();
    // Typed while the model's reply is on its way, before any ask.
    s.send("allow\n");
    s.expect("allow\n");
    drop(release);
    s.expect("ask: fs would write");
    s.expect(CHOOSE);
    s.send("deny\n");
    s.expect("  refused: denied by you\n");
    s.expect("Not written.\n");
    s.expect("> ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert!(!b.exists());
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn without_a_terminal_an_ask_expires_and_the_call_is_refused() {
    let h = home();
    let b = h.work.join("b.txt");
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&b, "x")])),
        now(reply("Not written.", &[])),
    ]);
    source(&h, port, 1_000);
    // Not committed, so not used, and said so.
    fs::write(h.home.join(".eft/source/notes.txt"), "draft").unwrap();

    let out = piped(eft(&h, &[]), "Write b.txt.\n");
    let (stdout, stderr) = (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    );
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    // Only the model's text is data.
    assert_eq!(stdout, "Not written.\n");
    for said in [
        "ask: fs would write",
        "  no terminal to answer on: the ask will expire, and the call be refused\n",
        "  refused: the ask expired\n",
        "to go on: eft run --resume conv_",
        "has changes that are not committed; they are not used until you commit them\n",
    ] {
        assert!(stderr.contains(said), "{said:?} in\n{stderr}");
    }
    assert!(!b.exists());
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn ctrl_c_at_an_ask_stops_the_turn_and_at_the_prompt_leaves() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("", &[shell(&h.work, "touch never.txt")]))]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &[]);
    s.expect("> ");
    s.send("Touch never.txt.\n");
    s.expect(&format!(
        "ask: shell would run this command, in {}:\n    touch never.txt\n",
        h.work.display()
    ));
    s.expect(CHOOSE);
    s.send("\x03");
    s.expect("stopping...");
    s.expect("  cancelled\n");
    s.expect("stopped\n");
    s.expect("> ");
    s.send("\x03");
    s.expect("to go on: eft run --resume conv_");
    let (code, screen) = s.end();
    assert_eq!(code, 3, "{screen}");
    assert!(!h.work.join("never.txt").exists());
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn ctrl_c_in_a_slow_model_reply_stops_and_a_second_leaves_at_once() {
    let h = home();
    let (late, release) = held(reply("Too late.", &[]));
    let (port, arrivals, server) = serve(vec![late]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &[]);
    s.expect("> ");
    s.send("Take your time.\n");
    arrivals.recv_timeout(WAIT).unwrap();
    s.send("\x03");
    s.expect("stopping...");
    // The reply is still held: the stop waits for it, the second Ctrl-C
    // does not.
    s.send("\x03");
    let (code, screen) = s.end();
    assert_eq!(code, 3, "{screen}");
    assert!(
        screen.contains("to go on: eft run --resume conv_"),
        "{screen}"
    );
    assert!(!screen.contains("Too late."), "{screen}");
    drop(release);
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn escape_sequences_from_the_model_and_a_command_come_out_escaped() {
    let h = home();
    let evil = "\x1b[2J\x1b]0;pwned\x07 hi \u{202e}txt\rX";
    let (port, _, server) = serve(vec![
        now(reply(
            evil,
            &[shell(&h.work, r"printf '\033[31mred\033[0m\n'")],
        )),
        now(reply("Done.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &[]);
    s.expect("> ");
    s.send("Print something red.\n");
    s.expect(CHOOSE);
    s.send("allow\n");
    s.expect("Done.\n");
    s.expect("> ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert!(
        screen.contains(r"\x1b[2J\x1b]0;pwned\x07 hi \u{202e}txt\x0dX"),
        "{screen}"
    );
    assert!(screen.contains(r"\x1b[31mred\x1b[0m"), "{screen}");
    // Not one raw escape, bell, carriage return or override: the
    // terminal's own line ends are `\r\n`, gone in `screen`.
    for c in ['\x1b', '\x07', '\r', '\u{202e}'] {
        assert!(!screen.contains(c), "{c:?} in {screen}");
    }
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_conversation_resumes_where_it_left_off() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("One.", &[])), now(reply("Two.", &[]))]);
    source(&h, port, 60_000);

    let first = piped(eft(&h, &[]), "The first message.\n");
    let stderr = String::from_utf8(first.stderr).unwrap();
    assert_eq!(first.status.code(), Some(0), "{stderr}");
    assert_eq!(first.stdout, b"One.\n");
    let id = resume_id(&stderr);

    // From elsewhere: the workspace is the conversation's.
    fs::create_dir_all(h.home.join("elsewhere")).unwrap();
    let mut cmd = eft(&h, &["--resume", &id]);
    cmd.current_dir(h.home.join("elsewhere"));
    let second = piped(cmd, "The second message.\n");
    let stderr = String::from_utf8(second.stderr).unwrap();
    assert_eq!(second.status.code(), Some(0), "{stderr}");
    assert_eq!(second.stdout, b"Two.\n");
    assert!(
        stderr.contains(&format!("conversation  {id} (resumed)\n")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("workspace     {}\n", h.work.display())),
        "{stderr}"
    );
    let bodies = server.join().unwrap();
    // The model saw the first exchange.
    assert!(bodies[1].contains("The first message."), "{}", bodies[1]);
    assert!(bodies[1].contains("One."), "{}", bodies[1]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_missing_key_says_how_to_set_it() {
    let h = home();
    source(&h, 9, 60_000);
    eft::FileSecrets::remove(&h.home.join(".eft/secrets.toml"), "model").unwrap();
    let out = piped(eft(&h, &[]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("run `eft secret set model`"), "{stderr}");
}

#[test]
fn without_a_source_it_says_to_run_eft_init() {
    let h = home();
    let out = piped(eft(&h, &[]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("run `eft init`"), "{stderr}");
    assert!(out.stdout.is_empty());
}

#[test]
fn a_workspace_and_resume_do_not_go_together() {
    let h = home();
    let out = piped(eft(&h, &["--workspace", ".", "--resume", "conv_x"]), "");
    assert_eq!(out.status.code(), Some(2));
}
