//! Effects behind grants: fs, exec, fetch, model; the sandbox backend trait.
//!
//! The gateway is the only way to touch the world (I3). Before every effect
//! it checks two things: the grant is live, so the turn that minted it is
//! running its call ([`Turn::live`]), and the grant's claims cover the key
//! the effect touches. That is where a wrong declaration gets caught.
//!
//! | Effect | Key | Claim |
//! |---|---|---|
//! | `read_file(path)` | `file:<path>` | read |
//! | `write_file(path)` | `file:<path>` | write |
//! | `list_dir(path)`, `search_text(path)` | `dir:<path>/` | read |
//! | `exec` | `workspace:*` | write |
//! | `exec` with a secret | `secret:<name>`, for each one | read |
//! | `fetch`, `model` | `host:<the URL's host>` | read |
//!
//! The file effects take no path through a symlink: the path must be
//! canonical. A listing and a search also open their directory, and from
//! its descriptor everything below it, without following a link, even one
//! put there while they run. A gap stays between the check of a path and
//! its open: a directory on the path that is replaced by a link in between
//! is followed, and so is a link put in place of a file before `read_file`
//! opens it. For a listing or a search, only a directory above theirs is
//! on that path. A command is not bound by any of this: what it reaches is
//! up to the sandbox backend. Two reads have no grant, for no call makes them:
//! [`Gateway::workspace_file`] and [`Gateway::matching_files`], with which
//! the kernel reads what a context plugin names. They have limits of their
//! own, and follow a link that stays in the workspace, or in your home
//! folder for a skill there. [`confine`] holds a program to a few
//! directories by the system's sandbox; no backend uses it yet.
//!
//! A claim to a directory reads what is below it, but no name
//! that often holds secrets, such as `.env`: a listing and a search leave
//! it out, and `read_file` refuses it. Only a claim that names it reads it:
//! the file itself, or a directory at or below it. What these effects
//! return goes to the model's provider, so a policy can allow a directory
//! read without asking and still ask about each such file.
//!
//! Secrets are passed by name and resolved inside the effect, and a command
//! gets only the secrets its call claims. Their values are also masked in
//! what the effect returns, against an accidental echo. A command runs
//! until it exits, its call stops or it times out, and then nothing it
//! started is left running. What a command prints, and the body of an HTTP
//! response, is cut at [`OUTPUT_LIMIT`] bytes. A [`Tap`] sees what a
//! command prints while it runs, unless the command gets a secret, and
//! what a model writes while it writes it, with the provider's key masked.

// One list for the gateway and the policy, which is another workspace.
#[path = "../../../plugins/policy-base/src/secret_names.rs"]
mod secret_names;

pub mod confine;
#[cfg(unix)]
mod container;
#[cfg(unix)]
mod fixture;
#[cfg(unix)]
mod ignore;
#[cfg(unix)]
mod provider;
#[cfg(unix)]
mod walk;

#[cfg(unix)]
pub use container::{Container, Engine};
#[cfg(unix)]
pub use fixture::Fixture;
#[cfg(unix)]
pub use provider::{File, Provider, Workspace, WorkspaceSpec};
#[cfg(unix)]
pub use walk::{files_in, left_in};

use std::fmt;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{self, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::pin::pin;
use std::process::{self, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use kernel::{Budget, Grant, Turn};
use reqwest::Client;
use reqwest::redirect::Policy;
use sha2::{Digest, Sha256};
use tokio::runtime::{self, Runtime};
use types::{CallId, Claims};

use crate::secret_names::may_hold_secret;

/// Whether a file or directory with this name often holds secrets.
pub fn often_secret(name: &str) -> bool {
    may_hold_secret(name)
}

/// Why the gateway refused or failed an effect, as `gateway-error` in the WIT.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewayError {
    /// The grant is not live, or its claims don't cover this key.
    NotGranted(String),
    /// The file changed since it was read. Its version now, 0 if it is gone.
    StaleVersion(u64),
    /// The sandbox backend refused the command.
    SandboxRefused(String),
    /// The connection of an HTTP request failed before a response came. A
    /// plugin gets it as `failed`.
    NoResponse(String),
    /// It failed in the middle of the response, whose status was no error. A
    /// plugin gets it as `failed`.
    BrokeOff(String),
    Failed(String),
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GatewayError::NotGranted(what) => write!(f, "not granted: {what}"),
            GatewayError::StaleVersion(v) => write!(f, "stale version: the file is now at {v}"),
            GatewayError::SandboxRefused(why) => write!(f, "refused by the sandbox: {why}"),
            GatewayError::NoResponse(why)
            | GatewayError::BrokeOff(why)
            | GatewayError::Failed(why) => {
                write!(f, "failed: {why}")
            }
        }
    }
}

impl std::error::Error for GatewayError {}

pub type Result<T> = std::result::Result<T, GatewayError>;

fn failed(e: impl fmt::Display) -> GatewayError {
    GatewayError::Failed(e.to_string())
}

/// Whether a grant may act now.
pub trait Live: Send + Sync {
    fn live(&self, g: &Grant) -> bool;
}

impl Live for Turn {
    fn live(&self, g: &Grant) -> bool {
        Turn::live(self, g)
    }
}

/// A turn the loop shares with running calls. A poisoned lock is not live.
impl Live for Mutex<Turn> {
    fn live(&self, g: &Grant) -> bool {
        self.lock().is_ok_and(|t| t.live(g))
    }
}

/// A secret's value. `Debug` never shows it.
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Secret {
        Secret(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether it is in `data`, as it is or as a JSON text has it, which can
    /// be in another one. One that is shorter than [`Secret::SHORTEST`] is
    /// never found: it could be a word.
    pub fn is_in(&self, data: &[u8]) -> bool {
        let mut form = self.0.clone();
        if form.len() < Secret::SHORTEST {
            return false;
        }
        for _ in 0..3 {
            let bytes = form.as_bytes();
            let same = |part: &[u8]| part[0] == bytes[0] && part == bytes;
            if data.windows(bytes.len()).any(same) {
                return true;
            }
            let quoted = serde_json::Value::from(&*form).to_string();
            let inner = &quoted[1..quoted.len() - 1];
            if inner == form {
                break;
            }
            form = inner.into();
        }
        false
    }

    /// In bytes, see [`Secret::is_in`].
    pub const SHORTEST: usize = 8;
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// Where the gateway finds secrets, by name.
pub trait Secrets: Send + Sync {
    fn resolve(&self, name: &str) -> Option<Secret>;

    /// Whether any of them is in `data`. It gives no name and no value.
    fn any_in(&self, data: &[u8]) -> bool;

    /// The name of the first that is, which is for the owner alone. A source
    /// need not say.
    fn name_in(&self, _data: &[u8]) -> Option<String> {
        None
    }
}

/// One source shared by several gateways.
impl<S: Secrets + ?Sized> Secrets for std::sync::Arc<S> {
    fn resolve(&self, name: &str) -> Option<Secret> {
        (**self).resolve(name)
    }

    fn any_in(&self, data: &[u8]) -> bool {
        (**self).any_in(data)
    }

    fn name_in(&self, data: &[u8]) -> Option<String> {
        (**self).name_in(data)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub argv: Vec<String>,
    /// An absolute path.
    pub cwd: String,
    pub stdin: Vec<u8>,
    /// Environment variables to set, each to the secret of the given name.
    pub secrets: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecReport {
    /// -1 if a signal ended the command.
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// What an entry of a directory is. A symlink is named, never followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: EntryKind,
}

/// What a listing found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    /// The first entries by name, at most the limit asked for.
    pub entries: Vec<DirEntry>,
    /// How many entries come after them.
    pub more: u32,
    /// How many entries are left out because their names often hold secrets.
    pub hidden: u32,
}

/// A line that contains the text searched for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    /// The file, relative to the directory searched.
    pub path: String,
    /// The line's number, from 1.
    pub line: u64,
    /// The line without its end, as lossy UTF-8, cut at [`LINE_LIMIT`].
    pub text: String,
}

/// What a search found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Matches {
    /// File by file, each directory's entries taken by name: at most the
    /// limit asked for.
    pub matches: Vec<Match>,
    /// The search stopped at the limit: there are more matches.
    pub cut: bool,
    /// How many files and directories were not searched because their
    /// names often hold secrets.
    pub hidden: u32,
}

/// Asked while a command runs: why to kill it now, if it should be.
pub type Stop<'a> = &'a dyn Fn() -> Option<String>;

/// Where a piece of a call's output comes from: a command's stdout or
/// stderr, or a model's text or reasoning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pipe {
    Stdout,
    Stderr,
    Text,
    Reasoning,
}

/// Given each piece of a command's output as it is read.
pub type Out<'a> = &'a dyn Fn(Pipe, &[u8]);

/// Given each piece of a call's output as it is read, with the call. What
/// it sees of a command is not masked, so a command that gets a secret is
/// not tapped.
pub type Tap = Box<dyn Fn(&CallId, Pipe, &[u8]) + Send + Sync>;

/// What the model adapter makes of some events of a streamed reply.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Piece {
    /// The text they add, for the tap.
    pub text: String,
    /// The reasoning they add, for the tap.
    pub reasoning: String,
    /// What the adapter needs of them once the reply has ended, on one
    /// line. Empty for nothing.
    pub keep: String,
}

/// Given the events of a streamed model reply as they arrive: the `data`
/// of each, in order, with the provider's key masked.
pub type Reader<'a> = &'a dyn Fn(Vec<String>) -> std::result::Result<Piece, String>;

/// Runs the gateway's commands. A kernel-tier slot that only you fill
/// (docs/14). The commands of a fresh run go to the workspace that a
/// [`Provider`] opened for it.
pub trait SandboxBackend: Send + Sync {
    /// Runs `cmd` with `env` set, confined to `claims` as far as the
    /// backend can. Kills it, and everything it started, as soon as `stop`
    /// gives a reason. Keeps at most [`OUTPUT_LIMIT`] bytes of its stdout
    /// and of its stderr, each followed by [`CUT`] if there was more, and
    /// gives `out` each piece it keeps as it reads it.
    fn exec(
        &self,
        cmd: &Command,
        claims: &Claims,
        env: &[(String, Secret)],
        stop: Stop,
        out: Out,
    ) -> Result<ExecReport>;
}

/// How often a running command or an HTTP request is checked for a stop.
const POLL: Duration = Duration::from_millis(10);

/// How long to wait for the rest of a command's output once it exits.
/// Only a process that left its group can hold the pipes open longer.
const GRACE: Duration = Duration::from_secs(1);

/// How many bytes of a command's stdout, of its stderr, or of an HTTP
/// response body the gateway keeps. Enough for any model response or a
/// large page; past it, a runaway command or server would only fill memory.
pub const OUTPUT_LIMIT: usize = 8 << 20;

/// Follows a command's stdout or stderr that was cut at [`OUTPUT_LIMIT`].
pub const CUT: &str = "\n[eft cut the output here]\n";

/// A header added to an HTTP response whose body was cut at
/// [`OUTPUT_LIMIT`], set to the limit. Nothing is added to the body, which
/// may be JSON or binary.
pub const CUT_HEADER: &str = "eft-cut";

/// How many bytes of a matched line a search returns: its first ones.
pub const LINE_LIMIT: usize = 4 << 10;

/// How many entries a listing returns at most, and how many matches a
/// search does. A higher limit counts as this one, so a plugin can't make
/// the host hold more.
pub const ENTRY_LIMIT: u32 = 10_000;
pub const MATCH_LIMIT: u32 = 1_000;

/// How large a file may be that a fresh run reads or writes through the
/// gateway. A command can make one of any size.
pub const FILE_LIMIT: u64 = 64 << 20;

/// How many bytes the text of a search has at most. A search checks its
/// grant once for each megabyte it reads, and matching a megabyte takes
/// time in proportion to the text's length: with this limit a stop is
/// seen within a fraction of a second.
pub const TEXT_LIMIT: usize = 1 << 10;

/// The `none` backend, for development: it confines nothing. So the
/// gateway lets a command run only on a grant that writes `workspace:*`,
/// and that claim makes the policy ask you first (docs/14).
///
/// The command gets no environment but `PATH`, `HOME` and its secrets. It
/// runs in its own process group, which is killed when it exits or stops,
/// so nothing it started in the background outlives it. A process that
/// leaves the group, with `setsid`, escapes: the backend stops waiting for
/// its output [`GRACE`] after the command exits.
pub struct UnconfinedBackend;

impl SandboxBackend for UnconfinedBackend {
    fn exec(
        &self,
        cmd: &Command,
        _claims: &Claims,
        env: &[(String, Secret)],
        stop: Stop,
        out: Out,
    ) -> Result<ExecReport> {
        let (program, args) = cmd
            .argv
            .split_first()
            .ok_or_else(|| failed("empty command"))?;
        let mut c = process::Command::new(program);
        c.args(args).current_dir(&cmd.cwd).env_clear();
        for var in ["PATH", "HOME"] {
            if let Some(v) = std::env::var_os(var) {
                c.env(var, v);
            }
        }
        for (var, secret) in env {
            c.env(var, secret.expose());
        }
        run(c, program, &cmd.stdin, stop, out)
    }
}

/// Runs `c`, the command that is shown as `program`, on `input`, until it
/// exits or `stop` gives a reason. Then nothing of its process group is
/// left.
fn run(
    mut c: process::Command,
    program: &str,
    input: &[u8],
    stop: Stop,
    out: Out,
) -> Result<ExecReport> {
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    c.process_group(0);
    let mut child = c.spawn().map_err(|e| failed(format!("{program}: {e}")))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.to_vec();
    // A command may exit without reading its input, and a process that
    // left its group may keep the pipe open: never waited for.
    thread::spawn(move || stdin.write_all(&input));
    let stdout = drain(child.stdout.take().expect("stdout is piped"));
    let stderr = drain(child.stderr.take().expect("stderr is piped"));
    let (mut stdout_kept, mut stderr_kept) = (Vec::new(), Vec::new());
    let status = loop {
        pump(&stdout, &mut stdout_kept, Pipe::Stdout, out, None);
        pump(&stderr, &mut stderr_kept, Pipe::Stderr, out, None);
        if let Some(status) = child.try_wait().map_err(failed)? {
            break Ok(status);
        }
        if let Some(why) = stop() {
            break Err(why);
        }
        thread::sleep(POLL);
    };
    #[cfg(unix)]
    kill_group(&child);
    #[cfg(not(unix))]
    let _ = child.kill();
    let status = match status {
        Ok(status) => status,
        Err(why) => {
            let _ = child.wait();
            return Err(failed(format!("{program} was killed: {why}")));
        }
    };
    let deadline = Some(Instant::now() + GRACE);
    pump(&stdout, &mut stdout_kept, Pipe::Stdout, out, deadline);
    pump(&stderr, &mut stderr_kept, Pipe::Stderr, out, deadline);
    Ok(ExecReport {
        exit_code: status.code().unwrap_or(-1),
        stdout: stdout_kept,
        stderr: stderr_kept,
    })
}

/// Reads `r` on another thread, sending on what it reads up to
/// [`OUTPUT_LIMIT`] bytes, then [`CUT`] as soon as there is more. The rest
/// is read and dropped, so the command never blocks on a full pipe.
fn drain(mut r: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0; 8192];
        let mut left = OUTPUT_LIMIT;
        let mut cut = false;
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return,
            };
            if n <= left {
                left -= n;
                let _ = tx.send(buf[..n].to_vec());
            } else if !cut {
                cut = true;
                let _ = tx.send([&buf[..left], CUT.as_bytes()].concat());
                left = 0;
            }
        }
    });
    rx
}

/// Moves what `drain` sent into `kept`, giving each piece to `out`: what
/// it sent so far, or with a `deadline`, all it sends until it finishes or
/// the deadline passes.
fn pump(
    rx: &mpsc::Receiver<Vec<u8>>,
    kept: &mut Vec<u8>,
    pipe: Pipe,
    out: Out,
    deadline: Option<Instant>,
) {
    loop {
        let chunk = match deadline {
            None => rx.try_recv().ok(),
            Some(d) => rx
                .recv_timeout(d.saturating_duration_since(Instant::now()))
                .ok(),
        };
        let Some(chunk) = chunk else { return };
        out(pipe, &chunk);
        kept.extend(chunk);
    }
}

/// Kills the command and every process in its group.
#[cfg(unix)]
fn kill_group(child: &process::Child) {
    let group = libc::pid_t::try_from(child.id()).expect("a pid fits pid_t");
    // SAFETY: killpg takes no pointers. The group is the command's own:
    // `process_group(0)` made its pid the group id.
    unsafe {
        libc::killpg(group, libc::SIGKILL);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A header that carries a secret, such as a model provider's key: the
/// header `header`, set to `prefix` followed by the secret named `secret`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretHeader {
    pub secret: String,
    pub header: String,
    pub prefix: String,
}

/// How long a command may run, unless the gateway is given another limit.
const EXEC_TIMEOUT: Duration = Duration::from_secs(600);

/// How long an HTTP request may take, with its whole response, unless the
/// gateway is given another limit. Long, so a slow model completion is not
/// cut short.
const HTTP_TIMEOUT: Duration = Duration::from_secs(600);

/// The same for a tool's fetch: a server that doesn't answer must not hold
/// the turn for as long as a model may.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs the connections of every gateway on a thread of its own, so that a
/// connection is closed as soon as its request is given up. It is never
/// shut down: that could wait for the lookup of a host's name.
static NET: LazyLock<io::Result<Runtime>> = LazyLock::new(|| {
    runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
});

/// Whether a name on the path often holds secrets or is eft's own.
fn private(path: &Path) -> bool {
    path.iter()
        .any(|name| may_hold_secret(&name.to_string_lossy()) || name.eq_ignore_ascii_case(".eft"))
}

/// Where `path` below `root`, an absolute, canonical directory that `whose`
/// names, leads: a canonical path below it too. `None` if nothing is there.
fn real_below(root: &Path, whose: &str, path: &str) -> Result<Option<PathBuf>> {
    let no = |why: &str| {
        let why = format!("{path} {why} {whose}");
        Err(GatewayError::NotGranted(why))
    };
    let inside = |c: Component| matches!(c, Component::Normal(_));
    let named = Path::new(path);
    let no_root = !root.is_absolute() || root.parent().is_none();
    if no_root || path.is_empty() || !named.components().all(inside) {
        return no("is not a path inside");
    }
    match fs::canonicalize(root.join(named)) {
        Ok(real) if real.starts_with(root) => Ok(Some(real)),
        Ok(_) => no("leads outside"),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(failed(e)),
    }
}

/// The names in the directory `parts` below `root`, sorted: those that are
/// UTF-8 and don't start with a dot. None if there is no such directory.
fn names_in(root: &Path, whose: &str, parts: &[&str]) -> Result<Vec<String>> {
    let dir = match parts {
        [] => Some(root.into()),
        _ => real_below(root, whose, &parts.join("/"))?,
    };
    let Some(dir) = dir else {
        return Ok(vec![]);
    };
    if !dir.is_dir() {
        return Ok(vec![]);
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(failed)? {
        let name = entry.map_err(failed)?.file_name();
        names.extend(name.into_string().ok().filter(|n| !n.starts_with('.')));
    }
    names.sort();
    Ok(names)
}

/// Makes every effect, each one checked against its grant, except
/// [`Gateway::workspace_file`] and [`Gateway::matching_files`].
pub struct Gateway {
    sandbox: Arc<dyn SandboxBackend>,
    secrets: Arc<dyn Secrets>,
    tap: Option<Tap>,
    /// Follows no redirect and uses no proxy, so a request reaches only
    /// the host its URL names.
    http: Client,
    net: &'static Runtime,
    exec_timeout: Duration,
    http_timeout: Duration,
    bounds: Option<Bounds>,
    home: Option<PathBuf>,
}

/// The only file that a context plugin may read in your home folder.
const SKILL_FILE: &str = "SKILL.md";

/// The files that a pattern of a context plugin matches.
#[derive(Debug, Default)]
pub struct Matching {
    pub files: Vec<MatchingFile>,
    /// There are more than the limit.
    pub more: bool,
}

/// One of them.
#[derive(Debug)]
pub struct MatchingFile {
    /// Its path as the pattern has it, with the name that matched `*`.
    pub path: String,
    pub read: Result<FileStart>,
}

/// The start of a file.
#[derive(Debug, PartialEq, Eq)]
pub struct FileStart {
    /// Its absolute, canonical path.
    pub real: String,
    pub data: Vec<u8>,
    /// How many bytes come after `data`.
    pub left_out: u64,
}

/// What the effects of a fresh run may touch, whatever their grant says:
/// what the recipe allows without asking may be everything, and the files
/// and the secrets are yours.
#[derive(Clone)]
struct Bounds {
    /// The workspace, an absolute, canonical path.
    dir: String,
    hosts: Vec<String>,
}

impl Gateway {
    pub fn new(sandbox: Box<dyn SandboxBackend>, secrets: Box<dyn Secrets>) -> Result<Gateway> {
        let http = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .build()
            .map_err(failed)?;
        let net = NET.as_ref().map_err(failed)?;
        Ok(Gateway {
            sandbox: sandbox.into(),
            secrets: secrets.into(),
            tap: None,
            http,
            net,
            exec_timeout: EXEC_TIMEOUT,
            http_timeout: HTTP_TIMEOUT,
            bounds: None,
            home: None,
        })
    }

    /// The same gateway for a fresh run: it touches only files below `dir`,
    /// fetches only from `hosts`, and gives no command a secret. The model
    /// is still called where you set it, with its key.
    pub fn with_bounds(mut self, dir: &str, hosts: &[String]) -> Gateway {
        self.bounds = Some(Bounds {
            dir: dir.into(),
            hosts: hosts.to_vec(),
        });
        self
    }

    /// The same gateway, for a conversation of yours: a context plugin may
    /// also read the skills in `home`, your home folder.
    pub fn with_home(mut self, home: Option<&Path>) -> Gateway {
        self.home = home.and_then(|home| fs::canonicalize(home).ok());
        self
    }

    /// Whether the bounds, if any, let an effect touch the file or
    /// directory at `path`. Whoever asks checks that `path` is canonical,
    /// so that it is where it says. What is neither a file nor a directory,
    /// such as a pipe that a program of the run made, is refused: to open
    /// it may wait forever.
    fn in_bounds(&self, path: &str) -> Result<()> {
        let Some(Bounds { dir, .. }) = &self.bounds else {
            return Ok(());
        };
        let below = path.strip_prefix(dir.as_str());
        if !below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/')) {
            return Err(GatewayError::NotGranted(format!(
                "{path} is outside the workspace of the run"
            )));
        }
        match fs::symlink_metadata(path) {
            // eft would have it all in memory.
            Ok(m) if m.is_file() && m.len() > FILE_LIMIT => Err(GatewayError::NotGranted(format!(
                "{path} is larger than {FILE_LIMIT} bytes"
            ))),
            Ok(m) if !m.is_file() && !m.is_dir() => Err(GatewayError::NotGranted(format!(
                "{path} is neither a file nor a directory"
            ))),
            _ => Ok(()),
        }
    }

    /// The same gateway, killing a command after `timeout`.
    pub fn with_exec_timeout(mut self, timeout: Duration) -> Gateway {
        self.exec_timeout = timeout;
        self
    }

    /// The same gateway, giving `tap` what its commands print as they run.
    pub fn with_tap(mut self, tap: Tap) -> Gateway {
        self.tap = Some(tap);
        self
    }

    /// The same gateway for a sub-agent: with no tap, which knows the calls
    /// of one conversation only.
    pub fn quiet(&self) -> Gateway {
        Gateway {
            sandbox: self.sandbox.clone(),
            secrets: self.secrets.clone(),
            tap: None,
            http: self.http.clone(),
            net: self.net,
            exec_timeout: self.exec_timeout,
            http_timeout: self.http_timeout,
            bounds: self.bounds.clone(),
            home: self.home.clone(),
        }
    }

    /// The same gateway, failing an HTTP request that waits longer than
    /// `timeout` for its response, or then for any read of its body.
    pub fn with_http_timeout(mut self, timeout: Duration) -> Gateway {
        self.http_timeout = timeout;
        self
    }

    /// The file at `path` and its version.
    pub fn read_file(&self, live: &dyn Live, g: &Grant, path: &str) -> Result<(Vec<u8>, u64)> {
        alive(live, g)?;
        self.in_bounds(path)?;
        reads(g, &file_key(path)?, path)?;
        let data = fs::read(path).map_err(failed)?;
        let v = version(&data);
        Ok((data, v))
    }

    /// The first `limit` bytes of the file at `path` in `workspace`, an
    /// absolute, canonical directory, and how many come after them. `None`
    /// if nothing is there. For the kernel, which reads what a context
    /// plugin names: with no grant, it reads only a file inside the
    /// workspace, and none that often holds secrets or is eft's own
    /// (`.eft`). A symlink is followed if it leads to such a file. Nothing
    /// is inside a workspace that is `/` or not known.
    pub fn workspace_file(
        &self,
        workspace: &str,
        path: &str,
        limit: u64,
    ) -> Result<Option<(Vec<u8>, u64)>> {
        let start = self.file_below(Path::new(workspace), "the workspace", path, limit)?;
        Ok(start.map(|start| (start.data, start.left_out)))
    }

    /// The files that `pattern` matches, by name, each read as
    /// [`Gateway::workspace_file`] reads one: the first `most` of them. One
    /// part of the pattern may be `*`, which is any name that doesn't start
    /// with a dot. A pattern that starts with `~/` is one of files in your
    /// home folder. It matches nothing if this gateway was not given one,
    /// and it must end with `/SKILL.md`: a plugin may read your skills, and
    /// nothing else of yours. A link is followed if it leads to such a file.
    pub fn matching_files(
        &self,
        workspace: &str,
        pattern: &str,
        limit: u64,
        most: usize,
    ) -> Result<Matching> {
        let no = |why: &str| Err(GatewayError::NotGranted(format!("{pattern} {why}")));
        let (root, whose, before, below) = match pattern.strip_prefix("~/") {
            Some(below) => {
                if Path::new(below).file_name() != Some(SKILL_FILE.as_ref()) {
                    return no("is not a skill, the only file read in your home folder");
                }
                let Some(home) = &self.home else {
                    return Ok(Matching::default());
                };
                (home.as_path(), "your home folder", "~/", below)
            }
            None => (Path::new(workspace), "the workspace", "", pattern),
        };
        let parts: Vec<&str> = below.split('/').collect();
        let mut stars = (0..parts.len()).filter(|&i| parts[i] == "*");
        let paths = match (stars.next(), stars.next()) {
            (None, _) => vec![below.to_string()],
            (Some(star), None) => {
                let names = names_in(root, whose, &parts[..star])?;
                let path = |name: String| {
                    let mut parts = parts.clone();
                    parts[star] = &name;
                    parts.join("/")
                };
                names.into_iter().map(path).collect()
            }
            _ => return no("has more than one *"),
        };
        let mut found = Matching::default();
        for path in paths {
            let read = match self.file_below(root, whose, &path, limit) {
                Ok(None) => continue,
                Ok(Some(start)) if !before.is_empty() && !start.real.ends_with("/SKILL.md") => {
                    let why = format!("{before}{path} leads to a file that is not a skill");
                    Err(GatewayError::NotGranted(why))
                }
                Ok(Some(start)) => Ok(start),
                Err(e) => Err(e),
            };
            if found.files.len() == most {
                found.more = true;
                break;
            }
            let path = format!("{before}{path}");
            found.files.push(MatchingFile { path, read });
        }
        Ok(found)
    }

    /// The start of the file at `path` below `root`, which `whose` names.
    fn file_below(
        &self,
        root: &Path,
        whose: &str,
        path: &str,
        limit: u64,
    ) -> Result<Option<FileStart>> {
        let no = |why: &str| Err(GatewayError::NotGranted(format!("{path} {why}")));
        let named = Path::new(path);
        let Some(real) = real_below(root, whose, path)? else {
            return Ok(None);
        };
        let below = real.strip_prefix(root).unwrap_or(&real);
        if private(named) || private(below) {
            return no("has a name that often holds secrets, or is eft's own");
        }
        let Some(real_path) = real.to_str() else {
            return no("has a name that is not UTF-8");
        };
        self.in_bounds(real_path)?;
        // To open a pipe may wait forever.
        let meta = fs::metadata(&real).map_err(failed)?;
        if !meta.is_file() {
            return no("is not a file");
        }
        let mut data = Vec::new();
        let file = fs::File::open(&real).map_err(failed)?;
        file.take(limit).read_to_end(&mut data).map_err(failed)?;
        Ok(Some(FileStart {
            real: real_path.into(),
            left_out: meta.len().saturating_sub(data.len() as u64),
            data,
        }))
    }

    /// The entries of the directory at `path`, not of those below it: the
    /// first `limit` by name, and at most [`ENTRY_LIMIT`]. A name that
    /// often holds secrets is left out, and a symlink is named, not
    /// followed.
    pub fn list_dir(&self, live: &dyn Live, g: &Grant, path: &str, limit: u32) -> Result<Listing> {
        alive(live, g)?;
        self.in_bounds(path)?;
        reads_dir(g, path)?;
        #[cfg(unix)]
        return walk::list(path, limit.min(ENTRY_LIMIT) as usize);
        #[cfg(not(unix))]
        Err(failed("a listing needs a Unix system"))
    }

    /// The lines that contain `text`, exactly as written, in the files
    /// below the directory at `path`: the first `limit`, and at most
    /// [`MATCH_LIMIT`]. `text` is not empty, has no line end and is at most
    /// [`TEXT_LIMIT`] bytes long. The search follows no symlink, and skips
    /// binary files, names that often hold secrets, what a `.gitignore` at
    /// or below `path` names, and what lies more than 100 directories
    /// deep. A `.gitignore` above `path` is not read: the claim doesn't
    /// cover it. The search ends once the grant is no longer live, as when
    /// its call is stopped (V5).
    pub fn search_text(
        &self,
        live: &dyn Live,
        g: &Grant,
        path: &str,
        text: &str,
        limit: u32,
    ) -> Result<Matches> {
        alive(live, g)?;
        self.in_bounds(path)?;
        reads_dir(g, path)?;
        if text.is_empty() || text.contains('\n') || text.len() > TEXT_LIMIT {
            return Err(failed(format!(
                "the text to search for is empty, has a line end or is longer than {TEXT_LIMIT} bytes"
            )));
        }
        #[cfg(unix)]
        return walk::search(
            live,
            g,
            path,
            text.as_bytes(),
            limit.min(MATCH_LIMIT) as usize,
        );
        #[cfg(not(unix))]
        Err(failed("a search needs a Unix system"))
    }

    /// Writes `data` to `path` if the file is still at version `read`, or
    /// still missing if `read` is `None`. Returns the new version.
    ///
    /// A new file is created only if nothing is there. An existing one is
    /// replaced by renaming a new file over it, so a hard link to it is
    /// left alone, a symlink put there since the check is replaced, not
    /// followed, and no reader sees half a write.
    pub fn write_file(
        &self,
        live: &dyn Live,
        g: &Grant,
        path: &str,
        data: &[u8],
        read: Option<u64>,
    ) -> Result<u64> {
        alive(live, g)?;
        self.in_bounds(path)?;
        covers(g, &file_key(path)?, true)?;
        let now = match fs::read(path) {
            Ok(old) => Some(version(&old)),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(failed(e)),
        };
        if now != read {
            return Err(GatewayError::StaleVersion(now.unwrap_or(0)));
        }
        if now.is_none() {
            create_new(Path::new(path), data).map_err(|e| match e.kind() {
                // Created since the check.
                ErrorKind::AlreadyExists => {
                    GatewayError::StaleVersion(fs::read(path).map_or(0, |d| version(&d)))
                }
                _ => failed(e),
            })?;
        } else {
            replace(Path::new(path), data)?;
        }
        Ok(version(data))
    }

    /// Runs a command through the sandbox backend. It needs a claim to
    /// write `workspace:*`, since the `none` backend can't confine a
    /// command to narrower claims, and a claim to read `secret:<name>` for
    /// each secret it gets. The command is killed once the grant is no
    /// longer live, as when its call is stopped, or after the timeout.
    pub fn exec(&self, live: &dyn Live, g: &Grant, cmd: &Command) -> Result<ExecReport> {
        alive(live, g)?;
        covers(g, "workspace:*", true)?;
        for (_, name) in &cmd.secrets {
            covers(g, &format!("secret:{name}"), false)?;
        }
        if self.bounds.is_some() && !cmd.secrets.is_empty() {
            return Err(GatewayError::SandboxRefused(
                "a fresh run gets no secret".into(),
            ));
        }
        if !Path::new(&cmd.cwd).is_absolute() {
            return Err(failed(format!("cwd `{}` is not absolute", cmd.cwd)));
        }
        let env = cmd
            .secrets
            .iter()
            .map(|(var, name)| Ok((var.clone(), self.secret(name)?)))
            .collect::<Result<Vec<_>>>()?;
        let deadline = Instant::now() + self.exec_timeout;
        let stop = || {
            if !live.live(g) {
                Some("its call is no longer running".to_string())
            } else if Instant::now() >= deadline {
                Some(format!("timed out after {:?}", self.exec_timeout))
            } else {
                None
            }
        };
        // The tap sees output before it is masked: none if there is a secret.
        let out = |pipe: Pipe, bytes: &[u8]| {
            if let (Some(tap), true) = (&self.tap, env.is_empty()) {
                tap(g.call(), pipe, bytes);
            }
        };
        let mut report = self.sandbox.exec(cmd, g.claims(), &env, &stop, &out)?;
        let values: Vec<&str> = env.iter().map(|(_, s)| s.expose()).collect();
        // A secret the cut split leaves its start just before `CUT`.
        let masked = |out: &[u8]| match out.strip_suffix(CUT.as_bytes()) {
            Some(kept) => [mask(kept, &values, true), CUT.into()].concat(),
            None => mask(out, &values, false),
        };
        report.stdout = masked(&report.stdout);
        report.stderr = masked(&report.stderr);
        Ok(report)
    }

    /// Sends `req` to a host the grant claims. The request ends once the
    /// grant is no longer live, as when its call is stopped, and after
    /// [`FETCH_TIMEOUT`].
    pub fn fetch(&self, live: &dyn Live, g: &Grant, req: HttpRequest) -> Result<HttpResponse> {
        self.fetch_with_secrets(live, g, req, &[])
    }

    /// The same, with `secrets` in the headers. The grant must claim to
    /// read `secret:<name>` for each. They go only over `https`, or `http`
    /// to this machine, and their values are masked in the response. A
    /// fresh run gets none.
    pub fn fetch_with_secrets(
        &self,
        live: &dyn Live,
        g: &Grant,
        mut req: HttpRequest,
        secrets: &[SecretHeader],
    ) -> Result<HttpResponse> {
        alive(live, g)?;
        let key = host_key(&req.url)?;
        covers(g, &key, false)?;
        if let Some(Bounds { hosts, .. }) = &self.bounds
            && !hosts.iter().any(|host| key == format!("host:{host}"))
        {
            return Err(GatewayError::NotGranted(format!(
                "{key} is none that the run may reach"
            )));
        }
        for header in secrets {
            covers(g, &format!("secret:{}", header.secret), false)?;
        }
        if !secrets.is_empty() {
            if self.bounds.is_some() {
                return Err(GatewayError::NotGranted(
                    "a secret; a fresh run gets none".into(),
                ));
            }
            encrypted(&req.url)?;
        }
        let values = self.add_secrets(&mut req, secrets)?;
        let timeout = self.http_timeout.min(FETCH_TIMEOUT);
        let resp = self.send(live, g, req, timeout, None)?;
        Ok(mask_response(resp, &values))
    }

    /// Sends a model request the adapter encoded, to a host the grant
    /// claims, with the provider's key added if it has one. Only over
    /// `https`, or `http` to this machine, with a key or without, so
    /// neither the key nor the conversation crosses a network in the
    /// clear. Refused once the budget is spent (L4). The request ends once
    /// the grant is no longer live, as when its call is stopped.
    ///
    /// A reply that comes as an event stream (`text/event-stream`) is
    /// given to `read` as it arrives. The tap gets the text and the
    /// reasoning `read` returns, and the body returned is not the stream:
    /// it is what `read` kept, one line per piece. The key is masked in
    /// each event by itself, so not one that two events share.
    pub fn model(
        &self,
        live: &dyn Live,
        g: &Grant,
        left: &Budget,
        req: HttpRequest,
        key: Option<&SecretHeader>,
        read: Reader,
    ) -> Result<HttpResponse> {
        covers(g, &host_key(&req.url)?, false)?;
        self.side_model(live, g, left, req, key, read)
    }

    /// The same for a question that the tool of `g` asks the model in its
    /// call. Its claims don't name the model's host: the loop sends `req`
    /// where you set the model, and the tool has no say in it.
    pub fn side_model(
        &self,
        live: &dyn Live,
        g: &Grant,
        left: &Budget,
        mut req: HttpRequest,
        key: Option<&SecretHeader>,
        read: Reader,
    ) -> Result<HttpResponse> {
        alive(live, g)?;
        encrypted(&req.url)?;
        if left.is_spent() {
            return Err(failed("the budget is spent"));
        }
        let secrets = self.add_secrets(&mut req, key.map_or(&[], std::slice::from_ref))?;
        let values: Vec<&str> = secrets.iter().map(|s| s.expose()).collect();
        let events = |events: Vec<String>| {
            let masked = |e: &String| {
                String::from_utf8_lossy(&mask(e.as_bytes(), &values, false)).into_owned()
            };
            let piece = read(events.iter().map(masked).collect()).map_err(failed)?;
            if let Some(tap) = &self.tap {
                for (pipe, text) in [
                    (Pipe::Reasoning, &piece.reasoning),
                    (Pipe::Text, &piece.text),
                ] {
                    if !text.is_empty() {
                        tap(g.call(), pipe, text.as_bytes());
                    }
                }
            }
            Ok(piece.keep)
        };
        let resp = self.send(live, g, req, self.http_timeout, Some(&events))?;
        Ok(mask_response(resp, &secrets))
    }

    /// Adds each of `headers` to `req`, in place of any of the same name,
    /// and returns the values of their secrets.
    fn add_secrets(&self, req: &mut HttpRequest, headers: &[SecretHeader]) -> Result<Vec<Secret>> {
        let mut values = Vec::new();
        for SecretHeader {
            secret,
            header,
            prefix,
        } in headers
        {
            let secret = self.secret(secret)?;
            req.headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case(header));
            req.headers
                .push((header.clone(), format!("{prefix}{}", secret.expose())));
            values.push(secret);
        }
        Ok(values)
    }

    fn secret(&self, name: &str) -> Result<Secret> {
        self.secrets
            .resolve(name)
            .ok_or_else(|| failed(format!("no secret named `{name}`")))
    }

    /// Sends `req`, and gives it `timeout` for the whole response. A `Host`
    /// header is refused: the host is the URL's, the one the grant was
    /// checked against. A body over [`OUTPUT_LIMIT`]
    /// bytes is cut there, and [`CUT_HEADER`] added.
    ///
    /// With `events`, a body that is an event stream is read as it
    /// arrives: `events` gets the events each read completes, and what it
    /// returns, if not empty, is a line of the body in place of them. A
    /// response that is an error is no such stream, and what was read of
    /// its body is enough: the status says more.
    fn send(
        &self,
        live: &dyn Live,
        g: &Grant,
        req: HttpRequest,
        timeout: Duration,
        events: Option<&dyn Fn(Vec<String>) -> Result<String>>,
    ) -> Result<HttpResponse> {
        if req
            .headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("host"))
        {
            return Err(GatewayError::NotGranted(
                "a Host header; the host is the URL's".into(),
            ));
        }
        let method = reqwest::Method::from_bytes(req.method.as_bytes()).map_err(failed)?;
        let mut b = self.http.request(method, &req.url).body(req.body);
        for (name, value) in &req.headers {
            b = b.header(name, value);
        }
        let req = b.build().map_err(failed)?;
        self.net
            .block_on(self.exchange(live, g, self.http.execute(req), timeout, events))
    }

    /// Reads the response that `sent` gives, as [`send`](Self::send) says.
    async fn exchange(
        &self,
        live: &dyn Live,
        g: &Grant,
        sent: impl Future<Output = reqwest::Result<reqwest::Response>>,
        timeout: Duration,
        events: Option<&dyn Fn(Vec<String>) -> Result<String>>,
    ) -> Result<HttpResponse> {
        // For all of it: a server that keeps the connection open and says
        // nothing does not hold the call.
        let limit = (Instant::now(), timeout);
        let mut r = self
            .within(live, g, limit, sent)
            .await?
            .map_err(|e| GatewayError::NoResponse(e.to_string()))?;
        let status = r.status().as_u16();
        let mut headers: Vec<(String, String)> = r
            .headers()
            .iter()
            .map(|(n, v)| {
                (
                    n.to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let stream =
            |(n, v): &(String, String)| n == "content-type" && v.starts_with("text/event-stream");
        let answered = r.status().is_success();
        let events = events.filter(|_| answered && headers.iter().any(stream));
        let mut stream = EventStream::default();
        let mut body = Vec::new();
        while body.len() <= OUTPUT_LIMIT {
            let read = match self.within(live, g, limit, r.chunk()).await? {
                Err(_) if !answered => None,
                read => read.map_err(|e| GatewayError::BrokeOff(e.to_string()))?,
            };
            let ended = read.is_none();
            match events {
                None => body.extend_from_slice(&read.unwrap_or_default()),
                Some(events) => {
                    // The end of the stream ends its last event.
                    let done = stream.push(read.as_deref().unwrap_or(b"\n\n"));
                    if stream.unfinished() > OUTPUT_LIMIT {
                        return Err(failed(format!(
                            "an event of the stream is over {OUTPUT_LIMIT} bytes"
                        )));
                    }
                    if !done.is_empty() {
                        let keep = events(done).map_err(|e| match e {
                            // Cut in the middle of an event.
                            GatewayError::Failed(why) if ended => GatewayError::BrokeOff(why),
                            e => e,
                        })?;
                        if !keep.is_empty() {
                            body.extend_from_slice(keep.as_bytes());
                            body.push(b'\n');
                        }
                    }
                }
            }
            if ended {
                break;
            }
        }
        if body.len() > OUTPUT_LIMIT {
            body.truncate(OUTPUT_LIMIT);
            headers.push((CUT_HEADER.into(), OUTPUT_LIMIT.to_string()));
        }
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }

    /// Waits for `step` of a request, while the grant is live and at most
    /// until `timeout` after `began`. Giving up drops it, which ends the request.
    async fn within<T>(
        &self,
        live: &dyn Live,
        g: &Grant,
        (began, timeout): (Instant, Duration),
        step: impl Future<Output = T>,
    ) -> Result<T> {
        let mut step = pin!(step);
        loop {
            if !live.live(g) {
                return Err(failed("its call is no longer running"));
            }
            if began.elapsed() >= timeout {
                return Err(failed(format!("timed out after {timeout:?}")));
            }
            if let Ok(out) = tokio::time::timeout(POLL, step.as_mut()).await {
                return Ok(out);
            }
        }
    }
}

/// Splits an event stream into its events, as server-sent events are
/// written, but for lines that end in a lone carriage return.
#[derive(Default)]
struct EventStream {
    /// The line that has not ended.
    line: Vec<u8>,
    /// The data lines of the event that has not ended.
    data: Vec<String>,
}

impl EventStream {
    /// The `data` of each event that `bytes` end. An event without data,
    /// such as a comment that keeps the connection open, is left out.
    fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut done = Vec::new();
        for &b in bytes {
            if b != b'\n' {
                self.line.push(b);
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let line = String::from_utf8_lossy(&line);
            let line = line.strip_suffix('\r').unwrap_or(&line);
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.strip_prefix(' ').unwrap_or(data);
                self.data.push(data.into());
            } else if line.is_empty() && !self.data.is_empty() {
                done.push(std::mem::take(&mut self.data).join("\n"));
            }
        }
        done
    }

    /// The bytes of the event that has not ended.
    fn unfinished(&self) -> usize {
        self.line.len() + self.data.iter().map(String::len).sum::<usize>()
    }
}

fn alive(live: &dyn Live, g: &Grant) -> Result<()> {
    if live.live(g) {
        Ok(())
    } else {
        let call = &g.call().0;
        Err(GatewayError::NotGranted(format!(
            "the grant of call `{call}` is not live"
        )))
    }
}

fn covers(g: &Grant, key: &str, write: bool) -> Result<()> {
    let ok = if write {
        g.allows_write(key)
    } else {
        g.allows_read(key)
    };
    if ok {
        Ok(())
    } else {
        Err(GatewayError::NotGranted(key.into()))
    }
}

/// Whether the grant reads `key`, the key of the file or directory at
/// `path`. A claim to a directory does not read a name below it that often
/// holds secrets: only a claim that names it does, the file itself or a
/// directory at or below it. `workspace:*` reads everything, as before.
fn reads(g: &Grant, key: &str, path: &str) -> Result<()> {
    covers(g, key, false)?;
    let path = path.strip_suffix('/').unwrap_or(path);
    let claims = g.claims();
    let named = claims.reads.iter().chain(&claims.writes).any(|claim| {
        if let Some(dir) = claim.strip_prefix("dir:") {
            // The names of `path` below the directory, if it is there.
            let dir = dir.strip_suffix('/').unwrap_or(dir);
            let below = match path.strip_prefix(dir) {
                Some("") => Some(""),
                Some(rest) => rest.strip_prefix('/'),
                None => None,
            };
            below.is_some_and(|names| !names.split('/').any(may_hold_secret))
        } else {
            claim == "workspace:*" || claim.strip_prefix("file:") == Some(path)
        }
    });
    if named {
        Ok(())
    } else {
        Err(GatewayError::NotGranted(format!(
            "{key}: a claim to a directory does not read a name that often holds secrets"
        )))
    }
}

/// Checks that the grant reads `dir:<path>/`, and then that `path` is
/// absolute and canonical: no symlink, `.` or `..` in it, so the key names
/// the directory that is read. The claim comes first, on the path as it is
/// given: a path that no claim covers is refused the same way whether
/// something is there or not.
fn reads_dir(g: &Grant, path: &str) -> Result<()> {
    let key = match path.ends_with('/') {
        true => format!("dir:{path}"),
        false => format!("dir:{path}/"),
    };
    reads(g, &key, path)?;
    let p = Path::new(path);
    if !p.is_absolute() || fs::canonicalize(p).map_err(failed)? != p {
        return Err(GatewayError::NotGranted(format!(
            "dir:{path} is not an absolute, canonical path"
        )));
    }
    Ok(())
}

/// `file:<path>`, if `path` is absolute and canonical: no symlink, `.` or
/// `..` in it. Then the key names the file that is touched.
fn file_key(path: &str) -> Result<String> {
    let p = Path::new(path);
    let not =
        || GatewayError::NotGranted(format!("file:{path} is not an absolute, canonical path"));
    if !p.is_absolute() {
        return Err(not());
    }
    let real = match fs::canonicalize(p) {
        Ok(real) => real,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // Nothing there, not even a dangling symlink: a new file in a
            // canonical directory.
            if fs::symlink_metadata(p).is_ok() {
                return Err(not());
            }
            let (dir, name) = (p.parent().ok_or_else(not)?, p.file_name().ok_or_else(not)?);
            fs::canonicalize(dir).map_err(failed)?.join(name)
        }
        Err(e) => return Err(failed(e)),
    };
    if real != p {
        return Err(not());
    }
    Ok(format!("file:{path}"))
}

/// `host:<name>` for an `http` or `https` URL.
pub fn host_key(url: &str) -> Result<String> {
    let u = reqwest::Url::parse(url).map_err(|e| failed(format!("{url}: {e}")))?;
    match (u.scheme(), u.host_str()) {
        ("http" | "https", Some(host)) => Ok(format!("host:{host}")),
        _ => Err(GatewayError::NotGranted(format!(
            "{url} is not an http(s) URL"
        ))),
    }
}

/// Refuses `url` unless [`encrypted_or_local`].
fn encrypted(url: &str) -> Result<()> {
    if encrypted_or_local(url) {
        return Ok(());
    }
    Err(GatewayError::NotGranted(format!(
        "{url} is neither https nor this machine"
    )))
}

/// Whether `url` is `https`, or `http` to a loopback address.
pub fn encrypted_or_local(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    match (u.scheme(), u.host_str()) {
        ("https", _) => true,
        ("http", Some(h)) => {
            let ip = h.trim_start_matches('[').trim_end_matches(']');
            h.eq_ignore_ascii_case("localhost")
                || ip
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        _ => false,
    }
}

/// Creates `path` with `data`, failing if anything is there, even a
/// dangling symlink.
fn create_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(data)
}

/// Replaces the file at `path` with one holding `data`, with the same
/// permissions, by renaming a new file in the same directory over it.
fn replace(path: &Path, data: &[u8]) -> Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().ok_or_else(|| failed("no file name"))?;
    let tmp = path.with_file_name(format!(
        ".{}.eft-{}-{}",
        name.to_string_lossy(),
        process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let perms = fs::symlink_metadata(path).map_err(failed)?.permissions();
    let written = create_new(&tmp, data)
        .and_then(|()| fs::set_permissions(&tmp, perms))
        .and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.map_err(failed)
}

/// A file's version: the first 8 bytes of the SHA-256 of its contents.
fn version(data: &[u8]) -> u64 {
    let hash = Sha256::digest(data);
    u64::from_be_bytes(hash[..8].try_into().expect("8 bytes"))
}

/// `resp` with the value of each of `secrets` masked.
fn mask_response(mut resp: HttpResponse, secrets: &[Secret]) -> HttpResponse {
    if secrets.is_empty() {
        return resp;
    }
    let values: Vec<&str> = secrets.iter().map(|s| s.expose()).collect();
    let cut = resp.headers.iter().any(|(n, _)| n == CUT_HEADER);
    resp.body = mask(&resp.body, &values, cut);
    for (_, v) in &mut resp.headers {
        *v = String::from_utf8_lossy(&mask(v.as_bytes(), &values, false)).into_owned();
    }
    resp
}

/// `bytes` with each secret value replaced by `***`, in one pass. Where
/// values overlap, every byte of each is masked. If `bytes` was `cut`, the
/// start of a value at its end is masked too.
fn mask(bytes: &[u8], values: &[&str], cut: bool) -> Vec<u8> {
    let mut values: Vec<&[u8]> = values
        .iter()
        .map(|v| v.as_bytes())
        .filter(|v| !v.is_empty())
        .collect();
    values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    let mut out = Vec::with_capacity(bytes.len());
    // Bytes before this one are masked.
    let mut masked = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let rest = &bytes[i..];
        if let Some(v) = values
            .iter()
            .find(|v| rest.starts_with(v) || (cut && v.starts_with(rest)))
        {
            if i >= masked {
                out.extend_from_slice(b"***");
            }
            masked = masked.max(i + v.len());
        }
        if i >= masked {
            out.push(b);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{EventStream, mask};

    #[test]
    fn an_event_stream_gives_each_events_data_however_it_is_cut() {
        let stream = ": a comment\n\nevent: named\ndata: one\n\ndata:two\r\ndata:  2\r\n\r\n\
                      id: 7\n\ndata: {\"a\": \"\u{e9}\"}\n\ndata: last";
        let events = ["one", "two\n 2", "{\"a\": \"\u{e9}\"}", "last"];
        for size in 1..=stream.len() {
            let mut s = EventStream::default();
            let mut got = Vec::new();
            for bytes in stream.as_bytes().chunks(size) {
                got.extend(s.push(bytes));
            }
            // The stream's end ends the event that no empty line ended.
            assert_eq!(got, events[..3], "in pieces of {size}");
            got.extend(s.push(b"\n\n"));
            assert_eq!(got, events, "in pieces of {size}");
        }
    }

    #[test]
    fn mask_replaces_every_occurrence() {
        assert_eq!(mask(b"a s3 b s3s3", &["s3"], false), b"a *** b ******");
        assert_eq!(mask(b"abc", &["", "x"], false), b"abc");
        assert_eq!(mask(b"abcdef", &["abc", "abcdef"], false), b"***");
        // Overlapping values leave nothing of either.
        assert_eq!(mask(b"abcdefg", &["abc", "bcdef"], false), b"***g");
    }

    #[test]
    fn mask_hides_the_start_of_a_value_a_cut_split() {
        assert_eq!(mask(b"x s3cr", &["s3cr3t"], true), b"x ***");
        assert_eq!(mask(b"x s3cr", &["s3cr3t"], false), b"x s3cr");
        assert_eq!(mask(b"x", &["s3cr3t"], true), b"x");
    }
}
