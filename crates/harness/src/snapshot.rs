//! The files a conversation starts from, kept so that its task can be done
//! again from the same place.
//!
//! They are a commit in a git repo of eft's own, `snapshots.git` in the
//! store, under `refs/snapshots/<conversation>`. A file that was kept
//! before is not stored again. Nothing is written in the workspace, nor in
//! its repo.
//!
//! In a git repo, the files are the tracked ones, as they are on disk, and
//! those that git does not ignore. Elsewhere they are all but what a
//! `.gitignore` names. A file that git does not track, and whose name often
//! holds secrets, is left out. So is a repo inside the workspace.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, openat, readlinkat, statat};
use rustix::io::Errno;
use types::{Commit, ConversationId, Snapshot};

/// What a snapshot may hold and take. A workspace past this has none.
const MAX_FILES: usize = 20_000;
const MAX_BYTES: u64 = 200 << 20;
const MAX_TIME: Duration = Duration::from_secs(10);

/// Goes before every `.gitattributes`: git gives the files back as they were
/// kept, and `git archive` leaves none out.
const AS_THEY_ARE: &str =
    "* -text -ident -filter -working-tree-encoding -export-ignore -export-subst\n";

/// Keeps the files of `workspace` for the conversation `id`, in the store
/// at `root`. A conversation starts without them if that fails: the
/// snapshot then says why.
pub(crate) fn take(root: &Path, id: &ConversationId, workspace: &Path) -> Snapshot {
    match keep(root, id, workspace) {
        Ok((commit, left_out)) => Snapshot {
            commit: Some(commit),
            left_out,
            error: None,
        },
        Err(why) => Snapshot {
            error: Some(why),
            ..Snapshot::default()
        },
    }
}

fn keep(root: &Path, id: &ConversationId, workspace: &Path) -> Result<(Commit, u64), String> {
    let deadline = Instant::now() + MAX_TIME;
    // A home directory, for one: it would hold the snapshots themselves.
    if fs::canonicalize(root).is_ok_and(|root| root.starts_with(workspace)) {
        return Err("the workspace holds eft's own store".into());
    }
    let repo = root.join("snapshots.git");
    if !repo.join("HEAD").exists() {
        let info = repo.join("info");
        let made = fs::create_dir_all(&info);
        made.and_then(|()| fs::write(info.join("attributes"), AS_THEY_ARE))
            .map_err(|e| format!("{}: {e}", info.display()))?;
        let mut init = git();
        init.args(["init", "-q", "--bare", "--template="])
            .arg(&repo);
        output(init, deadline)?;
    }
    let (paths, mut left_out) = files(&repo, workspace, deadline)?;
    if paths.len() > MAX_FILES {
        return Err(format!("the workspace has more than {MAX_FILES} files"));
    }

    let mut import = git();
    import
        .arg("--git-dir")
        .arg(&repo)
        .args(["fast-import", "--quiet", "--done"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = import.spawn().map_err(|e| format!("git: {e}"))?;
    let sent = match child.stdin.take() {
        Some(stdin) => send(stdin, id, workspace, &paths, deadline, &mut left_out),
        None => Err("git has no input".into()),
    };
    if let Err(Failed::Limit(why)) = &sent {
        let _ = child.kill();
        let _ = child.wait();
        return Err(why.clone());
    }
    let out = child.wait_with_output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(said(&out.stderr));
    }
    if let Err(Failed::Git(why)) = sent {
        return Err(why);
    }
    let hash = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((Commit(hash), left_out))
}

/// How long git may take to give files back.
const GIVES: Duration = Duration::from_secs(60);

/// A file of a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Kept {
    pub path: String,
    pub size: u64,
    pub executable: bool,
    /// A symbolic link: what it holds is where it leads.
    pub link: bool,
    object: String,
}

/// Why the files of a snapshot are not there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Lost {
    /// What is asked for is not in the store any more, or can't be used.
    Gone(String),
    /// git can't read the store's snapshots now. That says nothing of this one.
    Unread(String),
}

impl From<Lost> for String {
    fn from(lost: Lost) -> String {
        let (Lost::Gone(why) | Lost::Unread(why)) = lost;
        why
    }
}

/// The files of the snapshot `commit` in the store at `root`.
pub(crate) fn list(root: &Path, commit: &Commit) -> Result<Vec<Kept>, Lost> {
    let gone = |why: String| {
        Lost::Gone(format!(
            "the files that the conversation started from are not in the store any more ({why}): \
             nothing can be made again from this conversation"
        ))
    };
    // It is an argument of git.
    if commit.0.is_empty() || !commit.0.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(gone(format!("`{}` is no commit", commit.0)));
    }
    let mut ls = of(root);
    ls.args(["ls-tree", "-r", "-z", "--long", &commit.0]);
    let all = output(ls, Instant::now() + GIVES).map_err(|why| {
        // Is it this commit, or all of them?
        let mut there = of(root);
        there.args(["rev-parse", "--git-dir"]);
        match output(there, Instant::now() + GIVES) {
            Ok(_) if why != late() => gone(why),
            _ => unread(why),
        }
    })?;
    let file = |line: &[u8]| {
        let line = std::str::from_utf8(line).map_err(|_| {
            let path = line.split(|&b| b == b'\t').next_back().unwrap_or_default();
            let path = String::from_utf8_lossy(path);
            format!(
                "the name of `{path}`, which the conversation started from, is not UTF-8, so \
                     eft can't give its files to a run: use another conversation"
            )
        })?;
        let odd = || format!("git: `{line}` is no file");
        let (about, path) = line.split_once('\t').ok_or_else(odd)?;
        let about: Vec<_> = about.split_whitespace().collect();
        let [mode, "blob", object, size] = about[..] else {
            return Err(odd());
        };
        Ok(Kept {
            path: path.into(),
            // git says `BAD` for one that is gone. `read` tells.
            size: size.parse().unwrap_or(0),
            executable: mode == "100755",
            link: mode == "120000",
            object: object.into(),
        })
    };
    let lines = all.split(|&b| b == 0).filter(|line| !line.is_empty());
    let all: Result<_, String> = lines.map(file).collect();
    all.map_err(Lost::Gone)
}

/// The bytes of each of `files`.
pub(crate) fn read(root: &Path, files: &[&Kept]) -> Result<Vec<Vec<u8>>, Lost> {
    let (stdin, mut to) = io::pipe().map_err(|e| unread(format!("git: {e}")))?;
    let mut cat = of(root);
    cat.args(["cat-file", "--batch"]).stdin(stdin);
    let ask: String = files.iter().map(|f| format!("{}\n", f.object)).collect();
    // It ends when git does, which may not read all of it.
    thread::spawn(move || to.write_all(ask.as_bytes()));
    // Of an object that is not there it says so, and does not fail.
    let all = output(cat, Instant::now() + GIVES).map_err(unread)?;
    let mut rest = &all[..];
    let mut next = |file: &&Kept| {
        let head = format!("{} blob {}\n", file.object, file.size);
        let (data, after) = rest
            .strip_prefix(head.as_bytes())
            .and_then(|rest| rest.split_at_checked(usize::try_from(file.size).ok()?))?;
        rest = after.strip_prefix(b"\n")?;
        Some(data.to_vec())
    };
    let gone = |path: &str| {
        Lost::Gone(format!(
            "`{path}`, which the conversation started from, is not in the store any more: leave \
             it out, or use another conversation"
        ))
    };
    let read = files.iter().map(|f| next(f).ok_or_else(|| gone(&f.path)));
    read.collect()
}

/// `why` is what git, or the start of it, failed with.
fn unread(why: String) -> Lost {
    let most = GIVES.as_secs();
    Lost::Unread(if why == late() {
        format!("git took more than {most} s to give the files that the conversation started from")
    } else {
        format!("`snapshots.git` in the store can't be read ({why})")
    })
}

/// A git on the snapshots of the store at `root`.
fn of(root: &Path) -> Command {
    let mut git = git();
    git.arg("--git-dir").arg(root.join("snapshots.git"));
    git
}

/// Deletes the files kept for the conversation `id` in the store at `root`,
/// if it has any: those that no other conversation started from.
pub(crate) fn forget(root: &Path, id: &ConversationId) -> Result<(), String> {
    let repo = root.join("snapshots.git");
    if !repo.join("HEAD").exists() {
        return Ok(());
    }
    let run = |args: &[&str]| {
        let mut git = git();
        git.arg("--git-dir").arg(&repo).args(args);
        let out = git.output().map_err(|e| format!("git: {e}"))?;
        match out.status.success() {
            true => Ok(()),
            false => Err(said(&out.stderr)),
        }
    };
    run(&["update-ref", "-d", &format!("refs/snapshots/{}", id.0)])?;
    // Not what is newer: another eft may be keeping files now, and it names
    // them only once they are all there.
    let old = format!("--prune={}.seconds.ago", 2 * MAX_TIME.as_secs());
    run(&["gc", "--quiet", &old])
}

/// Why the files were not all sent: a limit, or git, which then says why.
enum Failed {
    Limit(String),
    Git(String),
}

impl From<&str> for Failed {
    fn from(why: &str) -> Failed {
        Failed::Git(why.into())
    }
}

impl From<io::Error> for Failed {
    fn from(e: io::Error) -> Failed {
        Failed::Git(format!("git: {e}"))
    }
}

/// Writes the commit of `paths` to a `git fast-import`. It takes the bytes
/// as they are on disk, with none of the filters git has for a file that is
/// added.
fn send(
    stdin: impl Write,
    id: &ConversationId,
    workspace: &Path,
    paths: &BTreeSet<Vec<u8>>,
    deadline: Instant,
    left_out: &mut u64,
) -> Result<(), Failed> {
    let mut to = BufWriter::new(stdin);
    // No time in it: the same files are the same commit.
    write!(
        to,
        "commit refs/snapshots/{}\nmark :1\ncommitter eft <eft@localhost> 0 +0000\ndata 0\n",
        id.0
    )?;
    let top = open(CWD, workspace.as_os_str().as_bytes(), OFlags::DIRECTORY)?;
    let (mut total, mut held) = (0, Vec::new());
    for path in paths {
        if Instant::now() > deadline {
            return Err(Failed::Limit(late()));
        }
        let (mode, bytes) = match file(&top, &mut held, path, MAX_BYTES - total) {
            Ok(Some(file)) => file,
            Ok(None) => continue,
            Err(e) if e.kind() == io::ErrorKind::FileTooLarge => {
                let most = MAX_BYTES >> 20;
                return Err(Failed::Limit(format!(
                    "the workspace has more than {most} MB of files"
                )));
            }
            Err(_) => {
                *left_out += 1;
                continue;
            }
        };
        total += bytes.len() as u64;
        write!(to, "M {mode} inline \"")?;
        for &b in path {
            match b {
                b'\n' => to.write_all(b"\\n")?,
                b'"' | b'\\' => to.write_all(&[b'\\', b])?,
                b => to.write_all(&[b])?,
            }
        }
        write!(to, "\"\ndata {}\n", bytes.len())?;
        to.write_all(&bytes)?;
        to.write_all(b"\n")?;
    }
    to.write_all(b"\nget-mark :1\ndone\n")?;
    to.flush()?;
    Ok(())
}

/// Opens what `name` is in `dir`, and follows no link there. It does not wait,
/// as the open of a FIFO would for a writer.
fn open(dir: impl AsFd, name: &[u8], also: OFlags) -> io::Result<fs::File> {
    let how = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | also;
    Ok(openat(dir, name, how, Mode::empty())?.into())
}

/// How many directories stay open from one file to the next. Each holds a
/// descriptor, and a tree can be deeper than eft may have of them.
const HELD: usize = 32;

/// The mode that git has for the file `path` below the open directory `top`,
/// and its bytes, `most` of them. `None` if it is not there. That is so too
/// for one whose directory is a link now: git still lists what it tracked
/// there, and the link leads elsewhere. It is a file of its own.
///
/// `held` has the directories of the path before, each with its name. Those
/// that this one shares are not opened again.
fn file(
    top: &fs::File,
    held: &mut Vec<(Vec<u8>, fs::File)>,
    path: &[u8],
    most: u64,
) -> io::Result<Option<(&'static str, Vec<u8>)>> {
    let mut above: Vec<_> = path.split(|&b| b == b'/').collect();
    // Not through a name such as `..`, whatever git says.
    if above.iter().any(|name| matches!(*name, b"" | b"." | b"..")) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let name = above.pop().unwrap_or_default();
    let kind = |at: &fs::File, name: &[u8]| match statat(at, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(FileType::from_raw_mode(stat.st_mode))),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(io::Error::from(e)),
    };
    let same = held.iter().zip(&above);
    let same = same.take_while(|((had, _), name)| had == *name).count();
    held.truncate(same);
    let mut deeper = None;
    for name in &above[same..] {
        let at = deeper.as_ref().or(held.last().map(|(_, dir)| dir));
        let at = at.unwrap_or(top);
        if kind(at, name)? != Some(FileType::Directory) {
            return Ok(None);
        }
        let dir = open(at, name, OFlags::DIRECTORY)?;
        match held.len() < HELD {
            true => held.push((name.to_vec(), dir)),
            false => deeper = Some(dir),
        }
    }
    let at = deeper.as_ref().or(held.last().map(|(_, dir)| dir));
    let at = at.unwrap_or(top);
    match kind(at, name)? {
        None => return Ok(None),
        Some(FileType::Symlink) => {
            let to = readlinkat(at, name, Vec::new())?;
            return Ok(Some(("120000", to.into_bytes())));
        }
        Some(FileType::RegularFile) => {}
        // A submodule, or something that is no file.
        Some(_) => return Err(io::ErrorKind::InvalidInput.into()),
    }
    let file = open(at, name, OFlags::empty())?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    file.take(most + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > most {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let runs = meta.permissions().mode() & 0o111 != 0;
    Ok(Some((if runs { "100755" } else { "100644" }, bytes)))
}

/// The paths of the files to keep, from the workspace, and how many are
/// left out.
fn files(
    repo: &Path,
    workspace: &Path,
    deadline: Instant,
) -> Result<(BTreeSet<Vec<u8>>, u64), String> {
    let list = |args: &[&str], repo: Option<&Path>| {
        let mut ls = git();
        if let Some(repo) = repo {
            ls.arg("--git-dir").arg(repo);
            ls.arg("--work-tree").arg(workspace);
        }
        ls.current_dir(workspace)
            // Else git runs the program that the repo names here.
            .args(["-c", "core.fsmonitor=false", "ls-files", "-z"])
            .args(args);
        output(ls, deadline)
    };
    const OTHERS: [&str; 2] = ["--others", "--exclude-standard"];
    let (tracked, mut others) = match list(&["--cached"], None) {
        Ok(tracked) => (tracked, list(&OTHERS, None)?),
        Err(why) if why == late() => return Err(why),
        // Not in a repo, or in one that git does not trust.
        Err(_) => Default::default(),
    };
    // Nor is it in a repo that ignores the whole of it.
    if tracked.is_empty() && others.is_empty() {
        others = list(&OTHERS, Some(repo))?;
    }
    let paths = |list: Vec<u8>| -> Vec<Vec<u8>> {
        list.split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .map(<[u8]>::to_vec)
            .collect()
    };
    let mut all: BTreeSet<_> = paths(tracked).into_iter().collect();
    let mut left_out = 0;
    for path in paths(others) {
        let secret = path
            .split(|&b| b == b'/')
            .any(|name| gateway::often_secret(&String::from_utf8_lossy(name)));
        // Git names a repo inside this one, and does not go into it.
        if secret || path.ends_with(b"/") {
            left_out += 1;
        } else {
            all.insert(path);
        }
    }
    Ok((all, left_out))
}

/// A git that takes nothing from the environment about which repo to use.
pub(crate) fn git() -> Command {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    git.env("LC_ALL", "C").stdin(Stdio::null());
    git
}

/// What `git` puts out. It is killed at the deadline.
pub(crate) fn output(mut git: Command, deadline: Instant) -> Result<Vec<u8>, String> {
    let mut child = git
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git: {e}"))?;
    let (out, err) = (reader(child.stdout.take()), reader(child.stderr.take()));
    let left = deadline.saturating_duration_since(Instant::now());
    let Ok(out) = out.recv_timeout(left) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(late());
    };
    let status = child.wait().map_err(|e| format!("git: {e}"))?;
    if status.success() {
        Ok(out)
    } else {
        Err(said(&err.recv().unwrap_or_default()))
    }
}

/// Reads `from` to its end on a thread, and sends what it held.
fn reader(from: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (send, all) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut from) = from {
            let _ = from.read_to_end(&mut bytes);
        }
        let _ = send.send(bytes);
    });
    all
}

fn late() -> String {
    format!(
        "the workspace took more than {} s to read",
        MAX_TIME.as_secs()
    )
}

/// The first line git said of what went wrong.
fn said(stderr: &[u8]) -> String {
    let said = String::from_utf8_lossy(stderr);
    format!("git: {}", said.lines().next().unwrap_or("failed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    /// A store, and a workspace next to it.
    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let (root, work) = (base.join("store"), base.join("work"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&work).unwrap();
        (tmp, root, work)
    }

    fn write(work: &Path, files: &[(&str, &str)]) {
        for (name, text) in files {
            let at = work.join(name);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(at, text).unwrap();
        }
    }

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = git()
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn snap(root: &Path, id: &str, work: &Path) -> Snapshot {
        take(root, &ConversationId(id.into()), work)
    }

    #[test]
    fn what_takes_too_long_is_stopped() {
        let mut hangs = Command::new("sleep");
        hangs.arg("600");
        let began = Instant::now();
        assert!(output(hangs, began + Duration::from_millis(100)).is_err());
        assert!(began.elapsed() < Duration::from_secs(300));
    }

    /// What the snapshot holds: mode and path.
    fn held(root: &Path, s: &Snapshot) -> Vec<String> {
        let commit = &s.commit.as_ref().unwrap_or_else(|| panic!("{s:?}")).0;
        let format = "--format=%(objectmode) %(path)";
        run(
            &root.join("snapshots.git"),
            &["ls-tree", "-r", format, commit],
        )
        .lines()
        .map(String::from)
        .collect()
    }

    #[test]
    fn a_repo_is_kept_as_it_is_on_disk_and_is_not_touched() {
        let (_tmp, root, work) = dirs();
        run(&work, &["init", "-q"]);
        // Added with a filter, git would turn the line ends of a.txt.
        write(
            &work,
            &[
                (
                    ".gitattributes",
                    "* text=auto\nrun.sh export-ignore\nsrc/* eol=crlf\n",
                ),
                (".gitignore", "target/\n"),
                ("a.txt", "one\r\n"),
                ("gone.txt", "gone"),
                ("src/secrets.rs", "// tracked, so it is kept\n"),
            ],
        );
        run(&work, &["add", "."]);
        run(&work, &["commit", "-q", "-m", "first"]);
        fs::remove_file(work.join("gone.txt")).unwrap();
        write(
            &work,
            &[
                ("a.txt", "two\r\n"),
                ("new \"file\"\n.txt", "new"),
                ("run.sh", "#!/bin/sh"),
                (".env", "KEY=1"),
                ("target/built", "x"),
                ("inner/b.txt", "in another repo"),
            ],
        );
        fs::set_permissions(work.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("/etc/hosts", work.join("link")).unwrap();
        run(&work.join("inner"), &["init", "-q"]);
        let (index, objects) = (
            fs::read(work.join(".git/index")).unwrap(),
            run(&work, &["count-objects"]),
        );

        let s = snap(&root, "conv_1", &work);
        assert_eq!(
            held(&root, &s),
            [
                "100644 .gitattributes",
                "100644 .gitignore",
                "100644 a.txt",
                "120000 link",
                "100644 \"new \\\"file\\\"\\n.txt\"",
                "100755 run.sh",
                "100644 src/secrets.rs",
            ]
        );
        // `.env` and `inner/`.
        assert_eq!((s.left_out, &s.error), (2, &None));
        // They come back byte for byte, whatever `.gitattributes` says.
        let (repo, back) = (root.join("snapshots.git"), root.with_file_name("back"));
        fs::create_dir(&back).unwrap();
        let archive = format!("--output={}", back.join("all.tar").display());
        run(&repo, &["archive", &archive, &s.commit.unwrap().0]);
        let tar = Command::new("tar")
            .args(["-xf", "all.tar"])
            .current_dir(&back)
            .status();
        assert!(tar.unwrap().success());
        for name in ["a.txt", "run.sh", "src/secrets.rs", "new \"file\"\n.txt"] {
            let read = |dir: &Path| fs::read(dir.join(name)).unwrap();
            assert_eq!(read(&back), read(&work), "{name}");
        }
        assert_eq!(fs::read(work.join(".git/index")).unwrap(), index);
        assert_eq!(run(&work, &["count-objects"]), objects);
    }

    /// git still lists what it tracked there. The link leads out.
    #[test]
    fn a_link_in_place_of_a_directory_brings_nothing_in() {
        let (_tmp, root, work) = dirs();
        run(&work, &["init", "-q"]);
        write(
            &work,
            &[("conf/a.toml", "mine"), ("x/y/b", "mine"), ("z", "z")],
        );
        run(&work, &["add", "."]);
        let out = work.with_file_name("outside");
        write(&out, &[("a.toml", "not mine"), ("b", "not mine")]);
        fs::remove_dir_all(work.join("conf")).unwrap();
        fs::remove_dir_all(work.join("x/y")).unwrap();
        symlink(&out, work.join("conf")).unwrap();
        symlink(&out, work.join("x/y")).unwrap();
        let s = snap(&root, "conv_1", &work);
        assert_eq!(held(&root, &s), ["120000 conf", "120000 x/y", "100644 z"]);
        assert_eq!((s.left_out, &s.error), (0, &None));
    }

    /// Each directory is opened once for all its files, and what comes after a
    /// link is not read by way of it.
    #[test]
    fn a_link_between_two_files_brings_nothing_in() {
        let (_tmp, root, work) = dirs();
        run(&work, &["init", "-q"]);
        // Deeper than what stays open.
        let deep = "d/".repeat(HELD + 3);
        let mut files = Vec::new();
        for dir in ["p/q/", "p/r/", &deep] {
            let names = ["a", "m/b", "m/n/b", "z/b"];
            files.extend(names.map(|name| format!("{dir}{name}")));
        }
        for name in &files {
            write(&work, &[(name, name)]);
        }
        run(&work, &["add", "."]);
        let out = work.with_file_name("outside");
        write(&out, &[("b", "not mine"), ("n/b", "not mine")]);
        for dir in ["p/q/", &deep] {
            fs::remove_dir_all(work.join(dir).join("m")).unwrap();
            symlink(&out, work.join(dir).join("m")).unwrap();
        }
        let s = snap(&root, "conv_1", &work);
        let mut all = held(&root, &s);
        let mut there = vec![format!("120000 {deep}m"), "120000 p/q/m".into()];
        for name in &files {
            if !name.contains("m/") || name.starts_with("p/r/") {
                there.push(format!("100644 {name}"));
            }
        }
        all.sort();
        there.sort();
        assert_eq!(all, there);
        // Each has its own bytes.
        let commit = s.commit.unwrap();
        for f in list(&root, &commit).unwrap().iter().filter(|f| !f.link) {
            let bytes = read(&root, &[f]).unwrap().remove(0);
            assert_eq!(bytes, f.path.as_bytes());
        }
    }

    /// A repo that can't be read says nothing of what is in it.
    #[test]
    fn a_commit_that_is_gone_is_not_taken_for_a_repo_that_is() {
        let (_tmp, root, work) = dirs();
        write(&work, &[("a", "a")]);
        let commit = snap(&root, "conv_1", &work).commit.unwrap();
        let files = list(&root, &commit).unwrap();
        let other = Commit("1".repeat(40));
        assert!(matches!(list(&root, &other), Err(Lost::Gone(_))));
        let mut lost = files[0].clone();
        lost.object = "1".repeat(40);
        assert!(matches!(read(&root, &[&lost]), Err(Lost::Gone(_))));

        let (repo, away) = (root.join("snapshots.git"), root.join("away"));
        fs::rename(&repo, &away).unwrap();
        assert!(matches!(list(&root, &commit), Err(Lost::Unread(_))));
        assert!(matches!(read(&root, &[&files[0]]), Err(Lost::Unread(_))));
        fs::rename(&away, &repo).unwrap();
        assert_eq!(list(&root, &commit), Ok(files));
    }

    #[test]
    fn a_name_that_is_not_utf_8_is_said() {
        let (_tmp, root, work) = dirs();
        write(&work, &[("a", "a")]);
        snap(&root, "conv_1", &work);
        // Not every file system has such a name, but git does.
        let repo = root.join("snapshots.git");
        let blob = run(&repo, &["rev-parse", "refs/snapshots/conv_1:a"]);
        let mut tree = format!("100644 blob {}\ta", blob.trim()).into_bytes();
        tree.extend(b"\xff.txt\0");
        let at = root.join("tree");
        fs::write(&at, tree).unwrap();
        let made = git()
            .args(["-C", repo.to_str().unwrap(), "mktree", "-z"])
            .stdin(fs::File::open(&at).unwrap())
            .output()
            .unwrap();
        let tree = String::from_utf8(made.stdout).unwrap().trim().to_string();
        let Err(Lost::Gone(e)) = list(&root, &Commit(tree)) else {
            panic!("it is not told")
        };
        assert!(
            e.contains("`a\u{fffd}.txt`") && e.contains("not UTF-8"),
            "{e}"
        );
    }

    #[test]
    fn what_is_forgotten_is_gone_but_for_what_another_started_from() {
        let (_tmp, root, work) = dirs();
        let id = |id: &str| ConversationId(id.into());
        // Nothing was kept in this store.
        forget(&root, &id("conv_1")).unwrap();
        write(&work, &[("a.txt", "both"), ("b.txt", "only the first")]);
        let one = snap(&root, "conv_1", &work);
        fs::remove_file(work.join("b.txt")).unwrap();
        let two = snap(&root, "conv_2", &work);
        // They were kept a while ago.
        let repo = root.join("snapshots.git");
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        let mut dirs = vec![repo.join("objects")];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let at = entry.unwrap().path();
                match at.is_dir() {
                    true => dirs.push(at),
                    false => {
                        // Git makes them read-only.
                        fs::set_permissions(&at, fs::Permissions::from_mode(0o644)).unwrap();
                        let file = fs::File::options().write(true).open(&at).unwrap();
                        file.set_modified(old).unwrap();
                    }
                }
            }
        }
        let has = |s: &Snapshot| {
            let commit = &s.commit.as_ref().unwrap().0;
            let mut git = git();
            git.current_dir(&repo).args(["cat-file", "-e", commit]);
            git.output().unwrap().status.success()
        };
        assert!(has(&one) && has(&two));
        forget(&root, &id("conv_1")).unwrap();
        assert!(!has(&one));
        assert_eq!(held(&root, &two), ["100644 a.txt"]);
        // The second's commit, tree and file are all there is.
        let all = ["cat-file", "--batch-all-objects", "--batch-check"];
        assert_eq!(run(&repo, &all).lines().count(), 3);
        // Again, when there is nothing left of it.
        forget(&root, &id("conv_1")).unwrap();
    }

    #[test]
    fn a_directory_that_is_no_repo_is_kept_without_what_it_ignores() {
        let (_tmp, root, work) = dirs();
        write(
            &work,
            &[
                (".gitignore", "*.log\n"),
                ("a.txt", "a"),
                ("b.log", "b"),
                ("id_rsa", "k"),
            ],
        );
        let s = snap(&root, "conv_1", &work);
        assert_eq!(held(&root, &s), ["100644 .gitignore", "100644 a.txt"]);
        assert_eq!(s.left_out, 1);
    }

    #[test]
    fn a_workspace_that_its_repo_ignores_is_still_kept() {
        let (_tmp, root, work) = dirs();
        write(
            &work,
            &[(".gitignore", "scratch/\n"), ("scratch/a.txt", "a")],
        );
        run(&work, &["init", "-q"]);
        let s = snap(&root, "conv_1", &work.join("scratch"));
        assert_eq!(held(&root, &s), ["100644 a.txt"]);
    }

    #[test]
    fn the_same_files_are_the_same_commit_and_each_conversation_has_a_ref() {
        let (_tmp, root, work) = dirs();
        write(&work, &[("a.txt", "a")]);
        let (one, two) = (snap(&root, "conv_1", &work), snap(&root, "conv_2", &work));
        assert_eq!(one, two);
        let format = "--format=%(refname)";
        let refs = run(&root.join("snapshots.git"), &["for-each-ref", format]);
        assert_eq!(refs, "refs/snapshots/conv_1\nrefs/snapshots/conv_2\n");
        // An empty workspace has a snapshot too: of no file.
        let empty = root.with_file_name("empty");
        fs::create_dir(&empty).unwrap();
        assert!(held(&root, &snap(&root, "conv_3", &empty)).is_empty());
    }

    #[test]
    fn a_workspace_that_holds_the_store_or_too_much_has_no_snapshot() {
        let (_tmp, root, work) = dirs();
        let s = snap(&root, "conv_1", root.parent().unwrap());
        assert_eq!(s.commit, None);
        assert_eq!(s.error.unwrap(), "the workspace holds eft's own store");
        // A file with a hole: it takes no room on the disk.
        let big = fs::File::create(work.join("big")).unwrap();
        big.set_len(MAX_BYTES + 1).unwrap();
        let s = snap(&root, "conv_2", &work);
        assert_eq!(
            s.error.unwrap(),
            "the workspace has more than 200 MB of files"
        );
        assert_eq!(run(&root.join("snapshots.git"), &["for-each-ref"]), "");
    }
}
