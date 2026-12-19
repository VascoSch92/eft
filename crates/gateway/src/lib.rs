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
//! No effect follows a symlink, so a listing or a search can't leave its
//! directory. A claim to a directory reads what is below it, but no name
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

mod ignore;

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{self, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use kernel::{Budget, Grant, Turn};
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use sha2::{Digest, Sha256};
use types::{CallId, Claims};

use crate::ignore::Ignore;
use crate::secret_names::may_hold_secret;

/// Why the gateway refused or failed an effect, as `gateway-error` in the WIT.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GatewayError {
    /// The grant is not live, or its claims don't cover this key.
    NotGranted(String),
    /// The file changed since it was read. Its version now, 0 if it is gone.
    StaleVersion(u64),
    /// The sandbox backend refused the command.
    SandboxRefused(String),
    Failed(String),
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GatewayError::NotGranted(what) => write!(f, "not granted: {what}"),
            GatewayError::StaleVersion(v) => write!(f, "stale version: the file is now at {v}"),
            GatewayError::SandboxRefused(why) => write!(f, "refused by the sandbox: {why}"),
            GatewayError::Failed(why) => write!(f, "failed: {why}"),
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
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// Where the gateway finds secrets, by name.
pub trait Secrets: Send + Sync {
    fn resolve(&self, name: &str) -> Option<Secret>;
}

/// One source shared by several gateways.
impl<S: Secrets + ?Sized> Secrets for std::sync::Arc<S> {
    fn resolve(&self, name: &str) -> Option<Secret> {
        (**self).resolve(name)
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
/// (docs/14).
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

/// How often a running command is checked for a stop.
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

/// How many bytes of a matched line a search returns.
pub const LINE_LIMIT: usize = 4 << 10;

/// How many bytes of one line a search holds at a time. A longer line is
/// searched in pieces of this size, so a match across two pieces is missed.
const LINE_PIECE: u64 = 1 << 20;

/// How many bytes of a `.gitignore` a search reads.
const IGNORE_LIMIT: u64 = 1 << 20;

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
        c.args(args)
            .current_dir(&cmd.cwd)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for var in ["PATH", "HOME"] {
            if let Some(v) = std::env::var_os(var) {
                c.env(var, v);
            }
        }
        for (var, secret) in env {
            c.env(var, secret.expose());
        }
        #[cfg(unix)]
        c.process_group(0);
        let mut child = c.spawn().map_err(|e| failed(format!("{program}: {e}")))?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let input = cmd.stdin.clone();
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

/// Where a model provider takes its key: the header `header`, set to
/// `prefix` followed by the secret named `secret`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelKey {
    pub secret: String,
    pub header: String,
    pub prefix: String,
}

/// How long a command may run, unless the gateway is given another limit.
const EXEC_TIMEOUT: Duration = Duration::from_secs(600);

/// How long an HTTP request may wait for its response, and then for each
/// read of its body, unless the gateway is given another limit. Long, so
/// a slow model completion is not cut short.
const HTTP_TIMEOUT: Duration = Duration::from_secs(600);

/// Makes every effect, each one checked against its grant.
pub struct Gateway {
    sandbox: Box<dyn SandboxBackend>,
    secrets: Box<dyn Secrets>,
    tap: Option<Tap>,
    /// Follows no redirect and uses no proxy, so a request reaches only
    /// the host its URL names.
    http: Client,
    exec_timeout: Duration,
    http_timeout: Duration,
}

impl Gateway {
    pub fn new(sandbox: Box<dyn SandboxBackend>, secrets: Box<dyn Secrets>) -> Result<Gateway> {
        let http = Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .build()
            .map_err(failed)?;
        Ok(Gateway {
            sandbox,
            secrets,
            tap: None,
            http,
            exec_timeout: EXEC_TIMEOUT,
            http_timeout: HTTP_TIMEOUT,
        })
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

    /// The same gateway, failing an HTTP request that waits longer than
    /// `timeout` for its response, or then for any read of its body.
    pub fn with_http_timeout(mut self, timeout: Duration) -> Gateway {
        self.http_timeout = timeout;
        self
    }

    /// The file at `path` and its version.
    pub fn read_file(&self, live: &dyn Live, g: &Grant, path: &str) -> Result<(Vec<u8>, u64)> {
        alive(live, g)?;
        reads(g, &file_key(path)?, path)?;
        let data = fs::read(path).map_err(failed)?;
        let v = version(&data);
        Ok((data, v))
    }

    /// The entries of the directory at `path`, not of those below it: the
    /// first `limit` by name. A name that often holds secrets is left out,
    /// and a symlink is named, not followed.
    pub fn list_dir(&self, live: &dyn Live, g: &Grant, path: &str, limit: u32) -> Result<Listing> {
        alive(live, g)?;
        reads(g, &dir_key(path)?, path)?;
        let mut found = Listing::default();
        for (name, kind) in entries(Path::new(path)).map_err(failed)? {
            let name = name.to_string_lossy().into_owned();
            if may_hold_secret(&name) {
                found.hidden += 1;
            } else if found.entries.len() < limit as usize {
                found.entries.push(DirEntry { name, kind });
            } else {
                found.more += 1;
            }
        }
        Ok(found)
    }

    /// The lines that contain `text`, exactly as written, in the files
    /// below the directory at `path`: the first `limit`. It follows no
    /// symlink, and skips binary files, names that often hold secrets, and
    /// what a `.gitignore` at or below `path` names. One above `path` is
    /// not read: the claim doesn't cover it. The search ends once the
    /// grant is no longer live, as when its call is stopped (V5).
    pub fn search_text(
        &self,
        live: &dyn Live,
        g: &Grant,
        path: &str,
        text: &str,
        limit: u32,
    ) -> Result<Matches> {
        alive(live, g)?;
        reads(g, &dir_key(path)?, path)?;
        if text.is_empty() || text.contains('\n') {
            return Err(failed("the text to search for is empty or has a line end"));
        }
        let mut search = Search {
            live,
            g,
            text: text.as_bytes(),
            limit: limit as usize,
            ignores: Vec::new(),
            found: Matches::default(),
        };
        let top = entries(Path::new(path)).map_err(failed)?;
        search.dir(Path::new(path), "", top)?;
        Ok(search.found)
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

    /// Sends `req` to a host the grant claims.
    pub fn fetch(&self, live: &dyn Live, g: &Grant, req: HttpRequest) -> Result<HttpResponse> {
        alive(live, g)?;
        covers(g, &host_key(&req.url)?, false)?;
        self.send(req, None)
    }

    /// Sends a model request the adapter encoded, to a host the grant
    /// claims, with the provider's key added if it has one. Only over
    /// `https`, or `http` to this machine, with a key or without, so
    /// neither the key nor the conversation crosses a network in the
    /// clear. Refused once the budget is spent (L4).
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
        mut req: HttpRequest,
        key: Option<&ModelKey>,
        read: Reader,
    ) -> Result<HttpResponse> {
        alive(live, g)?;
        covers(g, &host_key(&req.url)?, false)?;
        if !encrypted_or_local(&req.url) {
            return Err(GatewayError::NotGranted(format!(
                "{} is neither https nor this machine",
                req.url
            )));
        }
        if left.is_spent() {
            return Err(failed("the budget is spent"));
        }
        let secret = key.map(|k| self.secret(&k.secret)).transpose()?;
        if let (Some(key), Some(secret)) = (key, &secret) {
            req.headers
                .retain(|(name, _)| !name.eq_ignore_ascii_case(&key.header));
            let value = format!("{}{}", key.prefix, secret.expose());
            req.headers.push((key.header.clone(), value));
        }
        let values: Vec<&str> = secret.iter().map(|s| s.expose()).collect();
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
        let mut resp = self.send(req, Some(&events))?;
        if values.is_empty() {
            return Ok(resp);
        }
        let cut = resp.headers.iter().any(|(n, _)| n == CUT_HEADER);
        resp.body = mask(&resp.body, &values, cut);
        for (_, v) in &mut resp.headers {
            *v = String::from_utf8_lossy(&mask(v.as_bytes(), &values, false)).into_owned();
        }
        Ok(resp)
    }

    fn secret(&self, name: &str) -> Result<Secret> {
        self.secrets
            .resolve(name)
            .ok_or_else(|| failed(format!("no secret named `{name}`")))
    }

    /// Sends `req`. A `Host` header is refused: the host is the URL's, the
    /// one the grant was checked against. A body over [`OUTPUT_LIMIT`]
    /// bytes is cut there, and [`CUT_HEADER`] added.
    ///
    /// With `events`, a body that is an event stream is read as it
    /// arrives: `events` gets the events each read completes, and what it
    /// returns, if not empty, is a line of the body in place of them.
    fn send(
        &self,
        req: HttpRequest,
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
        let mut b = self
            .http
            .request(method, &req.url)
            .timeout(self.http_timeout)
            .body(req.body);
        for (name, value) in &req.headers {
            b = b.header(name, value);
        }
        let mut r = b.send().map_err(failed)?;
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
        let mut body = Vec::new();
        match events.filter(|_| headers.iter().any(stream)) {
            None => {
                r.take(OUTPUT_LIMIT as u64 + 1)
                    .read_to_end(&mut body)
                    .map_err(failed)?;
            }
            Some(events) => {
                let mut stream = EventStream::default();
                let mut buf = vec![0; 16 << 10];
                while body.len() <= OUTPUT_LIMIT {
                    let n = match r.read(&mut buf) {
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        n => n.map_err(failed)?,
                    };
                    // The end of the stream ends its last event.
                    let done = stream.push(if n == 0 { b"\n\n" } else { &buf[..n] });
                    if stream.unfinished() > OUTPUT_LIMIT {
                        return Err(failed(format!(
                            "an event of the stream is over {OUTPUT_LIMIT} bytes"
                        )));
                    }
                    if !done.is_empty() {
                        let keep = events(done)?;
                        if !keep.is_empty() {
                            body.extend_from_slice(keep.as_bytes());
                            body.push(b'\n');
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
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

/// A search on its way down a tree.
struct Search<'a> {
    live: &'a dyn Live,
    g: &'a Grant,
    text: &'a [u8],
    limit: usize,
    /// The `.gitignore` of each directory from the one searched down to
    /// the one being read, with that directory's path from the first:
    /// empty, or ending in `/`.
    ignores: Vec<(String, Ignore)>,
    found: Matches,
}

impl Search<'_> {
    /// Searches the directory `dir`, whose entries are `entries` and whose
    /// path from the directory searched is `rel`. `Ok(false)` once the
    /// limit is passed. What can't be read below it is skipped.
    fn dir(&mut self, dir: &Path, rel: &str, entries: Vec<(OsString, EntryKind)>) -> Result<bool> {
        let ignore = match entries.iter().find(|(name, _)| name == ".gitignore") {
            Some((name, EntryKind::File)) => read_ignore(&dir.join(name)),
            _ => Ignore::parse(""),
        };
        self.ignores.push((rel.into(), ignore));
        let mut go_on = true;
        for (name, kind) in entries {
            alive(self.live, self.g)?;
            let below = format!("{rel}{}", name.to_string_lossy());
            if may_hold_secret(&name.to_string_lossy()) {
                self.found.hidden += 1;
                continue;
            }
            // Only files and directories: a symlink is not followed.
            let is_dir = match kind {
                EntryKind::Dir => true,
                EntryKind::File => false,
                EntryKind::Symlink | EntryKind::Other => continue,
            };
            if self.ignored(&below, is_dir) {
                continue;
            }
            let path = dir.join(&name);
            go_on = match (is_dir, self::entries(&path)) {
                (true, Ok(inside)) => self.dir(&path, &format!("{below}/"), inside)?,
                (true, Err(_)) => true,
                (false, _) => self.file(&path, &below),
            };
            if !go_on {
                break;
            }
        }
        self.ignores.pop();
        Ok(go_on)
    }

    /// Whether a `.gitignore` names `path`, given from the directory
    /// searched. The file nearest to `path` that says something decides.
    fn ignored(&self, path: &str, is_dir: bool) -> bool {
        self.ignores
            .iter()
            .rev()
            .find_map(|(dir, ignore)| ignore.names(&path[dir.len()..], is_dir))
            .unwrap_or(false)
    }

    /// Searches the file at `path`, line by line. `false` once the limit
    /// is passed. A file with a NUL in what is read of it first is binary,
    /// as git tells it, and is skipped.
    fn file(&mut self, path: &Path, rel: &str) -> bool {
        let Ok(file) = File::open(path) else {
            return true;
        };
        let mut file = BufReader::new(file);
        if !file.fill_buf().is_ok_and(|head| !head.contains(&0)) {
            return true;
        }
        let mut line = Vec::new();
        let mut number = 1;
        // The line being read has matched in a piece before this one.
        let mut matched = false;
        loop {
            line.clear();
            let piece = file.by_ref().take(LINE_PIECE).read_until(b'\n', &mut line);
            if !piece.is_ok_and(|n| n > 0) {
                return true;
            }
            if !matched && line.windows(self.text.len()).any(|w| w == self.text) {
                if self.found.matches.len() == self.limit {
                    self.found.cut = true;
                    return false;
                }
                matched = true;
                self.found.matches.push(Match {
                    path: rel.into(),
                    line: number,
                    text: shown(&line),
                });
            }
            if line.ends_with(b"\n") {
                number += 1;
                matched = false;
            }
        }
    }
}

/// The entries of the directory at `dir`, by name, and what each one is,
/// without following it.
fn entries(dir: &Path) -> std::io::Result<Vec<(OsString, EntryKind)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = match entry.file_type()? {
            t if t.is_symlink() => EntryKind::Symlink,
            t if t.is_dir() => EntryKind::Dir,
            t if t.is_file() => EntryKind::File,
            _ => EntryKind::Other,
        };
        entries.push((entry.file_name(), kind));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

/// The patterns of the `.gitignore` at `path`: none if it can't be read.
fn read_ignore(path: &Path) -> Ignore {
    let mut text = Vec::new();
    let _ = File::open(path).and_then(|f| f.take(IGNORE_LIMIT).read_to_end(&mut text));
    Ignore::parse(&String::from_utf8_lossy(&text))
}

/// A matched line as a search returns it: without its end, as lossy UTF-8,
/// cut at [`LINE_LIMIT`] before a character that doesn't fit whole.
fn shown(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut text = String::from_utf8_lossy(line).into_owned();
    let mut end = text.len().min(LINE_LIMIT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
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

/// `dir:<path>/`, if `path` is absolute and canonical: no symlink, `.` or
/// `..` in it. Then the key names the directory that is read.
fn dir_key(path: &str) -> Result<String> {
    let p = Path::new(path);
    if !p.is_absolute() || fs::canonicalize(p).map_err(failed)? != p {
        return Err(GatewayError::NotGranted(format!(
            "dir:{path} is not an absolute, canonical path"
        )));
    }
    Ok(match path.ends_with('/') {
        true => format!("dir:{path}"),
        false => format!("dir:{path}/"),
    })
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

/// Whether `url` is `https`, or `http` to a loopback address.
fn encrypted_or_local(url: &str) -> bool {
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
