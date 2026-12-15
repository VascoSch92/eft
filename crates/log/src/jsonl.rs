//! The local backend: JSONL segments on the file system.
//!
//! ```text
//! <root>/conversations/<id>/
//!   log/00000000000000000001.jsonl   segment, named by its first seq
//!   log/00000000000000000001.idx     cache: one u64 LE byte offset per line
//!   head                             {"seq":…,"hash":"sha256:…"} of the last line
//!   lease                            the last fencing token handed out
//! ```

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use types::{ConversationId, Digest, ENVELOPE_VERSION, Event, Seq};

use crate::{Error, EventDraft, Fence, LogStore, Result, line_digest};

/// Rotate a segment once it would grow past this size (~64 MiB, docs/19).
pub const DEFAULT_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;

/// `~/.eft/store`, or `None` if `HOME` is not set.
pub fn default_root() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".eft").join("store"))
}

/// The local [`LogStore`]: one directory of JSONL segments per conversation.
///
/// A writer first takes the lease with [`JsonlStore::acquire`]. The lease is
/// an OS lock on the conversation's `lease` file, held until
/// [`JsonlStore::release`] or until the store is dropped or the process
/// dies. Each lease writes a larger token to that file; the token is the
/// [`Fence`].
pub struct JsonlStore {
    root: PathBuf,
    segment_bytes: u64,
    writers: Mutex<HashMap<ConversationId, Writer>>,
}

/// The state of a conversation this store holds the lease on.
struct Writer {
    /// Open and locked for as long as the lease is held.
    _lease: File,
    fence: Fence,
    dir: PathBuf,
    segment: File,
    segment_len: u64,
    /// `None` once a write to it failed; reads then fall back to scanning.
    index: Option<File>,
    last_seq: Seq,
    last_hash: Option<Digest>,
}

/// The result of [`JsonlStore::verify`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every line chains to the one before it, and the head file matches.
    Intact {
        head: Seq,
    },
    Broken(Break),
}

/// Where the chain breaks first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Break {
    pub seq: Seq,
    pub problem: Problem,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The line is not a JSON object with a `seq`.
    Unreadable,
    /// A line or segment holds `found` where `seq` belongs: a gap, a repeat or a reorder.
    WrongSeq { found: Seq },
    /// The line's bytes do not hash to what the next line's `prev`, or the
    /// head file, recorded: the line was changed.
    Edited,
    /// The head file names a later seq than the log holds: lines were cut off the end.
    Missing,
    /// The log has lines but no readable head file.
    NoHead,
}

/// The fields of a line that the chain needs.
#[derive(Deserialize)]
struct Link {
    seq: Seq,
    #[serde(default)]
    prev: Option<Digest>,
}

#[derive(Serialize, Deserialize)]
struct Head {
    seq: Seq,
    hash: Digest,
}

impl JsonlStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        JsonlStore {
            root: root.into(),
            segment_bytes: DEFAULT_SEGMENT_BYTES,
            writers: Mutex::new(HashMap::new()),
        }
    }

    /// Rotate segments at `bytes` instead of [`DEFAULT_SEGMENT_BYTES`].
    pub fn with_segment_bytes(mut self, bytes: u64) -> Self {
        self.segment_bytes = bytes;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Take the lease on a conversation and get its fence.
    ///
    /// Recovers the log first: an incomplete last line, never acknowledged,
    /// is cut off, and missing or stale `.idx` files are rebuilt. Fails with
    /// [`Error::Leased`] while any store, in this process or another, holds
    /// the lease.
    pub fn acquire(&self, conversation: &ConversationId) -> Result<Fence> {
        let dir = self.conversation_dir(conversation)?;
        let mut writers = self.writers();
        if writers.contains_key(conversation) {
            return Err(Error::Leased);
        }
        let log_dir = dir.join("log");
        fs::create_dir_all(&log_dir)?;
        sync_dir(&log_dir)?;
        sync_dir(&dir)?;
        sync_dir(&self.root.join("conversations"))?;

        let mut lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("lease"))?;
        match lease.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::Leased),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        let mut text = String::new();
        lease.read_to_string(&mut text)?;
        let last: u64 = match text.trim() {
            "" => 0,
            t => t
                .parse()
                .map_err(|_| Error::Corrupt(format!("lease token `{t}`")))?,
        };
        let fence = Fence(last + 1);
        lease.set_len(0)?;
        lease.seek(SeekFrom::Start(0))?;
        lease.write_all(format!("{}\n", fence.0).as_bytes())?;
        lease.sync_all()?;

        let writer = recover(lease, fence, dir, &log_dir)?;
        writers.insert(conversation.clone(), writer);
        Ok(fence)
    }

    /// Give up the lease. Appends with `fence` fail from now on.
    pub fn release(&self, conversation: &ConversationId, fence: Fence) -> Result<()> {
        let mut writers = self.writers();
        match writers.get(conversation) {
            Some(w) if w.fence == fence => {
                writers.remove(conversation);
                Ok(())
            }
            _ => Err(Error::StaleFence),
        }
    }

    /// Re-hash the chain and check every seq, from the first line to the head file.
    ///
    /// Returns the first seq where the log breaks. An incomplete last line
    /// is ignored: it was never acknowledged.
    pub fn verify(&self, conversation: &ConversationId) -> Result<Verdict> {
        let dir = self.conversation_dir(conversation)?;
        let head = fs::read(dir.join("head"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Head>(&b).ok());
        let segments = segments(&dir.join("log"))?;
        let broken = |seq, problem| Ok(Verdict::Broken(Break { seq, problem }));

        let mut expected: Seq = 1;
        let mut prev: Option<Digest> = None;
        let mut buf = Vec::new();
        for (i, (first, path)) in segments.iter().enumerate() {
            if *first != expected {
                return broken(expected, Problem::WrongSeq { found: *first });
            }
            let mut reader = BufReader::new(File::open(path)?);
            loop {
                match read_line(&mut reader, &mut buf)? {
                    Line::Eof => break,
                    Line::Partial if i + 1 == segments.len() => break,
                    Line::Partial => return broken(expected, Problem::Unreadable),
                    Line::Complete => {}
                }
                let Ok(link) = serde_json::from_slice::<Link>(&buf) else {
                    return broken(expected, Problem::Unreadable);
                };
                if link.seq != expected {
                    return broken(expected, Problem::WrongSeq { found: link.seq });
                }
                if link.prev != prev {
                    // This line recorded a different hash for the one before it.
                    return broken(expected.saturating_sub(1).max(1), Problem::Edited);
                }
                let hash = line_digest(&buf);
                if let Some(h) = &head
                    && h.seq == expected
                    && h.hash != hash
                {
                    return broken(expected, Problem::Edited);
                }
                prev = Some(hash);
                expected += 1;
            }
        }
        let last = expected - 1;
        match head {
            None if last == 0 => Ok(Verdict::Intact { head: 0 }),
            None => broken(last, Problem::NoHead),
            Some(h) if h.seq > last => broken(last + 1, Problem::Missing),
            Some(_) => Ok(Verdict::Intact { head: last }),
        }
    }

    fn writers(&self) -> MutexGuard<'_, HashMap<ConversationId, Writer>> {
        self.writers.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn conversation_dir(&self, conversation: &ConversationId) -> Result<PathBuf> {
        let id = &conversation.0;
        let ok = !id.is_empty()
            && id.len() <= 200
            && !id.starts_with('.')
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
        if !ok {
            return Err(Error::InvalidConversation(id.clone()));
        }
        Ok(self.root.join("conversations").join(id))
    }

    fn rotate(&self, w: &mut Writer, first: Seq) -> Result<()> {
        let log_dir = w.dir.join("log");
        let segment = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(segment_path(&log_dir, first))?;
        sync_dir(&log_dir)?;
        w.segment = segment;
        w.segment_len = 0;
        w.index = File::create(index_path(&log_dir, first)).ok();
        Ok(())
    }

    fn write(&self, w: &mut Writer, conversation: &ConversationId, ev: EventDraft) -> Result<Seq> {
        let seq = w.last_seq + 1;
        let event = Event {
            v: ENVELOPE_VERSION,
            seq,
            ts: ev.ts,
            conversation: conversation.clone(),
            call: ev.call,
            cand: ev.cand,
            by: ev.by,
            body: ev.body,
            prev: w.last_hash.clone(),
        };
        let mut line = serde_json::to_vec(&event).map_err(|e| Error::Corrupt(e.to_string()))?;
        let hash = line_digest(&line);
        line.push(b'\n');

        if w.segment_len > 0 && w.segment_len + line.len() as u64 > self.segment_bytes {
            self.rotate(w, seq)?;
        }
        w.segment.write_all(&line)?;
        w.segment.sync_data()?;

        // Durable: everything below is a cache or a summary of the log.
        if let Some(index) = &mut w.index
            && index.write_all(&w.segment_len.to_le_bytes()).is_err()
        {
            w.index = None;
        }
        w.segment_len += line.len() as u64;
        w.last_seq = seq;
        w.last_hash = Some(hash);
        let _ = write_head(&w.dir, seq, w.last_hash.as_ref(), false);
        Ok(seq)
    }
}

impl LogStore for JsonlStore {
    fn append(&self, conversation: &ConversationId, ev: EventDraft, fence: Fence) -> Result<Seq> {
        let mut writers = self.writers();
        let w = match writers.get_mut(conversation) {
            Some(w) if w.fence == fence => w,
            _ => return Err(Error::StaleFence),
        };
        let result = self.write(w, conversation, ev);
        if matches!(result, Err(Error::Io(_))) {
            // The segment may hold part of a line, or an fsync failed: drop the
            // lease, so the next writer recovers the log before appending.
            writers.remove(conversation);
        }
        result
    }

    fn read(&self, conversation: &ConversationId, start: Seq, limit: u32) -> Result<Vec<Event>> {
        let log_dir = self.conversation_dir(conversation)?.join("log");
        let start = start.max(1);
        let limit = limit as usize;
        let segments = segments(&log_dir)?;
        let from = segments
            .partition_point(|(first, _)| *first <= start)
            .saturating_sub(1);
        let mut out = Vec::new();
        let mut buf = Vec::new();
        for (i, (first, path)) in segments.iter().enumerate().skip(from) {
            if out.len() >= limit {
                break;
            }
            let mut file = File::open(path)?;
            let offset = if i == from && start > *first {
                index_lookup(&log_dir, *first, start, &mut file).unwrap_or(0)
            } else {
                0
            };
            file.seek(SeekFrom::Start(offset))?;
            let mut reader = BufReader::new(file);
            while out.len() < limit && read_line(&mut reader, &mut buf)? == Line::Complete {
                let link: Link = serde_json::from_slice(&buf).map_err(|e| corrupt(path, e))?;
                if link.seq < start {
                    continue;
                }
                out.push(serde_json::from_slice(&buf).map_err(|e| corrupt(path, e))?);
            }
        }
        Ok(out)
    }

    fn head(&self, conversation: &ConversationId) -> Result<Seq> {
        let log_dir = self.conversation_dir(conversation)?.join("log");
        for (_, path) in segments(&log_dir)?.iter().rev() {
            if let Some(line) = last_line(path)? {
                let link: Link = serde_json::from_slice(&line).map_err(|e| corrupt(path, e))?;
                return Ok(link.seq);
            }
        }
        Ok(0)
    }
}

/// Cut off an incomplete last line, rebuild `.idx` files, rewrite the head
/// file, and open the last segment for appending.
fn recover(lease: File, fence: Fence, dir: PathBuf, log_dir: &Path) -> Result<Writer> {
    let mut segments = segments(log_dir)?;
    for pair in segments.windows(2) {
        let (first, next) = (pair[0].0, pair[1].0);
        if next <= first {
            return Err(Error::Corrupt(format!("segment {next} after {first}")));
        }
        let index = index_path(log_dir, first);
        let ok = fs::metadata(&index).is_ok_and(|m| m.len() == (next - first) * 8);
        if !ok {
            let scan = scan(&pair[0].1, first)?;
            write_index(&index, &scan.offsets)?;
        }
    }

    let (first, path, scan) = loop {
        let Some((first, path)) = segments.pop() else {
            let path = segment_path(log_dir, 1);
            File::create(&path)?;
            sync_dir(log_dir)?;
            break (1, path, Scan::default());
        };
        let scan = scan(&path, first)?;
        if scan.valid_len < fs::metadata(&path)?.len() {
            let file = OpenOptions::new().write(true).open(&path)?;
            file.set_len(scan.valid_len)?;
            file.sync_all()?;
        }
        if scan.offsets.is_empty() && !segments.is_empty() {
            // A segment created by a rotation whose first line never became durable.
            fs::remove_file(&path)?;
            let _ = fs::remove_file(index_path(log_dir, first));
            sync_dir(log_dir)?;
            continue;
        }
        if scan.offsets.is_empty() && first != 1 {
            return Err(Error::Corrupt(format!(
                "the only segment starts at seq {first}"
            )));
        }
        break (first, path, scan);
    };

    let index = index_path(log_dir, first);
    write_index(&index, &scan.offsets)?;
    let last_seq = first + scan.offsets.len() as u64 - 1;
    if let Some(hash) = &scan.last_hash {
        write_head(&dir, last_seq, Some(hash), true)?;
    }
    Ok(Writer {
        _lease: lease,
        fence,
        dir,
        segment: OpenOptions::new().append(true).open(&path)?,
        segment_len: scan.valid_len,
        index: OpenOptions::new().append(true).open(&index).ok(),
        last_seq,
        last_hash: scan.last_hash,
    })
}

#[derive(Default)]
struct Scan {
    /// Byte offset of each complete line.
    offsets: Vec<u64>,
    /// Bytes up to the end of the last complete line.
    valid_len: u64,
    last_hash: Option<Digest>,
}

/// Read a segment's complete lines and check that they are numbered from `first`.
fn scan(path: &Path, first: Seq) -> Result<Scan> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut buf = Vec::new();
    let mut scan = Scan::default();
    while read_line(&mut reader, &mut buf)? == Line::Complete {
        let link: Link = serde_json::from_slice(&buf).map_err(|e| corrupt(path, e))?;
        let expected = first + scan.offsets.len() as u64;
        if link.seq != expected {
            return Err(Error::Corrupt(format!(
                "{}: seq {} where {expected} belongs",
                path.display(),
                link.seq
            )));
        }
        scan.offsets.push(scan.valid_len);
        scan.valid_len += buf.len() as u64 + 1;
        scan.last_hash = Some(line_digest(&buf));
    }
    Ok(scan)
}

#[derive(Debug, PartialEq, Eq)]
enum Line {
    Complete,
    /// Bytes without a final newline: a write that never finished.
    Partial,
    Eof,
}

/// Read one line into `buf`, without its newline.
fn read_line(reader: &mut impl BufRead, buf: &mut Vec<u8>) -> io::Result<Line> {
    buf.clear();
    if reader.read_until(b'\n', buf)? == 0 {
        return Ok(Line::Eof);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        Ok(Line::Complete)
    } else {
        Ok(Line::Partial)
    }
}

/// The last complete line of a file, without its newline.
fn last_line(path: &Path) -> io::Result<Option<Vec<u8>>> {
    const CHUNK: u64 = 8192;
    let mut file = File::open(path)?;
    let mut pos = file.metadata()?.len();
    let mut tail: Vec<u8> = Vec::new();
    loop {
        if let Some(end) = tail.iter().rposition(|&b| b == b'\n') {
            if let Some(start) = tail[..end].iter().rposition(|&b| b == b'\n') {
                return Ok(Some(tail[start + 1..end].to_vec()));
            }
            if pos == 0 {
                tail.truncate(end);
                return Ok(Some(tail));
            }
        } else if pos == 0 {
            return Ok(None);
        }
        let n = pos.min(CHUNK);
        pos -= n;
        let mut chunk = vec![0; n as usize];
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut chunk)?;
        chunk.extend_from_slice(&tail);
        tail = chunk;
    }
}

/// The byte offset of `seq` in the segment starting at `first`, if its
/// `.idx` has it and the line there really is `seq`. Any doubt gives `None`.
fn index_lookup(log_dir: &Path, first: Seq, seq: Seq, segment: &mut File) -> Option<u64> {
    let mut index = File::open(index_path(log_dir, first)).ok()?;
    index.seek(SeekFrom::Start((seq - first) * 8)).ok()?;
    let mut bytes = [0; 8];
    index.read_exact(&mut bytes).ok()?;
    let offset = u64::from_le_bytes(bytes);
    segment.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = Vec::new();
    let mut reader = BufReader::new(&mut *segment);
    if read_line(&mut reader, &mut buf).ok()? != Line::Complete {
        return None;
    }
    let link: Link = serde_json::from_slice(&buf).ok()?;
    (link.seq == seq).then_some(offset)
}

fn write_index(path: &Path, offsets: &[u64]) -> io::Result<()> {
    let bytes: Vec<u8> = offsets.iter().flat_map(|o| o.to_le_bytes()).collect();
    fs::write(path, bytes)
}

/// Replace the head file. `durable` also fsyncs it; after an append it is
/// not, because the log line already is and recovery rewrites the head.
fn write_head(dir: &Path, seq: Seq, hash: Option<&Digest>, durable: bool) -> io::Result<()> {
    let Some(hash) = hash else { return Ok(()) };
    let mut text = serde_json::to_vec(&Head {
        seq,
        hash: hash.clone(),
    })
    .map_err(io::Error::other)?;
    text.push(b'\n');
    let tmp = dir.join("head.tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(&text)?;
    if durable {
        file.sync_all()?;
    }
    fs::rename(&tmp, dir.join("head"))?;
    if durable {
        sync_dir(dir)?;
    }
    Ok(())
}

/// Segments of a log, sorted by first seq. A missing directory has none.
fn segments(log_dir: &Path) -> io::Result<Vec<(Seq, PathBuf)>> {
    let entries = match fs::read_dir(log_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")) else {
            continue;
        };
        if stem.len() == 20
            && stem.bytes().all(|b| b.is_ascii_digit())
            && let Ok(first) = stem.parse()
        {
            out.push((first, entry.path()));
        }
    }
    out.sort();
    Ok(out)
}

fn segment_path(log_dir: &Path, first: Seq) -> PathBuf {
    log_dir.join(format!("{first:020}.jsonl"))
}

fn index_path(log_dir: &Path, first: Seq) -> PathBuf {
    log_dir.join(format!("{first:020}.idx"))
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn corrupt(path: &Path, e: serde_json::Error) -> Error {
    Error::Corrupt(format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use types::{Body, By, ConversationState};

    use super::*;

    #[test]
    fn reads_use_the_index() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = JsonlStore::new(dir.path());
        let conv = ConversationId("c".into());
        let fence = store.acquire(&conv).unwrap();
        for step in 0..5 {
            let ev = EventDraft {
                ts: "2026-12-03T10:15:02.123Z".into(),
                call: None,
                cand: None,
                by: By::Kernel,
                body: Body::ConversationState(ConversationState::Running { step }),
            };
            store.append(&conv, ev, fence).unwrap();
        }
        let log_dir = dir.path().join("conversations/c/log");
        let mut segment = File::open(segment_path(&log_dir, 1)).unwrap();
        let text = fs::read_to_string(segment_path(&log_dir, 1)).unwrap();
        let offset = text.match_indices('\n').nth(2).unwrap().0 as u64 + 1;
        assert_eq!(index_lookup(&log_dir, 1, 4, &mut segment), Some(offset));
        assert_eq!(index_lookup(&log_dir, 1, 6, &mut segment), None);
    }
}
