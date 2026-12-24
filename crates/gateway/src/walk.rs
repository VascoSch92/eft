//! A listing and a search, walked by file descriptor.
//!
//! Between the moment a name is listed and the moment it is opened, what
//! it names can be replaced: a directory or a file by a link that leads
//! out, a file by a FIFO that never answers. So only the directory asked
//! for is opened by its path. Everything below it is opened from its
//! parent's descriptor, without following a link and without waiting, and
//! the open handle says what it is. A directory that is moved while it is
//! read is still read where it is.
//!
//! One gap stays, the one `read_file` has. The directory asked for is
//! opened by its path after the check that the path is canonical. A link
//! at its end is not followed, but a directory above it that is replaced
//! by a link between the check and the open is.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use kernel::Grant;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};

use crate::ignore::Ignore;
use crate::secret_names::may_hold_secret;
use crate::{
    DirEntry, EntryKind, LINE_LIMIT, Listing, Live, Match, Matches, Result, alive, failed,
};

/// How many bytes of one line a search holds at a time. A longer line is
/// searched in pieces of this size. It is also how much a search reads
/// between two checks of its grant.
const LINE_PIECE: u64 = 1 << 20;

/// How many bytes of a `.gitignore` a search reads.
const IGNORE_LIMIT: u64 = 1 << 20;

/// How many directories below the one searched a search goes down. Each
/// level holds a descriptor and a frame of the stack, and nothing else
/// bounds how deep a tree is when no path is used.
const DEPTH_LIMIT: usize = 100;

/// How a directory is opened, and a file: not through a link, and without
/// waiting, as the open of a FIFO would for a writer.
const DIR: OFlags = FILE.union(OFlags::DIRECTORY);
const FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

/// The entries of the directory at `path`: the first `limit` by name.
pub(crate) fn list(path: &str, limit: usize) -> Result<Listing> {
    let dir = rustix::fs::open(path, DIR, Mode::empty()).map_err(failed)?;
    let mut found = Listing::default();
    for (name, kind) in entries(&dir).map_err(failed)? {
        let name = name.to_string_lossy().into_owned();
        if may_hold_secret(&name) {
            found.hidden += 1;
        } else if found.entries.len() < limit {
            found.entries.push(DirEntry { name, kind });
        } else {
            found.more += 1;
        }
    }
    Ok(found)
}

/// The lines that contain `text` in the files below the directory at
/// `path`: the first `limit`.
pub(crate) fn search(
    live: &dyn Live,
    g: &Grant,
    path: &str,
    text: &[u8],
    limit: usize,
) -> Result<Matches> {
    let dir = rustix::fs::open(path, DIR, Mode::empty()).map_err(failed)?;
    let top = entries(&dir).map_err(failed)?;
    let mut search = Search {
        live,
        g,
        text,
        limit,
        ignores: Vec::new(),
        found: Matches::default(),
    };
    search.dir(&dir, "", top)?;
    Ok(search.found)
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
    /// Searches the open directory `dir`, whose entries are `entries` and
    /// whose path from the directory searched is `rel`. `Ok(false)` once
    /// the limit is passed. What can't be opened below it is skipped, and
    /// so is what lies deeper than [`DEPTH_LIMIT`].
    fn dir(
        &mut self,
        dir: &OwnedFd,
        rel: &str,
        entries: Vec<(OsString, EntryKind)>,
    ) -> Result<bool> {
        let ignore = entries
            .iter()
            .any(|(name, kind)| name == ".gitignore" && *kind == EntryKind::File)
            .then(|| open_file(dir, OsStr::new(".gitignore")))
            .flatten()
            .map_or_else(|| Ignore::parse(""), read_ignore);
        self.ignores.push((rel.into(), ignore));
        let mut go_on = true;
        for (name, kind) in entries {
            alive(self.live, self.g)?;
            let below = format!("{rel}{}", name.to_string_lossy());
            if may_hold_secret(&name.to_string_lossy()) {
                self.found.hidden += 1;
                continue;
            }
            // Only files and directories: a symlink is not followed. What
            // an entry was when it was listed only says how to open it.
            let is_dir = match kind {
                EntryKind::Dir => true,
                EntryKind::File => false,
                EntryKind::Symlink | EntryKind::Other => continue,
            };
            if self.ignored(&below, is_dir) {
                continue;
            }
            go_on = if !is_dir {
                match open_file(dir, &name) {
                    Some(file) => self.file(file, &below)?,
                    None => true,
                }
            } else if self.ignores.len() > DEPTH_LIMIT {
                true
            } else {
                let inside = rustix::fs::openat(dir, &name, DIR, Mode::empty())
                    .map_err(io::Error::from)
                    .and_then(|inside| Ok((self::entries(&inside)?, inside)));
                match inside {
                    Ok((entries, inside)) => self.dir(&inside, &format!("{below}/"), entries)?,
                    Err(_) => true,
                }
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

    /// Searches `file`, whose path from the directory searched is `rel`,
    /// line by line. `Ok(false)` once the limit is passed. A file with a
    /// NUL in what is read of it first is binary, as git tells it, and is
    /// skipped. The grant is checked once for each [`LINE_PIECE`] read, so
    /// a stop ends the search inside a file too (V5).
    fn file(&mut self, file: File, rel: &str) -> Result<bool> {
        let mut file = BufReader::new(file);
        if !file.fill_buf().is_ok_and(|head| !head.contains(&0)) {
            return Ok(true);
        }
        // What is searched now: a line, or a piece of one after the end of
        // the piece before it.
        let mut piece = Vec::new();
        // The start of the line, once it is longer than one piece.
        let mut head: Option<Vec<u8>> = None;
        let mut number = 1;
        // The line being read has matched in a piece before this one.
        let mut matched = false;
        let mut unchecked = 0;
        loop {
            let read = file.by_ref().take(LINE_PIECE).read_until(b'\n', &mut piece);
            let Ok(read @ 1..) = read else {
                return Ok(true);
            };
            unchecked += read as u64;
            if unchecked >= LINE_PIECE {
                alive(self.live, self.g)?;
                unchecked = 0;
            }
            if !matched && piece.windows(self.text.len()).any(|w| w == self.text) {
                if self.found.matches.len() == self.limit {
                    self.found.cut = true;
                    return Ok(false);
                }
                matched = true;
                self.found.matches.push(Match {
                    path: rel.into(),
                    line: number,
                    text: shown(head.as_deref().unwrap_or(&piece)),
                });
            }
            if piece.ends_with(b"\n") {
                number += 1;
                matched = false;
                head = None;
                piece.clear();
            } else {
                // The line goes on. Keep its start, which is what a match
                // in it shows, with room for a character cut at the limit.
                // And keep the end of this piece: the text may lie across
                // this piece and the next.
                head.get_or_insert_with(|| piece[..piece.len().min(LINE_LIMIT + 4)].to_vec());
                let kept = piece.len().min(self.text.len() - 1);
                piece.drain(..piece.len() - kept);
            }
        }
    }
}

/// The regular files of the directory `below` under `root`, each by its
/// name and open. Only `root` is opened by its path. The directories
/// below it and each file are opened from their parent's descriptor,
/// without following a link: what was left there by a program that is not
/// trusted is read where it is, and a link that leads out is no file.
pub fn files_in(root: &Path, below: &[&str]) -> io::Result<Vec<(OsString, File)>> {
    let mut dir = rustix::fs::open(root, DIR, Mode::empty())?;
    for name in below {
        dir = rustix::fs::openat(&dir, *name, DIR, Mode::empty())?;
    }
    let mut files = Vec::new();
    for (name, _) in entries(&dir)? {
        if let Some(file) = open_file(&dir, &name) {
            files.push((name, file));
        }
    }
    Ok(files)
}

/// How much of a workspace is copied, in bytes and in files.
const COPY_LIMIT: u64 = 256 << 20;
const COPY_FILES: usize = 100_000;

/// What a run left in the workspace at `root`: every regular file, to be
/// copied into another one. A link is left out, wherever it leads, and so is
/// what can't be opened, has a name that is not UTF-8 or lies deeper than
/// [`DEPTH_LIMIT`]: a program that is not trusted made these. An error says
/// that there is too much, or that reading failed.
pub fn left_in(root: &Path) -> Result<Vec<crate::File>> {
    let mut left = Vec::new();
    let mut size = 0;
    let dir = rustix::fs::open(root, DIR, Mode::empty()).map_err(failed)?;
    copy(&dir, "", 0, &mut size, &mut left)?;
    Ok(left)
}

fn copy(
    dir: &OwnedFd,
    rel: &str,
    depth: usize,
    size: &mut u64,
    left: &mut Vec<crate::File>,
) -> Result<()> {
    for (name, kind) in entries(dir).map_err(failed)? {
        let Some(path) = name.to_str().map(|name| format!("{rel}{name}")) else {
            continue;
        };
        if kind == EntryKind::Dir && depth < DEPTH_LIMIT {
            if let Ok(inside) = rustix::fs::openat(dir, &name, DIR, Mode::empty()) {
                copy(&inside, &format!("{path}/"), depth + 1, size, left)?;
            }
        } else if kind == EntryKind::File
            && let Some(file) = open_file(dir, &name)
        {
            let about = file.metadata().map_err(failed)?;
            let mut data = Vec::new();
            let mut most = file.take(COPY_LIMIT + 1 - *size);
            *size += most.read_to_end(&mut data).map_err(failed)? as u64;
            if *size > COPY_LIMIT || left.len() == COPY_FILES {
                let mib = COPY_LIMIT >> 20;
                return Err(failed(format!(
                    "the workspace holds more than {mib} MiB or {COPY_FILES} files"
                )));
            }
            left.push(crate::File {
                path,
                data,
                executable: about.permissions().mode() & 0o100 != 0,
                modified: about.modified().ok(),
            });
        }
    }
    Ok(())
}

/// The entries of the open directory `dir`, by name, and what each one
/// is, without following it.
fn entries(dir: &OwnedFd) -> io::Result<Vec<(OsString, EntryKind)>> {
    let mut entries = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let kind = match entry.file_type() {
            // Not every file system says what an entry is with its name.
            FileType::Unknown => rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
                .map_or(FileType::Unknown, |s| FileType::from_raw_mode(s.st_mode)),
            kind => kind,
        };
        let kind = match kind {
            FileType::Symlink => EntryKind::Symlink,
            FileType::Directory => EntryKind::Dir,
            FileType::RegularFile => EntryKind::File,
            _ => EntryKind::Other,
        };
        entries.push((OsStr::from_bytes(name.to_bytes()).to_owned(), kind));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

/// The regular file `name` in the open directory `dir`, if it is one and
/// can be opened. The open handle says what it is, so a link, a FIFO or a
/// directory put there since it was listed is left alone.
fn open_file(dir: &OwnedFd, name: &OsStr) -> Option<File> {
    let file = rustix::fs::openat(dir, name, FILE, Mode::empty()).ok()?;
    let kind = FileType::from_raw_mode(rustix::fs::fstat(&file).ok()?.st_mode);
    (kind == FileType::RegularFile).then(|| File::from(file))
}

/// The patterns of the `.gitignore` in `file`: those that can be read.
fn read_ignore(file: File) -> Ignore {
    let mut text = Vec::new();
    let _ = file.take(IGNORE_LIMIT).read_to_end(&mut text);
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
