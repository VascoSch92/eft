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
    /// When it was changed, for one that a run left: `make` goes by it. It
    /// is no part of what the file is. `None` is when it is written.
    pub modified: Option<SystemTime>,
}

/// What to open a workspace with.
#[derive(Clone, Copy, Debug)]
pub struct WorkspaceSpec<'a> {
    pub files: &'a [File],
    /// What goes in too, but for a file that is in the way of one of
    /// `files`, as the file system has it: it may ignore case.
    pub under: &'a [File],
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

    /// Removes the workspaces whose eft was stopped before it could. One that
    /// is open stays. An error names each that can't be removed, after all the
    /// others are.
    fn clean(&self) -> Result<()>;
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

/// Why what runs in a workspace was not stopped.
pub(crate) enum Stuck {
    /// The engine does not answer, so another is not tried either.
    Engine(GatewayError),
    /// It answers, and did not do it for this one.
    This(GatewayError),
}

impl From<Stuck> for GatewayError {
    fn from(why: Stuck) -> GatewayError {
        let (Stuck::Engine(e) | Stuck::This(e)) = why;
        e
    }
}

pub(crate) type Reaped = std::result::Result<(), Stuck>;
/// Stops what runs in the workspace of a name. The flag is whether one of this
/// round did not answer.
pub(crate) type Reap = Box<dyn Fn(&str, &mut bool) -> Reaped + Send + Sync>;

/// Takes the lock of all workspaces in `root`. While it is held, nobody takes
/// a lock that is not locked yet for one whose eft is gone.
fn all(root: &Path) -> Result<fs::File> {
    let at = root.join("lock");
    let open = OpenOptions::new().append(true).create(true).open(&at);
    let turn = open.and_then(|turn| turn.lock().map(|()| turn));
    turn.map_err(|e| failed(format!("{}: {e}", at.display())))
}

/// The names of those in `root` whose eft was stopped before it could remove
/// them, and the lock of each.
fn dead(root: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let mut dead = Vec::new();
    for entry in fs::read_dir(root)?.flatten() {
        let (lock, name) = (entry.path(), entry.file_name());
        let name = name.to_string_lossy();
        if let Some(name) = name.strip_suffix(".lock")
            && fs::File::open(&lock).is_ok_and(|held| held.try_lock().is_ok())
        {
            dead.push((name.to_string(), lock));
        }
    }
    Ok(dead)
}

/// Removes the workspaces in `root` whose eft was stopped before it could, and
/// returns why for each that is still there. `reap` stops what runs in one. If
/// it can't, the files go all the same, and the lock stays: the next one to
/// open tries again. An engine that does not answer is not asked again here:
/// one that hangs takes its time for each. The caller holds the lock of all.
fn reclaim(root: &Path, reap: &dyn Fn(&str, &mut bool) -> Reaped) -> io::Result<Vec<String>> {
    let (mut left, mut hung, mut down) = (Vec::new(), false, None);
    for (name, lock) in dead(root)? {
        let dir = root.join(&name);
        let stays = match &down {
            Some(why) => Some(format!("not tried after this: {why}")),
            None => match reap(&name, &mut hung) {
                Ok(()) => None,
                Err(Stuck::This(e)) => Some(e.to_string()),
                Err(Stuck::Engine(e)) => Some(down.insert(e.to_string()).clone()),
            },
        };
        let removed = match stays {
            None => remove(&dir, &lock),
            Some(why) => {
                left.push(format!("{}: {why}", dir.display()));
                clear(&dir).map_err(|e| failed(format!("{}: {e}", dir.display())))
            }
        };
        left.extend(removed.err().map(|e| e.to_string()));
    }
    Ok(left)
}

/// The same for what a provider keeps in `root`, if it opened any there. It
/// fails if one is left.
pub(crate) fn clean(root: &Path, reap: &dyn Fn(&str, &mut bool) -> Reaped) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    let at = |e: io::Error| failed(format!("{}: {e}", root.display()));
    let _turn = all(root)?;
    let left = reclaim(root, reap).map_err(at)?;
    match left.is_empty() {
        true => Ok(()),
        false => Err(failed(left.join("; "))),
    }
}

/// The directory of an open workspace, `<root>/<name>/`. A lock on
/// `<root>/<name>.lock` says that its eft is alive.
pub(crate) struct Dir {
    pub path: String,
    pub name: String,
    lock: PathBuf,
    reap: Reap,
    /// Held as long as the workspace is open.
    _held: fs::File,
}

impl Dir {
    /// A new directory in `root` with the files of `spec`. First it removes those whose
    /// eft was stopped before it could: `reap` stops what runs in the one
    /// of a name.
    pub fn new(root: &Path, spec: &WorkspaceSpec, reap: Reap) -> Result<Dir> {
        let at = |path: &Path, e: io::Error| failed(format!("{}: {e}", path.display()));
        fs::create_dir_all(root).map_err(|e| at(root, e))?;
        let root = fs::canonicalize(root).map_err(|e| at(root, e))?;
        let _turn = all(&root)?;
        // One that can't be removed keeps its lock, for the next to open. It
        // is in nobody's way.
        reclaim(&root, &reap).map_err(|e| at(&root, e))?;

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "run-{:x}-{:x}-{:x}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let (path, lock) = (root.join(&name), root.join(format!("{name}.lock")));
        let held = fs::File::create_new(&lock).map_err(|e| at(&lock, e))?;
        // By the clock of the file system: on Linux it is some ms behind.
        let opened = held.metadata().and_then(|held| held.modified());
        let opened = opened.map_err(|e| at(&lock, e))?;
        held.lock().map_err(|e| at(&lock, e))?;
        let text = path.to_str().map(str::to_string);
        // From here on, dropping it removes it.
        let dir = Dir {
            path: text.ok_or_else(|| failed(format!("{} is not UTF-8", path.display())))?,
            name,
            lock,
            reap,
            _held: held,
        };
        fs::create_dir(&path).map_err(|e| at(&path, e))?;
        for file in spec.files {
            write(&path, file, opened)?
                .map_err(|e| failed(format!("the file `{}`: {e}", file.path)))?;
        }
        for file in spec.under {
            match write(&path, file, opened)? {
                Err(e) if in_the_way(&e) => {}
                done => done.map_err(|e| failed(format!("the file `{}`: {e}", file.path)))?,
            }
        }
        Ok(dir)
    }

    /// Stops what runs in it and removes it. If that fails its lock stays,
    /// which is all that says what is left, and the next one to open tries
    /// again.
    pub fn remove(&self) -> Result<()> {
        (self.reap)(&self.name, &mut false)?;
        remove(Path::new(&self.path), &self.lock)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        if self.lock.exists() {
            let _ = self.remove();
        }
    }
}

/// Whether there was still something to do it to: something else on this
/// machine may remove it first.
fn found(done: io::Result<()>) -> io::Result<bool> {
    match done {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        done => done.map(|()| true),
    }
}

/// Removes a workspace, and its lock last.
fn remove(dir: &Path, lock: &Path) -> Result<()> {
    clear(dir)
        .and_then(|()| found(fs::remove_file(lock)).map(drop))
        .map_err(|e| failed(format!("{}: {e}", dir.display())))
}

/// Removes the directory `top` with all that is in it, also where nobody may
/// write. `fs::remove_dir_all` has a file open for each level, and a program
/// may have made more levels than eft may open files, or than a path has
/// room for. So each directory that is deeper is first moved up into `top`.
/// It follows no link.
fn clear(top: &Path) -> io::Result<()> {
    let mine = |dir: &Path| fs::set_permissions(dir, Permissions::from_mode(0o700));
    if !found(mine(top))? {
        return Ok(());
    }
    // No program knows the time now, so none has made such a name.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut moved = 0u64;
    let mut dirs = vec![top.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            entries => entries?.collect::<io::Result<Vec<_>>>()?,
        };
        for entry in entries {
            let path = entry.path();
            if !entry.file_type()?.is_dir() {
                found(fs::remove_file(path))?;
                continue;
            }
            if !found(mine(&path))? {
                continue;
            }
            if dir == top {
                dirs.push(path);
                continue;
            }
            moved += 1;
            let up = top.join(format!("{now:x}-{moved:x}"));
            if found(fs::rename(path, &up))? {
                dirs.push(up);
            }
        }
        if dir != top {
            found(fs::remove_dir(&dir))?;
        }
    }
    found(fs::remove_dir(top)).map(drop)
}

/// Whether a file could not be made because there is another in its place,
/// or in that of a directory above it, or because its path is too long.
fn in_the_way(e: &io::Error) -> bool {
    use io::ErrorKind::{AlreadyExists, InvalidFilename, NotADirectory};
    matches!(e.kind(), AlreadyExists | InvalidFilename | NotADirectory)
}

/// Writes a new file below `dir`, and the directories above it. None is of a
/// time after `opened`: what a run built would else look newer than a file
/// that is put next to it.
fn write(dir: &Path, file: &File, opened: SystemTime) -> Result<io::Result<()>> {
    let path = inside(dir, &file.path)?;
    let mode = if file.executable { 0o755 } else { 0o644 };
    Ok(
        fs::create_dir_all(path.parent().expect("a file in a directory"))
            .and_then(|()| create_new(&path, &file.data))
            .and_then(|()| fs::set_permissions(&path, Permissions::from_mode(mode)))
            .map(|()| {
                // A program may have set a time that this system can't.
                if let (Some(at), Ok(open)) =
                    (file.modified, OpenOptions::new().write(true).open(&path))
                {
                    let _ = open.set_modified(at.min(opened));
                }
            }),
    )
}

/// The file `path` of the workspace `dir`.
pub(crate) fn inside(dir: &Path, path: &str) -> Result<PathBuf> {
    let plain = |c| matches!(c, Component::Normal(_));
    if path.is_empty() || !Path::new(path).components().all(plain) {
        return Err(failed(format!("`{path}` is no path inside the workspace")));
    }
    Ok(dir.join(path))
}

/// The directory of the workspace `dir` that a command starts in, without a
/// link or `..`: an engine reads those in its own way, and might make a
/// directory that is not there, as another user.
pub(crate) fn starts_in(dir: &str, cwd: &str) -> Result<String> {
    let real = fs::canonicalize(cwd).ok();
    let real = real.filter(|real| real.starts_with(dir) && real.is_dir());
    let real = real.and_then(|real| real.to_str().map(String::from));
    real.ok_or_else(|| {
        let why = format!("{cwd} is no directory in the workspace {dir}");
        GatewayError::SandboxRefused(why)
    })
}
