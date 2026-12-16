//! Content-addressed payloads, next to the log (F1), and their redaction (F4).
//!
//! ```text
//! <root>/blobs/sha256/ab/cd/abcd…            raw bytes, named by the SHA-256 of the bytes
//! <root>/blobs/sha256/ab/cd/abcd….redacted   left in their place by a redaction
//! ```
//!
//! Blobs are shared by every conversation that stores the same bytes, so a
//! redaction removes them for all of those conversations. The marker tells
//! each of them why. It is a cache: the `redacted` events in the logs hold
//! the same facts (F6).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use types::{BlobRef, Body, By, ConversationId, Digest, Redacted, Seq};

use crate::jsonl::sync_dir;
use crate::{Error, EventDraft, Fence, LogStore, Result, line_digest};

/// Storage for payloads, addressed by the SHA-256 of their bytes.
pub trait BlobStore {
    /// Store `bytes` once; storing the same bytes again only returns the same ref.
    /// Fails with [`Error::Redacted`] if these bytes were redacted, so
    /// redacted content can't come back.
    fn put(&self, bytes: &[u8]) -> Result<BlobRef>;

    /// A blob's bytes, or why they are gone: redacted (through any
    /// conversation), or missing.
    fn get(&self, blob: &Digest) -> Result<Content>;

    /// Like [`get`](BlobStore::get), but at most the first `max` bytes, for a
    /// reader that needs no more.
    fn get_prefix(&self, blob: &Digest, max: usize) -> Result<Content> {
        Ok(match self.get(blob)? {
            Content::Present(mut bytes) => {
                bytes.truncate(max);
                Content::Present(bytes)
            }
            other => other,
        })
    }

    /// Delete a blob and record why (F4): appends a `redacted` event to
    /// `conversation` with `fence`, marks the blob redacted for every
    /// conversation that shares it, then deletes the bytes. Returns the
    /// event's seq. The log line comes first, so a crash after it leaves a
    /// record and a blob that replay of this conversation already treats as
    /// gone; running `redact` again finishes the job.
    fn redact(
        &self,
        log: &dyn LogStore,
        conversation: &ConversationId,
        fence: Fence,
        ts: String,
        blob: &Digest,
        reason: &str,
    ) -> Result<Seq>;
}

/// The local [`BlobStore`]: one file per blob under `<root>/blobs/sha256/`.
pub struct LocalBlobStore {
    root: PathBuf,
    /// Tests set this to run between `put`'s check for a redaction and its write.
    #[cfg(test)]
    before_write: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl LocalBlobStore {
    /// `root` is the store root, the same one the [`crate::JsonlStore`] uses.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        LocalBlobStore {
            root: root.into(),
            #[cfg(test)]
            before_write: std::sync::Mutex::new(None),
        }
    }

    /// Where a blob's bytes live: `<root>/blobs/sha256/ab/cd/abcd…`.
    pub fn path(&self, blob: &Digest) -> Result<PathBuf> {
        let hex = blob
            .0
            .strip_prefix("sha256:")
            .filter(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .ok_or_else(|| Error::InvalidDigest(blob.0.clone()))?;
        Ok(self
            .root
            .join("blobs/sha256")
            .join(&hex[..2])
            .join(&hex[2..4])
            .join(hex))
    }

    /// Where tests make a redaction race a `put`.
    fn race_point(&self) {
        #[cfg(test)]
        if let Some(f) = self.before_write.lock().unwrap().take() {
            f();
        }
    }
}

impl BlobStore for LocalBlobStore {
    fn put(&self, bytes: &[u8]) -> Result<BlobRef> {
        let blob = BlobRef {
            blob: line_digest(bytes),
            size: bytes.len() as u64,
        };
        let path = self.path(&blob.blob)?;
        if marker_path(&path).exists() {
            return Err(Error::Redacted(blob.blob));
        }
        if !path.exists() {
            self.race_point();
            write_file(&path, bytes)?;
        }
        // A redaction that ran since the check above may have deleted the
        // bytes before they were written: take them back.
        if marker_path(&path).exists() {
            remove(&path)?;
            return Err(Error::Redacted(blob.blob));
        }
        Ok(blob)
    }

    fn get(&self, blob: &Digest) -> Result<Content> {
        let path = self.path(blob)?;
        if let Some(marker) = read_marker(&path)? {
            return Ok(Content::Redacted {
                reason: marker.reason,
            });
        }
        match fs::read(&path) {
            Ok(bytes) => Ok(Content::Present(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Content::Missing),
            Err(e) => Err(e.into()),
        }
    }

    fn get_prefix(&self, blob: &Digest, max: usize) -> Result<Content> {
        let path = self.path(blob)?;
        if let Some(marker) = read_marker(&path)? {
            return Ok(Content::Redacted {
                reason: marker.reason,
            });
        }
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Content::Missing),
            Err(e) => return Err(e.into()),
        };
        let mut bytes = Vec::new();
        file.take(max as u64).read_to_end(&mut bytes)?;
        Ok(Content::Present(bytes))
    }

    fn redact(
        &self,
        log: &dyn LogStore,
        conversation: &ConversationId,
        fence: Fence,
        ts: String,
        blob: &Digest,
        reason: &str,
    ) -> Result<Seq> {
        let path = self.path(blob)?;
        let event = EventDraft {
            ts,
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::Redacted(Redacted {
                blob: blob.clone(),
                reason: reason.to_owned(),
            }),
        };
        let seq = log.append(conversation, event, fence)?.seq;
        let marker = marker_path(&path);
        if !marker.exists() {
            let marker_bytes = serde_json::to_vec(&Marker {
                reason: reason.to_owned(),
                conversation: conversation.clone(),
                seq,
            })
            .expect("a marker serializes");
            write_file(&marker, &marker_bytes)?;
        }
        remove(&path)?;
        Ok(seq)
    }
}

/// A payload of a conversation, as replay finds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payload {
    /// The event that references it.
    pub seq: Seq,
    pub blob: BlobRef,
    pub content: Content,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Present(Vec<u8>),
    /// Redacted: a `redacted` event in this conversation names the blob, or
    /// another conversation that shares it redacted it.
    Redacted {
        reason: String,
    },
    /// Not in the blob store and never redacted: deleted some other way, or
    /// never stored.
    Missing,
}

impl Content {
    pub fn is_gone(&self) -> bool {
        !matches!(self, Content::Present(_))
    }
}

/// Walk a conversation and resolve every blob it references, in order.
///
/// A redacted or missing blob is reported as gone; it never stops the walk.
/// Blobs inside events of kinds this crate does not know are not resolved.
pub fn replay(
    log: &dyn LogStore,
    blobs: &dyn BlobStore,
    conversation: &ConversationId,
) -> Result<Vec<Payload>> {
    const BATCH: u32 = 1024;
    let mut events = Vec::new();
    loop {
        let batch = log.read(conversation, events.len() as Seq + 1, BATCH)?;
        let done = batch.len() < BATCH as usize;
        events.extend(batch);
        if done {
            break;
        }
    }
    let redacted: HashMap<&Digest, &str> = events
        .iter()
        .filter_map(|e| match &e.body {
            Body::Redacted(r) => Some((&r.blob, r.reason.as_str())),
            _ => None,
        })
        .collect();

    let mut out = Vec::new();
    for event in &events {
        for blob in blob_refs(&event.body) {
            let content = match redacted.get(&blob.blob) {
                Some(reason) => Content::Redacted {
                    reason: (*reason).to_owned(),
                },
                None => blobs.get(&blob.blob)?,
            };
            out.push(Payload {
                seq: event.seq,
                blob: blob.clone(),
                content,
            });
        }
    }
    Ok(out)
}

/// The payloads an event's body references.
fn blob_refs(body: &Body) -> Vec<&BlobRef> {
    match body {
        Body::InputUser(b) | Body::InputSteer(b) => vec![&b.message],
        Body::ModelRequest(b) => vec![&b.request],
        Body::ModelResponse(b) => vec![&b.response],
        Body::CallProposed(b) => vec![&b.args],
        Body::CallDeclared(b) => vec![&b.args],
        Body::CallResult(b) => vec![&b.output],
        Body::ConversationState(_)
        | Body::CallVote(_)
        | Body::CallState(_)
        | Body::TurnEnded(_)
        | Body::Redacted(_)
        | Body::Unknown { .. } => vec![],
    }
}

/// What a redaction leaves in place of the bytes: why, and which `redacted`
/// event recorded it.
#[derive(Serialize, Deserialize)]
struct Marker {
    reason: String,
    conversation: ConversationId,
    seq: Seq,
}

/// `<blob path>.redacted`.
fn marker_path(blob_path: &Path) -> PathBuf {
    blob_path.with_extension("redacted")
}

fn read_marker(blob_path: &Path) -> Result<Option<Marker>> {
    let path = marker_path(blob_path);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| Error::Corrupt(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Delete a blob's bytes, if they are there.
fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => sync_dir(path.parent().expect("a blob path has a parent"))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// Write aside, fsync and rename, so the file is either whole or absent.
fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().expect("a blob path has a parent");
    fs::create_dir_all(dir)?;
    let tmp = temp_path(dir);
    let result = write_durably(&tmp, bytes).and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;
    sync_dir(dir)?;
    Ok(())
}

fn temp_path(dir: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".tmp-{}-{n}", std::process::id()))
}

fn write_durably(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file: File = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsonlStore;

    #[test]
    fn a_put_racing_a_redaction_does_not_bring_the_bytes_back() {
        let dir = tempfile::TempDir::new().unwrap();
        let blobs = LocalBlobStore::new(dir.path());
        let blob = line_digest(b"a key");
        // `put` finds no marker, then this redaction runs before it writes.
        let (root, target) = (dir.path().to_owned(), blob.clone());
        *blobs.before_write.lock().unwrap() = Some(Box::new(move || {
            let log = JsonlStore::new(&root);
            let conv = ConversationId("c".into());
            let fence = log.acquire(&conv).unwrap();
            let ts = "2026-12-03T10:15:02.123Z".to_owned();
            LocalBlobStore::new(&root)
                .redact(&log, &conv, fence, ts, &target, "leaked")
                .unwrap();
        }));

        assert!(matches!(blobs.put(b"a key"), Err(Error::Redacted(d)) if d == blob));
        assert!(!blobs.path(&blob).unwrap().exists());
        assert_eq!(
            blobs.get(&blob).unwrap(),
            Content::Redacted {
                reason: "leaked".into()
            }
        );
    }
}
