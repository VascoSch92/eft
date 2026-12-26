//! `eft run`, the real binary, against the issue's "done when": read a
//! file, propose a write, ask, and write it once you allow it. Also: an
//! edit, deny, text typed before an ask, no terminal, Ctrl-C, escaping,
//! and resuming. Then the same with the box, and what only the box does.
//!
//! The binary gets its own `HOME`, holding `~/.eft/source` with the default
//! plugins, built by `plugins/build.sh`, and `~/.eft/secrets.toml`. The
//! model is a local HTTP server that replays chat completions. Where asks
//! matter, it runs in a pseudo-terminal, and the tests type into it: with
//! `--plain` for lines, and without for the box, whose screen a terminal
//! emulator reads.

#![cfg(unix)]

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd};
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
    /// The reply is an event stream: `reply` goes first, and this after
    /// the hold.
    rest: Option<String>,
    /// The status and headers a whole reply starts with.
    head: &'static str,
}

const OK: &str = "200 OK";

fn now(reply: String) -> Step {
    Step {
        reply,
        hold: None,
        rest: None,
        head: OK,
    }
}

/// A reply that waits until the returned sender sends or is dropped.
fn held(reply: String) -> (Step, Sender<()>) {
    let (release, hold) = mpsc::channel();
    let step = Step {
        reply,
        hold: Some(hold),
        rest: None,
        head: OK,
    };
    (step, release)
}

/// A reply that comes as an event stream: the events of `first` at once,
/// and those of `rest` once the returned sender sends or is dropped.
fn streamed(first: &[Value], rest: &[Value]) -> (Step, Sender<()>) {
    let events =
        |events: &[Value]| -> String { events.iter().map(|e| format!("data: {e}\n\n")).collect() };
    let (release, hold) = mpsc::channel();
    let step = Step {
        reply: format!(": a comment\n\n{}", events(first)),
        hold: Some(hold),
        rest: Some(events(rest) + "data: [DONE]\n\n"),
        head: OK,
    };
    (step, release)
}

/// A chunk of a streamed chat completion that adds `delta`.
fn chunk(delta: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": delta}], "usage": null})
}

/// The chunk that ends a streamed chat completion, with its usage.
fn usage(reasoning_tokens: u32) -> Value {
    json!({"choices": [],
           "usage": {"prompt_tokens": 10, "completion_tokens": 9,
                     "completion_tokens_details": {"reasoning_tokens": reasoning_tokens}}})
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
            if let Some(rest) = step.rest {
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                            connection: close\r\n\r\n";
                let _ = stream.write_all((head.to_string() + &step.reply).as_bytes());
                if let Some(hold) = step.hold {
                    let _ = hold.recv();
                }
                let _ = stream.write_all(rest.as_bytes());
                continue;
            }
            if let Some(hold) = step.hold {
                let _ = hold.recv();
            }
            let out = format!(
                "HTTP/1.1 {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                step.head,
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

fn list(path: &Path) -> (&'static str, Value) {
    ("fs", json!({"op": "list_dir", "path": path}))
}

fn search(path: &Path, text: &str) -> (&'static str, Value) {
    (
        "fs",
        json!({"op": "search_text", "path": path, "text": text}),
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

/// Every conversation a test leaves must pass `eft log verify`, with the
/// head file at its last event.
impl Drop for Home {
    fn drop(&mut self) {
        if thread::panicking() {
            return;
        }
        let store = self.home.join(".eft/store/conversations");
        for conversation in fs::read_dir(store).into_iter().flatten() {
            let id = conversation.unwrap().file_name();
            let out = self.log(&["verify", id.to_str().unwrap()]);
            assert!(out.ends_with("the head file matches\n"), "{id:?}: {out}");
        }
    }
}

impl Home {
    /// What `eft log` prints with `args`.
    fn log(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_eft"))
            .arg("log")
            .args(args)
            .env("HOME", &self.home)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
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
        "model-responses",
    ] {
        let from = format!("{built}/{}.wasm", name.replace('-', "_"));
        fs::copy(&from, source.join(format!("plugins/{name}.wasm")))
            .expect("run plugins/build.sh first");
    }
    let manifest = format!(
        r#"ask_ms = {ask_ms}

[plugins]
messages = "context-basic"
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
    harness::FileSecrets::set(&eft.join("secrets.toml"), "model", "test-key").unwrap();
}

/// Has the settings of `h` let every new conversation do `what`.
fn permit(h: &Home, what: &str) {
    let source = h.home.join(".eft/source");
    let path = source.join("eft.toml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(path, format!("allow = \"{what}\"\n{manifest}")).unwrap();
    git(&source, &["commit", "-q", "-a", "-m", "permissions"]);
}

/// The same, with the adapter for OpenAI's Responses API and an effort.
fn openai_source(h: &Home, port: u16) {
    source(h, port, 60_000);
    let source = h.home.join(".eft/source");
    let path = source.join("eft.toml");
    let manifest = fs::read_to_string(&path)
        .unwrap()
        .replace("model-http", "model-responses")
        .replace("chat/completions\"", "responses\"\neffort = \"high\"");
    fs::write(path, manifest).unwrap();
    git(&source, &["commit", "-q", "-a", "-m", "openai"]);
}

/// A reply of the Responses API.
fn response(status: &str, output: Value) -> String {
    json!({"id": "resp_1", "status": status, "output": output,
           "usage": {"input_tokens": 10, "output_tokens": 5,
                     "output_tokens_details": {"reasoning_tokens": 4}}})
    .to_string()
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
    ended(child)
}

/// What `child` put out, once it has ended. Kills it if it does not end.
fn ended(child: Child) -> Output {
    let pid = child.id() as libc::pid_t;
    let (done, output) = mpsc::channel();
    thread::spawn(move || done.send(child.wait_with_output().unwrap()));
    output.recv_timeout(WAIT).unwrap_or_else(|_| {
        // SAFETY: kill takes no pointers; the child is not reaped yet.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        panic!("eft run did not end");
    })
}

/// What a pseudo-terminal shows: the bytes, and the screen they draw.
struct Shown {
    bytes: Vec<u8>,
    /// The program has closed the terminal.
    closed: bool,
    term: vt100::Parser<Frames>,
}

/// Whether the program is in the middle of a frame: it has started a
/// synchronized update and not ended it. A terminal shows nothing of a
/// frame until it is whole, and macOS hands one over in pieces.
#[derive(Default)]
struct Frames {
    drawing: bool,
}

impl vt100::Callbacks for Frames {
    fn unhandled_csi(
        &mut self,
        _: &mut vt100::Screen,
        private: Option<u8>,
        _: Option<u8>,
        params: &[&[u16]],
        set: char,
    ) {
        if private == Some(b'?') && params == [[2026]] {
            self.drawing = set == 'h';
        }
    }
}

type Screen = Arc<(Mutex<Shown>, Condvar)>;

/// The terminal's mode, as tcgetattr gives it.
#[derive(Debug, PartialEq, Eq)]
struct Mode {
    flags: [u64; 4],
    chars: Vec<u8>,
}

/// `eft run` in a pseudo-terminal, as you would use it. Dropping it kills
/// the program if it still runs, as after a failed test.
struct Session {
    /// The owner of the terminal's session, which ends as the program did;
    /// see [`under_an_owner`].
    child: Child,
    master: File,
    screen: Screen,
    /// The terminal's mode before the program started.
    before: Mode,
    /// Where the next `expect` starts to look.
    from: usize,
}

impl Session {
    /// `eft run` with `args` in a terminal with no size, as for lines.
    fn start(h: &Home, args: &[&str]) -> Session {
        Session::spawn(eft(h, args), None, false)
    }

    /// `cmd` in a terminal of `size`, rows by columns; with none, it says
    /// 0 by 0, as openpty gives. With `piped`, stdout is a pipe instead,
    /// in `child.stdout`.
    fn spawn(mut cmd: Command, size: Option<(u16, u16)>, piped: bool) -> Session {
        let (rows, cols) = size.unwrap_or((24, 80));
        let (mut master, mut slave) = (0, 0);
        let mut win = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let win = match size {
            Some(_) => &mut win as *mut libc::winsize,
            None => std::ptr::null_mut(),
        };
        // SAFETY: openpty fills two fds; no name or settings.
        let made = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                win,
            )
        };
        assert_eq!(made, 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: both fds were just opened and are owned here.
        let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        let before = mode(&master);
        cmd.stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        if piped {
            cmd.stdout(Stdio::piped());
        }
        // SAFETY: it calls only what is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| under_an_owner());
        }
        let child = cmd.spawn().unwrap();
        // The owner's and the program's copies of the terminal are the only
        // ones left, so it reads as closed once both are gone.
        drop(cmd);
        let shown = Shown {
            bytes: Vec::new(),
            closed: false,
            term: vt100::Parser::new_with_callbacks(
                nonzero(rows),
                nonzero(cols),
                10_000,
                Frames::default(),
            ),
        };
        let screen: Screen = Arc::new((Mutex::new(shown), Condvar::new()));
        let (shown, mut reader) = (screen.clone(), master.try_clone().unwrap());
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                let n = reader.read(&mut buf).unwrap_or(0);
                let mut s = shown.0.lock().unwrap();
                if n == 0 {
                    s.closed = true;
                } else {
                    s.bytes.extend_from_slice(&buf[..n]);
                    s.term.process(&buf[..n]);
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
            before,
            from: 0,
        }
    }

    /// Everything shown so far, with the terminal's line ends as `\n`.
    fn shown(&self) -> String {
        let s = self.screen.0.lock().unwrap();
        String::from_utf8_lossy(&s.bytes).replace("\r\n", "\n")
    }

    /// Waits until `text` is shown after what earlier expects found.
    fn expect(&mut self, text: &str) {
        let deadline = Instant::now() + WAIT;
        let mut s = self.screen.0.lock().unwrap();
        loop {
            let shown = String::from_utf8_lossy(&s.bytes).replace("\r\n", "\n");
            if let Some(k) = shown.get(self.from..).and_then(|rest| rest.find(text)) {
                self.from += k + text.len();
                return;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero() && !s.closed,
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
        while !s.closed {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "eft run did not end");
            s = self.screen.1.wait_timeout(s, left).unwrap().0;
        }
        drop(s);
        let status = self.child.wait().unwrap();
        (status.code().unwrap_or(-1), self.shown())
    }

    /// Waits until the screen is as `ready` wants, and returns its rows.
    /// It looks at whole frames only.
    fn until(&self, what: &str, ready: impl Fn(&vt100::Screen) -> bool) -> Vec<String> {
        let deadline = Instant::now() + WAIT;
        let mut s = self.screen.0.lock().unwrap();
        loop {
            if !s.term.callbacks().drawing && ready(s.term.screen()) {
                return rows(s.term.screen());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let shown = rows(s.term.screen()).join("\n");
            assert!(
                !left.is_zero() && !s.closed,
                "never shown: {what}\n--- the screen ---\n{shown}"
            );
            s = self.screen.1.wait_timeout(s, left).unwrap().0;
        }
    }

    /// Waits until a row of the screen holds `text`, and returns the rows.
    fn shows(&self, text: &str) -> Vec<String> {
        self.until(text, |screen| rows(screen).iter().any(|r| r.contains(text)))
    }

    /// Every row the terminal has had, the scrolled-off ones first.
    fn history(&self) -> Vec<String> {
        let mut s = self.screen.0.lock().unwrap();
        let screen = s.term.screen_mut();
        let (height, _) = screen.size();
        let height = usize::from(height.get());
        screen.set_scrollback(usize::MAX);
        let mut back = screen.scrollback();
        let mut all = Vec::new();
        while back > 0 {
            screen.set_scrollback(back);
            let n = back.min(height);
            all.extend(rows(screen).into_iter().take(n));
            back -= n;
        }
        screen.set_scrollback(0);
        all.extend(rows(screen));
        while all.last().is_some_and(String::is_empty) {
            all.pop();
        }
        all
    }

    /// Makes the window `rows` high and `cols` wide, as dragging it does.
    fn resize(&self, rows: u16, cols: u16) {
        let mut s = self.screen.0.lock().unwrap();
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ reads a valid winsize; the program gets
        // SIGWINCH.
        let set = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
        s.term.screen_mut().set_size(nonzero(rows), nonzero(cols));
    }

    /// The terminal's mode now.
    fn mode(&self) -> Mode {
        mode(&self.master)
    }

    /// Sends `signal` to the program. The owner gets it too, and lets it
    /// pass.
    fn signal(&self, signal: libc::c_int) {
        // SAFETY: kill takes no pointers; the owner is not reaped yet, and
        // its process group is the program's.
        unsafe { libc::kill(-(self.child.id() as libc::pid_t), signal) };
    }
}

/// Runs in the child that `pre_exec` forks, where the terminal is already
/// stdin. Makes it the owner of a new session with that terminal, as your
/// shell is, and returns in a child of it, which becomes the program: so
/// Ctrl-C typed into the terminal is SIGINT for the program. The owner
/// waits for the program, then until all that the terminal holds is read,
/// and ends as the program did.
///
/// Without the owner, the program owns the session and holds the terminal's
/// last copies. When such a process exits, macOS drops what nobody has read
/// within about half a second, so a test whose reader is that late sees a
/// screen that is cut off.
///
/// # Safety
///
/// Only for `pre_exec`. It calls only what is async-signal-safe.
unsafe fn under_an_owner() -> std::io::Result<()> {
    extern "C" fn pass(_: libc::c_int) {}
    let failed = || Err(std::io::Error::last_os_error());
    let interrupted = || std::io::Error::last_os_error().kind() == ErrorKind::Interrupted;
    // SAFETY: none of these takes a pointer but waitpid, which fills
    // `status`.
    unsafe {
        if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
            return failed();
        }
        // What the terminal sends its foreground group, and what a test
        // sends, reaches the owner too. A handler, unlike ignoring, is not
        // passed on to the program.
        let handler = pass as extern "C" fn(libc::c_int) as libc::sighandler_t;
        for signal in [
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTSTP,
            libc::SIGTERM,
            libc::SIGHUP,
        ] {
            libc::signal(signal, handler);
        }
        let program = libc::fork();
        if program < 0 {
            return failed();
        }
        if program == 0 {
            return Ok(());
        }
        // The owner keeps the terminal and nothing else: not the pipe that
        // tells the test that the program started, nor another test's
        // terminal.
        for fd in 3..libc::getdtablesize() {
            libc::close(fd);
        }
        let mut status = 0;
        while libc::waitpid(program, &mut status, 0) < 0 && interrupted() {}
        // The program may have left the owner in the background, where
        // waiting for the terminal would stop it.
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        while libc::tcdrain(0) < 0 && interrupted() {}
        if libc::WIFSIGNALED(status) {
            libc::signal(libc::WTERMSIG(status), libc::SIG_DFL);
            libc::kill(libc::getpid(), libc::WTERMSIG(status));
        }
        libc::_exit(libc::WEXITSTATUS(status))
    }
}

fn nonzero(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).unwrap()
}

/// The rows of `screen`, without the blanks at their ends.
fn rows(screen: &vt100::Screen) -> Vec<String> {
    let (_, width) = screen.size();
    screen
        .rows(0, width.get())
        .map(|r| r.trim_end().to_string())
        .collect()
}

/// Rows `from..to` of `screen` with their look, written as
/// `tui::draw::snapshot` writes rows: cells that look the same in
/// `[tag|…]`, with a colour of eft's by its name and others as
/// `#rrggbb`, `b` for bold, `i` italic, `l` underlined and `sel` reversed.
/// Each row ends with `┊`, as far after the screen's last column as the
/// longest tags push it.
fn looks(screen: &vt100::Screen, from: usize, to: usize) -> String {
    looks_with(screen, from, to, &[])
}

/// [`looks`], with each `(text, by)` of `replace` replaced in the rows
/// before they are lined up: for text that is not the same each run, as a
/// temporary directory.
fn looks_with(screen: &vt100::Screen, from: usize, to: usize, replace: &[(&str, &str)]) -> String {
    const NAMES: [((u8, u8, u8), &str); 7] = [
        ((138, 138, 138), "d"),
        ((86, 182, 194), "c"),
        ((152, 195, 121), "m"),
        ((98, 98, 98), "border"),
        ((198, 120, 221), "you"),
        ((229, 192, 123), "ask"),
        ((232, 112, 112), "error"),
    ];
    let tag = |c: &vt100::Cell| {
        let mut tags = Vec::new();
        match c.fgcolor() {
            vt100::Color::Default => {}
            vt100::Color::Rgb(r, g, b) => {
                tags.push(match NAMES.iter().find(|(rgb, _)| *rgb == (r, g, b)) {
                    Some((_, name)) => name.to_string(),
                    None => format!("#{r:02x}{g:02x}{b:02x}"),
                })
            }
            vt100::Color::Idx(k) => tags.push(format!("idx{k}")),
        }
        for (on, name) in [
            (c.bold(), "b"),
            (c.italic(), "i"),
            (c.underline(), "l"),
            (c.inverse(), "sel"),
        ] {
            if on {
                tags.push(name.to_string());
            }
        }
        tags.join(",")
    };
    let (_, width) = screen.size();
    let mut lines = Vec::new();
    for row in from..to {
        let cells: Vec<vt100::Cell> = (0..width.get())
            .filter_map(|col| screen.cell(row as u16, col).cloned())
            .filter(|c| !c.is_wide_continuation())
            .collect();
        // The blank cells at the row's end, which look as if empty.
        let used = cells
            .iter()
            .rposition(|c| c.has_contents() && (c.contents() != " " || !tag(c).is_empty()))
            .map_or(0, |k| k + 1);
        let mut out = String::new();
        // The columns the cells take, and those the tags take.
        let cols: usize = cells[..used]
            .iter()
            .map(|c| if c.is_wide() { 2 } else { 1 })
            .sum();
        let mut tags = 0;
        let mut k = 0;
        while k < used {
            let look = tag(&cells[k]);
            let end = (k..used).find(|&j| tag(&cells[j]) != look).unwrap_or(used);
            let text: String = cells[k..end]
                .iter()
                .map(|c| if c.has_contents() { c.contents() } else { " " })
                .collect();
            match look.as_str() {
                "" => out.push_str(&text),
                look => {
                    out.push_str(&format!("[{look}|{text}]"));
                    tags += look.len() + 3;
                }
            }
            k = end;
        }
        let before = out.chars().count();
        for (text, by) in replace {
            out = out.replace(text, by);
        }
        let wide = (cols + out.chars().count()).saturating_sub(before);
        lines.push((out, wide + tags, tags));
    }
    let edge = usize::from(width.get()) + lines.iter().map(|l| l.2).max().unwrap_or(0);
    lines
        .iter()
        .map(|(l, wide, _)| format!("{l}{}┊\n", " ".repeat(edge.saturating_sub(*wide))))
        .collect()
}

/// The mode of the terminal whose master end is `master`.
// Its flags are a u64 on macOS, a u32 on Linux.
#[allow(clippy::unnecessary_cast)]
fn mode(master: &File) -> Mode {
    let mut t = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr fills `t` when it returns 0; on the master end, it
    // gives the terminal's mode.
    let got = unsafe { libc::tcgetattr(master.as_raw_fd(), t.as_mut_ptr()) };
    assert_eq!(got, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: filled just above.
    let t = unsafe { t.assume_init() };
    Mode {
        flags: [
            t.c_iflag as u64,
            t.c_oflag as u64,
            t.c_cflag as u64,
            t.c_lflag as u64,
        ],
        chars: t.c_cc.to_vec(),
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.signal(libc::SIGKILL);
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

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("conversation  conv_");
    s.expect(&format!("workspace     {}\n", h.work.display()));
    s.expect("model         scripted\n");
    s.expect("❯ ");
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
    s.expect("❯ ");
    s.send("\x04");
    s.expect("to go on: eft run --resume conv_");
    let (code, screen) = s.end();
    println!("{screen}");
    assert_eq!(code, 0, "{screen}");
    // With lines, eft leaves the terminal's mode alone.
    assert_eq!(s.mode(), s.before, "the terminal's mode");
    assert_eq!(fs::read_to_string(&b).unwrap(), "HELLO\n");
    let bodies = server.join().unwrap();
    // The model saw what the read returned.
    assert!(bodies[1].contains("hello"), "{}", bodies[1]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_listing_and_a_search_ask_only_outside_the_workspace() {
    let h = home();
    let outside = h.work.parent().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(h.work.join("a.txt"), "the needle\n").unwrap();
    fs::write(h.work.join(".env"), "KEY=needle\n").unwrap();
    fs::write(outside.join("far.txt"), "a far needle\n").unwrap();
    let (port, _, server) = serve(vec![
        now(reply("", &[list(&h.work), search(&h.work, "needle")])),
        now(reply("", &[list(&outside)])),
        now(reply("", &[search(&outside, "needle")])),
        now(reply("Done.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
    s.send("Look around.\n");
    // Inside the workspace neither asks: the model's next reply comes.
    s.expect(&format!("- fs list {}\n", h.work.display()));
    s.expect(&format!("- fs search {} for needle\n", h.work.display()));
    s.expect(&format!("- fs list {}\n", outside.display()));
    s.expect(&format!("ask: fs would list {}\n", outside.display()));
    s.expect(&format!(
        "  claims: reads dir:{}/; read-only\n",
        outside.display()
    ));
    s.expect(CHOOSE);
    s.send("allow\n");
    s.expect(&format!("- fs search {} for needle\n", outside.display()));
    s.expect(&format!(
        "ask: fs would search {} for this text:\n    needle\n",
        outside.display()
    ));
    s.expect(CHOOSE);
    s.send("deny\n");
    s.expect("Done.\n");
    s.expect("❯ ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert_eq!(screen.matches("ask: ").count(), 2, "{screen}");
    let bodies = server.join().unwrap();
    // The model saw the listing and the line found, and after your yes
    // the listing outside. It never saw what `.env` holds, or the search
    // you refused.
    for seen in ["a.txt\\n", "1: the needle\\n", "Not shown: 1 entry"] {
        assert!(bodies[1].contains(seen), "{seen} in {}", bodies[1]);
    }
    assert!(bodies[2].contains("far.txt\\n"), "{}", bodies[2]);
    for body in &bodies {
        assert!(!body.contains("KEY=") && !body.contains("a far needle"));
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_line_end_in_a_path_or_a_search_text_adds_no_line_to_an_ask() {
    let h = home();
    let outside = h.work.parent().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    let out = outside.display();
    // A path and a text that go on as the last line of an ask would.
    let fake = "\n  claims: reads nothing; read-only";
    let path = PathBuf::from(format!("{out}/a{fake}"));
    let (port, _, server) = serve(vec![
        now(reply("", &[list(&path)])),
        now(reply("", &[search(&outside, &format!("x{fake}"))])),
        now(reply("", &[read(&path)])),
        now(reply("Done.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
    s.send("Look around.\n");
    // The line end is shown as `\n`, so each stays on its line.
    let fake = "\\n  claims: reads nothing; read-only";
    s.expect(&format!("- fs list {out}/a{fake}\n"));
    s.expect(&format!(
        "ask: fs would list {out}/a{fake}\n  claims: reads dir:{out}/a{fake}/; read-only\n"
    ));
    s.expect(CHOOSE);
    s.send("deny\n");
    s.expect(&format!("- fs search {out} for x{fake}\n"));
    s.expect(&format!(
        "ask: fs would search {out} for this text:\n    x{fake}\n  claims: reads dir:{out}/; read-only\n"
    ));
    s.expect(CHOOSE);
    s.send("deny\n");
    s.expect(&format!("- fs read {out}/a{fake}\n"));
    s.expect(&format!(
        "ask: fs would read {out}/a{fake}\n  claims: reads file:{out}/a{fake}; read-only\n"
    ));
    s.expect(CHOOSE);
    s.send("deny\n");
    s.expect("Done.\n");
    s.expect("❯ ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    // Each ask has one line of claims: its own.
    assert_eq!(screen.matches("\n  claims: ").count(), 3, "{screen}");
    server.join().unwrap();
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

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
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
    s.expect("❯ ");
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

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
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
    s.expect("❯ ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert!(!b.exists());
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_command_you_deny_never_runs() {
    let h = home();
    let (port, _, server) = serve(vec![
        now(reply("", &[shell(&h.work, "touch never.txt")])),
        now(reply("Not touched.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
    s.send("Touch never.txt.\n");
    s.expect("ask: shell would run this command");
    s.expect(CHOOSE);
    s.send("deny\n");
    s.expect("  refused: denied by you\n");
    s.expect("Not touched.\n");
    s.expect("❯ ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert!(!h.work.join("never.txt").exists());
    let bodies = server.join().unwrap();
    let refused = "[The user refused this call. It did not run.]";
    assert!(bodies[1].contains(refused), "{}", bodies[1]);
}

/// You deny a command three times. One step of training makes a policy of
/// it, which refuses the command and asks no more, until you roll it back.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_agent_learns_to_refuse_what_you_denied() {
    let h = home();
    let push = |to: &str| {
        let calls = [shell(&h.work, &format!("git push --force {to}"))];
        [now(reply("", &calls)), now(reply("Not pushed.", &[]))]
    };
    let rule = |text: &str| {
        let rule = json!({"tool": "shell", "field": "command", "text": text});
        now(reply(&rule.to_string(), &[]))
    };
    let mut steps: Vec<Step> = ["a", "b", "c"].into_iter().flat_map(push).collect();
    // The first rule is about nothing that was denied, so it asks again.
    steps.extend([rule("rm"), rule("git push --force")]);
    steps.extend(push("d"));
    let plain = [shell(&h.work, "git push nowhere")];
    steps.extend([now(reply("", &plain)), now(reply("Done.", &[]))]);
    steps.extend(push("e"));
    let (port, _, server) = serve(steps);

    let says = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
        cmd.args(args).env("HOME", &h.home);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
    says(&["init", "--model", "scripted", "--url", &url]);
    let secrets = h.home.join(".eft/secrets.toml");
    harness::FileSecrets::set(&secrets, "model", "test-key").unwrap();
    let source = h.home.join(".eft/source");
    let manifest = fs::read_to_string(source.join("eft.toml")).unwrap();
    let key = "key = { secret = \"model\", header = \"authorization\", prefix = \"Bearer \" }";
    let manifest = manifest.replace("[model]\n", &format!("[model]\n{key}\n"));
    fs::write(source.join("eft.toml"), manifest).unwrap();
    let recipe = r#"[objective]
outcomes = ["denied_refused", "allowed_not_refused"]

[windows]
dev = 1
gate = 1
test = 1

[gate]
rule = "net_gain >= 1"
regressions = 0
reproduce = 2
cap = 1
queries = 5

[plugins]
attributor = "plugins/attrib-trace"
search = "plugins/search-policy"

[budget]
model_calls = 3
"#;
    fs::write(source.join("train.toml"), recipe).unwrap();
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-q", "-m", "train"]);

    // CI has no sandbox for a build.
    let train = ["train", "--once", "--unconfined"];
    let said = says(&train);
    assert!(said.contains("has 0 of the 1 conversations"), "{said}");
    let denies = || {
        let mut s = Session::start(&h, &["-p", "Push it."]);
        s.expect(CHOOSE);
        s.send("deny\n");
        s.expect("Not pushed.\n");
        assert_eq!(s.end().0, 0);
    };
    (0..3).for_each(|_| denies());

    let said = says(&train);
    let learned = "Tried policy.no-git-push-force-";
    assert!(said.starts_with(learned), "{said}");
    let why = "You denied `git push --force` in `command` of shell, ";
    assert!(said.contains(why), "{said}");
    let (id, tag) = said
        .split_once("Candidate ")
        .and_then(|(_, rest)| rest.split_once(" passed. It is on main, as "))
        .unwrap_or_else(|| panic!("{said}"));
    let tag = tag.lines().next().unwrap().trim_end_matches('.');
    // The ledger has it, with the bit of the gate.
    let shown = says(&["cand", "show", id]);
    let last = shown.lines().last().unwrap();
    assert!(last.contains("  accepted "), "{shown}");

    // It refuses the command, and asks nobody.
    let out = piped(eft(&h, &["-p", "Push it."]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("  refused: denied by policy\n"), "{stderr}");
    let log = h.log(&["show", &resume_id(&stderr)]);
    let why = "you denied `git push --force` before";
    assert!(log.contains(why), "{log}");
    assert!(!stderr.contains("ask"), "{stderr}");
    // There is nothing more to learn from what you denied so far.
    assert!(says(&train).contains("has 0 of the 1 conversations"));
    // What you did not deny is asked about as before, and runs.
    let mut s = Session::start(&h, &["-p", "Push it."]);
    s.expect(CHOOSE);
    s.send("allow\n");
    s.expect("Done.\n");
    assert_eq!(s.end().0, 0);

    // The version before it asks you again.
    says(&["rollback", &format!("{tag}^")]);
    denies();
    let bodies = server.join().unwrap();
    assert_eq!(bodies.len(), 14);
    assert!(bodies[6].contains("git push --force a"), "{}", bodies[6]);
    let again = "it refuses none of the calls that the user denied";
    assert!(bodies[7].contains(again), "{}", bodies[7]);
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

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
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
    s.expect("❯ ");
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
fn a_prompt_is_one_turn_and_its_reply_is_on_stdout() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Hello to you.", &[]))]);
    source(&h, port, 60_000);

    // What stdin holds is not a message.
    let out = piped(eft(&h, &["-p", "Hello."]), "Not sent.\n");
    let (stdout, stderr) = (
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    );
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(stdout, "Hello to you.\n");
    assert!(stderr.contains("conversation  conv_"), "{stderr}");
    assert!(
        stderr.contains("to go on: eft run --resume conv_"),
        "{stderr}"
    );
    assert!(!stderr.contains("Ctrl-D"), "{stderr}");
    let bodies = server.join().unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("Hello."), "{}", bodies[0]);
    assert!(!bodies[0].contains("Not sent."), "{}", bodies[0]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_prompt_with_json_prints_each_event_of_its_turn_as_it_is_logged() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("One.", &[])), now(reply("Two.", &[]))]);
    source(&h, port, 60_000);

    let first = piped(eft(&h, &["-p", "First."]), "");
    let id = resume_id(&String::from_utf8(first.stderr).unwrap());
    let before = h.log(&["show", &id, "--json"]).lines().count();

    let out = piped(eft(&h, &["--resume", &id, "-p", "Second.", "--json"]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    // The lines the turn added to the log, byte for byte, and no other.
    let stdout = String::from_utf8(out.stdout).unwrap();
    let log = h.log(&["show", &id, "--json"]);
    let added: Vec<&str> = log.lines().skip(before).collect();
    assert_eq!(stdout.lines().collect::<Vec<_>>(), added);
    let events: Vec<Value> = added
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events[0]["kind"], "input.user");
    let last = events.last().unwrap();
    assert_eq!(last["kind"], "conversation.state");
    assert_eq!(
        last["body"],
        json!({"state": "Ended", "reason": "Completed"})
    );
    assert!(events.iter().all(|e| e["conversation"] == id.as_str()));
    // The second request holds the first turn.
    let bodies = server.join().unwrap();
    assert!(bodies[1].contains("First.") && bodies[1].contains("Second."));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_prompt_whose_turn_fails_exits_with_1() {
    let h = home();
    let (port, _, server) = serve(vec![now("{}".into())]);
    source(&h, port, 60_000);

    let out = piped(eft(&h, &["-p", "Hello."]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("the turn failed: "), "{stderr}");
    assert!(out.stdout.is_empty());
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_prompt_without_a_terminal_never_answers_an_ask() {
    let h = home();
    let b = h.work.join("b.txt");
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&b, "x")])),
        now(reply("Not written.", &[])),
    ]);
    source(&h, port, 1_000);

    let out = piped(eft(&h, &["-p", "Write b.txt."]), "allow\n");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "Not written.\n");
    assert!(stderr.contains("  refused: the ask expired\n"), "{stderr}");
    assert!(!b.exists());
    assert_eq!(server.join().unwrap().len(), 2);
}

/// With --allow edits, a write in the workspace needs no answer, so -p
/// without a terminal can make it.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_prompt_with_allow_runs_what_it_allows_without_an_answer() {
    let h = home();
    let b = h.work.join("b.txt");
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&b, "x")])),
        now(reply("Written.", &[])),
    ]);
    source(&h, port, 1_000);

    let out = piped(eft(&h, &["-p", "Write b.txt.", "--allow", "edits"]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "Written.\n");
    assert!(!stderr.contains("ask"), "{stderr}");
    assert_eq!(fs::read_to_string(&b).unwrap(), "x");
    assert_eq!(server.join().unwrap().len(), 2);
}

/// A new conversation starts with the permissions of the settings, unless
/// --allow says others. One that was there before keeps its own.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_new_conversation_starts_with_the_permissions_of_the_settings() {
    let h = home();
    let file = |name: &str| h.work.join(name);
    let (port, _, server) = serve(vec![
        now(reply("Hello.", &[])),
        now(reply("", &[write(&file("new"), "x")])),
        now(reply("Done.", &[])),
        now(reply("", &[write(&file("asked"), "x")])),
        now(reply("Done.", &[])),
        now(reply("", &[write(&file("old"), "x")])),
        now(reply("Done.", &[])),
    ]);
    source(&h, port, 300);
    let run = |args: &[&str]| {
        let out = piped(eft(&h, args), "");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        stderr
    };
    let said = run(&["-p", "Hi."]);
    let old = said.split_whitespace().find(|w| w.starts_with("conv_"));

    permit(&h, "edits");
    run(&["-p", "Write new."]);
    assert!(file("new").exists());
    let said = run(&["-p", "Write asked.", "--allow", "ask"]);
    assert!(said.contains("refused: the ask expired"), "{said}");
    let said = run(&["-p", "Write old.", "--resume", old.unwrap()]);
    assert!(said.contains("refused: the ask expired"), "{said}");
    assert!(!file("asked").exists() && !file("old").exists());
    assert_eq!(server.join().unwrap().len(), 7);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_prompt_in_a_terminal_waits_for_your_answer_to_an_ask() {
    let h = home();
    let b = h.work.join("b.txt");
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&b, "x")])),
        now(reply("Written.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &["-p", "Write b.txt."]);
    s.expect("ask: fs would write");
    s.expect(CHOOSE);
    s.send("allow\n");
    s.expect("Written.\n");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert_eq!(fs::read_to_string(&b).unwrap(), "x");
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn ctrl_c_stops_the_turn_of_a_prompt_and_the_exit_code_says_so() {
    let h = home();
    let (late, release) = held(reply("", &[shell(&h.work, "touch never.txt")]));
    let (port, arrivals, server) = serve(vec![late]);
    source(&h, port, 60_000);

    // In a terminal, a prompt still draws no box.
    let mut s = Session::start(&h, &["-p", "Touch never.txt."]);
    s.expect("conversation  conv_");
    arrivals.recv_timeout(WAIT).unwrap();
    s.send("\x03");
    s.expect("stopping...");
    // The reply is still held: the stop does not wait for it.
    s.expect("stopped\n");
    drop(release);
    s.expect("to go on: eft run --resume conv_");
    let (code, screen) = s.end();
    assert_eq!(code, 3, "{screen}");
    assert!(!h.work.join("never.txt").exists());
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_model_call_that_is_tried_again_says_why_and_when() {
    let h = home();
    let fails = |head| Step {
        head,
        ..now("{}".into())
    };
    let (port, _, server) = serve(vec![
        fails("429 X\r\nretry-after: 1"),
        fails("503 X\r\nretry-after: 1"),
        now(reply("Hello.", &[])),
    ]);
    source(&h, port, 60_000);

    let out = piped(eft(&h, &["-p", "Hello."]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(out.stdout, b"Hello.\n");
    for line in [
        "rate limited, trying again in 1s\n",
        "the model's server failed with status 503, trying again in 1s\n",
    ] {
        assert!(stderr.contains(line), "{stderr}");
    }
    assert_eq!(server.join().unwrap().len(), 3);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_prompt_whose_turn_cannot_run_ends_with_the_error() {
    use event_log::{BlobStore, JsonlStore, LocalBlobStore, LogStore};

    let h = home();
    let (port, _, _server) = serve(vec![now(reply("Never asked.", &[]))]);
    source(&h, port, 60_000);
    // The prompt's text was redacted in another conversation, so it can't
    // be stored: the turn ends before it logs anything.
    let root = h.home.join(".eft/store");
    let (store, blobs) = (JsonlStore::new(&root), LocalBlobStore::new(&root));
    let other = types::ConversationId("conv_other".into());
    let fence = store.acquire(&other).unwrap();
    let prompt = blobs.put(b"Hello.").unwrap();
    let ts = "2026-12-03T10:15:02.123Z".parse().unwrap();
    blobs
        .redact(&store, &other, fence, ts, &prompt.blob, "a secret")
        .unwrap();
    drop(store);

    let out = piped(eft(&h, &["-p", "Hello."]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("eft: "), "{stderr}");
    assert!(out.stdout.is_empty());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_closed_stdout_does_not_end_a_prompt_before_its_turn_ends() {
    use std::io::{BufRead, BufReader};

    let h = home();
    // A reply that makes the turn fail.
    let (late, release) = held("{}".into());
    let (port, arrivals, server) = serve(vec![late]);
    source(&h, port, 60_000);

    let mut child = eft(&h, &["-p", "Hello.", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // As `| head -1` does: it reads one line and closes stdout.
    let mut first = String::new();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    lines.read_line(&mut first).unwrap();
    drop(lines);
    arrivals.recv_timeout(WAIT).unwrap();
    drop(release);
    let out = ended(child);
    let stderr = String::from_utf8(out.stderr).unwrap();
    // The exit code it would have had, and a log that is closed, which
    // `Home` checks.
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(first.contains(r#""kind":"input.user""#), "{first}");
    assert!(stderr.contains("the turn failed: "), "{stderr}");
    assert!(
        stderr.contains("to go on: eft run --resume conv_"),
        "{stderr}"
    );
    assert_eq!(server.join().unwrap().len(), 1);
}

/// --allow is sent with the first message, and not before: sending takes
/// the lease, so a turn left open by a crash would run unseen.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn allow_waits_for_the_first_message_on_a_resume() {
    use event_log::{JsonlStore, LogStore};

    let h = home();
    let (lost, release) = held(reply("Lost.", &[]));
    let (port, arrivals, _server) = serve(vec![lost, now(reply("Old.", &[]))]);
    source(&h, port, 60_000);
    // eft is killed while the model writes its first reply.
    let mut first = eft(&h, &["-p", "First."])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    arrivals.recv_timeout(WAIT).unwrap();
    first.kill().unwrap();
    let said = String::from_utf8(first.wait_with_output().unwrap().stderr).unwrap();
    drop(release);
    let id = said
        .split_whitespace()
        .find(|w| w.starts_with("conv_"))
        .expect(&said);

    // Resumed with --allow, and left with nothing sent.
    let out = piped(eft(&h, &["--resume", id, "--allow", "all", "--plain"]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let store = JsonlStore::new(h.home.join(".eft/store"));
    let events = store
        .read(&types::ConversationId(id.into()), 1, 1_000)
        .unwrap();
    let ran = events.iter().any(|e| {
        matches!(
            e.body,
            types::Body::InputAllow(_)
                | types::Body::ConversationState(types::ConversationState::Recovering)
        )
    });
    assert!(!ran, "{events:#?}");
    assert!(arrivals.try_recv().is_err(), "the open turn ran");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_prompt_after_a_crash_puts_only_its_own_turn_on_stdout() {
    for json in [false, true] {
        let h = home();
        let (lost, release) = held(reply("Lost.", &[]));
        let (port, arrivals, server) =
            serve(vec![lost, now(reply("Old.", &[])), now(reply("New.", &[]))]);
        source(&h, port, 60_000);

        // eft is killed while the model writes its first reply.
        let mut first = eft(&h, &["-p", "First."])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        arrivals.recv_timeout(WAIT).unwrap();
        first.kill().unwrap();
        let said = String::from_utf8(first.wait_with_output().unwrap().stderr).unwrap();
        drop(release);
        let id = said
            .split_whitespace()
            .find(|w| w.starts_with("conv_"))
            .expect(&said);

        // The turn that was left open runs first, and stdout has none of it.
        let mut args = vec!["--resume", id, "-p", "Second."];
        args.extend(json.then_some("--json"));
        let out = piped(eft(&h, &args), "");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        if json {
            let kinds: Vec<Value> = stdout
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap()["kind"].take())
                .collect();
            assert_eq!(kinds[0], "input.user", "{kinds:?}");
            let ends = kinds.iter().filter(|k| *k == "turn.ended").count();
            assert_eq!(ends, 1, "{kinds:?}");
        } else {
            assert_eq!(stdout, "New.\n");
        }
        assert_eq!(server.join().unwrap().len(), 3);
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_prompt_with_json_keeps_the_lines_on_stderr_apart() {
    let h = home();
    // The command puts out a line with no end, and waits for the test.
    let wait = "printf abc; while [ ! -e go ]; do sleep 0.05; done; exit 3";
    let (port, _, server) = serve(vec![
        now(reply("", &[shell(&h.work, wait)])),
        now(reply("It failed.", &[])),
    ]);
    source(&h, port, 60_000);

    // A terminal to answer on, and stdout in a pipe.
    let cmd = eft(&h, &["-p", "Run it.", "--json"]);
    let mut s = Session::spawn(cmd, None, true);
    let mut stdout = s.child.stdout.take().unwrap();
    s.expect(CHOOSE);
    s.send("allow\n");
    // What the command put out is shown while it runs, and ends its line
    // before the next one starts, whatever went to stdout in between.
    s.expect("abc");
    fs::write(h.work.join("go"), "").unwrap();
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert!(screen.contains("abc\n  exit code 3\n"), "{screen}");
    let mut out = String::new();
    stdout.read_to_string(&mut out).unwrap();
    assert!(out.lines().count() > 1, "{out}");
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_prompt_with_json_puts_no_text_on_stdout_while_the_model_writes() {
    let h = home();
    let (written, release) = streamed(
        &[
            chunk(json!({"role": "assistant", "content": ""})),
            chunk(json!({"content": "Four, I"})),
        ],
        &[chunk(json!({"content": " think.\n"})), usage(0)],
    );
    drop(release);
    let (port, _, server) = serve(vec![written]);
    source(&h, port, 60_000);

    let out = piped(eft(&h, &["-p", "What is two and two?", "--json"]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.lines().count() > 1, "{stdout}");
    for line in stdout.lines() {
        let event: Value = serde_json::from_str(line).expect(line);
        assert!(event["kind"].is_string(), "{line}");
    }
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_prompt_whose_budget_is_spent_exits_with_1() {
    let h = home();
    let a = h.work.join("a.txt");
    fs::write(&a, "hello\n").unwrap();
    // The budget of `source` is ten model calls, and each asks for more.
    let again = || now(reply("", &[read(&a)]));
    let (port, _, server) = serve((0..10).map(|_| again()).collect());
    source(&h, port, 60_000);

    let out = piped(eft(&h, &["-p", "Read a.txt for ever."]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("the turn ended: its budget is spent\n"),
        "{stderr}"
    );
    assert_eq!(server.join().unwrap().len(), 10);
}

#[test]
fn json_without_a_prompt_and_an_empty_prompt_are_usage_errors() {
    let h = home();
    for (args, said) in [
        (&["--json"][..], "--prompt <PROMPT>"),
        (&["-p", ""], "the prompt is empty"),
        (&["-p", " \n"], "the prompt is empty"),
    ] {
        let out = piped(eft(&h, args), "");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains(said), "{said:?} in\n{stderr}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
    // Nothing was started.
    assert!(!h.home.join(".eft").exists());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_version_runs_the_commit_it_names_and_the_log_says_which() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Old.", &[])), now(reply("New.", &[]))]);
    source(&h, port, 60_000);
    let source = h.home.join(".eft/source");
    let head = || {
        let git = Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(git.stdout).unwrap().trim().to_string()
    };
    let old = head();
    // The next commit names another model.
    let path = source.join("eft.toml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(&path, manifest.replace("\"scripted\"", "\"newer\"")).unwrap();
    git(&source, &["commit", "-q", "-a", "-m", "newer"]);
    let new = head();
    // And a change that is not committed.
    fs::write(&path, manifest.replace("\"scripted\"", "\"newest\"")).unwrap();
    let warning = "has changes that are not committed";

    // A turn on the older commit, named by the start of its hash, then one
    // on the latest, in the same conversation. Only the latest warns of
    // what is not committed: a version you name is run as it is.
    let first = piped(eft(&h, &["--version", &old[..8], "-p", "Hi."]), "");
    let stderr = String::from_utf8(first.stderr).unwrap();
    assert_eq!(first.status.code(), Some(0), "{stderr}");
    assert_eq!(first.stdout, b"Old.\n");
    assert!(stderr.contains("model         scripted\n"), "{stderr}");
    assert!(!stderr.contains(warning), "{stderr}");
    let id = resume_id(&stderr);
    let second = piped(eft(&h, &["--resume", &id, "-p", "Again."]), "");
    let stderr = String::from_utf8(second.stderr).unwrap();
    assert_eq!(second.stdout, b"New.\n", "{stderr}");
    assert!(stderr.contains("model         newer\n"), "{stderr}");
    assert!(stderr.contains(warning), "{stderr}");
    let bodies = server.join().unwrap();
    assert!(bodies[0].contains("\"scripted\"") && bodies[1].contains("\"newer\""));

    // Each turn's end names the commit it ran.
    let log = h.log(&["show", &id, "--kind", "turn.ended", "--json"]);
    let commit = |line: &str| {
        let event: Value = serde_json::from_str(line).unwrap();
        event["body"]["commit"].as_str().unwrap().to_string()
    };
    assert_eq!(log.lines().map(commit).collect::<Vec<_>>(), [old, new]);

    // A name that is no commit starts nothing.
    let out = piped(eft(&h, &["--version", "nope", "-p", "Hi."]), "");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "eft: the source: `nope` names no commit\n"
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_new_version_of_the_agent_runs_from_the_next_turn_on() {
    let h = home();
    // Eight replies. The model writes each of the first six only when
    // the test lets it.
    let texts = [
        "One.", "Two.", "Three.", "Four.", "Five.", "Six.", "Seven.", "Eight.",
    ];
    let (waits, go): (Vec<_>, Vec<_>) = texts[..6].iter().map(|t| held(reply(t, &[]))).unzip();
    let rest = texts[6..].iter().map(|t| now(reply(t, &[])));
    let (port, arrivals, server) = serve(waits.into_iter().chain(rest).collect());
    source(&h, port, 60_000);
    let source = h.home.join(".eft/source");
    let path = source.join("eft.toml");
    let manifest = fs::read_to_string(&path).unwrap();
    let head = || {
        let git = Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(git.stdout).unwrap().trim().to_string()
    };
    // Commits `manifest` as the agent's next version.
    let commit = |manifest: String| {
        fs::write(&path, manifest).unwrap();
        git(&source, &["commit", "-q", "-a", "-m", "next"]);
        head()
    };
    let old = head();

    // Eight messages. While the model writes its first reply, a version
    // lands that names another model. Then, one with each reply: a
    // version that does not load, as it binds a plugin that is not there;
    // one that loads and does not start, with a tool bound twice; and
    // one whose model has a key that is not set. Nothing lands with the
    // fifth reply, so the last of them is found again. With the sixth
    // the source can no longer be read.
    let mut child = eft(&h, &["--plain"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"1\n2\n3\n4\n5\n6\n7\n8\n").unwrap();
    drop(stdin);
    // Lets the model write the reply it was asked for, after `lands`.
    let mut go = go.into_iter();
    let mut during = |lands: &dyn Fn() -> String| {
        arrivals.recv_timeout(WAIT).unwrap();
        let landed = lands();
        go.next().unwrap().send(()).unwrap();
        landed
    };
    let new = during(&|| commit(manifest.replace("\"scripted\"", "\"newer\"")));
    let tools = "\"tool-shell\"]";
    let broken = during(&|| commit(manifest.replace(tools, "\"tool-shell\", \"none\"]")));
    let twice = during(&|| commit(manifest.replace(tools, "\"tool-shell\", \"tool-shell\"]")));
    let keyless = during(&|| commit(manifest.replace("secret = \"model\"", "secret = \"other\"")));
    during(&String::new);
    let at = source.join(".git/HEAD");
    let on = fs::read_to_string(&at).unwrap();
    during(&|| {
        fs::write(&at, "nothing\n").unwrap();
        String::new()
    });
    let out = ended(child);
    fs::write(&at, on).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(
        out.stdout,
        texts.map(|t| format!("{t}\n")).concat().as_bytes(),
        "{stderr}"
    );

    // The turn that ran when the version landed ended on the old one. The
    // next ones run the new one, and none of those after it.
    let bodies = server.join().unwrap();
    let models: Vec<bool> = bodies.iter().map(|b| b.contains("\"newer\"")).collect();
    assert_eq!(models, [false, true, true, true, true, true, true, true]);
    let id = resume_id(&stderr);
    let log = h.log(&["show", &id, "--kind", "turn.ended", "--json"]);
    let ran = |line: &str| {
        let event: Value = serde_json::from_str(line).unwrap();
        event["body"]["commit"].as_str().unwrap().to_string()
    };
    let ran: Vec<String> = log.lines().map(ran).collect();
    assert_eq!(ran[0], old);
    assert_eq!(ran[1..], vec![new.clone(); 7]);
    // Each is said once, with why.
    let once = |text: &str| assert_eq!(stderr.matches(text).count(), 1, "{text}\n{stderr}");
    once(&format!("the agent is now version {}\n", &new[..12]));
    once("the agent is now");
    let not = |version: &str, what: &str, why: &str| {
        let goes = &new[..12];
        let version = &version[..12];
        once(&format!(
            "version {version} of the agent does not {what}, so version {goes} goes on: {why}"
        ));
    };
    not(&broken, "load", "");
    not(&twice, "start", "");
    not(
        &keyless,
        "load",
        "the model's key, the secret `other`, is not set",
    );
    once("the agent's source: ");
    once(&format!("; version {} goes on\n", &new[..12]));

    // A version you name is the one that runs, whatever lands.
    let (first, one) = held(reply("One.", &[]));
    let (again, arrivals, server) = serve(vec![first, now(reply("Two.", &[]))]);
    let served = manifest.replace(&format!(":{port}/"), &format!(":{again}/"));
    assert_ne!(served, manifest);
    let pinned = commit(served.clone());
    let mut child = eft(&h, &["--plain", "--version", &pinned])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"1\n2\n").unwrap();
    drop(stdin);
    arrivals.recv_timeout(WAIT).unwrap();
    commit(served.replace("\"scripted\"", "\"newer\""));
    one.send(()).unwrap();
    let out = ended(child);
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.stdout, b"One.\nTwo.\n", "{stderr}");
    assert!(!stderr.contains("the agent is now"), "{stderr}");
    let bodies = server.join().unwrap();
    assert!(bodies.iter().all(|b| b.contains("\"scripted\"")));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn openai_gets_its_reasoning_back_and_each_request_continues_the_last() {
    let h = home();
    let (a, b) = (h.work.join("a.txt"), h.work.join("b.txt"));
    fs::write(&a, "from a").unwrap();
    fs::write(&b, "from b").unwrap();
    let reasoning = |n: u32| {
        json!({"id": format!("rs_{n}"), "type": "reasoning", "summary": [],
               "encrypted_content": format!("sealed {n}")})
    };
    let message = |phase: &str, text: &str| {
        json!({"id": "msg_1", "type": "message", "role": "assistant", "status": "completed",
               "phase": phase,
               "content": [{"type": "output_text", "text": text, "annotations": []}]})
    };
    let call = |n: u32, id: &str, (tool, args): (&str, Value)| {
        json!({"id": format!("fc_{n}"), "type": "function_call", "status": "completed",
               "call_id": id, "name": tool, "arguments": args.to_string()})
    };
    // The second call comes after more reasoning, so the order shows.
    let first = |x: &str, y: &str| {
        vec![
            reasoning(1),
            message("commentary", "Reading both."),
            call(1, x, read(&a)),
            reasoning(2),
            call(2, y, read(&b)),
        ]
    };
    let last = [reasoning(3), message("final_answer", "They differ.")];
    let (port, _, server) = serve(vec![
        now(response("completed", json!(first("call_x", "call_y")))),
        now(response("completed", json!(last))),
        now(response(
            "completed",
            json!([message("final_answer", "Bye.")]),
        )),
    ]);
    openai_source(&h, port);

    let out = piped(eft(&h, &[]), "Compare a.txt and b.txt.\n");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.stdout, b"Reading both.\nThey differ.\n", "{stderr}");
    // OpenAI keeps the reasoning to itself: only its tokens show.
    assert_eq!(
        stderr.matches("thinking, 4 tokens\n").count(),
        2,
        "{stderr}"
    );
    let store = h.home.join(".eft/store/conversations");
    let id = fs::read_dir(store).unwrap().next().unwrap().unwrap();
    let id = id.file_name().into_string().unwrap();
    let out = piped(eft(&h, &["--resume", &id]), "Thanks.\n");
    assert_eq!(out.stdout, b"Bye.\n", "{out:?}");

    let bodies = server.join().unwrap();
    let bodies: Vec<Value> = bodies
        .iter()
        .map(|b| serde_json::from_str(b).unwrap())
        .collect();
    assert_eq!(bodies[0]["store"], false);
    assert_eq!(bodies[0]["reasoning"], json!({"effort": "high"}));
    assert_eq!(bodies[0]["max_output_tokens"], 256);
    let tool = &bodies[0]["tools"][0];
    assert_eq!(tool["type"], "function");
    assert_eq!(tool["strict"], false);
    assert_eq!(tool["parameters"]["type"], "object");

    let inputs: Vec<&[Value]> = bodies
        .iter()
        .map(|b| &b["input"].as_array().unwrap()[..])
        .collect();
    assert_eq!(inputs[0].len(), 2);
    assert_eq!(inputs[0][0]["role"], "system");
    assert_eq!(inputs[0][1]["content"], "Compare a.txt and b.txt.");
    let (before, new) = inputs[1].split_at(2);
    assert_eq!(before, inputs[0]);
    // The calls go back with the ids their results answer.
    assert_eq!(new[..5], first("call_2_1_1", "call_2_1_2"));
    for (item, id, text) in [
        (&new[5], "call_2_1_1", "from a"),
        (&new[6], "call_2_1_2", "from b"),
    ] {
        assert_eq!(item["type"], "function_call_output");
        assert_eq!(item["call_id"], id);
        assert!(item["output"].as_str().unwrap().contains(text), "{item}");
    }
    let (before, new) = inputs[2].split_at(9);
    assert_eq!(before, inputs[1]);
    assert_eq!(new[..2], last);
    assert_eq!(new[2..], [json!({"role": "user", "content": "Thanks."})]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_models_thinking_is_shown_before_its_answer_and_logged() {
    let h = home();
    let thought = "Two and two.\nThat makes four.";
    let reply = |content: &str, thought: Option<&str>, tokens: u32| {
        let mut message = json!({"content": content});
        if let Some(t) = thought {
            message["reasoning_content"] = t.into();
        }
        json!({"choices": [{"message": message}],
               "usage": {"prompt_tokens": 10, "completion_tokens": 9,
                         "completion_tokens_details": {"reasoning_tokens": tokens}}})
        .to_string()
    };
    let (port, _, server) = serve(vec![
        now(reply("Four.", Some(thought), 7)),
        // The provider keeps this reasoning to itself.
        now(reply("Still four.", None, 3)),
        now(reply("Yes.", None, 0)),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
    s.send("What is two and two?\n");
    s.expect("thinking, 7 tokens\n  Two and two.\n  That makes four.\nFour.\n");
    s.expect("❯ ");
    s.send("Sure?\n");
    s.expect("thinking, 3 tokens\nStill four.\n");
    s.expect("❯ ");
    s.send("Really?\n");
    s.expect("Yes.\n");
    s.expect("❯ ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert_eq!(screen.matches("thinking").count(), 2, "{screen}");

    let store = h.home.join(".eft/store/conversations");
    let id = fs::read_dir(store).unwrap().next().unwrap().unwrap();
    let id = id.file_name().into_string().unwrap();
    let logged = h.log(&["show", &id, "--kind", "model.response", "--inline-blobs"]);
    let lines: Vec<&str> = logged.lines().collect();
    assert!(lines[0].contains(r#""reasoning":7"#), "{logged}");
    assert!(lines[0].contains("That makes four."), "{logged}");
    assert!(lines[1].contains(r#""reasoning":3"#), "{logged}");
    assert!(lines[2].contains(r#""reasoning":0"#), "{logged}");
    // The text goes back once, as the provider sent it.
    let bodies = server.join().unwrap();
    assert_eq!(bodies[1].matches("That makes four.").count(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_reply_is_shown_while_the_model_writes_it() {
    let h = home();
    let (first, release) = streamed(
        &[
            chunk(json!({"role": "assistant", "content": ""})),
            chunk(json!({"reasoning_content": "\nTwo and two.\nThat "})),
            chunk(json!({"reasoning_content": "makes four.\n\n"})),
            chunk(json!({"content": "Four, I"})),
        ],
        &[chunk(json!({"content": " think.\n"})), usage(7)],
    );
    let (port, _, server) = serve(vec![first, now(reply("Yes.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((20, 64)), false);
    s.shows("· idle");
    s.send("What is two and two?\r");
    // The model still writes: what it wrote so far is there.
    let shown = s.shows("Four, I");
    let at = shown.iter().position(|r| r == " thinking").unwrap();
    let so_far = [
        " thinking",
        "   Two and two.",
        "   That makes four.",
        "",
        " Four, I",
    ];
    assert_eq!(shown[at..at + 5], so_far, "{shown:?}");
    assert!(shown.last_non_empty().contains("running, step 1"));
    drop(release);
    s.shows("Four, I think.");
    let shown = s.shows("· idle");
    // The whole reply is not shown again, and its reasoning was seen.
    let whole = [
        " thinking",
        "   Two and two.",
        "   That makes four.",
        "",
        " Four, I think.",
    ];
    assert_eq!(shown[at..at + 5], whole, "{shown:?}");
    // Then how long the turn took, and an empty line above the box.
    let end = worked(&shown[at + 5..at + 8]);
    assert_eq!(end, ["", " Worked for …", ""], "{shown:?}");
    assert!(shown[at + 8].starts_with('╭'), "{shown:?}");
    assert!(!shown.iter().any(|r| r.contains("tokens")), "{shown:?}");
    s.send("Sure?\r");
    s.shows("Yes.");
    s.shows("· idle");
    s.send("\x04");
    assert_eq!(s.end().0, 0);

    // The log has the reply whole, as one that was not streamed.
    let store = h.home.join(".eft/store/conversations");
    let id = fs::read_dir(store).unwrap().next().unwrap().unwrap();
    let id = id.file_name().into_string().unwrap();
    let logged = h.log(&["show", &id, "--kind", "model.response", "--inline-blobs"]);
    let first = logged.lines().next().unwrap();
    assert!(first.contains(r#""reasoning":7"#), "{logged}");
    assert!(first.contains(r"Four, I think.\\n"), "{logged}");
    assert!(first.contains("That makes four."), "{logged}");
    let bodies = server.join().unwrap();
    let asked: Value = serde_json::from_str(&bodies[0]).unwrap();
    assert_eq!(asked["stream"], true);
    assert_eq!(asked["stream_options"], json!({"include_usage": true}));
    // And it goes back to the model as one.
    let next: Value = serde_json::from_str(&bodies[1]).unwrap();
    let said = &next["messages"][2];
    assert_eq!(said["content"], "Four, I think.\n");
    assert_eq!(
        said["reasoning_content"],
        "\nTwo and two.\nThat makes four.\n\n"
    );
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_models_text_is_shown_as_the_markdown_it_is() {
    let h = home();
    let text = "## Status\n\nAll **is** well, `truly`.\n\n\
        - one that is long enough to need a second row of its own\n- two\n\n```sh\necho hi\n```\n\n\
        > a quote long enough to need a second row\n\n- [x] [done](https://x.y)\n\n---\n\n\
        Try *.rs";
    // Once as the model writes it, cut inside its marks, and once whole.
    let pieces: Vec<Value> = [&text[..1], &text[1..19], &text[19..]]
        .iter()
        .map(|piece| chunk(json!({"content": piece})))
        .collect();
    let (first, _) = streamed(&pieces, &[usage(0)]);
    let (port, _, server) = serve(vec![first, now(reply(text, &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((40, 40)), false);
    s.shows("· idle");
    let mut first = None;
    for turn in 1..=2 {
        s.send("How is it?\r");
        let shown = s.until("the reply, and the turn's end", |screen| {
            let r = rows(screen);
            let ended = r.iter().filter(|r| r.starts_with(" Worked for ")).count();
            r.iter().filter(|r| *r == " Try *.rs").count() == turn && ended == turn
        });
        println!("{}", shown.join("\n"));
        let at = shown.iter().rposition(|r| r == " Status").unwrap();
        // No marks, a bullet for a list item, and the rows of a long line
        // under its first word, with a quote's bar. A rule reaches the
        // right margin. What only looks like a mark is as written. Bold,
        // code, dim and underlined where they should be.
        let screen = looks(s.screen.0.lock().unwrap().term.screen(), at - 2, at + 18);
        match &first {
            None => insta::assert_snapshot!("markdown_at_40_columns", screen),
            // As the model wrote it, cut inside its marks, it is as whole.
            Some(first) => assert_eq!(&screen, first, "turn {turn}"),
        }
        first = Some(screen);
        let end = worked(&shown[at + 18..at + 21]);
        assert_eq!(end, ["", " Worked for …", ""], "turn {turn}: {shown:?}");
        assert!(shown[at + 21].starts_with('╭'), "turn {turn}: {shown:?}");
    }
    // On a wider screen, the rules reach its right margin, and the quote
    // fits on a row.
    s.resize(40, 50);
    let rule = format!(" {}", "─".repeat(48));
    let shown = s.until("the rules, 50 wide", |screen| {
        rows(screen).iter().filter(|r| **r == rule).count() == 2
    });
    let at = shown.iter().rposition(|r| r == " Status").unwrap();
    let screen = looks(s.screen.0.lock().unwrap().term.screen(), at - 2, at + 17);
    insta::assert_snapshot!("markdown_at_50_columns", screen);
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_drag_selects_text_and_puts_it_on_the_clipboard() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply(
        "Alpha beta gamma.\n\nSecond line here.",
        &[],
    ))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((20, 60)), false);
    s.shows("· idle");
    s.send("Say it.\r");
    let shown = s.until("the reply", |screen| {
        rows(screen).iter().any(|r| r == " Second line here.")
    });
    let y = shown
        .iter()
        .position(|r| r == " Alpha beta gamma.")
        .unwrap();
    // From the `b` of beta to the `d` of Second: rows and columns from 1.
    s.send(&format!("\x1b[<0;8;{}M", y + 1));
    s.send(&format!("\x1b[<32;9;{}M", y + 1));
    s.send(&format!("\x1b[<32;7;{}M", y + 3));
    s.send(&format!("\x1b[<0;7;{}m", y + 3));
    // "beta gamma.\n\nSecond", in base64.
    let copied = "\x1b]52;c;YmV0YSBnYW1tYS4KClNlY29uZA==\x07";
    let started = Instant::now();
    while !s.shown().contains(copied) {
        assert!(started.elapsed() < Duration::from_secs(10), "never copied");
        thread::sleep(Duration::from_millis(20));
    }
    let reversed = |screen: &vt100::Screen, row: usize, col: u16| {
        screen.cell(row as u16, col).is_some_and(|c| c.inverse())
    };
    // What was selected stays reversed, and only that.
    s.until("the selection", |screen| {
        let on = |row, col| reversed(screen, row, col);
        on(y, 7) && on(y + 2, 6) && !on(y + 2, 0) && !on(y, 6) && !on(y + 2, 7)
    });
    // A key takes the selection away.
    s.send("x");
    s.until("no selection", |screen| !reversed(screen, y, 7));
    s.send("\x7f\x04");
    assert_eq!(s.end().0, 0);
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_table_is_drawn_to_fit_the_screen_and_again_after_a_resize() {
    let h = home();
    let text = "Here is what is in it:\n\n| File | Type | Lines |\n|---|---|--:|\n\
        | `hello.py` | Python script | 10 |\n| `poem.md` | **Markdown** | 246 |\n\nThat is all.";
    let (port, _, server) = serve(vec![now(reply(text, &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 80)), false);
    s.shows("· idle");
    s.send("What is in it?\r");
    let shown = s.until("the reply's end", |screen| {
        rows(screen).iter().any(|r| r == " That is all.")
    });
    let at = shown
        .iter()
        .position(|r| r == " Here is what is in it:")
        .unwrap();
    // In a frame, the header bold, and code is code.
    let screen = looks(s.screen.0.lock().unwrap().term.screen(), at, at + 10);
    insta::assert_snapshot!("table_at_80_columns", screen);

    // Too narrow for its columns, each row is a list of its cells.
    s.resize(30, 30);
    let shown = s.until("the table as lists", |screen| {
        rows(screen).iter().any(|r| r == " Lines: 246")
    });
    let at = shown.iter().position(|r| r == " File: hello.py").unwrap();
    let screen = looks(s.screen.0.lock().unwrap().term.screen(), at, at + 7);
    insta::assert_snapshot!("table_at_30_columns", screen);
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn math_is_shown_as_unicode_in_its_colour() {
    let h = home();
    let text = "The roots are $x = \\frac{-b \\pm \\sqrt{b^2 - 4ac}}{2a}$, and:\n\n\
        $$\n\\begin{aligned} f(x) &= (x+1)^2 \\\\ &= x^2 + 2x + 1 \\end{aligned}\n$$\n\nThat costs $5, not $10.";
    let (port, _, server) = serve(vec![now(reply(text, &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 80)), false);
    s.shows("· idle");
    s.send("Solve it.\r");
    let shown = s.until("the reply's end", |screen| {
        rows(screen).iter().any(|r| r == " That costs $5, not $10.")
    });
    let at = shown
        .iter()
        .position(|r| r.starts_with(" The roots are"))
        .unwrap();
    // Math has a colour of its own; the text around it has none.
    let screen = looks(s.screen.0.lock().unwrap().term.screen(), at, at + 6);
    insta::assert_snapshot!(screen);
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_streamed_reply_runs_its_calls_and_says_how_much_the_model_thought() {
    let h = home();
    fs::write(h.work.join("a.txt"), "hi\n").unwrap();
    let args = read(&h.work.join("a.txt")).1.to_string();
    let (half, rest) = args.split_at(args.len() / 2);
    let call = |f: Value| chunk(json!({"tool_calls": [{"index": 0, "function": f}]}));
    let first = || {
        streamed(
            &[
                chunk(json!({"content": "Reading "})),
                chunk(json!({"content": "it."})),
                chunk(
                    json!({"tool_calls": [{"index": 0, "id": "x0", "type": "function",
                "function": {"name": "fs", "arguments": ""}}]}),
                ),
                call(json!({"arguments": half})),
                call(json!({"arguments": rest})),
            ],
            // The provider keeps this reasoning to itself.
            &[usage(1024)],
        )
        .0
    };
    let last = || now(reply("It says hi.", &[]));
    let (port, _, server) = serve(vec![first(), last(), first(), last()]);
    source(&h, port, 60_000);

    // The count comes after the text, which was shown by then.
    let (code, screen) = Session::start(&h, &["-p", "What does a.txt say?"]).end();
    assert_eq!(code, 0, "{screen}");
    let text = "Reading it.\nthought for 1024 tokens\n- fs read ";
    assert!(screen.contains(text), "{screen}");
    assert!(screen.contains("It says hi.\n"), "{screen}");
    assert!(!screen.contains("thinking"), "{screen}");
    // A pipe gets each text once, in order.
    let out = piped(eft(&h, &["-p", "What does a.txt say?"]), "");
    assert_eq!(out.stdout, b"Reading it.\nIt says hi.\n");
    let bodies = server.join().unwrap();
    let next: Value = serde_json::from_str(&bodies[1]).unwrap();
    let id = &next["messages"][2]["tool_calls"][0]["id"];
    assert!(id.is_string(), "{next}");
    assert_eq!(next["messages"][3]["role"], "tool");
    assert_eq!(&next["messages"][3]["tool_call_id"], id);
    assert!(next["messages"][3]["content"].to_string().contains("hi"));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_streamed_reply_that_breaks_off_fails_the_turn() {
    let h = home();
    // It names no status, so whether another attempt helps is not known.
    let broke = json!({"error": {"message": "Provider disconnected"},
        "choices": [{"index": 0, "delta": {"content": ""}, "finish_reason": "error"}]});
    let (first, _) = streamed(&[chunk(json!({"content": "Half an ans"})), broke], &[]);
    let (port, _, _server) = serve(vec![first]);
    source(&h, port, 60_000);

    let out = piped(eft(&h, &[]), "Go.\n");
    let stderr = String::from_utf8(out.stderr).unwrap();
    // Only a whole reply goes into a pipe.
    assert_eq!(out.stdout, b"", "{stderr}");
    assert!(
        stderr.contains("the turn failed: the reply broke off: "),
        "{stderr}"
    );
    assert!(stderr.contains("Provider disconnected"), "{stderr}");
}

/// The text that came is not a part of the answer: a terminal says so, and
/// anything else gets only the answer.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_reply_that_broke_off_is_shown_apart_from_the_one_that_comes_after() {
    let broke = json!({"error": {"code": 502, "message": "Provider disconnected"}});
    let half = json!({"reasoning_content": "Hm", "content": "Half an ans"});
    let half = || streamed(&[chunk(half.clone()), broke.clone()], &[]).0;
    let h = home();
    let whole = || now(reply("Whole.", &[]));
    let steps = vec![half(), whole(), half(), whole(), half(), whole()];
    let (port, _, server) = serve(steps);
    source(&h, port, 60_000);

    let (code, screen) = Session::start(&h, &["-p", "Go."]).end();
    assert_eq!(code, 0, "{screen}");
    let mark = "Half an ans\n[the reply broke off here, and starts anew]\n\
                the reply broke off, trying again in ";
    assert!(screen.contains(mark), "{screen}");
    assert!(screen.contains("Whole.\n"), "{screen}");

    let out = piped(eft(&h, &["-p", "Go."]), "");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "Whole.\n");
    let again = "thinking\n  Hm\nthe reply broke off, trying again in ";
    assert!(stderr.contains(again), "{stderr}");
    assert!(!stderr.contains("Half"), "{stderr}");

    // Of the half text, the events have nothing either.
    let out = piped(eft(&h, &["-p", "Go.", "--json"]), "");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let events: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect(l))
        .collect();
    let of = |kind: &str| events.iter().filter(|e| e["kind"] == kind).count();
    assert_eq!((of("model.retry"), of("model.response")), (1, 1));
    assert!(!stdout.contains("Half") && !stdout.contains("anew"));
    assert_eq!(server.join().unwrap().len(), 6);
}

/// A stream that ends as it should, but before the model was done: in its
/// text, or in a call. No tool runs, and the model is asked again.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_stream_that_ends_halfway_is_asked_for_again() {
    let call = json!({"tool_calls": [{"index": 0, "id": "x0", "type": "function",
        "function": {"name": "fs", "arguments": "{\"op\": \"read_"}}]});
    for more in [None, Some(chunk(call))] {
        let h = home();
        let chunks = [Some(chunk(json!({"content": "Half an ans"}))), more];
        let chunks = chunks.iter().flatten();
        let step = Step {
            rest: Some(chunks.map(|c| format!("data: {c}\n\n")).collect()),
            ..now(String::new())
        };
        let (port, _, server) = serve(vec![step, now(reply("Whole.", &[]))]);
        source(&h, port, 60_000);

        let out = piped(eft(&h, &["-p", "Go."]), "");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        assert_eq!(out.stdout, b"Whole.\n", "{stderr}");
        let again = stderr
            .matches("the reply broke off, trying again in ")
            .count();
        assert_eq!(again, 1, "{stderr}");
        let sent = server.join().unwrap();
        assert_eq!(sent[0], sent[1]);
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_source_can_turn_streaming_off() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Whole.", &[]))]);
    source(&h, port, 60_000);
    let source = h.home.join(".eft/source");
    let path = source.join("eft.toml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        manifest.replace("max_tokens = 256", "max_tokens = 256\nstream = false"),
    )
    .unwrap();
    git(&source, &["commit", "-q", "-a", "-m", "no stream"]);

    let out = piped(eft(&h, &[]), "Go.\n");
    assert_eq!(out.stdout, b"Whole.\n");
    let asked: Value = serde_json::from_str(&server.join().unwrap()[0]).unwrap();
    assert!(asked.get("stream").is_none() && asked.get("stream_options").is_none());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn openai_streams_its_reply_and_gets_its_reasoning_back() {
    let h = home();
    let output = json!([
        {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "sealed"},
        {"type": "message", "id": "msg_1",
         "content": [{"type": "output_text", "text": "Hello there."}]}]);
    let done: Value = serde_json::from_str(&response("completed", output)).unwrap();
    let delta = |text: &str| json!({"type": "response.output_text.delta", "delta": text});
    let (first, _) = streamed(
        &[
            json!({"type": "response.created", "response": {"status": "in_progress"}}),
            delta("Hello "),
            delta("there."),
            json!({"type": "response.output_text.done", "text": "Hello there."}),
        ],
        &[json!({"type": "response.completed", "response": done})],
    );
    let again = response(
        "completed",
        json!([{"type": "message", "content": [{"type": "output_text", "text": "Again."}]}]),
    );
    let (port, _, server) = serve(vec![first, now(again)]);
    openai_source(&h, port);

    let out = piped(eft(&h, &[]), "Hi.\nAnd again.\n");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.stdout, b"Hello there.\nAgain.\n", "{stderr}");
    // In a pipe each is shown whole, streamed or not.
    let thought = stderr.matches("thinking, 4 tokens\n").count();
    assert_eq!(thought, 2, "{stderr}");
    let bodies = server.join().unwrap();
    let asked: Value = serde_json::from_str(&bodies[0]).unwrap();
    assert_eq!(asked["stream"], true);
    let next: Value = serde_json::from_str(&bodies[1]).unwrap();
    let input = next["input"].as_array().unwrap();
    assert!(
        input.iter().any(|i| i["encrypted_content"] == "sealed"),
        "{next}"
    );
    assert!(input.iter().any(|i| i["id"] == "msg_1"), "{next}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_reply_openai_cut_or_failed_fails_the_turn_and_its_call_does_not_run() {
    for (status, field, why, shown) in [
        (
            "incomplete",
            "incomplete_details",
            json!({"reason": "max_output_tokens"}),
            "was cut at max_tokens",
        ),
        (
            "failed",
            "error",
            json!({"code": "server_error", "message": "Try again."}),
            "Try again.",
        ),
    ] {
        let h = home();
        let a = h.work.join("a.txt");
        fs::write(&a, "old").unwrap();
        let (tool, args) = read(&a);
        let call = json!({"id": "fc_1", "type": "function_call", "status": "incomplete",
                          "call_id": "call_x", "name": tool, "arguments": args.to_string()});
        let mut reply: Value = serde_json::from_str(&response(status, json!([call]))).unwrap();
        reply[field] = why;
        let (port, _, server) = serve(vec![now(reply.to_string())]);
        openai_source(&h, port);

        let out = piped(eft(&h, &[]), "Read a.txt.\n");
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(stderr.contains("the turn failed: "), "{stderr}");
        assert!(stderr.contains(shown), "{stderr}");
        assert!(out.stdout.is_empty());
        // One request: the call did not run, or its result would go back.
        assert_eq!(server.join().unwrap().len(), 1);
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn text_typed_before_an_ask_does_not_answer_it() {
    let h = home();
    let b = h.work.join("b.txt");
    let (first, release) = held(reply("", &[write(&b, "x")]));
    let (port, arrivals, server) = serve(vec![first, now(reply("Not written.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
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
    s.expect("❯ ");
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

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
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
    s.expect("❯ ");
    s.send("\x03");
    s.expect("to go on: eft run --resume conv_");
    let (code, screen) = s.end();
    assert_eq!(code, 3, "{screen}");
    assert!(!h.work.join("never.txt").exists());
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn ctrl_c_in_a_slow_model_reply_stops_at_once_and_a_second_leaves() {
    let h = home();
    let (late, release) = held(reply("Too late.", &[]));
    let (port, arrivals, server) = serve(vec![late]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
    s.send("Take your time.\n");
    arrivals.recv_timeout(WAIT).unwrap();
    s.send("\x03");
    s.expect("stopping...");
    // The reply is still held: the stop does not wait for it.
    s.expect("stopped\n");
    s.expect("❯ ");
    s.send("\x03");
    let (code, screen) = s.end();
    assert_eq!(code, 3, "{screen}");
    assert_eq!(s.mode(), s.before, "the terminal's mode");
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

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
    s.send("Print something red.\n");
    s.expect(CHOOSE);
    s.send("allow\n");
    s.expect("Done.\n");
    s.expect("❯ ");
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
fn a_turn_goes_on_after_a_crash() {
    let h = home();
    let (a, b) = (h.work.join("a.txt"), h.work.join("b.txt"));
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&a, "x")])),
        now(reply("", &[write(&b, "x")])),
        now(reply("Only a.txt is there.", &[])),
        now(reply("Hello again.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::start(&h, &["--plain"]);
    s.expect("❯ ");
    s.send("Write a.txt and b.txt.\n");
    s.expect(CHOOSE);
    s.send("allow\n");
    s.expect("ask: fs would write");
    s.expect(CHOOSE);
    // SIGKILL: eft gets no chance to clean up.
    s.child.kill().unwrap();
    s.end();

    let store = h.home.join(".eft/store/conversations");
    let id = fs::read_dir(store).unwrap().next().unwrap().unwrap();
    let id = id.file_name().into_string().unwrap();
    let out = piped(eft(&h, &["--resume", &id]), "Hello.\n");
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(out.stdout, b"Only a.txt is there.\nHello again.\n");
    assert!(a.exists() && !b.exists());

    // The open call was cancelled, and the turn went on with what was done.
    let states = h.log(&["show", &id, "--kind", "call.state"]);
    let cancelled = states
        .lines()
        .filter(|l| l.contains("the loop stopped before the call ended"));
    assert_eq!(cancelled.count(), 1, "{states}");
    let bodies = server.join().unwrap();
    assert!(
        bodies[2].contains("Write a.txt and b.txt."),
        "{}",
        bodies[2]
    );
    assert!(!bodies[2].contains("Hello."), "{}", bodies[2]);
    let cancelled = "[eft stopped before this call ran. It did not run.]";
    assert_eq!(bodies[2].matches(cancelled).count(), 1, "{}", bodies[2]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_missing_key_says_how_to_set_it() {
    let h = home();
    source(&h, 9, 60_000);
    harness::FileSecrets::remove(&h.home.join(".eft/secrets.toml"), "model").unwrap();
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

// The box: `eft run` in a terminal, without `--plain`.

/// The box's rows, `cols` wide.
fn top(cols: usize) -> String {
    format!("╭{}╮", "─".repeat(cols - 2))
}

fn bottom(cols: usize) -> String {
    format!("╰{}╯", "─".repeat(cols - 2))
}

/// A row in the box that shows `text`; the cursor, at its end, is a blank.
fn inside(cols: usize, text: &str) -> String {
    let width = text.chars().count();
    format!("│ {text}{} │", " ".repeat(cols - 4 - width))
}

/// `rows`, with the line that ends a turn the same each time: its time
/// changes.
fn worked(rows: &[String]) -> Vec<String> {
    let same = |r: &String| match r.starts_with(" Worked for ") {
        true => " Worked for …".to_string(),
        false => r.clone(),
    };
    rows.iter().map(same).collect()
}

/// What the terminal reports of the mouse to the program.
fn mouse(s: &Session) -> vt100::MouseProtocolMode {
    s.screen
        .0
        .lock()
        .unwrap()
        .term
        .screen()
        .mouse_protocol_mode()
}

/// `eft run` as a terminal starts it: `TERM` says what the terminal is, and
/// `COLORTERM` that it has 24-bit colour.
fn boxed(h: &Home, args: &[&str]) -> Command {
    let mut cmd = eft(h, args);
    cmd.env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env_remove("NO_COLOR");
    cmd
}

/// Checks that the terminal is as it was: the box and the status line
/// gone from the bottom, the cursor shown, paste plain, and the mode as
/// before.
fn given_back(s: &Session) {
    let s_ = s.screen.0.lock().unwrap();
    let screen = s_.term.screen();
    assert!(!screen.hide_cursor(), "the cursor is hidden");
    assert!(
        !screen.alternate_screen(),
        "the viewer's screen is still shown"
    );
    let mouse = screen.mouse_protocol_mode();
    assert_eq!(
        mouse,
        vt100::MouseProtocolMode::None,
        "the mouse is still taken"
    );
    assert!(!screen.bracketed_paste(), "bracketed paste is on");
    let shown = rows(screen);
    let last = shown.last_non_empty();
    assert!(
        !last.starts_with(['╭', '│', '╰']) && !last.contains(" · conv_"),
        "the box is still there:\n{}",
        shown.join("\n")
    );
    drop(s_);
    assert_eq!(s.mode(), s.before, "the terminal's mode");
}

/// The id in the status line.
fn status_id(rows: &[String]) -> String {
    let status = rows.iter().rev().find(|r| r.contains(" · conv_")).unwrap();
    status.split(" · ").nth(1).unwrap().to_string()
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_box_at_start_and_ctrl_d_gives_the_terminal_back() {
    let h = home();
    let app = h.home.join("code/app");
    fs::create_dir_all(&app).unwrap();
    let (port, _, _) = serve(vec![]);
    source(&h, port, 60_000);

    let app = app.display().to_string();
    let mut s = Session::spawn(boxed(&h, &["--workspace", &app]), Some((20, 64)), false);
    let shown = s.shows("· idle");
    println!("{}", shown.join("\n"));
    let id = status_id(&shown);
    assert!(id.starts_with("conv_"), "{id}");
    assert_eq!(
        shown[..7],
        [
            " eft".to_string(),
            " model: scripted · /help for help".into(),
            String::new(),
            top(64),
            inside(64, "❯  "),
            bottom(64),
            format!("~/code/app · {id} · idle"),
        ]
    );
    assert!(shown[7..].iter().all(String::is_empty), "{shown:?}");
    {
        let s_ = s.screen.0.lock().unwrap();
        let screen = s_.term.screen();
        let fg = |row, col| screen.cell(row, col).unwrap().fgcolor();
        use vt100::Color::Rgb;
        // The title's gradient, after the margin: from deep to light pink.
        assert_eq!(fg(0, 1), Rgb(214, 84, 128));
        assert_eq!(fg(0, 2), Rgb(226, 136, 164));
        assert_eq!(fg(0, 3), Rgb(250, 178, 200));
        // Grey for the model line, the border and the status line.
        assert_eq!(fg(1, 1), Rgb(138, 138, 138));
        assert_eq!(fg(3, 0), Rgb(98, 98, 98));
        assert_eq!(fg(6, 0), Rgb(138, 138, 138));
        // What you type, and the cursor: a block after `❯ `.
        assert_eq!(fg(4, 2), vt100::Color::Default);
        assert!(screen.cell(4, 4).unwrap().inverse());
        assert!(!screen.cell(4, 5).unwrap().inverse());
        assert!(screen.hide_cursor());
        assert!(screen.bracketed_paste());
    }
    assert_ne!(s.mode(), s.before, "the box changes the mode");

    s.send("\x04");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    assert_eq!(
        s.history(),
        [
            " eft".to_string(),
            " model: scripted · /help for help".into(),
            format!("to go on: eft run --resume {id}"),
        ]
    );
    given_back(&s);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_colours_follow_colorterm_and_no_color() {
    let h = home();
    let (port, _, _) = serve(vec![]);
    source(&h, port, 60_000);
    use vt100::Color::{Default, Idx};

    // 256 colours when the terminal doesn't say it has more.
    let mut cmd = boxed(&h, &[]);
    cmd.env_remove("COLORTERM");
    let mut s = Session::spawn(cmd, Some((20, 64)), false);
    let shown = s.shows("· idle");
    println!("{}", shown.join("\n"));
    {
        let s_ = s.screen.0.lock().unwrap();
        let fg = |row, col| s_.term.screen().cell(row, col).unwrap().fgcolor();
        assert_eq!(
            [fg(0, 1), fg(0, 2), fg(0, 3)],
            [Idx(168), Idx(175), Idx(218)]
        );
        assert_eq!(
            [fg(1, 1), fg(3, 0), fg(6, 0)],
            [Idx(245), Idx(241), Idx(245)]
        );
    }
    s.send("\x04");
    assert_eq!(s.end().0, 0);

    // None at all with NO_COLOR, but the cursor.
    let mut cmd = boxed(&h, &[]);
    cmd.env("NO_COLOR", "1");
    let mut s = Session::spawn(cmd, Some((20, 64)), false);
    s.shows("· idle");
    {
        let s_ = s.screen.0.lock().unwrap();
        let screen = s_.term.screen();
        for row in 0..20 {
            for col in 0..64 {
                let cell = screen.cell(row, col).unwrap();
                assert_eq!(cell.fgcolor(), Default, "at {row}, {col}");
                assert_eq!(cell.inverse(), (row, col) == (4, 4), "at {row}, {col}");
            }
        }
    }
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    let bytes = s.shown();
    assert!(!bytes.contains("\x1b[38;"), "{bytes:?}");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn tool_calls_are_counted_on_one_line_and_a_click_opens_them() {
    let h = home();
    let a = h.work.join("a.txt");
    fs::write(&a, "hello\nworld\n").unwrap();
    let gone = h.work.join("gone.txt");
    let (port, _, server) = serve(vec![
        now(reply("", &[read(&a), list(&h.work), read(&gone)])),
        now(reply("Read them.", &[])),
        now(reply("", &[list(&h.work)])),
        now(reply("Listed.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((60, 120)), false);
    s.shows("· idle");
    s.send("Read a.txt.\r");
    s.shows("Read them.");
    let shown = s.shows("· idle");
    println!("{}", shown.join("\n"));
    let at = shown.iter().position(|r| r == " ❯ Read a.txt.").unwrap();
    // One line for the three calls, and nothing of each. eft has the
    // whole screen, and the mouse.
    assert_eq!(
        shown[at + 1..at + 5],
        ["", " ▸ 3 tool calls", "", " Read them."]
    );
    assert!(s.screen.0.lock().unwrap().term.screen().alternate_screen());
    assert_eq!(mouse(&s), vt100::MouseProtocolMode::ButtonMotion);

    // A click on the line opens it where it is, on the calls in full;
    // the rest moves down. The terminal counts from 1.
    let y = at + 2 + 1;
    s.send(&format!("\x1b[<0;4;{y}M\x1b[<0;4;{y}m"));
    let shown = s.shows("▾ 3 tool calls");
    println!("{}", shown.join("\n"));
    assert_eq!(shown[at + 2], " ▾ 3 tool calls");
    let has = |want: &str| shown.contains(&want.to_string());
    let work = h.work.display();
    assert!(has(&format!("    fs read  {}", a.display())), "{shown:?}");
    assert!(has(&format!("    fs list  {work}")), "{shown:?}");
    assert!(
        has(&format!("    fs read  {}", gone.display())),
        "{shown:?}"
    );
    assert!(
        has("             hello") && has("             world"),
        "{shown:?}"
    );
    let failed = |r: &&String| r.starts_with("             failed: No such file");
    assert!(shown.iter().any(|r| failed(&r)), "{shown:?}");
    let done = shown.iter().filter(|r| *r == "             done").count();
    assert_eq!(done, 2, "{shown:?}");
    let below = shown.iter().position(|r| r == " Read them.").unwrap();
    assert!(below > at + 10, "{shown:?}");

    // Another click closes it; a click on text does nothing.
    s.send(&format!("\x1b[<0;4;{y}M\x1b[<0;4;{y}m"));
    s.shows("▸ 3 tool calls");
    s.send("\x1b[<0;4;1M\x1b[<0;4;1m");

    // The next calls count on a line of their own. Ctrl-O opens the last
    // line of calls, and closes it.
    s.send("List.\r");
    s.shows("Listed.");
    s.shows("· idle");
    s.send("\x0f");
    let shown = s.shows("▾ 1 tool call");
    assert!(shown.iter().any(|r| r == " ▸ 3 tool calls"), "{shown:?}");
    assert!(has(&format!("    fs list  {work}")), "{shown:?}");
    s.send("\x0f");
    s.shows("▸ 1 tool call");

    // On the way out, the conversation is printed on the terminal's own
    // screen, so it stays in its history.
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    given_back(&s);
    let history = s.history();
    let counts: Vec<&String> = history
        .iter()
        .filter(|r| r.contains(" tool call"))
        .collect();
    assert_eq!(counts, [" ▸ 3 tool calls", " ▸ 1 tool call"], "{history:?}");
    assert!(history.iter().any(|r| r == " Listed."), "{history:?}");
    assert_eq!(server.join().unwrap().len(), 4);
}

/// A click opens and closes the line of the calls also while its command
/// prints, between the button going down and coming up too.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_click_opens_a_tool_call_whose_command_keeps_printing() {
    let h = home();
    let command = "while [ ! -e end ]; do echo $((n += 1)); sleep 0.02; done";
    let (port, _, server) = serve(vec![
        now(reply("", &[shell(&h.work, command)])),
        now(reply("It ran.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &["--allow", "all"]), Some((60, 120)), false);
    s.shows("· idle");
    s.send("Run it.\r");
    let shown = s.shows("▸ 1 tool call");
    let y = 1 + shown.iter().position(|r| r == " ▸ 1 tool call").unwrap();
    for after in ["▾ 1 tool call", "▸ 1 tool call"] {
        s.send(&format!("\x1b[<0;4;{y}M"));
        thread::sleep(Duration::from_millis(300));
        s.send(&format!("\x1b[<0;4;{y}m"));
        s.shows(after);
    }
    fs::write(h.work.join("end"), "").unwrap();
    s.shows("It ran.");
    s.shows("· idle");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    assert_eq!(server.join().unwrap().len(), 2);
}

/// The line of the calls opens on what a command printed so far, and once
/// it ended, on its output as before.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_open_tool_call_shows_what_its_command_prints_while_it_runs() {
    let h = home();
    let until = |file: &str| format!("while [ ! -e {file} ]; do sleep 0.05; done");
    let command = format!(
        "echo first; {}; seq 1 30; printf half; {}; echo ' done' >&2",
        until("more"),
        until("end")
    );
    let (port, _, server) = serve(vec![
        now(reply("", &[shell(&h.work, &command)])),
        now(reply("It ran.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((60, 120)), false);
    s.shows("· idle");
    s.send("Run it.\r");
    s.shows("enter confirm");
    s.send("y");
    // Closed, it says nothing of it.
    let shown = s.shows("▸ 1 tool call");
    assert!(!shown.iter().any(|r| r.trim() == "first"), "{shown:?}");
    s.send("\x0f");
    s.shows("▾ 1 tool call");
    let row = |text: &str| format!("           {text}");
    let at = |shown: &[String], text: &str| shown.iter().position(|r| *r == row(text));
    s.until("the first line", |screen| {
        at(&rows(screen), "first").is_some()
    });
    // The last twenty lines, also of one that has not ended yet.
    fs::write(h.work.join("more"), "").unwrap();
    let shown = s.until("the last lines", |screen| {
        at(&rows(screen), "half").is_some()
    });
    println!("{}", shown.join("\n"));
    let half = at(&shown, "half").unwrap();
    assert_eq!(shown[half - 1], row("30"));
    assert_eq!(shown[half - 19], row("12"));
    assert_eq!(shown[half - 20], row("… 12 earlier lines"));
    assert_eq!(shown[half - 21], row("running"));
    // Then its first lines, and how many more there are.
    fs::write(h.work.join("end"), "").unwrap();
    s.shows("It ran.");
    let shown = s.shows("· idle");
    println!("{}", shown.join("\n"));
    let ended = at(&shown, "done · exit code 0").unwrap();
    assert_eq!(shown[ended + 1], row("first"));
    assert_eq!(shown[ended + 21], row("… 12 more lines"));
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_turn_with_a_read_and_an_ask_in_the_box() {
    let h = home();
    let (a, b) = (h.work.join("a.txt"), h.work.join("b.txt"));
    fs::write(&a, "hello\n").unwrap();
    let (port, _, server) = serve(vec![
        now(reply("", &[read(&a)])),
        now(reply("", &[write(&b, "HELLO\n")])),
        now(reply("I wrote b.txt.", &[])),
    ]);
    // Long enough that the time left is not shown.
    source(&h, port, 3_600_000);

    let cols = 130;
    let mut s = Session::spawn(boxed(&h, &[]), Some((36, cols as u16)), false);
    s.shows("· idle");
    s.send("Copy a.txt to b.txt, in capitals.\r");
    let shown = s.until("the ask", |screen| {
        rows(screen).iter().any(|r| r.contains("enter confirm"))
    });
    println!("{}", shown.join("\n"));
    let at = shown.iter().position(|r| r.starts_with('╭')).unwrap();
    // The ask is in place of the box, and what the agent does is grey.
    let work = h.work.display().to_string();
    let screen = looks_with(
        s.screen.0.lock().unwrap().term.screen(),
        0,
        at + 7,
        &[(&work, "[work]")],
    );
    // The last border ends where the length of the path in it says.
    let rest = format!("{}╯", "─".repeat(cols - 4 - work.len()));
    let (screen, _) = screen.split_once(&rest).unwrap();
    insta::assert_snapshot!("an_ask_in_the_box", screen);

    s.send("y");
    let shown = s.until("the reply, and the box under it", |screen| {
        let r = rows(screen);
        r.iter().any(|r| r == " I wrote b.txt.") && r.iter().any(|r| r.ends_with(" · idle"))
    });
    println!("{}", shown.join("\n"));
    let k = shown.iter().position(|r| r == " I wrote b.txt.").unwrap();
    // Your answer has the colour of what you sent; the reply has none.
    let screen = looks(s.screen.0.lock().unwrap().term.screen(), k - 2, k + 1);
    insta::assert_snapshot!("an_answer_and_the_reply", screen);
    // How long the turn took, then the box.
    assert_eq!(worked(&shown[k + 1..k + 4]), ["", " Worked for …", ""]);
    assert_eq!(shown[k + 4], top(cols));
    assert_eq!(shown[k + 5], inside(cols, "❯  "));
    assert_eq!(shown[k + 6], bottom(cols));
    assert!(shown[k + 7].ends_with(" · idle"), "{}", shown[k + 7]);
    s.send("\x04");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    given_back(&s);
    assert_eq!(fs::read_to_string(&b).unwrap(), "HELLO\n");
    assert_eq!(server.join().unwrap().len(), 3);
}

/// /clear starts a new conversation in the workspace on a clear screen,
/// between turns only, with the permissions of the settings; and the way
/// out names the new conversation.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn clear_starts_a_new_conversation_on_a_clear_screen() {
    let h = home();
    let (slow, release) = held(reply("Hello.", &[]));
    let (port, _, server) = serve(vec![slow, now(reply("Again.", &[]))]);
    source(&h, port, 60_000);
    permit(&h, "edits");
    let ids = || -> Vec<String> {
        let store = h.home.join(".eft/store/conversations");
        let mut ids: Vec<String> = fs::read_dir(store)
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        ids.sort();
        ids
    };

    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 100)), false);
    s.shows("· idle");
    let [first] = &ids()[..] else {
        panic!("{:?}", ids())
    };
    let first = first.clone();
    s.shows(" · idle · permissions: edits");
    s.send("/permissions all\r");
    s.shows(" · idle · permissions: all");
    s.send("Hi.\r");
    s.shows("❯ Hi.");
    // Not while a turn runs.
    s.send("/clear\r");
    s.shows(" /clear: a turn runs; Ctrl-C stops it, and /clear works after");
    drop(release);
    s.shows(" Hello.");
    s.shows(" · idle");
    s.send("/clear\r");
    let said = format!(" a new conversation; the last one goes on with eft run --resume {first}");
    let shown = s.shows(&said);
    println!("{}", shown.join("\n"));
    assert!(
        !shown
            .iter()
            .any(|r| r.contains("Hello.") || r.contains("Hi."))
    );
    assert_eq!(shown[0], " eft");
    assert_eq!(shown[1], " model: scripted · /help for help");
    let all = ids();
    assert_eq!(all.len(), 2, "{all:?}");
    let second = all.iter().find(|id| **id != first).unwrap().clone();
    s.shows(&format!(" · {second} · idle · permissions: edits"));

    s.send("Once more.\r");
    s.shows(" Again.");
    s.send("/exit\r");
    let (code, out) = s.end();
    assert_eq!(code, 0);
    given_back(&s);
    assert!(
        out.contains(&format!("to go on: eft run --resume {second}")),
        "{out}"
    );
    assert_eq!(server.join().unwrap().len(), 2);
    // Each conversation has its own message, and the new one what it allows.
    let log = |id: &str| h.log(&["show", id, "--kind", "input.allow,input.user", "--json"]);
    let (old, new) = (log(&first), log(&second));
    assert_eq!(old.lines().count(), 2, "{old}");
    assert_eq!(new.lines().count(), 2, "{new}");
    assert!(
        new.lines().next().unwrap().contains(r#""allow":"edits""#),
        "{new}"
    );
}

/// /permissions says what runs without asking and offers the choices in a
/// menu; a choice is set between turns with the next message, and during
/// a turn from the next step.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn permissions_in_the_box_say_and_set_what_runs_without_asking() {
    let h = home();
    let (a, b) = (h.work.join("a.txt"), h.work.join("b.txt"));
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&a, "x")])),
        now(reply("Wrote a.", &[])),
        now(reply("", &[shell(&h.work, "true")])),
        now(reply("", &[shell(&h.work, "touch b.txt")])),
        now(reply("Ran both.", &[])),
    ]);
    source(&h, port, 60_000);
    let idle_after = |text: &'static str| {
        move |screen: &vt100::Screen| {
            let r = rows(screen);
            r.iter().any(|r| r == text) && r.iter().any(|r| r.contains(" · idle"))
        }
    };

    let mut s = Session::spawn(boxed(&h, &[]), Some((40, 120)), false);
    s.shows("· idle");
    s.send("/permissions nope\r");
    s.shows(" /permissions takes ask, edits or all, not nope");
    // It says what runs now, and the box offers the choices.
    s.send("/permissions\r");
    s.shows(" permissions: ask, every call that asks waits for your answer");
    let shown = s.shows("enter to run");
    let at = shown
        .iter()
        .position(|r| r.contains("❯ /permissions "))
        .unwrap();
    assert_eq!(
        shown[at + 3..at + 7],
        [
            " /permissions ask    ·  Ask before each call that a policy asks about",
            " /permissions edits  ·  Read and write files in the workspace without asking",
            " /permissions all    ·  Run every call without asking; a deny still refuses",
            " ↑↓ to select  ·  tab to complete  ·  enter to run",
        ],
        "{}",
        shown.join("\n")
    );
    // Down and Enter choose edits: from the next message, and the status
    // line says it.
    s.send("\x1b[B\r");
    s.shows(" permissions: edits, from your next message: reading and writing files");
    s.shows(" · idle · permissions: edits");
    s.send("Write a.txt.\r");
    s.until("the first reply", idle_after(" Wrote a."));
    assert_eq!(fs::read_to_string(&a).unwrap(), "x");
    // At an ask: yes to it, and to all from now on, also to the call that
    // came with it.
    s.send("Run two commands.\r");
    s.shows("Yes, and run everything without asking");
    s.send("\x1b[B");
    s.shows("❯ Yes, and run");
    s.send("\r");
    s.until("the second reply", idle_after(" Ran both."));
    s.shows(" · idle · permissions: all");
    s.send("/permissions\r");
    s.shows(" permissions: all, every call runs without asking; a policy's deny still refuses");
    // The menu goes with what is in the box.
    s.send("\x15\x04");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    assert!(b.exists());
    assert_eq!(server.join().unwrap().len(), 5);

    let store = h.home.join(".eft/store/conversations");
    let id = fs::read_dir(store)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name();
    let log = h.log(&["show", id.to_str().unwrap(), "--json"]);
    let count = |text: &str| log.lines().filter(|l| l.contains(text)).count();
    assert_eq!(count(r#""state":"Asking""#), 1, "{log}");
    assert_eq!(count(r#""reason":"you allow edits""#), 1, "{log}");
    assert_eq!(count(r#""reason":"you allow all""#), 1, "{log}");
    let allowed: Vec<&str> = log
        .lines()
        .filter(|l| l.contains(r#""kind":"input.allow""#))
        .map(|l| {
            if l.contains(r#""allow":"all""#) {
                "all"
            } else {
                "edits"
            }
        })
        .collect();
    assert_eq!(allowed, ["edits", "all"]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_paste_of_three_lines_is_one_message() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Got it.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((20, 64)), false);
    s.shows("· idle");
    s.send("\x1b[200~one\rtwo\r\nthree\x1b[201~");
    let shown = s.shows("three");
    let at = shown.iter().position(|r| r.starts_with('╭')).unwrap();
    assert_eq!(
        shown[at + 1..at + 4],
        [
            inside(64, "❯ one"),
            inside(64, "  two"),
            inside(64, "  three ")
        ]
    );
    s.send("\r");
    s.shows("Got it.");
    s.shows("· idle");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    let history = s.history();
    let k = history.iter().position(|r| r == " ❯ one").unwrap();
    assert_eq!(
        history[k..k + 5],
        [" ❯ one", "   two", "   three", "", " Got it."]
    );
    let bodies = server.join().unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains(r#""one\ntwo\nthree""#), "{}", bodies[0]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_line_of_1500_characters_is_sent_whole() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Long.", &[]))]);
    source(&h, port, 60_000);

    let long: String = (0..150).map(|k| format!("word{:05} ", k)).collect();
    let long = long.trim_end().to_string() + "!";
    assert_eq!(long.len(), 1500);
    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 100)), false);
    s.shows("· idle");
    s.send(&long);
    // It wraps in the box, which grows.
    let shown = s.shows("word00149!");
    let inner = shown.iter().filter(|r| r.starts_with('│')).count();
    // `❯ ` and 94 characters, then 94 a row under them, and the cursor.
    assert_eq!(
        inner,
        1 + (1501 - 94usize).div_ceil(94),
        "{}",
        shown.join("\n")
    );
    s.send("\r");
    s.shows("Long.");
    s.shows("· idle");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    let bodies = server.join().unwrap();
    assert!(bodies[0].contains(&format!("\"{long}\"")), "{}", bodies[0]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_line_of_10000_characters_is_sent_whole() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Longer.", &[]))]);
    source(&h, port, 60_000);

    let long: String = (0..1000).map(|k| format!("word{k:05} ")).collect();
    let long = long.trim_end().to_string() + "!";
    assert_eq!(long.len(), 10_000);
    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 100)), false);
    s.shows("· idle");
    s.send(&long);
    // The box is higher than the screen, which shows its end.
    s.shows("word00999!");
    s.send("\r");
    s.shows("Longer.");
    s.shows("· idle");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    given_back(&s);
    let bodies = server.join().unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains(&format!("\"{long}\"")), "{}", bodies[0]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_paste_of_50_lines_is_one_message() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Got them.", &[]))]);
    source(&h, port, 60_000);

    // More than one read holds: 50 lines of 100 characters.
    let lines: Vec<String> = (1..=50)
        .map(|k| format!("line {k:02} {}", "x".repeat(92)))
        .collect();
    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 120)), false);
    s.shows("· idle");
    s.send(&format!("\x1b[200~{}\x1b[201~", lines.join("\r")));
    // The box is higher than the screen, which shows its end.
    s.shows("line 50 ");
    s.send("\r");
    s.shows("Got them.");
    s.shows("· idle");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    let history = s.history();
    let k = history.iter().position(|r| r == " Got them.").unwrap();
    // What you sent is above the reply, every line of it.
    assert_eq!(history[k - 51], format!(" ❯ {}", lines[0]));
    assert_eq!(history[k - 2], format!("   {}", lines[49]));
    let bodies = server.join().unwrap();
    assert_eq!(bodies.len(), 1);
    let sent = serde_json::to_string(&lines.join("\n")).unwrap();
    assert!(bodies[0].contains(&sent), "{}", bodies[0]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn ctrl_j_and_alt_enter_start_a_new_line_without_sending() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Got it.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((20, 64)), false);
    s.shows("· idle");
    // Ctrl-J sends a line feed, and Alt-Enter an escape before Enter's
    // carriage return.
    s.send("one\ntwo\x1b\rthree");
    let shown = s.shows("three");
    let at = shown.iter().position(|r| r.starts_with('╭')).unwrap();
    assert_eq!(
        shown[at + 1..at + 4],
        [
            inside(64, "❯ one"),
            inside(64, "  two"),
            inside(64, "  three ")
        ]
    );
    s.send("\r");
    s.shows("Got it.");
    s.shows("· idle");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    let bodies = server.join().unwrap();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains(r#""one\ntwo\nthree""#), "{}", bodies[0]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn up_brings_back_the_messages_you_sent_and_down_goes_forward() {
    let h = home();
    let (port, _, server) = serve(vec![
        now(reply("First.", &[])),
        now(reply("Second.", &[])),
        now(reply("Third.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((24, 64)), false);
    s.shows("· idle");
    for (message, reply) in [("one", "First."), ("two", "Second.")] {
        s.send(&format!("{message}\r"));
        s.shows(reply);
        s.shows("· idle");
    }
    let (up, down) = ("\x1b[A", "\x1b[B");
    // Each key, and what the box holds after it.
    for (keys, text) in [
        ("dra", "dra"),
        (up, "two"),
        (up, "one"),
        // There is none before the first.
        (up, "one"),
        (down, "two"),
        // After the last comes what you were typing.
        (down, "dra"),
        (down, "dra"),
        (up, "two"),
        ("!", "two!"),
    ] {
        s.send(keys);
        let want = inside(64, &format!("❯ {text}"));
        s.until(&want, |screen| rows(screen).contains(&want));
    }
    s.send("\r");
    s.shows("Third.");
    s.shows("· idle");
    // What was sent last is the first to come back.
    s.send(up);
    let want = inside(64, "❯ two!");
    s.until(&want, |screen| rows(screen).contains(&want));
    s.send("\x15\x04");
    assert_eq!(s.end().0, 0);
    given_back(&s);
    let bodies = server.join().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(bodies[2].contains("\"two!\""), "{}", bodies[2]);
}

/// What the box says when it drops a paste at an ask.
const NO_PASTE: &str = "a paste never answers an ask, so it was dropped";

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_paste_does_not_answer_an_ask_and_a_typed_allow_does() {
    let h = home();
    let b = h.work.join("b.txt");
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&b, "x")])),
        now(reply("Written.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((36, 100)), false);
    s.shows("· idle");
    s.send("Write b.txt.\r");
    s.shows("enter confirm");
    // How many rows above the box start with `text`.
    let count = |screen: &vt100::Screen, text: &str| {
        let above = rows(screen);
        above.iter().filter(|r| r.starts_with(text)).count()
    };
    // The letter alone, with Enter, as a line among others, and Enter alone.
    for (k, paste) in ["y", "y\r", "notes\ry\rmore", "\r"].iter().enumerate() {
        s.send(&format!("\x1b[200~{paste}\x1b[201~"));
        s.until("the paste dropped", |screen| {
            count(screen, &format!(" {NO_PASTE}")) == k + 1
        });
        s.shows("enter confirm");
        assert!(!b.exists(), "the paste {paste:?} allowed the call");
    }
    // Only a key you press allows.
    s.send("y");
    s.shows("Written.");
    s.shows("· idle");
    // Between asks a paste goes in the box, as before.
    s.send("\x1b[200~allow\x1b[201~");
    let want = inside(100, "❯ allow");
    s.until(&want, |screen| rows(screen).contains(&want));
    s.send("\x15\x04");
    assert_eq!(s.end().0, 0);
    given_back(&s);
    assert_eq!(fs::read_to_string(&b).unwrap(), "x");
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_paste_on_its_way_when_an_ask_is_shown_does_not_answer_it() {
    let h = home();
    let b = h.work.join("b.txt");
    let (first, release) = held(reply("", &[write(&b, "x")]));
    let (port, arrivals, server) = serve(vec![first, now(reply("Not written.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 100)), false);
    s.shows("· idle");
    s.send("Write b.txt.\r");
    arrivals.recv_timeout(WAIT).unwrap();
    // A paste starts while the model's reply is on its way, before any ask.
    s.send("\x1b[200~some notes\r");
    drop(release);
    s.shows("enter confirm");
    // Its rest comes once the ask is shown: it is not typed, so its line
    // ends are not Enter. When it ends, the box says that it was dropped.
    s.send("y\ry\r\x1b[201~");
    s.shows(NO_PASTE);
    s.send("n");
    s.shows("refused: denied by you");
    s.shows("Not written.");
    let shown = s.shows("· idle");
    println!("{}", shown.join("\n"));
    // Nothing of the paste was taken: not as an answer, nor as a message.
    let at = shown.iter().position(|r| r.starts_with('╭')).unwrap();
    assert_eq!(shown[at + 1], inside(100, "❯  "));
    assert!(!shown.iter().any(|r| r.contains("notes")), "{shown:?}");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    assert!(!b.exists());
    let bodies = server.join().unwrap();
    assert_eq!(bodies.len(), 2);
    let refused = "[The user refused this call. It did not run.]";
    assert!(bodies[1].contains(refused), "{}", bodies[1]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_paste_that_holds_an_end_mark_does_not_answer_an_ask() {
    let h = home();
    let b = h.work.join("b.txt");
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&b, "x")])),
        now(reply("Not written.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 100)), false);
    s.shows("· idle");
    s.send("Write b.txt.\r");
    s.shows("enter confirm");
    // How many rows above the box start with `text`.
    let count = |screen: &vt100::Screen, text: &str| {
        let above = rows(screen);
        above.iter().filter(|r| r.starts_with(text)).count()
    };
    // From a terminal that lets a paste hold an end mark of its own: the
    // paste ends there, and its rest looks typed. In one write, which one
    // read takes, then with the rest in a write of its own, then with
    // Enter typed after it.
    let pastes = [
        "\x1b[200~notes\x1b[201~y\r\x1b[201~",
        "y\r\x1b[201~",
        "y\x1b[201~",
    ];
    for (k, paste) in pastes.iter().enumerate() {
        s.send(paste);
        s.until("the paste dropped", |screen| {
            count(screen, &format!(" {NO_PASTE}")) == k + 1
        });
        assert!(!b.exists(), "the paste {paste:?} allowed the call");
    }
    s.shows("enter confirm");
    s.send("n");
    s.shows("refused: denied by you");
    s.shows("Not written.");
    s.shows("· idle");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    assert!(!b.exists());
    let bodies = server.join().unwrap();
    assert_eq!(bodies.len(), 2);
    let refused = "[The user refused this call. It did not run.]";
    assert!(bodies[1].contains(refused), "{}", bodies[1]);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_ask_gives_the_box_back_as_it_was_with_what_up_set_aside() {
    let h = home();
    let b = h.work.join("b.txt");
    let (first, release) = held(reply("", &[write(&b, "x")]));
    let (port, arrivals, server) = serve(vec![first, now(reply("Not written.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 100)), false);
    s.shows("· idle");
    let in_box = |s: &Session, text: &str| {
        let want = inside(100, &format!("❯ {text}"));
        s.until(&want, |screen| rows(screen).contains(&want));
    };
    s.send("one\r");
    arrivals.recv_timeout(WAIT).unwrap();
    // While the model's reply is on its way: a draft, then Up.
    s.send("my long draft");
    in_box(&s, "my long draft");
    s.send("\x1b[A");
    in_box(&s, "one");
    drop(release);
    s.shows("enter confirm");
    // You were typing, so a key counts only after a pause.
    s.send("y");
    std::thread::sleep(Duration::from_millis(900));
    s.shows("enter confirm");
    assert!(!b.exists(), "what you were typing allowed the call");
    s.send("n");
    s.shows("Not written.");
    s.shows("· idle");
    // The box is as it was, and Down still gives the draft back.
    in_box(&s, "one");
    s.send("\x1b[B");
    in_box(&s, "my long draft");
    s.send("\x15\x04");
    assert_eq!(s.end().0, 0);
    assert!(!b.exists());
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn up_right_after_enter_brings_back_what_enter_sent() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("First.", &[])), now(reply("Second.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((24, 64)), false);
    s.shows("· idle");
    s.send("first\r");
    s.shows("First.");
    s.shows("· idle");
    // In one write, so that one read holds both: Enter, then Up.
    s.send("second\r\x1b[A");
    let want = inside(64, "❯ second");
    s.until(&want, |screen| rows(screen).contains(&want));
    s.shows("Second.");
    s.shows("· idle");
    s.send("\x15\x04");
    assert_eq!(s.end().0, 0);
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn up_skips_your_answers_and_the_commands() {
    let h = home();
    let b = h.work.join("b.txt");
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&b, "x")])),
        now(reply("Written.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((36, 100)), false);
    s.shows("· idle");
    s.send("Write b.txt.\r");
    s.shows("enter confirm");
    s.send("y");
    s.shows("Written.");
    s.shows("· idle");
    s.send("/help\r");
    s.shows("Is one message, and never answers an ask");
    s.send("/nope\r");
    s.shows("/nope is not a command, so it was not sent; /help lists them");
    // The answer and the commands came after the message, and Up skips
    // them: the message is the last one sent.
    s.send("\x1b[A");
    let want = inside(100, "❯ Write b.txt.");
    s.until(&want, |screen| rows(screen).contains(&want));
    s.send("\x15\x04");
    assert_eq!(s.end().0, 0);
    assert_eq!(fs::read_to_string(&b).unwrap(), "x");
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_seconds_are_counted_above_the_box_while_a_turn_runs() {
    let h = home();
    let (first, release) = held(reply("Done.", &[]));
    let (port, arrivals, _server) = serve(vec![first]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((20, 80)), false);
    s.shows("· idle");
    s.send("go\r");
    arrivals.recv_timeout(WAIT).unwrap();
    // The model has not answered: the mark moves and the seconds go up.
    let is_mark = |c: char| ('⠀'..='⣿').contains(&c);
    let counter = |rows: &Vec<String>| -> Option<(char, u32)> {
        let top = rows.iter().rposition(|r| r.starts_with('╭'))?;
        let (mark, seconds) = rows[top - 1].trim().split_once(' ')?;
        let mark = mark.chars().next().filter(|&c| is_mark(c))?;
        Some((mark, seconds.strip_suffix('s')?.parse().ok()?))
    };
    let shown = s.until("the mark and the seconds", |screen| {
        counter(&rows(screen)).is_some()
    });
    let (mark, seconds) = counter(&shown).unwrap();
    // Under the box there is no counter, and above it an empty line.
    let status = shown.last_non_empty();
    assert!(status.ends_with(" · running, step 1 · Ctrl-C stops"));
    assert!(!status.contains(is_mark), "{shown:?}");
    let top = shown.iter().rposition(|r| r.starts_with('╭')).unwrap();
    assert_eq!(shown[top - 2], "", "{shown:?}");
    s.until("another mark", |screen| {
        counter(&rows(screen)).is_some_and(|(m, _)| m != mark)
    });
    s.until("more seconds", |screen| {
        counter(&rows(screen)).is_some_and(|(_, n)| n > seconds)
    });
    drop(release);
    s.shows("Done.");
    // At rest there is neither.
    let shown = s.shows("· idle");
    assert!(!shown.iter().any(|r| r.contains(is_mark)), "{shown:?}");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_message_typed_during_a_turn_is_sent_after_it() {
    let h = home();
    let (first, release) = held(reply("First.", &[]));
    let (port, arrivals, server) = serve(vec![first, now(reply("Second.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((20, 80)), false);
    s.shows("· idle");
    s.send("one\r");
    arrivals.recv_timeout(WAIT).unwrap();
    s.shows("running, step 1 · Ctrl-C stops");
    s.send("two\r");
    let shown = s.shows("1 message waits");
    println!("{}", shown.join("\n"));
    assert!(
        shown
            .last_non_empty()
            .ends_with("· running, step 1 · Ctrl-C stops · 1 message waits"),
        "{shown:?}"
    );
    drop(release);
    s.shows("Second.");
    s.shows("· idle");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    let history = s.history();
    let k = history.iter().position(|r| r == " ❯ one").unwrap();
    // Each turn ends with how long it took, and when.
    let shown = [
        " ❯ one",
        "",
        " First.",
        "",
        " Worked for …",
        "",
        " ❯ two",
        "",
        " Second.",
        "",
        " Worked for …",
    ];
    assert_eq!(worked(&history[k..k + 11]), shown);
    // How long in seconds, then the time of day: ` Worked for 0s · done 9:09 AM`.
    let line = &history[k + 4];
    let rest = line.strip_prefix(" Worked for ").unwrap();
    let (took, when) = rest.split_once(" · done ").unwrap();
    assert!(
        took.ends_with('s') && took[..took.len() - 1].parse::<u32>().is_ok(),
        "{line}"
    );
    let (time, half) = when.split_once(' ').unwrap();
    assert!(["AM", "PM"].contains(&half), "{line}");
    let (hour, min) = time.split_once(':').unwrap();
    assert!(
        (1..=12).contains(&hour.parse::<u32>().unwrap()) && min.len() == 2,
        "{line}"
    );
    let bodies = server.join().unwrap();
    assert!(bodies[1].contains("\"two\""), "{}", bodies[1]);
}

/// The last row that is not empty.
trait LastNonEmpty {
    fn last_non_empty(&self) -> &str;
}

impl LastNonEmpty for Vec<String> {
    fn last_non_empty(&self) -> &str {
        self.iter().rev().find(|r| !r.is_empty()).map_or("", |r| r)
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_slash_shows_the_commands_and_enter_runs_the_chosen_one() {
    let h = home();
    let (port, _, server) = serve(vec![]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 64)), false);
    let before = s.shows("· idle");
    s.send("/");
    let shown = s.shows("enter to run");
    println!("{}", shown.join("\n"));
    let at = shown.iter().position(|r| r.contains(" · idle")).unwrap();
    assert_eq!(
        shown[at + 1..at + 7],
        [
            " /clear        ·  Start a new conversation in this workspace",
            " /exit         ·  Leave",
            " /help         ·  Show the keys",
            " /permissions  ·  What runs without asking you",
            " /rename       ·  Name this conversation",
            " ↑↓ to select  ·  tab to complete  ·  enter to run",
        ]
    );
    // Nothing above it moved, and it goes with the slash.
    assert_eq!(shown[..at - 2], before[..at - 2]);
    s.send("\x7f");
    let gone = |screen: &vt100::Screen| !rows(screen).iter().any(|r| r.contains("enter to run"));
    assert_eq!(s.until("the box without the menu", gone), before);

    s.send("/h\t");
    s.shows("❯ /help");
    s.send("\r");
    let shown = s.shows("Is one message, and never answers an ask");
    assert!(!shown.iter().any(|r| r.contains("enter to run")));
    // Down, then Enter: the second command, which leaves.
    s.send("/\x1b[B\r");
    assert_eq!(s.end().0, 0);
    given_back(&s);
    assert!(server.join().unwrap().is_empty());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn help_shows_the_keys_in_a_frame_and_other_commands_are_not_sent() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Hello.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((54, 80)), false);
    s.shows("· idle");
    s.send("Hi.\r");
    s.shows("Hello.");
    s.shows("· idle");
    s.send("/help\r");
    let shown = s.shows("Is one message, and never answers an ask");
    println!("{}", shown.join("\n"));
    let at = shown
        .iter()
        .position(|r| r.starts_with(" Worked for "))
        .unwrap();
    // Set apart from what is above and the box, its columns lined up.
    let help = [
        "",
        " ╭ help ──────────────────────────────────────────────────────────────────╮",
        " │ Enter              Send the message                                    │",
        " │ Ctrl-J, Alt-Enter  Start a new line (Alt-Enter where Alt sends Escape) │",
    ];
    assert_eq!(shown[at + 1..at + 5], help);
    assert_eq!(
        shown[at + 12],
        " │ /permissions       What runs without asking: ask, edits or all         │"
    );
    assert_eq!(
        shown[at + 14],
        " │ /clear             Start a new conversation in this workspace          │"
    );
    assert_eq!(
        shown[at + 15],
        " │ /exit, Ctrl-D      Leave (Ctrl-D only when the box is empty)           │"
    );
    assert_eq!(
        shown[at + 18],
        " │ A drag             Selects text and copies it                          │"
    );
    assert!(shown[at + 24].starts_with(" ╰─") && shown[at + 24].ends_with("─╯"));
    assert_eq!([&shown[at + 25], &shown[at + 26]], ["", &top(80)]);
    let wide = |r: &String| r.chars().count();
    assert!(
        shown[at + 2..at + 25]
            .iter()
            .all(|r| wide(r) == wide(&shown[at + 2]))
    );

    s.send("/nope and more\r");
    s.shows("/nope is not a command, so it was not sent; /help lists them");
    // It is shown each time you ask.
    s.send("/help\r");
    let twice = |screen: &vt100::Screen| {
        let frames = |r: &&String| r.starts_with(" ╭ help ");
        rows(screen).iter().filter(frames).count() == 2
    };
    s.until("the help again", twice);
    s.send("/exit\r");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    given_back(&s);
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_resize_draws_the_box_at_the_new_width() {
    let h = home();
    let (port, _, _) = serve(vec![]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((20, 64)), false);
    s.shows("· idle");
    // Wide characters and a combining mark: the cursor is after them.
    s.send("中文e\u{301}");
    let shown = s.shows("中文");
    let at = shown.iter().position(|r| r.starts_with('╭')).unwrap();
    {
        let s_ = s.screen.0.lock().unwrap();
        let cell = |col| s_.term.screen().cell(at as u16 + 1, col).unwrap();
        assert_eq!(cell(8).contents(), "e\u{301}");
        assert!(cell(9).inverse());
        assert!(!cell(8).inverse());
    }
    for (high, cols) in [(20, 40), (20, 90), (2, 3), (1, 1), (12, 50)] {
        s.resize(high, cols);
        if cols >= 5 && high >= 4 {
            let want = top(usize::from(cols));
            s.until(&want, |screen| rows(screen).contains(&want));
        }
    }
    let shown = s.shows("· idle");
    println!("{}", shown.join("\n"));
    // The last box: a window shorter than the box leaves bits of the old
    // one above, in a terminal that doesn't reflow.
    let at = shown.iter().rposition(|r| r.starts_with('╭')).unwrap();
    // `❯ `, two wide characters, e and its accent, the cursor: 8 columns.
    let typed = format!("│ ❯ 中文e\u{301} {} │", " ".repeat(46 - 8));
    assert_eq!(shown[at..at + 3], [top(50), typed, bottom(50)]);
    s.send("\x15\x04");
    assert_eq!(s.end().0, 0);
    given_back(&s);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn ctrl_c_in_the_box_stops_the_turn_then_leaves() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("", &[shell(&h.work, "touch never.txt")]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((24, 100)), false);
    s.shows("· idle");
    s.send("Touch never.txt.\r");
    s.shows("enter confirm");
    s.send("\x03");
    s.shows("stopping... (Ctrl-C again leaves at once)");
    let shown = s.until("the turn stopped", |screen| {
        let r = rows(screen);
        r.iter().any(|r| r == " stopped") && r.iter().any(|r| r.ends_with(" · idle"))
    });
    println!("{}", shown.join("\n"));
    assert!(
        shown.iter().any(|r| r == "   cancelled · touch never.txt"),
        "{shown:?}"
    );
    let at = shown.iter().position(|r| r.starts_with('╭')).unwrap();
    assert_eq!(shown[at + 1], inside(100, "❯  "));
    // Between turns, Ctrl-C leaves.
    s.send("\x03");
    let (code, _) = s.end();
    assert_eq!(code, 3);
    let history = s.history();
    assert!(
        history
            .last_non_empty()
            .starts_with("to go on: eft run --resume conv_"),
        "{history:?}"
    );
    given_back(&s);
    assert!(!h.work.join("never.txt").exists());
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn ctrl_c_in_the_box_stops_a_slow_reply_at_once_and_a_second_leaves() {
    let h = home();
    let (late, release) = held(reply("Too late.", &[]));
    let (port, arrivals, server) = serve(vec![late]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((20, 80)), false);
    s.shows("· idle");
    s.send("Take your time.\r");
    arrivals.recv_timeout(WAIT).unwrap();
    s.send("\x03");
    let shown = s.shows("stopping... (Ctrl-C again leaves at once)");
    assert!(shown.contains(&top(80)), "{shown:?}");
    // The reply is still held: the stop does not wait for it.
    s.shows("stopped");
    s.shows("· idle");
    s.send("\x03");
    let (code, _) = s.end();
    assert_eq!(code, 3);
    let history = s.history();
    assert!(
        history
            .last_non_empty()
            .starts_with("to go on: eft run --resume conv_"),
        "{history:?}"
    );
    assert!(!history.iter().any(|r| r.contains("Too late.")));
    given_back(&s);
    drop(release);
    assert_eq!(server.join().unwrap().len(), 1);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn sigterm_and_sighup_give_the_terminal_back() {
    let h = home();
    let (port, _, _) = serve(vec![]);
    source(&h, port, 60_000);

    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let mut s = Session::spawn(boxed(&h, &[]), Some((20, 64)), false);
        s.shows("· idle");
        s.send("half typed");
        s.shows("half typed");
        s.signal(signal);
        let (code, _) = s.end();
        // It dies of the signal, as without the box.
        assert_eq!(code, -1, "signal {signal}");
        given_back(&s);
    }
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_screen_survives_ctrl_z_and_a_resize_and_ctrl_c_leaves_the_conversation() {
    let h = home();
    let a = h.work.join("a.txt");
    fs::write(&a, "hello\n").unwrap();
    let (port, _, _) = serve(vec![now(reply("", &[read(&a)])), now(reply("Read.", &[]))]);
    source(&h, port, 60_000);

    // A shell with job control, as you would run eft from.
    let cmd = boxed(&h, &[]);
    let eft = cmd.get_program().to_owned();
    let script = r#"set -m
"$EFT" run
echo "eft is stopped"
read -r line
fg
echo "eft ended: $?""#;
    let mut sh = Command::new("bash");
    sh.args(["--noprofile", "--norc", "-i", "-c", script])
        .env("EFT", eft)
        .current_dir(&h.work);
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => sh.env(k, v),
            None => sh.env_remove(k),
        };
    }
    let mut s = Session::spawn(sh, Some((20, 64)), false);
    s.shows("· idle");
    s.send("Read a.txt.\r");
    s.shows("Read.");
    s.shows("· idle");
    s.send("\x0f");
    s.shows("▾ 1 tool call");

    // Ctrl-Z gives all back, the mouse too; fg takes the screen again, as
    // it was.
    s.send("\x1a");
    s.shows("eft is stopped");
    given_back(&s);
    s.send("\r");
    let shown = s.until("the screen again", |screen| {
        screen.alternate_screen() && rows(screen).iter().any(|r| r == " ▾ 1 tool call")
    });
    assert!(shown.iter().any(|r| r == &top(64)), "{shown:?}");
    assert_eq!(mouse(&s), vt100::MouseProtocolMode::ButtonMotion);

    // A resize draws all of it again at the new size.
    s.resize(16, 50);
    let shown = s.until("the box, 50 wide", |screen| {
        rows(screen).iter().any(|r| r == &top(50))
    });
    assert!(shown.iter().all(|r| r.chars().count() <= 50), "{shown:?}");

    // Ctrl-C twice leaves at once, gives all back, and leaves the
    // conversation on the terminal's screen.
    s.send("\x03");
    s.send("\x03");
    s.shows("eft ended: 3");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    given_back(&s);
    let history = s.history();
    assert!(history.iter().any(|r| r == " Read."), "{history:?}");
    assert!(history.iter().any(|r| r == " ▾ 1 tool call"), "{history:?}");
    assert_eq!(s.mode(), s.before);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_long_conversation_keeps_the_box_at_the_bottom_and_scrolls() {
    let h = home();
    let items: Vec<String> = (1..=20).map(|k| format!("- item {k}")).collect();
    let (port, _, server) = serve(vec![
        now(reply(&items.join("\n"), &[])),
        now(reply("Again.", &[])),
    ]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((14, 60)), false);
    // Short, it starts at the top, the box just under it.
    let shown = s.shows("· idle");
    assert_eq!(shown[..2], [" eft", " model: scripted · /help for help"]);
    assert_eq!(shown[3], top(60), "{shown:?}");
    s.send("List them.\r");
    s.shows("• item 20");
    // Long, the box is at the bottom, with the end above it.
    let shown = s.until("the turn's end", |screen| {
        rows(screen).iter().any(|r| r.starts_with(" Worked for "))
    });
    println!("{}", shown.join("\n"));
    let at = shown.iter().position(|r| r == &top(60)).unwrap();
    assert_eq!(at, 10, "{shown:?}");
    assert!(shown[0].starts_with("   • item"), "{shown:?}");
    assert!(!shown.iter().any(|r| r == " eft"), "{shown:?}");

    // The wheel scrolls back, as far as the start.
    for _ in 0..10 {
        s.send("\x1b[<64;5;3M");
    }
    let shown = s.until("the start", |screen| rows(screen)[0] == " eft");
    assert_eq!(shown[10], top(60), "the box stays: {shown:?}");
    // Page Down goes a page down, to the end at most; what you send shows
    // the end too.
    s.send("\x1b[6~");
    s.until("a page down", |screen| rows(screen)[0] == "   • item 5");
    for _ in 0..5 {
        s.send("\x1b[6~");
    }
    s.until("the end", |screen| {
        rows(screen)[8].starts_with(" Worked for ")
    });
    s.send("\x1b[<64;5;3M");
    s.until("scrolled back", |screen| {
        !rows(screen)[8].starts_with(" Worked for ")
    });
    s.send("More.\r");
    s.shows("Again.");
    let shown = s.until("the second turn's end", |screen| {
        rows(screen)[8].starts_with(" Worked for ")
    });
    assert_eq!(shown[6], " Again.", "{shown:?}");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    // All of it, on the terminal's own screen.
    let history = s.history();
    for want in [" eft", "   • item 1", "   • item 20", " Again."] {
        assert!(history.iter().any(|r| r == want), "{want}: {history:?}");
    }
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn ctrl_z_gives_the_terminal_back_and_fg_takes_it_again() {
    let h = home();
    let (port, _, _) = serve(vec![]);
    source(&h, port, 60_000);

    // A shell with job control, as you would run eft from.
    let cmd = boxed(&h, &[]);
    let eft = cmd.get_program().to_owned();
    let script = r#"set -m
"$EFT" run
echo "eft is stopped"
read -r line
fg
echo "eft ended: $?""#;
    let mut sh = Command::new("bash");
    // Interactive, for job control; no rc files, and no prompt with -c.
    sh.args(["--noprofile", "--norc", "-i", "-c", script])
        .env("EFT", eft)
        .current_dir(&h.work);
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => sh.env(k, v),
            None => sh.env_remove(k),
        };
    }
    let mut s = Session::spawn(sh, Some((20, 64)), false);
    s.shows("· idle");
    s.send("half typed");
    s.shows("half typed");
    s.send("\x1a");
    s.shows("eft is stopped");
    given_back(&s);
    s.send("\r");
    let shown = s.shows("half typed");
    assert!(shown.contains(&top(64)), "{shown:?}");
    assert_ne!(s.mode(), s.before, "the box's mode again");
    s.send("\x15\x04");
    s.shows("eft ended: 0");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    assert_eq!(s.mode(), s.before);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn escape_sequences_in_the_box_come_out_escaped() {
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

    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 100)), false);
    s.shows("· idle");
    s.send("Print something red.\r");
    s.shows("enter confirm");
    s.send("y");
    s.shows("Done.");
    s.shows("· idle");
    let shown = s.shows("· idle");
    println!("{}", shown.join("\n"));
    assert_eq!(shown[0], " eft", "the screen was not cleared");
    let evil = r"\x1b[2J\x1b]0;pwned\x07 hi \u{202e}txt\x0dX";
    assert!(
        shown.iter().any(|r| r.strip_prefix(' ') == Some(evil)),
        "{shown:?}"
    );

    // What the command printed is in its line of calls, escaped too.
    s.send("\x0f");
    let shown = s.shows("▾ 1 tool call");
    let red = r"\x1b[31mred\x1b[0m";
    assert!(shown.iter().any(|r| r.contains(red)), "{shown:?}");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    // Nothing eft wrote could take over the terminal: not on its own
    // screen, nor in the conversation printed on the way out.
    let bytes = s.shown();
    for raw in ["\x1b[2J", "\x1b]", "\x07", "\u{202e}", "\x1b[31m", "\r X"] {
        assert!(!bytes.contains(raw), "{raw:?} reached the terminal");
    }
    let history = s.history();
    assert!(history.iter().any(|r| r.contains(red)), "{history:?}");
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn without_a_terminal_on_stdout_it_is_lines() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Hello there.", &[]))]);
    source(&h, port, 60_000);

    let mut s = Session::spawn(boxed(&h, &[]), Some((20, 64)), true);
    let mut stdout = s.child.stdout.take().unwrap();
    s.expect("conversation  conv_");
    s.expect("Ctrl-D leaves. Ctrl-C stops a turn.\n");
    s.expect("❯ ");
    s.send("Hi.\n");
    s.expect("❯ ");
    s.send("\x04");
    let (code, screen) = s.end();
    assert_eq!(code, 0, "{screen}");
    assert!(!screen.contains('╭'), "{screen}");
    let mut out = String::new();
    stdout.read_to_string(&mut out).unwrap();
    assert_eq!(out, "Hello there.\n");
    assert_eq!(s.mode(), s.before);
    assert_eq!(server.join().unwrap().len(), 1);
}

/// `eft` alone in a terminal, on one conversation with its files and an
/// agent's source of one version.
fn control() -> (Home, Session) {
    use event_log::{BlobStore, EventDraft, JsonlStore, LocalBlobStore, LogStore};
    use types::{Body, By, ConversationId, ConversationStarted, InputBody};
    let h = home();
    let (root, source) = (h.home.join(".eft/store"), h.home.join(".eft/source"));
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("eft.toml"), "").unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    git(&source, &["add", "."]);
    git(&source, &["commit", "-q", "-m", "The first version"]);
    let (log, blobs) = (JsonlStore::new(&root), LocalBlobStore::new(&root));
    let id = ConversationId("conv_1".into());
    let fence = log.acquire(&id).unwrap();
    let started = ConversationStarted {
        workspace: h.work.to_str().unwrap().into(),
        snapshot: None,
    };
    let message = blobs.put(b"What does a.txt say?").unwrap();
    for body in [
        Body::ConversationStarted(started),
        Body::InputUser(InputBody { message }),
    ] {
        let draft = EventDraft {
            ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
            call: None,
            cand: None,
            by: By::Kernel,
            body,
        };
        log.append(&id, draft, fence).unwrap();
    }
    log.release(&id, fence).unwrap();
    // A `pbcopy` of its own: a test leaves the clipboard of the Mac alone.
    let pbcopy = h.home.join("pbcopy");
    fs::write(&pbcopy, "#!/bin/sh\ncat > \"$HOME/copied\"\n").unwrap();
    fs::set_permissions(&pbcopy, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.env("HOME", &h.home)
        .env("PATH", format!("{}:{path}", h.home.display()))
        .env_remove("SSH_CONNECTION");
    let s = Session::spawn(cmd, Some((20, 90)), false);
    (h, s)
}

#[test]
fn control_goes_through_its_pages_and_gives_the_terminal_back() {
    let (h, mut s) = control();
    // The cards, then the list, and beside it the conversation.
    s.shows("0 envs");
    s.shows("enter start");
    s.send("\x1b[A");
    s.shows("enter open");
    s.send("\r");
    s.shows("Workspace");
    // A row is erased before it is drawn, never after: that would take the
    // frame off the last column, where a terminal's cursor stays.
    for (k, _) in s.shown().match_indices("\x1b[K") {
        assert!(s.shown()[..k].ends_with(";1H"));
    }
    s.send("\x1b[C");
    s.shows("open or close");
    s.send("\x1b");
    s.shows("home");
    s.send("\t");
    s.shows("Trajectories 1");
    s.send("3");
    s.shows("The first version");
    // It draws again at another size, with no room for both.
    s.resize(12, 60);
    s.until("the keys on the last row", |screen| {
        rows(screen)[11].contains("choose")
    });
    // A click on the name, on the first card, on the conversation, and on its first part.
    assert_eq!(mouse(&s), vt100::MouseProtocolMode::ButtonMotion);
    s.send("\x1b[<0;5;1M");
    s.shows("0 envs");
    s.send("\x1b[<0;5;3M");
    s.until("the list", |screen| rows(screen)[0].contains("› Archive"));
    s.send("\x1b[<0;5;3M");
    s.shows("▸ User");
    s.send("\x1b[<0;5;6M\x1b[<0;5;6m");
    s.shows("▾ User");
    // A drag over what it opened on: the text in the box is copied.
    s.send("\x1b[<0;4;7M\x1b[<32;50;7M\x1b[<0;50;7m");
    s.shows("Copied");
    // "What does a.txt say?", in base64.
    let copied = "\x1b]52;c;V2hhdCBkb2VzIGEudHh0IHNheT8=\x07";
    assert!(s.shown().contains(copied), "{}", s.shown());
    if cfg!(target_os = "macos") {
        let copied = fs::read_to_string(h.home.join("copied")).unwrap();
        assert_eq!(copied, "What does a.txt say?");
    }
    s.send("q");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    assert_eq!(s.mode(), s.before);
    // Nothing is left on the screen it had.
    assert!(s.history().is_empty(), "{:?}", s.history());
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn the_skills_are_listed_and_turned_on_in_the_settings() {
    let h = home();
    let out = Command::new(env!("CARGO_BIN_EXE_eft"))
        .arg("init")
        .env("HOME", &h.home)
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let skill = |dir: &Path, name: &str, text: &str| {
        let dir = dir.join(".agents/skills").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), text).unwrap();
    };
    let of = |about: &str| format!("---\ndescription: {about}\n---\n");
    let pdf = of("Fill in forms") + "\nAsk for the form first.\n";
    skill(&h.home, "pdf", &pdf);
    skill(&h.home, "both", &of("The one at home"));
    skill(&h.work, "both", &of("The one at work"));
    skill(&h.work, "bad", "No front matter");
    let file = h.home.join(".eft/source/eft.toml");
    let was = fs::read_to_string(&file).unwrap();
    assert!(!was.contains("context-skills"), "{was}");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.env("HOME", &h.home).current_dir(&h.work);
    let mut s = Session::spawn(cmd, Some((20, 100)), false);
    s.shows("enter start");
    s.send("\x1b[A");
    s.shows("s settings");
    s.send("s");
    s.shows("› Settings");
    s.send("\x1b[B\x1b[B\x1b[B\r");
    s.shows("Settings › Skills");
    s.shows("off · 2 found");
    s.shows("bad               it does not begin with a name and a description");
    s.shows("both              The one at work");
    s.shows("pdf               Fill in forms");
    // One of them is read, and closed.
    s.send("\x1b[F\r");
    s.shows("Settings › Skills › pdf");
    s.shows("~/.agents/skills/pdf/SKILL.md");
    s.shows("Ask for the form first.");
    s.send("\x1b[D");
    s.shows("enter read");
    s.send("\x1b[H\r");
    s.shows("‹ off ›");
    s.send("\x1b[C\r");
    s.shows("Saved");
    s.shows("on · 2 found");
    let now = fs::read_to_string(&file).unwrap();
    let bound = "context = [\"context-agents-md\", \"context-skills\"]";
    assert!(now.contains(bound), "{now}");
    s.send("\r\x1b[C\r");
    s.shows("off · 2 found");
    assert_eq!(fs::read_to_string(&file).unwrap(), was);
    s.send("q");
}

#[test]
fn a_setting_changed_in_control_is_a_commit() {
    let h = home();
    let source = h.home.join(".eft/source");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(h.home.join(".eft/store")).unwrap();
    let toml = "[plugins]\nmessages = \"m\"\nmodels = [\"a\"]\n\n[model]\nadapter = \"a\"\n\
                name = \"small\" # the name\nmax_tokens = 1000\ncontext_tokens = 64000\n\n\
                [budget]\nmodel_calls = 50\n";
    let file = source.join("eft.toml");
    fs::write(&file, toml).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    git(&source, &["add", "."]);
    git(&source, &["commit", "-q", "-m", "The first version"]);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.env("HOME", &h.home).current_dir(&h.work);
    let mut s = Session::spawn(cmd, Some((20, 90)), false);
    s.shows("enter start");
    // A click on it, above the cards.
    s.shows("[⚙]");
    s.send("\x1b[<0;88;2M\x1b[<0;88;2m");
    s.shows("› Settings");
    s.send("\r");
    s.shows("Settings › Model");
    s.send("\r");
    s.shows("enter save");
    s.send("er\r");
    s.shows("Saved");
    s.shows("smaller");
    let now = toml.replace("small", "smaller");
    assert_eq!(fs::read_to_string(&file).unwrap(), now);
    // What can't be is said, and stays to be changed.
    s.send("\x1b[B\x1b[B\r\x15many\r");
    s.shows("That is not a number");
    s.shows("many");
    s.send("\x152k\r");
    s.shows("2,000 tokens");
    s.shows("Saved");
    // The permissions are one of three.
    s.send("\x1b[D");
    s.shows("enter open");
    s.send("\x1b[B\x1b[B\r");
    s.shows("Settings › Permissions");
    s.send("\r");
    s.shows("‹ ask ›");
    s.send("\x1b[C");
    s.shows("‹ edits ›");
    s.send("\r");
    s.shows("Permissions       edits");
    s.shows("Saved");
    let now = fs::read_to_string(&file).unwrap();
    assert!(now.starts_with("allow = \"edits\"\n"), "{now}");
    // Each is a version.
    s.send("\x1b[D");
    s.shows("enter open");
    s.send("\x1b");
    s.shows("What should eft do?");
    s.send("\x1b[A");
    s.shows("s settings");
    s.send("3");
    s.shows("Set allow to edits");
    s.shows("Set model.max_tokens to 2,000");
    s.shows("Set model.name to smaller");
    s.send("q");
    assert_eq!(s.end().0, 0);
    assert_eq!(s.mode(), s.before);
}

/// A secret is set, changed and deleted in the settings, and its value is
/// never on the screen, nor in the agent's source.
#[test]
fn a_secret_is_set_and_deleted_in_the_settings() {
    let h = home();
    let source = h.home.join(".eft/source");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(h.home.join(".eft/store")).unwrap();
    // Only you may enter it, or the secrets in it are not read.
    fs::set_permissions(h.home.join(".eft"), fs::Permissions::from_mode(0o700)).unwrap();
    let toml = "[plugins]\nmessages = \"m\"\nmodels = [\"a\"]\n\n[model]\nadapter = \"a\"\n\
                name = \"small\"\nmax_tokens = 1000\ncontext_tokens = 64000\n\
                key = { secret = \"openai\", header = \"h\", prefix = \"\" }\n\n\
                [budget]\nmodel_calls = 50\n";
    fs::write(source.join("eft.toml"), toml).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    git(&source, &["add", "."]);
    git(&source, &["commit", "-q", "-m", "The first version"]);
    let file = h.home.join(".eft/secrets.toml");
    let kept = || fs::read_to_string(&file).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.env("HOME", &h.home).current_dir(&h.work);
    let mut s = Session::spawn(cmd, Some((30, 90)), false);
    s.shows("enter start");
    s.send("\x1b[As");
    s.shows("its key is not set");
    s.send("\x1b[F\r");
    s.shows("Settings › Secrets");
    s.send("\x1b[F\ropenai\r");
    s.shows("enter save");
    // Pasted with the end of its line.
    s.send("\x1b[200~sk-first\n\x1b[201~");
    s.shows("••••••••");
    s.send("\r");
    // It is saved already, whatever you say that it is for.
    s.shows("enter save what it is for");
    assert_eq!(kept(), "openai = \"sk-first\"\n");
    s.send("For work\r");
    s.shows("•••••••• · the model's key · For work");
    s.shows("Saved");
    let of = |value: &str| format!("[openai]\nabout = \"For work\"\nvalue = \"{value}\"\n");
    assert_eq!(kept(), of("sk-first"));
    let mode = fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // It is the chosen one now.
    s.send("\r");
    s.shows("enter save");
    s.send("sk-second\r");
    s.shows("Saved");
    assert_eq!(kept(), of("sk-second"));
    // An empty description is none.
    s.send("e");
    s.shows("enter save what it is for");
    s.send("\x15\r");
    s.shows("Saved");
    assert_eq!(kept(), "openai = \"sk-second\"\n");
    // Only a yes deletes it.
    s.send("D");
    s.shows("Delete it for good?");
    s.send("n");
    s.shows("D delete");
    s.send("D");
    s.shows("Delete it for good?");
    assert_eq!(kept(), "openai = \"sk-second\"\n");
    s.send("y");
    s.shows("enter change   esc back");
    assert_eq!(kept(), "");
    s.send("\x1b[D");
    s.shows("its key is not set");
    s.send("q");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    assert!(!s.shown().contains("sk-"), "{}", s.shown());
    let commits = Command::new("git")
        .args(["rev-list", "--count", "HEAD"])
        .current_dir(&source)
        .output()
        .unwrap();
    assert_eq!(commits.stdout, b"1\n");
}

#[test]
fn ctrl_c_leaves_control_and_gives_the_terminal_back() {
    let (_h, mut s) = control();
    s.shows("What does a.txt say?");
    s.send("\x03");
    let (_, shown) = s.end();
    assert!(shown.contains("\x1b[?1049l\x1b[?25h"), "{shown:?}");
    assert_eq!(s.mode(), s.before);
}

#[test]
fn eft_alone_without_a_terminal_shows_its_help() {
    let h = home();
    let eft = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
        cmd.args(args).env("HOME", &h.home);
        let out = piped(cmd, "");
        let err = String::from_utf8(out.stderr).unwrap();
        (out.status.code(), err)
    };
    let (code, help) = eft(&[]);
    assert_eq!(code, Some(2));
    assert!(help.contains("eft opens its screen"), "{help}");
    // The name it had before is gone.
    assert_eq!(eft(&["control"]).0, Some(2));
    // With a store to show there is no doubt what was meant.
    fs::create_dir_all(h.home.join(".eft/store")).unwrap();
    let store = h.home.join(".eft/store");
    let (code, err) = eft(&["--store", store.to_str().unwrap()]);
    assert_eq!(code, Some(1));
    assert_eq!(err, "eft: this needs a terminal; `eft list` does not\n");
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_message_sent_between_turns_is_said_to_wait_before_its_turn() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Hello.", &[]))]);
    source(&h, port, 60_000);
    let mut s = Session::spawn(boxed(&h, &[]), Some((24, 120)), false);
    s.shows("· idle");
    s.send("Hi.\r");
    s.shows("Hello.");
    // A new version of the agent may load first, which takes a while.
    // So the frame that says it comes before the one with the message.
    let shown = s.shown();
    let mut frames = shown.split("\x1b[?2026h");
    let waits = frames.find(|f| f.contains("1 message waits")).unwrap();
    assert!(!waits.contains("Hi."), "{waits:?}");
    s.shows("· idle");
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    server.join().unwrap();
}

/// The box is shorter at an ask, which sets a draft aside. If you had
/// scrolled up by less than that, the ask is shown.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn an_ask_is_shown_when_the_draft_it_sets_aside_was_longer_than_the_scroll() {
    let h = home();
    let long: String = (0..40).map(|k| format!("line {k}\n\n")).collect();
    let (asks, release) = held(reply("", &[shell(&h.work, "echo hi")]));
    let (port, _, server) = serve(vec![now(reply(&long, &[])), asks, now(reply("Fine.", &[]))]);
    source(&h, port, 60_000);
    let mut s = Session::spawn(boxed(&h, &[]), Some((30, 100)), false);
    s.shows("· idle");
    s.send("Count.\r");
    s.shows("Worked for");
    s.shows("· idle");
    s.send("Say hi.\r");
    s.shows("running, step 1");
    s.send("one\ntwo\nthree\nfour\nfive\nsix\nseven");
    s.shows("seven");
    // One turn of the wheel: three rows up.
    s.send("\x1b[<64;4;4M");
    s.until("scrolled", |x| {
        !rows(x).iter().any(|r| r.contains("Say hi."))
    });
    drop(release);
    s.shows("enter confirm");
    s.shows("Run this command?");
    s.shows("echo hi");
    std::thread::sleep(Duration::from_millis(900));
    s.send("n");
    s.shows("Fine.");
    s.shows("· idle");
    s.signal(libc::SIGTERM);
    s.end();
    server.join().unwrap();
}

#[test]
fn eft_alone_says_how_to_make_an_agent_if_there_is_none() {
    let h = home();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.env("HOME", &h.home);
    let mut s = Session::spawn(cmd, Some((20, 90)), false);
    let (code, shown) = s.end();
    assert_eq!(code, 1);
    assert!(shown.contains("run `eft init` to make one"), "{shown}");
}

/// `eft` alone, on an agent whose model is at `port`, with one
/// conversation there already.
fn control_of(h: &Home, port: u16) -> Session {
    source(h, port, 60_000);
    fs::create_dir_all(h.home.join(".eft/store")).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.env("HOME", &h.home)
        .env("TERM", "xterm-256color")
        .current_dir(&h.work);
    Session::spawn(cmd, Some((24, 100)), false)
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn control_starts_a_conversation_and_goes_on_with_it() {
    let h = home();
    let (port, _, server) = serve(vec![
        now(reply("Hello from the chat.", &[])),
        now(reply("Hello again.", &[])),
    ]);
    let mut s = control_of(&h, port);
    s.shows("0 conversations");
    s.shows("enter start");
    s.send("--say hello\r");
    // The chat, with the message sent.
    s.shows("Hello from the chat.");
    s.shows("· idle");
    // A Ctrl-C there leaves the chat, and not the control.
    s.send("\x03");
    s.shows("1 conversation");
    s.shows("What should eft do?");
    assert_eq!(mouse(&s), vt100::MouseProtocolMode::ButtonMotion);
    // In the box again, with the cards above it.
    s.shows("enter start");
    s.send("\x1b[A");
    s.shows("enter open");
    s.send("1");
    s.shows("▸ User  --say hello");
    s.send("\r");
    s.shows("· idle");
    // With what was said before.
    s.shows("❯ --say hello");
    s.shows("Hello from the chat.");
    s.send("And now?\r");
    s.shows("Hello again.");
    s.shows("· idle");
    // Left moves in what is typed, and goes back from an empty box.
    s.send("ab\x1b[D\x1b[D\x1b[D");
    s.send("\x15\x0b\x1b[C\x1b[C\x7f\x7f");
    s.shows("← goes back");
    s.send("\x1b[D");
    s.shows("▸ User  And now?");
    // Deleted there, once you say yes: it is in no list, nor in the store.
    s.shows("D delete");
    s.send("D");
    s.shows("Delete it for good?");
    s.send("y");
    s.shows("0 conversations");
    let store = h.home.join(".eft/store");
    let left = fs::read_dir(store.join("conversations")).unwrap().count();
    assert_eq!(left, 0);
    // One screen all along: it was neither left nor cleared on the way.
    for gone in ["\x1b[?1049l", "\x1b[J"] {
        let times = s.shown().matches(gone).count();
        assert_eq!(times, usize::from(gone == "\x1b[J"), "{gone:?}");
    }
    s.send("q");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    // And nothing is left on the one before.
    assert!(s.history().is_empty(), "{:?}", s.history());
    assert_eq!(s.mode(), s.before);
    let asked = server.join().unwrap();
    assert_eq!(asked.len(), 2);
}

#[test]
fn control_says_why_a_chat_could_not_start_and_keeps_the_message() {
    // Its `eft.toml` has nothing in it.
    let (_h, mut s) = control();
    s.shows("0 envs");
    s.send("Fix it\r");
    s.shows("eft.toml");
    s.shows("❯ Fix it");
    s.send("\x15/exit\r");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    assert_eq!(s.mode(), s.before);
}

/// Without the box too: the message first, then the lines of stdin.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_first_message_is_sent_before_the_lines_of_stdin() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("First.", &[])), now(reply("Second.", &[]))]);
    source(&h, port, 60_000);
    let out = piped(eft(&h, &["--", "-1?"]), "Two?\n");
    assert_eq!(out.status.code(), Some(0));
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(said.find("First.").unwrap() < said.find("Second.").unwrap());
    let asked = server.join().unwrap();
    assert!(asked[0].contains("-1?") && !asked[0].contains("Two?"));
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_first_message_is_sent_and_the_chat_goes_on() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("First.", &[])), now(reply("Second.", &[]))]);
    source(&h, port, 60_000);
    let mut s = Session::spawn(boxed(&h, &["One?"]), Some((20, 60)), false);
    s.shows("First.");
    s.shows("· idle");
    s.send("Two?\r");
    s.shows("Second.");
    s.shows("· idle");
    s.send("/exit\r");
    assert_eq!(s.end().0, 0);
    assert_eq!(server.join().unwrap().len(), 2);
}

#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn exit_in_a_chat_leaves_control_too() {
    let h = home();
    let (port, _, server) = serve(vec![now(reply("Hello.", &[]))]);
    let mut s = control_of(&h, port);
    s.shows("0 conversations");
    s.send("Hi\r");
    s.shows("Hello.");
    s.shows("· idle");
    s.send("/exit\r");
    let (code, _) = s.end();
    assert_eq!(code, 0);
    assert_eq!(s.mode(), s.before);
    assert!(s.history().is_empty(), "{:?}", s.history());
    server.join().unwrap();
}

/// Left during a turn goes back at once, and the turn goes on: when it asks,
/// you can open it, leave the question for later, and answer it.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn left_during_a_turn_goes_back_at_once_and_the_turn_goes_on() {
    let h = home();
    let (first, release) = held(reply("", &[shell(&h.work, "echo made > out.txt")]));
    let (port, arrivals, server) = serve(vec![first, now(reply("All done.", &[]))]);
    let mut s = control_of(&h, port);
    s.shows("0 conversations");
    s.send("Make it\r");
    arrivals.recv_timeout(WAIT).unwrap();
    s.shows("running");
    s.send("\x1b[D");
    // The model has not answered yet.
    s.shows("1 conversation");
    s.shows(" works");
    s.resize(30, 90);
    drop(release);
    s.shows(" asks");
    for _ in 0..2 {
        s.send("\x1b[B");
        s.shows("p pin");
        s.send("\r");
        s.shows("enter confirm");
        s.shows("❯ Make it");
        s.send("\x1b[D");
        s.shows("enter start");
    }
    assert!(!h.work.join("out.txt").exists());
    s.send("\x1b[B");
    s.shows("p pin");
    s.send("\r");
    s.shows("enter confirm");
    s.send("y");
    s.shows("All done.");
    s.shows("· idle");
    let made = fs::read_to_string(h.work.join("out.txt")).unwrap();
    assert_eq!(made, "made\n");
    s.send("/exit\r");
    assert_eq!(s.end().0, 0);
    assert_eq!(s.mode(), s.before);
    server.join().unwrap();
}

/// Two at once: a Ctrl-C in the chat you see does not reach the other one,
/// which ends by itself and can be gone on with.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_turn_goes_on_while_you_are_in_another_conversation() {
    let h = home();
    let waits = "until [ -e go ]; do sleep 0.05; done; echo made > out.txt";
    let (port, _, server) = serve(vec![
        now(reply("", &[shell(&h.work, waits)])),
        now(reply("Hello.", &[])),
        now(reply("All done.", &[])),
        now(reply("Still here.", &[])),
    ]);
    let mut s = control_of(&h, port);
    s.shows("0 conversations");
    s.send("Make it\r");
    s.shows("enter confirm");
    s.send("y");
    s.shows("running");
    s.send("\x1b[D");
    s.shows("1 conversation");
    s.send("Hi\r");
    s.shows("Hello.");
    s.shows("· idle");
    s.send("\x03");
    s.shows("2 conversations");
    s.shows(" works");
    fs::write(h.work.join("go"), "").unwrap();
    s.until("the end of the turn", |screen| {
        !rows(screen).join("\n").contains(" works")
    });
    let made = fs::read_to_string(h.work.join("out.txt")).unwrap();
    assert_eq!(made, "made\n");
    // It did something last, so it is the first one.
    s.send("\x1b[B");
    s.shows("p pin");
    s.send("\r");
    s.shows("All done.");
    s.shows("❯ Make it");
    s.send("And now?\r");
    s.shows("Still here.");
    s.shows("· idle");
    s.send("/exit\r");
    assert_eq!(s.end().0, 0);
    server.join().unwrap();
}

/// Waits until `ready`.
fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ready() {
        assert!(Instant::now() < deadline, "it never came: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Leaving stops what goes on, so it asks first. So does the end of eft.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn leaving_while_a_turn_goes_on_asks_and_stops_it() {
    for killed in [false, true] {
        let h = home();
        let forever = "echo $$ > pid; while :; do sleep 0.05; done";
        let (port, _, server) = serve(vec![now(reply("", &[shell(&h.work, forever)]))]);
        let mut s = control_of(&h, port);
        s.shows("0 conversations");
        s.send("Make it\r");
        s.shows("enter confirm");
        s.send("y");
        s.shows("running");
        wait_for("the command", || {
            fs::read_to_string(h.work.join("pid")).is_ok_and(|pid| pid.ends_with('\n'))
        });
        s.send("\x1b[D");
        s.shows("1 conversation");
        if killed {
            s.signal(libc::SIGTERM);
        } else {
            s.send("/exit\r");
            s.shows("1 conversation still works");
            s.send("\x1b");
            s.shows("enter start");
            s.shows(" works");
            s.send("/exit\r");
            s.shows("y stop and leave");
            s.send("y");
        }
        let (code, _) = s.end();
        assert_eq!(code == 0, !killed);
        assert_eq!(s.mode(), s.before);
        // The chat stops by itself, once it sees that eft is gone: it gives
        // the conversation up, and the turn has an end.
        let log = event_log::JsonlStore::new(h.home.join(".eft/store"));
        let store = h.home.join(".eft/store/conversations");
        let id = fs::read_dir(store).unwrap().next().unwrap().unwrap();
        let id = id.file_name().into_string().unwrap();
        wait_for("the end of the chat", || {
            !log.held(&types::ConversationId(id.clone())).unwrap()
        });
        let last = h.log(&["show", &id]);
        assert!(last.contains("StoppedByYou"), "{last}");
        // And so did its command.
        let pid = fs::read_to_string(h.work.join("pid")).unwrap();
        // SAFETY: signal 0 only asks whether it is there.
        let there = unsafe { libc::kill(pid.trim().parse().unwrap(), 0) } == 0;
        assert!(!there);
        server.join().unwrap();
    }
}

/// A conversation gone on with is there as it was: what you sent, what was
/// said and done, but not what you were asked.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_resumed_conversation_shows_what_was_before() {
    let h = home();
    let calls = [shell(&h.work, "echo one"), shell(&h.work, "echo two")];
    let (port, _, server) = serve(vec![
        now(reply("I'll run **two**.", &calls)),
        now(reply("Both ran.\n\n- one\n- two", &[])),
        now(reply("Still here.", &[])),
    ]);
    source(&h, port, 60_000);
    let mut s = Session::spawn(
        boxed(&h, &["First line\nand second"]),
        Some((24, 80)),
        false,
    );
    s.shows("enter confirm");
    s.send("y");
    s.until("the second ask", |screen| {
        let shown = rows(screen).join("\n");
        shown.contains("echo two") && shown.contains("enter confirm")
    });
    s.send("n");
    s.shows("Both ran.");
    s.shows("· idle");
    s.send("/exit\r");
    assert_eq!(s.end().0, 0);
    let list = Command::new(env!("CARGO_BIN_EXE_eft"))
        .arg("list")
        .env("HOME", &h.home)
        .output()
        .unwrap();
    let list = String::from_utf8(list.stdout).unwrap();
    let id = list.split_whitespace().next().unwrap().to_string();

    let mut s = Session::spawn(boxed(&h, &["--resume", &id]), Some((30, 80)), false);
    s.shows("· idle");
    let shown = rows_until(&s, "Both ran.");
    let row = |text: &str| {
        let k = shown.iter().position(|r| r.contains(text));
        k.unwrap_or_else(|| panic!("no {text:?} in {shown:#?}"))
    };
    let order = [
        "❯ First line",
        "and second",
        "I'll run two.",
        "2 tool calls",
        "Both ran.",
        "• one",
        "Worked for",
    ];
    let order = order.map(row);
    assert!(order.is_sorted(), "{order:?} {shown:#?}");
    let all = shown.join("\n");
    assert!(!all.contains("enter confirm"), "{all}");
    // The tool calls open on what they gave, and how they ended.
    s.send(&format!(
        "\x1b[<0;5;{0}M\x1b[<0;5;{0}m",
        row("2 tool calls") + 1
    ));
    s.shows("exit code 0");
    s.shows("refused");
    // And it goes on.
    s.send("Are you there?\r");
    s.shows("Still here.");
    s.shows("· idle");
    s.send("/exit\r");
    assert_eq!(s.end().0, 0);
    let asked = server.join().unwrap();
    assert!(asked[2].contains("Both ran.") && asked[2].contains("Are you there?"));
}

/// Yes for files here is for files here: the next one is written without a
/// question, a command still asks, and a click answers.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_yes_for_files_lets_the_next_file_through_but_no_command() {
    let h = home();
    let (a, b) = (h.work.join("a.txt"), h.work.join("b.txt"));
    let (port, _, server) = serve(vec![
        now(reply("", &[write(&a, "one\n"), write(&b, "two\n")])),
        now(reply("", &[shell(&h.work, "touch c.txt")])),
        now(reply("All there.", &[])),
    ]);
    source(&h, port, 60_000);
    let mut s = Session::spawn(boxed(&h, &["Write three."]), Some((30, 90)), false);
    s.shows("Create a.txt?");
    s.shows("+ one");
    s.shows("Yes, and don't ask again for files in this workspace");
    s.shows(" s left ─╯");
    s.send("\x1b[B");
    s.shows("❯ Yes, and don't");
    s.send("\r");
    s.shows("Run this command?");
    assert_eq!(fs::read_to_string(&b).unwrap(), "two\n");
    assert!(!h.work.join("c.txt").exists());
    let shown = rows_until(&s, "enter confirm");
    // Down and up on Yes.
    let yes = shown.iter().position(|r| r.contains("❯ Yes")).unwrap() + 1;
    s.send(&format!("\x1b[<0;6;{yes}M\x1b[<0;6;{yes}m"));
    s.shows("All there.");
    s.shows("· idle · permissions: edits");
    assert!(h.work.join("c.txt").exists());
    s.send("\x04");
    assert_eq!(s.end().0, 0);
    server.join().unwrap();
}

/// A name given in the chat is in the status line at once, also during a
/// turn, and under the box of `eft`, where R changes it.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_conversation_is_renamed_in_its_chat_and_in_eft_alone() {
    let h = home();
    let (first, release) = held(reply("Done.", &[]));
    let (port, arrivals, server) = serve(vec![first]);
    let mut s = control_of(&h, port);
    s.shows("0 conversations");
    s.send("Write a parser\r");
    arrivals.recv_timeout(WAIT).unwrap();
    s.send("/rename  Date   parser\r");
    s.shows(" renamed to Date parser");
    s.shows("/work · Date parser · ");
    drop(release);
    s.shows("Done.");
    s.shows("· Date parser · idle");
    // Without a name, the box waits for one.
    s.send("/rename\r");
    s.shows("❯ /rename ");
    s.send("Date parser 2\r");
    s.shows("· Date parser 2 · idle");
    s.send("\x1b[D");
    s.shows("enter start");
    s.until("the name in the list", |x| {
        rows(x).iter().any(|r| r.contains("  Date parser 2 "))
    });
    s.send("\x1b[B");
    s.shows("R rename");
    s.send("R");
    s.shows("enter save");
    s.send("Photos\r");
    s.until("the new name in the list", |x| {
        let shown = rows(x).join("\n");
        shown.contains("▌ Photos ") && !shown.contains("Date parser")
    });
    // The chat has it too.
    s.send("\r");
    s.shows("· Photos · idle");
    s.send("/exit\r");
    assert_eq!(s.end().0, 0);
    server.join().unwrap();
}

/// The rows of the screen once it shows `text`.
fn rows_until(s: &Session, text: &str) -> Vec<String> {
    s.until(text, |screen| rows(screen).join("\n").contains(text))
}

/// What a chat in another terminal does is seen under the box without a
/// key: that it asks, and that it does no more.
#[test]
#[ignore = "needs the components from plugins/build.sh"]
fn a_conversation_that_asks_in_another_terminal_needs_you() {
    let h = home();
    let call = shell(&h.work, "echo one");
    let (port, _, server) = serve(vec![now(reply("", &[call])), now(reply("It ran.", &[]))]);
    let mut screen = control_of(&h, port);
    screen.shows("Needs you");
    let mut chat = Session::spawn(boxed(&h, &["Say one"]), Some((20, 80)), false);
    chat.shows("enter confirm");
    screen.until("that it asks", |s| {
        let row = |r: &String| r.contains("Say one") && r.contains("asks");
        rows(s).iter().any(row)
    });
    // It can be read there, but not gone on with.
    screen.send("\x1b[B\r");
    screen.shows("It runs in another terminal");
    screen.send("\x1b");
    screen.shows("esc home");
    screen.send("\x1b");
    screen.shows("enter start");
    chat.send("y");
    chat.shows("It ran.");
    chat.shows("· idle");
    screen.until("that it is a recent one", |s| {
        let row = |r: &String| r.contains("Say one") && !r.contains("asks");
        rows(s).iter().any(row)
    });
    chat.send("/exit\r");
    assert_eq!(chat.end().0, 0);
    screen.send("/exit\r");
    assert_eq!(screen.end().0, 0);
    server.join().unwrap();
}
