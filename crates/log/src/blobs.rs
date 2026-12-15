//! Content-addressed payloads, next to the log (F1), and their redaction (F4).
//!
//! ```text
//! <root>/blobs/sha256/ab/cd/abcd…   raw bytes, named by the SHA-256 of the bytes
//! ```

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use types::{BlobRef, Body, By, ConversationId, Digest, Redacted, Seq};

use crate::jsonl::sync_dir;
use crate::{Error, EventDraft, Fence, LogStore, Result, line_digest};

/// Storage for payloads, addressed by the SHA-256 of their bytes.
pub trait BlobStore {
    /// Store `bytes` once; storing the same bytes again only returns the same ref.
    fn put(&self, bytes: &[u8]) -> Result<BlobRef>;

    /// The bytes of a blob, or `None` if it is gone: redacted, or never stored.
    fn get(&self, blob: &Digest) -> Result<Option<Vec<u8>>>;

    /// Delete a blob and record why (F4): appends a `redacted` event to
    /// `conversation` with `fence`, then deletes the bytes. Returns the
    /// event's seq. The log line comes first, so a crash in between leaves a
    /// record and a blob that replay already treats as gone.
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
}

impl LocalBlobStore {
    /// `root` is the store root, the same one the [`crate::JsonlStore`] uses.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        LocalBlobStore { root: root.into() }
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
}

impl BlobStore for LocalBlobStore {
    fn put(&self, bytes: &[u8]) -> Result<BlobRef> {
        let blob = BlobRef {
            blob: line_digest(bytes),
            size: bytes.len() as u64,
        };
        let path = self.path(&blob.blob)?;
        if path.exists() {
            return Ok(blob);
        }
        let dir = path.parent().expect("a blob path has a parent");
        fs::create_dir_all(dir)?;
        // Write aside and rename, so a blob is either whole or absent.
        let tmp = temp_path(dir);
        let result = write_durably(&tmp, bytes).and_then(|()| fs::rename(&tmp, &path));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result?;
        sync_dir(dir)?;
        Ok(blob)
    }

    fn get(&self, blob: &Digest) -> Result<Option<Vec<u8>>> {
        match fs::read(self.path(blob)?) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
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
        let seq = log.append(conversation, event, fence)?;
        match fs::remove_file(&path) {
            Ok(()) => sync_dir(path.parent().expect("a blob path has a parent"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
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
    /// A `redacted` event in the conversation names this blob.
    Redacted {
        reason: String,
    },
    /// Not in the blob store, with no `redacted` event: deleted some other way,
    /// or redacted through another conversation that shares it.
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
                None => match blobs.get(&blob.blob)? {
                    Some(bytes) => Content::Present(bytes),
                    None => Content::Missing,
                },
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
