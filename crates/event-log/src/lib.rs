//! Log store (JSONL segments, hash chain), blobs, and subscriptions.
//!
//! The kernel is the only writer of a conversation log (docs/19). Storage is
//! the [`LogStore`] trait; [`JsonlStore`] is the local backend: append-only
//! JSONL segments, fsynced before an append is acknowledged, chained by the
//! SHA-256 of each line's raw bytes (F2). Payloads live in a [`BlobStore`]
//! next to the log (F1); [`LocalBlobStore`] keeps them as files. [`Log`]
//! publishes each durable append to [`Subscription`]s (docs/16).

use std::fmt::{self, Write as _};
use std::io;

use sha2::{Digest as _, Sha256};
use types::{Body, By, CallId, CandId, ConversationId, Digest, Event, Seq, Timestamp};

mod blobs;
mod jsonl;
mod stops;
mod subscribe;

pub use blobs::{BlobStore, Content, LocalBlobStore, redactions};
pub use jsonl::{Break, Integrity, JsonlStore, Problem, default_store};
pub use subscribe::{Log, Subscription, SubscriptionItem};

/// The name of the ledger's stream, in its events: what happened to each
/// candidate (docs/19). See [`JsonlStore::ledger`].
pub const LEDGER: &str = "ledger";

/// The name of the stream that the gate of training records in: the gate
/// windows that it read, what it measured of each candidate, and what it
/// showed when a window closed (docs/19). See [`JsonlStore::gate`].
pub const GATE: &str = "gate";

/// The name of the stream that has what was made from conversations to
/// train on, and what may not be read any more. See
/// [`JsonlStore::registry`].
pub const REGISTRY: &str = "registry";

/// What is between the id of a conversation and the rest of the id of a
/// sub-agent that it started. No id that eft makes has it otherwise.
const AGENT: &str = ".agent-";

/// The id of the `k`th sub-agent, from 1, that `call` of `parent` starts. It
/// says whose it is, so a list of conversations can leave it out, and who
/// deletes `parent` finds it.
pub fn agent_id(parent: &ConversationId, call: &CallId, k: u32) -> ConversationId {
    ConversationId(format!("{}{AGENT}{}-{k}", parent.0, call.0))
}

/// Whether `id` is of a sub-agent.
fn is_agent(id: &ConversationId) -> bool {
    id.0.contains(AGENT)
}

/// Storage for conversation logs: append-only, durable, read by seq.
///
/// Sequence numbers start at 1 and have no gaps (O2). `head` is 0 for a
/// conversation with no events.
pub trait LogStore {
    /// Take the lease on a conversation and get its fence. A conversation has
    /// at most one lease at a time, so it has one writer, even when the
    /// storage is shared (docs/19). Fails with [`Error::Leased`] while
    /// another holder has it. Each lease gets a larger fence than the last.
    fn acquire(&self, conversation: &ConversationId) -> Result<Fence>;

    /// Give up the lease. Appends with `fence` fail from now on.
    fn release(&self, conversation: &ConversationId, fence: Fence) -> Result<()>;

    /// Durable append; returns only after the event is safe. Never update, never delete.
    ///
    /// The store fills in `v`, `seq`, `conversation` and `prev`, and returns
    /// the event as stored. Fails with [`Error::StaleFence`] unless `fence` is
    /// the current lease's token.
    fn append(&self, conversation: &ConversationId, ev: EventDraft, fence: Fence) -> Result<Event>;

    /// Up to `limit` events with `seq >= start`, in order. Needs no lease.
    fn read(&self, conversation: &ConversationId, start: Seq, limit: u32) -> Result<Vec<Event>>;

    /// The seq of the last durable event, or 0 if there is none.
    fn head(&self, conversation: &ConversationId) -> Result<Seq>;
}

/// An event before the store numbers and chains it.
#[derive(Clone, Debug, PartialEq)]
pub struct EventDraft {
    pub ts: Timestamp,
    pub call: Option<CallId>,
    pub cand: Option<CandId>,
    pub by: By,
    pub body: Body,
}

/// A fencing token from a lease on one conversation. A later lease gets a
/// larger token; appends with an older one fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Fence(pub u64);

/// The `prev` of the line after `line`: `sha256:<hex>` of its raw bytes,
/// without the newline (F2).
pub fn line_digest(line: &[u8]) -> Digest {
    let hash = Sha256::digest(line);
    let mut s = String::with_capacity(7 + 64);
    s.push_str("sha256:");
    for b in hash.iter() {
        let _ = write!(s, "{b:02x}");
    }
    Digest(s)
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// Another holder has the lease on this conversation.
    Leased,
    /// The fence is not the token of a lease this store holds.
    StaleFence,
    /// The bytes were redacted, so the blob store won't keep them again.
    Redacted(Digest),
    /// The id can't be used as a directory name.
    InvalidConversation(String),
    /// Not a `sha256:<64 lowercase hex>` digest.
    InvalidDigest(String),
    /// The store is not as it should be: a file it wrote (a log line, the
    /// head or lease file, a redaction marker) was changed, or the log lacks
    /// events that were published. Also an event that can't be serialized.
    Corrupt(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "i/o: {e}"),
            Error::Leased => f.write_str("the conversation is leased by another writer"),
            Error::StaleFence => f.write_str("stale fence: this writer no longer holds the lease"),
            Error::InvalidConversation(id) => write!(f, "invalid conversation id `{id}`"),
            Error::InvalidDigest(d) => write!(f, "invalid blob digest `{d}`"),
            Error::Redacted(d) => write!(f, "blob `{}` was redacted", d.0),
            Error::Corrupt(what) => write!(f, "corrupt store: {what}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
