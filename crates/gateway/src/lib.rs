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
//! | `exec` | `workspace:*` | write |
//! | `exec` with a secret | `secret:<name>`, for each one | read |
//! | `fetch`, `model` | `host:<the URL's host>` | read |
//!
//! Secrets are passed by name and resolved inside the effect, and a command
//! gets only the secrets its call claims. Their values are also masked in
//! what the effect returns, against an accidental echo. A command runs
//! until it exits, its call stops or it times out, and then nothing it
//! started is left running.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{self, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use kernel::{Budget, Grant, Turn};
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use sha2::{Digest, Sha256};
use types::Claims;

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
        Turn::live(self, g.call(), g)
    }
}

/// A turn the loop shares with running calls. A poisoned lock is not live.
impl Live for Mutex<Turn> {
    fn live(&self, g: &Grant) -> bool {
        self.lock().is_ok_and(|t| t.live(g.call(), g))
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

/// Asked while a command runs: why to kill it now, if it should be.
pub type Stop<'a> = &'a dyn Fn() -> Option<String>;

/// Runs the gateway's commands. A kernel-tier slot that only you fill
/// (docs/14).
pub trait SandboxBackend: Send + Sync {
    /// Runs `cmd` with `env` set, confined to `claims` as far as the
    /// backend can. Kills it, and everything it started, as soon as `stop`
    /// gives a reason.
    fn exec(
        &self,
        cmd: &Command,
        claims: &Claims,
        env: &[(String, Secret)],
        stop: Stop,
    ) -> Result<ExecReport>;
}

/// How often a running command is checked for a stop.
const POLL: Duration = Duration::from_millis(10);

/// The `none` backend, for development: it confines nothing. So the
/// gateway lets a command run only on a grant that writes `workspace:*`,
/// and that claim makes the policy ask you first (docs/14).
///
/// The command gets no environment but `PATH`, `HOME` and its secrets. It
/// runs in its own process group, which is killed when it exits or stops,
/// so nothing it started in the background outlives it.
pub struct NoneBackend;

impl SandboxBackend for NoneBackend {
    fn exec(
        &self,
        cmd: &Command,
        _claims: &Claims,
        env: &[(String, Secret)],
        stop: Stop,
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
        // A command may exit without reading its input.
        let writer = thread::spawn(move || stdin.write_all(&input));
        let stdout = drain(child.stdout.take().expect("stdout is piped"));
        let stderr = drain(child.stderr.take().expect("stderr is piped"));
        let status = loop {
            if let Some(status) = child.try_wait().map_err(failed)? {
                break Ok(status);
            }
            if let Some(why) = stop() {
                break Err(why);
            }
            thread::sleep(POLL);
        };
        kill_group(&mut child);
        let status = match status {
            Ok(status) => status,
            Err(why) => {
                let _ = child.wait();
                return Err(failed(format!("{program} was killed: {why}")));
            }
        };
        let _ = writer.join();
        Ok(ExecReport {
            exit_code: status.code().unwrap_or(-1),
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        })
    }
}

/// Reads all of `r` on another thread.
fn drain(mut r: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut out = Vec::new();
        let _ = r.read_to_end(&mut out);
        out
    })
}

/// Kills the command and every process in its group.
#[cfg(unix)]
fn kill_group(child: &mut process::Child) {
    let group = libc::pid_t::try_from(child.id()).expect("a pid fits pid_t");
    // SAFETY: killpg takes no pointers. The group is the command's own:
    // `process_group(0)` made its pid the group id.
    unsafe {
        libc::killpg(group, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_group(child: &mut process::Child) {
    let _ = child.kill();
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
pub const EXEC_TIMEOUT: Duration = Duration::from_secs(600);

/// Makes every effect, each one checked against its grant.
pub struct Gateway {
    sandbox: Box<dyn SandboxBackend>,
    secrets: Box<dyn Secrets>,
    /// Follows no redirect and uses no proxy, so a request reaches only
    /// the host its URL names.
    http: Client,
    exec_timeout: Duration,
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
            http,
            exec_timeout: EXEC_TIMEOUT,
        })
    }

    /// The same gateway, killing a command after `timeout`.
    pub fn with_exec_timeout(mut self, timeout: Duration) -> Gateway {
        self.exec_timeout = timeout;
        self
    }

    /// The file at `path` and its version.
    pub fn read_file(&self, live: &dyn Live, g: &Grant, path: &str) -> Result<(Vec<u8>, u64)> {
        alive(live, g)?;
        covers(g, &file_key(path)?, false)?;
        let data = fs::read(path).map_err(failed)?;
        let v = version(&data);
        Ok((data, v))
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
        let mut report = self.sandbox.exec(cmd, g.claims(), &env, &stop)?;
        let values: Vec<&str> = env.iter().map(|(_, s)| s.expose()).collect();
        report.stdout = mask(&report.stdout, &values);
        report.stderr = mask(&report.stderr, &values);
        Ok(report)
    }

    /// Sends `req` to a host the grant claims.
    pub fn fetch(&self, live: &dyn Live, g: &Grant, req: HttpRequest) -> Result<HttpResponse> {
        alive(live, g)?;
        covers(g, &host_key(&req.url)?, false)?;
        self.send(req)
    }

    /// Sends a model request the adapter encoded, to a host the grant
    /// claims, with the provider's key added. Only over `https`, or `http`
    /// to this machine, so the key never crosses a network in the clear.
    /// Refused once the budget is spent (L4).
    pub fn model(
        &self,
        live: &dyn Live,
        g: &Grant,
        left: &Budget,
        mut req: HttpRequest,
        key: &ModelKey,
    ) -> Result<HttpResponse> {
        alive(live, g)?;
        covers(g, &host_key(&req.url)?, false)?;
        if !encrypted_or_local(&req.url) {
            return Err(GatewayError::NotGranted(format!(
                "{} sends the key in the clear",
                req.url
            )));
        }
        if left.is_spent() {
            return Err(failed("the budget is spent"));
        }
        let secret = self.secret(&key.secret)?;
        req.headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case(&key.header));
        let value = format!("{}{}", key.prefix, secret.expose());
        req.headers.push((key.header.clone(), value));
        let mut resp = self.send(req)?;
        let values = [secret.expose()];
        resp.body = mask(&resp.body, &values);
        for (_, v) in &mut resp.headers {
            *v = String::from_utf8_lossy(&mask(v.as_bytes(), &values)).into_owned();
        }
        Ok(resp)
    }

    fn secret(&self, name: &str) -> Result<Secret> {
        self.secrets
            .resolve(name)
            .ok_or_else(|| failed(format!("no secret named `{name}`")))
    }

    /// Sends `req`. A `Host` header is refused: the host is the URL's, the
    /// one the grant was checked against.
    fn send(&self, req: HttpRequest) -> Result<HttpResponse> {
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
        let r = b.send().map_err(failed)?;
        let status = r.status().as_u16();
        let headers = r
            .headers()
            .iter()
            .map(|(n, v)| {
                (
                    n.to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect();
        let body = r.bytes().map_err(failed)?.to_vec();
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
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
fn host_key(url: &str) -> Result<String> {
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

/// `bytes` with each secret value replaced by `***`, the longest first, so
/// a value that contains another is masked whole.
fn mask(bytes: &[u8], values: &[&str]) -> Vec<u8> {
    let mut values: Vec<&[u8]> = values
        .iter()
        .map(|v| v.as_bytes())
        .filter(|v| !v.is_empty())
        .collect();
    let mut out = bytes.to_vec();
    if values.is_empty() {
        return out;
    }
    values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    for v in values {
        let mut next = Vec::with_capacity(out.len());
        let mut i = 0;
        while i < out.len() {
            if out[i..].starts_with(v) {
                next.extend_from_slice(b"***");
                i += v.len();
            } else {
                next.push(out[i]);
                i += 1;
            }
        }
        out = next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::mask;

    #[test]
    fn mask_replaces_every_occurrence() {
        assert_eq!(mask(b"a s3 b s3s3", &["s3"]), b"a *** b ******");
        assert_eq!(mask(b"abc", &["", "x"]), b"abc");
        assert_eq!(mask(b"abcdef", &["abc", "abcdef"]), b"***");
    }
}
