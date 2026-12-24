//! What opens the workspace of a fresh run (docs/14, "The environment of a
//! fresh run"). Which provider does is the owner's choice alone: each is
//! native code here, and no plugin is one.

use std::fs::{self, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use kernel::Capabilities;

use crate::{GatewayError, Result, SandboxBackend, create_new, failed};

/// A file that a workspace starts from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    /// Relative to the workspace, with no `..`.
    pub path: String,
    pub data: Vec<u8>,
    pub executable: bool,
}

/// What to open a workspace with.
#[derive(Clone, Copy, Debug)]
pub struct WorkspaceSpec<'a> {
    pub files: &'a [File],
    /// The runtime of the execution plan.
    pub runtime: &'a str,
    /// What its commands may take together, in MiB.
    pub memory_mb: u32,
}

/// Opens workspaces. A sandbox backend that is opened anew for each run:
/// what it opens runs the commands of that run and of no other.
pub trait Provider: Send + Sync {
    /// Its version, with that of what it runs programs with. An error means
    /// that this can't be reached.
    fn version(&self) -> Result<String>;

    /// What it can enforce, as it says. `tests/providers.rs` checks it.
    fn capabilities(&self) -> Capabilities;

    /// Whether `runtime` names one that it could open.
    fn takes(&self, runtime: &str) -> bool;

    /// Opens a workspace that holds the files of `spec` and nothing else. An
    /// error means that it could not be set up, and then nothing is left.
    /// Whoever asks has checked that the provider can keep to the plan.
    fn open(&self, spec: &WorkspaceSpec) -> Result<Box<dyn Workspace>>;
}

/// The workspace of one run: a directory of its own, and what runs its
/// commands. No program runs in it but while a command does.
pub trait Workspace: SandboxBackend {
    /// Its directory, an absolute, canonical path.
    fn dir(&self) -> &str;

    /// Stops what still runs and removes the workspace. Dropping it does the
    /// same, and says nothing if it fails.
    fn close(self: Box<Self>) -> Result<()>;
}

/// The directory of an open workspace, `<root>/<name>/`. A lock on
/// `<root>/<name>.lock` says that its eft is alive.
pub(crate) struct Dir {
    pub path: String,
    pub name: String,
    lock: PathBuf,
    /// Held as long as the workspace is open.
    _held: fs::File,
}

impl Dir {
    /// A new directory in `root` with `files`. First it removes those whose
    /// eft was stopped before it could: `reap` stops what runs in the one
    /// of a name.
    pub fn new(root: &Path, files: &[File], reap: impl Fn(&str) -> Result<()>) -> Result<Dir> {
        let at = |path: &Path, e: io::Error| failed(format!("{}: {e}", path.display()));
        fs::create_dir_all(root).map_err(|e| at(root, e))?;
        let root = fs::canonicalize(root).map_err(|e| at(root, e))?;
        // Held so that nobody takes a lock that is not locked yet for one
        // whose eft is gone.
        let all = root.join("lock");
        let open = OpenOptions::new().append(true).create(true).open(&all);
        let turn = open.map_err(|e| at(&all, e))?;
        turn.lock().map_err(|e| at(&all, e))?;
        for entry in fs::read_dir(&root).map_err(|e| at(&root, e))?.flatten() {
            let lock = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(name) = name.strip_suffix(".lock") else {
                continue;
            };
            if fs::File::open(&lock).is_ok_and(|held| held.try_lock().is_ok()) {
                reap(name)?;
                remove(&root.join(name), &lock)?;
            }
        }

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let name = format!(
            "run-{:x}-{:x}-{:x}",
            now.as_nanos(),
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let (path, lock) = (root.join(&name), root.join(format!("{name}.lock")));
        let held = fs::File::create_new(&lock).map_err(|e| at(&lock, e))?;
        held.lock().map_err(|e| at(&lock, e))?;
        let text = path.to_str().map(str::to_string);
        // From here on, dropping it removes it.
        let dir = Dir {
            path: text.ok_or_else(|| failed(format!("{} is not UTF-8", path.display())))?,
            name,
            lock,
            _held: held,
        };
        fs::create_dir(&path).map_err(|e| at(&path, e))?;
        for file in files {
            write(&path, file)?;
        }
        Ok(dir)
    }

    pub fn remove(&self) -> Result<()> {
        remove(Path::new(&self.path), &self.lock)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

/// Removes a workspace, and its lock last: until then the next one to open
/// tries again.
fn remove(dir: &Path, lock: &Path) -> Result<()> {
    let gone = |removed: io::Result<()>| match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    };
    gone(fs::remove_dir_all(dir))
        .or_else(|_| {
            // A program may have made a directory that nobody writes in.
            unlock(dir);
            gone(fs::remove_dir_all(dir))
        })
        .and_then(|()| gone(fs::remove_file(lock)))
        .map_err(|e| failed(format!("{}: {e}", dir.display())))
}

/// Lets the owner change every directory at or below `dir`. It follows no
/// link.
fn unlock(dir: &Path) {
    let _ = fs::set_permissions(dir, Permissions::from_mode(0o700));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            unlock(&entry.path());
        }
    }
}

/// Writes a new file below `dir`, and the directories above it.
fn write(dir: &Path, file: &File) -> Result<()> {
    let path = inside(dir, &file.path)?;
    let mode = if file.executable { 0o755 } else { 0o644 };
    fs::create_dir_all(path.parent().expect("a file in a directory"))
        .and_then(|()| create_new(&path, &file.data))
        .and_then(|()| fs::set_permissions(&path, Permissions::from_mode(mode)))
        .map_err(|e| failed(format!("the file `{}`: {e}", file.path)))
}

/// The file `path` of the workspace `dir`.
pub(crate) fn inside(dir: &Path, path: &str) -> Result<PathBuf> {
    let plain = |c| matches!(c, Component::Normal(_));
    if path.is_empty() || !Path::new(path).components().all(plain) {
        return Err(failed(format!("`{path}` is no path inside the workspace")));
    }
    Ok(dir.join(path))
}

/// Refuses a command that starts outside the workspace `dir`.
pub(crate) fn starts_in(dir: &str, cwd: &str) -> Result<()> {
    let below = cwd.strip_prefix(dir);
    let below = below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    if below && !cwd.split('/').any(|name| name == "..") {
        return Ok(());
    }
    Err(GatewayError::SandboxRefused(format!(
        "{cwd} is outside the workspace {dir}"
    )))
}
