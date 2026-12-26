//! The registry of training artifacts: what was made from which
//! conversation, and who may read it now (docs/17).
//!
//! ```text
//! <store>/registry/log/…            what was made, and what was revoked: a stream
//! <store>/registry/blobs/sha256/…   manifests, bodies and files
//! ```
//!
//! The blobs are not among those of the conversations, which a plugin of
//! the agent reads by their digest.
//!
//! All that is made from one conversation is a family. It lies in the window
//! that the conversation is in when it is read, so nothing here says a
//! window but for what you added yourself. The kernel says who may read what
//! ([`kernel::may_read`]).
//!
//! What a redaction or a deletion took a part of is revoked, with all that
//! was made from it. That is worked out from the conversation at each read:
//! there is no moment between the two.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use event_log::{
    BlobStore, Content, EventDraft, Fence, Integrity, JsonlStore, LocalBlobStore, LogStore,
    REGISTRY, line_digest, redactions,
};
use kernel::Reader;
use serde_json::{Value, json};
use types::{
    ArtifactKind, ArtifactMade, ArtifactRef, ArtifactRevoked, BlobRef, Body, By, Commit,
    ConversationId, Digest, Event, Family, Made, Seq, Timestamp, Window,
};

use crate::artifact::{
    BODIES, MAKES, Read, SCHEMA, TOO_LARGE, blobs_of, checked, content, events_in, show, sizes_in,
};
use crate::gate::{lease, now};
use crate::{Draft, Held, Maker, Manifest, Parent, Placed, SourceFile, Span};

/// How long to wait for another writer. One call can make 1,000 files, and
/// each is flushed to the disk: that took 9 s.
const WAIT: Duration = Duration::from_secs(60);

const TWO_SOURCES: &str = "they are not made from one source";

#[derive(Debug)]
pub enum ArtifactError {
    /// It is not there, it is held back, or it was revoked. The three are
    /// not told apart: a digest is no permission.
    Unavailable,
    /// What was asked can't be, by what the caller gave: why.
    Refused(String),
    /// Bytes are not what this digest says, or are gone. A search does not
    /// learn it.
    Changed(Digest),
    /// The store can't be read or written.
    Store(event_log::Error),
}

type Result<T> = std::result::Result<T, ArtifactError>;

use ArtifactError::{Changed, Refused, Unavailable};

impl fmt::Display for ArtifactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Unavailable => f.write_str("there is no such artifact to read"),
            Refused(why) => f.write_str(why),
            Changed(digest) => write!(f, "`{}` is not as it was written", digest.0),
            ArtifactError::Store(event_log::Error::Leased) => {
                f.write_str("another eft writes to the registry of artifacts: try it again")
            }
            ArtifactError::Store(e) => write!(f, "the store: {e}"),
        }
    }
}

impl std::error::Error for ArtifactError {}

impl From<event_log::Error> for ArtifactError {
    fn from(e: event_log::Error) -> ArtifactError {
        ArtifactError::Store(e)
    }
}

impl From<io::Error> for ArtifactError {
    fn from(e: io::Error) -> ArtifactError {
        ArtifactError::Store(e.into())
    }
}

/// The most that a plugin is shown of one blob, in bytes: a message or the
/// arguments of a call are whole in it.
const SHOWN: usize = 256 << 10;

/// Who reads, and where each conversation is now. The windows move, so
/// whoever reads later makes another one.
#[derive(Clone, Debug)]
pub struct Access {
    reader: Reader,
    windows: HashMap<ConversationId, Window>,
    /// The newest conversation that training could read, and when it began.
    shown: Option<(Timestamp, ConversationId)>,
}

impl Access {
    /// For a search, or what chooses for it. The gate's record says first
    /// that all in train and dev is shown, so that none of it is held back
    /// again. `placed` are the windows as they are with `held` held.
    pub fn search(held: &Held, placed: &[Placed]) -> std::result::Result<Access, crate::Error> {
        if let Some(newest) = placed.iter().rfind(|p| p.window < Window::Gate) {
            held.shows(newest)?;
        }
        Access::of(Reader::Search, held, placed)
    }

    /// For eft itself, to make and run what the recipe says, in any window.
    pub fn host(held: &Held, placed: &[Placed]) -> std::result::Result<Access, crate::Error> {
        Access::of(Reader::Host, held, placed)
    }

    fn of(
        reader: Reader,
        held: &Held,
        placed: &[Placed],
    ) -> std::result::Result<Access, crate::Error> {
        Ok(Access {
            reader,
            windows: placed.iter().map(|p| (p.id.clone(), p.window)).collect(),
            shown: held.shown()?,
        })
    }

    fn window(&self, family: &Family) -> Option<Window> {
        match family {
            Family::Conversation { conversation, .. } => self.windows.get(conversation).copied(),
            Family::Added { window, .. } => Some(*window),
        }
    }

    /// Whether a search can have read this family, also if it is gone.
    fn seen(&self, family: &Family) -> bool {
        let before = match family {
            Family::Conversation {
                conversation,
                began,
            } => {
                let shown = self.shown.as_ref();
                shown.is_some_and(|last| (*began, conversation) <= (last.0, &last.1))
            }
            Family::Added { .. } => false,
        };
        before || self.window(family).is_some_and(|w| w < Window::Gate)
    }

    /// `e`, as this reader may learn it.
    fn hide(&self, e: ArtifactError) -> ArtifactError {
        match e {
            Changed(_) if self.reader == Reader::Search => Unavailable,
            e => e,
        }
    }
}

/// What the stream says, read at once.
#[derive(Default)]
struct State {
    made: Vec<(Made, Family)>,
    /// Where each is in `made`.
    at: HashMap<Digest, usize>,
    revoked: HashSet<ConversationId>,
}

impl State {
    fn find(&self, digest: &Digest) -> Option<&(Made, Family)> {
        self.at.get(digest).map(|at| &self.made[*at])
    }

    fn revoked(&self, family: &Family) -> bool {
        matches!(family, Family::Conversation { conversation, .. }
            if self.revoked.contains(conversation))
    }
}

/// What one read worked out so far. It is not kept for the next one, which
/// has to see what was revoked since.
#[derive(Default)]
struct Known {
    /// `None` if something that it was made from is missing.
    alive: HashMap<Digest, Option<bool>>,
    logs: HashMap<ConversationId, Option<Rc<Log>>>,
}

/// A conversation, read once.
struct Log {
    lines: Vec<Vec<u8>>,
    events: Vec<Event>,
    /// Of each event, whether a blob of it was redacted: by an event of this
    /// log, also if the blob is there still, or by another conversation that
    /// has the same.
    gone: Vec<bool>,
}

impl Log {
    /// Where the events `first` to `last` are, as far as there are so many.
    fn part(&self, first: Seq, last: Seq) -> Range<usize> {
        let place =
            |n: Seq| usize::try_from(n).map_or(self.lines.len(), |n| n.min(self.lines.len()));
        let last = place(last);
        place(first.saturating_sub(1)).min(last)..last
    }

    fn snapshot(&self) -> Option<Commit> {
        match &self.events.first()?.body {
            Body::ConversationStarted(s) => s.snapshot.as_ref()?.commit.clone(),
            _ => None,
        }
    }
}

/// An artifact, read.
#[derive(Clone, Debug, PartialEq)]
pub struct Artifact {
    pub manifest: Manifest,
    /// JSON.
    pub body: String,
}

/// The files that an artifact has, or that a trajectory started from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Files {
    /// In the registry: [`Registry::read_file`] reads them.
    Kept(Vec<SourceFile>),
    /// In the store of the snapshots.
    Snapshot(Commit),
    /// Nothing says which files this trajectory started from.
    Unknown,
}

/// Where something that you add belongs.
#[derive(Clone, Debug)]
pub enum Origin {
    /// It has no source here: it starts a family of its own, in this window
    /// for good.
    Window(Window),
    /// The family of these.
    Parents(Vec<ArtifactRef>),
}

/// Where the fresh runs of the store at `root` have a store of their own each,
/// by their ids.
pub fn run_stores(root: &Path) -> PathBuf {
    root.join("runs/logs")
}

/// That of the run `id`.
pub fn run_store(root: &Path, id: &ConversationId) -> PathBuf {
    run_stores(root).join(&id.0)
}

/// The registry of one store.
pub struct Registry {
    root: PathBuf,
    stream: ConversationId,
    log: JsonlStore,
    blobs: LocalBlobStore,
    /// The conversations, and their blobs.
    conversations: JsonlStore,
    payloads: LocalBlobStore,
}

/// The registry, held to write in it.
struct Lock<'a>(&'a Registry, Fence);

impl Drop for Lock<'_> {
    fn drop(&mut self) {
        let _ = self.0.log.release(&self.0.stream, self.1);
    }
}

impl Lock<'_> {
    fn write(&self, by: By, body: Body) -> Result<()> {
        let draft = EventDraft {
            ts: now(),
            call: None,
            cand: None,
            by,
            body,
        };
        self.0.log.append(&self.0.stream, draft, self.1)?;
        Ok(())
    }
}

impl Registry {
    /// The registry of the store at `root`.
    pub fn open(root: &Path) -> Registry {
        Registry {
            root: root.into(),
            stream: ConversationId(REGISTRY.into()),
            log: JsonlStore::registry(root),
            blobs: LocalBlobStore::new(root.join(REGISTRY)),
            conversations: JsonlStore::new(root),
            payloads: LocalBlobStore::new(root),
        }
    }

    /// The store that it is the registry of.
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn lock(&self) -> Result<Lock<'_>> {
        Ok(Lock(self, lease(&self.log, &self.stream, WAIT)?))
    }

    fn state(&self) -> Result<State> {
        let mut state = State::default();
        for event in self.log.read(&self.stream, 1, u32::MAX)? {
            match event.body {
                Body::ArtifactMade(ArtifactMade { family, artifacts }) => {
                    for made in artifacts {
                        let digest = made.artifact.digest.clone();
                        state.at.insert(digest, state.made.len());
                        state.made.push((made, family.clone()));
                    }
                }
                Body::ArtifactRevoked(r) => {
                    state.revoked.insert(r.conversation);
                }
                _ => {}
            }
        }
        Ok(state)
    }

    /// The bytes that `blob` names.
    fn bytes(&self, blobs: &LocalBlobStore, blob: &Digest) -> Result<Vec<u8>> {
        match blobs.get(blob)? {
            Content::Present(bytes) if line_digest(&bytes) == *blob => Ok(bytes),
            _ => Err(Changed(blob.clone())),
        }
    }

    /// `None` if it was deleted.
    fn manifest(&self, digest: &Digest) -> Result<Option<Manifest>> {
        if self.blobs.get_prefix(digest, 0)? == Content::Missing {
            return Ok(None);
        }
        let bytes = self.bytes(&self.blobs, digest)?;
        let manifest = serde_json::from_slice(&bytes);
        manifest.map(Some).map_err(|_| Changed(digest.clone()))
    }

    fn redacted(&self, blob: &Digest) -> Result<bool> {
        let there = self.payloads.get_prefix(blob, 0)?;
        Ok(matches!(there, Content::Redacted { .. }))
    }

    /// Whether it may be read as far as redactions and deletions go: its
    /// own, and those of all that it was made from. `known` has what was
    /// worked out so far. That something is missing is an error, and does not
    /// say that it was revoked: a deletion writes that down first, and a
    /// redaction leaves a mark.
    fn alive(&self, state: &State, digest: &Digest, known: &mut Known) -> Result<bool> {
        if let Some(alive) = known.alive.get(digest) {
            return alive.ok_or(Unavailable);
        }
        let alive = self.is_alive(state, digest, known);
        let says = alive.as_ref().ok().copied();
        known.alive.insert(digest.clone(), says);
        alive
    }

    fn is_alive(&self, state: &State, digest: &Digest, known: &mut Known) -> Result<bool> {
        if state.find(digest).is_none_or(|m| state.revoked(&m.1)) {
            return Ok(false);
        }
        let manifest = self.manifest(digest)?.ok_or(Unavailable)?;
        for blob in manifest.blobs() {
            if self.redacted(&blob.blob)? {
                return Ok(false);
            }
        }
        // One that was revoked says more than one that is missing, and more
        // than the log: that of a run is deleted with what it was of.
        let mut missing = Ok(true);
        for parent in &manifest.parents {
            match self.alive(state, &parent.artifact.digest, known) {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                // The first has the reason.
                Err(e) => missing = missing.and(Err(e)),
            }
        }
        if let Some(span) = &manifest.recorded {
            let log = self.log_of(&span.conversation, span.run, known)?;
            let log = log.ok_or(Unavailable)?;
            let part = log.part(span.first, span.last);
            if log.gone[part.clone()].contains(&true) {
                return Ok(false);
            }
            if line_digest(&log.lines[part].join(&b'\n')) != span.lines {
                return Err(Changed(digest.clone()));
            }
        }
        missing
    }

    /// The log of a conversation, or of a `run`, as it is now. `None` if it is
    /// not there.
    fn log_of(&self, c: &ConversationId, run: bool, known: &mut Known) -> Result<Option<Rc<Log>>> {
        if let Some(log) = known.logs.get(c) {
            return Ok(log.clone());
        }
        let lines = match run {
            true => JsonlStore::new(run_store(&self.root, c)).read_raw(c, 1, u32::MAX)?,
            false => self.conversations.read_raw(c, 1, u32::MAX)?,
        };
        let parse = |line: &Vec<u8>| {
            serde_json::from_slice::<Event>(line).map_err(|_| Changed(line_digest(line)))
        };
        let events = lines.iter().map(parse).collect::<Result<Vec<_>>>()?;
        let redacted = redactions(&events);
        let (mut gone, mut asked) = (Vec::new(), HashMap::new());
        for event in &events {
            let mut any = false;
            for blob in blobs_of(std::slice::from_ref(event)) {
                any |= match asked.get(&blob) {
                    Some(gone) => *gone,
                    None => {
                        let gone = redacted.contains_key(&blob) || self.redacted(&blob)?;
                        asked.insert(blob, gone);
                        gone
                    }
                };
            }
            gone.push(any);
        }
        let log = (!lines.is_empty()).then(|| {
            Rc::new(Log {
                lines,
                events,
                gone,
            })
        });
        known.logs.insert(c.clone(), log.clone());
        Ok(log)
    }

    /// The first of `all` that may not be used: it was revoked, or it can't be
    /// read now. One that was never here may be.
    pub fn unusable<'a>(&self, all: &[&'a Digest]) -> Result<Option<&'a Digest>> {
        let state = self.state()?;
        let mut known = Known::default();
        for digest in all.iter().filter(|d| state.find(d).is_some()) {
            match self.alive(&state, digest, &mut known) {
                Ok(true) => {}
                Ok(false) | Err(Unavailable) => return Ok(Some(digest)),
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    /// Of each artifact that `all` names, whether it was made from the
    /// conversation `c`.
    pub fn made_from(&self, all: &[&Digest], c: &ConversationId) -> Result<Vec<bool>> {
        let state = self.state()?;
        let of = |digest: &&Digest| {
            let family = state.find(digest).map(|m| &m.1);
            matches!(family, Some(Family::Conversation { conversation, .. }) if conversation == c)
        };
        Ok(all.iter().map(of).collect())
    }

    /// Whether the reader may name `r` now, and its manifest.
    fn named(
        &self,
        state: &State,
        access: &Access,
        r: &ArtifactRef,
        known: &mut Known,
    ) -> Result<Manifest> {
        // Nothing is read of one that is held back: that an error came up
        // would say that it is there.
        let (_, family) = state.find(&r.digest).ok_or(Unavailable)?;
        if !kernel::may_name(access.reader, access.window(family)) {
            return Err(Unavailable);
        }
        self.living(state, r, known).map_err(|e| access.hide(e))
    }

    /// The manifest of `r`, if it was not revoked.
    fn living(&self, state: &State, r: &ArtifactRef, known: &mut Known) -> Result<Manifest> {
        let there = state.find(&r.digest).is_some_and(|m| m.0.artifact == *r);
        if !there || !self.alive(state, &r.digest, known)? {
            return Err(Unavailable);
        }
        self.manifest(&r.digest)?.ok_or(Unavailable)
    }

    /// The same if it may also see what is in it.
    fn readable(&self, access: &Access, r: &ArtifactRef, known: &mut Known) -> Result<Manifest> {
        self.readable_in(&self.state()?, access, r, known)
    }

    fn readable_in(
        &self,
        state: &State,
        access: &Access,
        r: &ArtifactRef,
        known: &mut Known,
    ) -> Result<Manifest> {
        let window = state.find(&r.digest).and_then(|m| access.window(&m.1));
        if !kernel::may_read(access.reader, window, r.kind == ArtifactKind::Verifier) {
            return Err(Unavailable);
        }
        self.named(state, access, r, known)
    }

    /// The artifacts of `kind` that are in `window` now, in the order they
    /// were made. One that can't be read, or is not as it was written, is
    /// left out: [`verify`](Registry::verify) says why.
    pub fn find(
        &self,
        access: &Access,
        window: Window,
        kind: ArtifactKind,
    ) -> Result<Vec<ArtifactRef>> {
        Ok(self.now()?.find(access, window, kind))
    }

    pub fn get(&self, access: &Access, r: &ArtifactRef) -> Result<Artifact> {
        self.now()?.get(access, r)
    }

    /// What it says at this moment, for a call that looks up many things.
    pub fn now(&self) -> Result<Now<'_>> {
        Ok(Now {
            registry: self,
            state: self.state()?,
            known: RefCell::default(),
        })
    }

    fn artifact(&self, manifest: Manifest) -> Result<Artifact> {
        let body = self.bytes(&self.blobs, &manifest.body.blob)?;
        let body = String::from_utf8(body).map_err(|_| Changed(manifest.body.blob.clone()))?;
        Ok(Artifact { manifest, body })
    }

    /// The events of the trajectory `r` from number `start` on, `limit` at
    /// most. The blobs that they refer to are as they were written.
    pub fn events(
        &self,
        access: &Access,
        r: &ArtifactRef,
        start: Seq,
        limit: u32,
    ) -> Result<Vec<Event>> {
        let mut known = Known::default();
        let manifest = self.readable(access, r, &mut known)?;
        self.events_checked(manifest, start, limit, &mut known)
            .map_err(|e| access.hide(e))
    }

    fn events_checked(
        &self,
        manifest: Manifest,
        start: Seq,
        limit: u32,
        known: &mut Known,
    ) -> Result<Vec<Event>> {
        let events = self.events_of(manifest.clone(), start, limit, known)?;
        let runs = self.runs_of(manifest)?;
        for blob in blobs_of(&events) {
            self.payload(&runs, &blob)?;
        }
        Ok(events)
    }

    /// The caller looked with the same `known` whether it may be read.
    fn events_of(
        &self,
        manifest: Manifest,
        start: Seq,
        limit: u32,
        known: &mut Known,
    ) -> Result<Vec<Event>> {
        // Nothing checked the events that something else says it has.
        if manifest.kind != ArtifactKind::Trajectory {
            return Err(Refused("it is no trajectory".into()));
        }
        let mut events = match &manifest.recorded {
            Some(span) => {
                let log = self.log_of(&span.conversation, span.run, known)?;
                let log = log.ok_or(Unavailable)?;
                let part = log.part(span.first.max(start), span.last);
                log.events[part]
                    .iter()
                    .take(limit as usize)
                    .cloned()
                    .collect()
            }
            None => {
                let body = self.artifact(manifest)?.body;
                let body: Value = serde_json::from_str(&body).unwrap_or_default();
                events_in(&body).map_err(Refused)?
            }
        };
        events.retain(|e| e.seq >= start);
        events.truncate(limit as usize);
        Ok(events)
    }

    /// The blobs of the fresh runs that `manifest` is of, or was made from.
    fn runs_of(&self, manifest: Manifest) -> Result<Vec<LocalBlobStore>> {
        let (mut runs, mut looked) = (Vec::new(), HashSet::new());
        let mut left = vec![manifest];
        while let Some(manifest) = left.pop() {
            if let Some(span) = manifest.recorded.filter(|span| span.run) {
                let root = run_store(&self.root, &span.conversation);
                runs.push(LocalBlobStore::new(&root));
            }
            for parent in manifest.parents {
                if looked.insert(parent.artifact.digest.clone()) {
                    left.extend(self.manifest(&parent.artifact.digest)?);
                }
            }
        }
        Ok(runs)
    }

    /// The bytes that an event names: those of a conversation, or of one of
    /// these runs.
    fn payload(&self, runs: &[LocalBlobStore], blob: &Digest) -> Result<Vec<u8>> {
        for blobs in [&self.payloads].into_iter().chain(runs) {
            if blobs.get_prefix(blob, 0)? != Content::Missing {
                return self.bytes(blobs, blob);
            }
        }
        Err(Changed(blob.clone()))
    }

    /// The same for a plugin: each event with its body as JSON, and next to
    /// the hash of each blob its text. They end after `bytes` of these, but
    /// with one event at least if there is one. A text of which `keep_back`
    /// says so is null.
    pub fn events_shown(
        &self,
        access: &Access,
        r: &ArtifactRef,
        start: Seq,
        limit: u32,
        bytes: usize,
        keep_back: &dyn Fn(&Event, &str) -> bool,
    ) -> Result<Vec<(Event, String)>> {
        let mut known = Known::default();
        let manifest = self.readable(access, r, &mut known)?;
        self.shown_of(manifest, start, limit, bytes, &mut known, keep_back)
            .map_err(|e| access.hide(e))
    }

    fn shown_of(
        &self,
        manifest: Manifest,
        start: Seq,
        limit: u32,
        bytes: usize,
        known: &mut Known,
        keep_back: &dyn Fn(&Event, &str) -> bool,
    ) -> Result<Vec<(Event, String)>> {
        let events = self.events_of(manifest.clone(), start, limit, known)?;
        let runs = self.runs_of(manifest)?;
        let (mut all, mut size) = (Vec::new(), 0);
        for event in events {
            if size >= bytes {
                break;
            }
            let body = self.shown(&runs, &event, keep_back)?;
            size += body.len();
            all.push((event, body));
        }
        Ok(all)
    }

    /// The body of an event of an artifact that may be read, with the text of
    /// what it refers to. The bytes are checked as a whole, and read now: one
    /// that was redacted since is not there.
    fn shown(
        &self,
        runs: &[LocalBlobStore],
        event: &Event,
        keep_back: &dyn Fn(&Event, &str) -> bool,
    ) -> Result<String> {
        let mut body = event.body.to_json();
        let body = body.as_mut().map_err(|e| Refused(e.to_string()))?;
        let most = match &event.body {
            // What it refers to is the plan, which is yours alone.
            Body::RunStarted(_) => return Ok(body.to_string()),
            // A call of the model has the whole conversation in it.
            Body::CallDeclared(call) if call.tool == agent_loop::MODEL_TOOL => 8 << 10,
            Body::ModelRequest(_) => 8 << 10,
            _ => SHOWN,
        };
        let read = |blob: &Digest, _| self.payload(runs, blob).map(Some);
        show(body, most, &read, &|text| keep_back(event, text))?;
        Ok(body.to_string())
    }

    /// The files of `r`, or those that it started from if it is a
    /// trajectory. An environment has only its own here, not those of what
    /// its `files_from` names.
    pub fn files(&self, access: &Access, r: &ArtifactRef) -> Result<Files> {
        let manifest = self.readable(access, r, &mut Known::default())?;
        self.files_of(manifest).map_err(|e| access.hide(e))
    }

    fn files_of(&self, manifest: Manifest) -> Result<Files> {
        let manifest = self.start(manifest)?;
        let files = match &manifest.recorded {
            Some(span) => span
                .snapshot
                .clone()
                .map_or(Files::Unknown, Files::Snapshot),
            None if manifest.kind == ArtifactKind::Trajectory && manifest.files.is_empty() => {
                Files::Unknown
            }
            None => Files::Kept(manifest.files.clone()),
        };
        Ok(files)
    }

    /// The manifest that says which files a trajectory started from: its own
    /// if it has files, or else that of what it was made from, up to the
    /// recorded one. All parents are of one conversation, so the first will
    /// do. What is no trajectory says it itself.
    fn start(&self, mut manifest: Manifest) -> Result<Manifest> {
        if manifest.kind != ArtifactKind::Trajectory {
            return Ok(manifest);
        }
        loop {
            let says = manifest.kind == ArtifactKind::Trajectory && !manifest.files.is_empty();
            if says || manifest.recorded.is_some() {
                return Ok(manifest);
            }
            let Some(parent) = manifest.parents.first() else {
                return Ok(manifest);
            };
            let parent = self.manifest(&parent.artifact.digest)?;
            manifest = parent.ok_or(Unavailable)?;
        }
    }

    /// Refuses artifacts that are not made from one source. One that was
    /// never here says nothing.
    pub fn one_source(&self, all: &[&Digest]) -> Result<()> {
        let state = self.state()?;
        let mut of = all.iter().filter_map(|digest| Some(&state.find(digest)?.1));
        let first = of.next();
        match of.all(|family| Some(family) == first) {
            true => Ok(()),
            false => Err(Refused(TWO_SOURCES.into())),
        }
    }

    /// Whether these bytes are something that was redacted in any
    /// conversation. They are not to be shown again, wherever they are.
    pub fn was_redacted(&self, bytes: &[u8]) -> Result<bool> {
        self.redacted(&line_digest(bytes))
    }

    /// Bytes of a file of `r`, from byte `start` on, `max` at most. Which
    /// files there are says [`files`](Registry::files).
    pub fn read_file(
        &self,
        access: &Access,
        r: &ArtifactRef,
        path: &str,
        start: u64,
        max: usize,
    ) -> Result<Vec<u8>> {
        let manifest = self.readable(access, r, &mut Known::default())?;
        self.file(&manifest, path, start, max)
            .map_err(|e| access.hide(e))
    }

    fn file(&self, manifest: &Manifest, path: &str, start: u64, max: usize) -> Result<Vec<u8>> {
        let manifest = self.start(manifest.clone())?;
        let file = manifest.files.iter().find(|f| f.path == path);
        let file = file.ok_or_else(|| Refused(format!("it has no file `{path}`")))?;
        let bytes = self.bytes(&self.blobs, &file.data.blob)?;
        let start = usize::try_from(start).unwrap_or(usize::MAX);
        Ok(bytes.into_iter().skip(start).take(max).collect())
    }

    /// As [`Now::case`].
    pub fn case(&self, access: &Access, case: [&ArtifactRef; 3]) -> Result<Window> {
        self.now()?.case(access, case)
    }

    /// Checks every byte of `r` and of all that it was made from, and that
    /// no line of the registry was changed.
    pub fn verify(&self, r: &ArtifactRef) -> Result<()> {
        if !matches!(self.log.verify(&self.stream)?, Integrity::Intact { .. }) {
            return Err(Changed(r.digest.clone()));
        }
        let state = self.state()?;
        let mut known = Known::default();
        let (mut left, mut looked) = (vec![r.clone()], HashSet::new());
        while let Some(r) = left.pop() {
            if !looked.insert(r.digest.clone()) {
                continue;
            }
            let manifest = self.living(&state, &r, &mut known)?;
            for blob in manifest.blobs() {
                self.bytes(&self.blobs, &blob.blob)?;
            }
            left.extend(manifest.parents.iter().map(|p| p.artifact.clone()));
            if manifest.recorded.is_some() {
                self.events_checked(manifest, 1, u32::MAX, &mut known)?;
            }
        }
        Ok(())
    }

    /// Events `first` to `last` of a conversation, as a trajectory. That is
    /// what all else is made from. It is not there if a part of it was
    /// redacted.
    pub fn record(&self, c: &ConversationId, first: Seq, last: Seq) -> Result<ArtifactRef> {
        let lock = self.lock()?;
        let state = self.state()?;
        let began = self.conversations.read(c, 1, 1)?;
        let began = began.first().ok_or(Unavailable)?.ts;
        let family = Family::Conversation {
            conversation: c.clone(),
            began,
        };
        if state.revoked(&family) {
            return Err(Unavailable);
        }
        let log = self.log_of(c, false, &mut Known::default())?;
        let log = log.ok_or(Unavailable)?;
        let part = log.part(first, last);
        if first == 0 || part.is_empty() || part.len() as u64 != last - first + 1 {
            return Err(Refused("the conversation has no such events".into()));
        }
        if log.gone[part.clone()].contains(&true) {
            return Err(Unavailable);
        }
        let span = Span {
            conversation: c.clone(),
            first,
            last,
            run: false,
            lines: line_digest(&log.lines[part].join(&b'\n')),
            // Before a later event the agent may have changed them.
            snapshot: (first == 1).then(|| log.snapshot()).flatten(),
        };
        let body = json!({
            "source": "recorded",
            "conversation": c,
            "first": first,
            "last": last,
        });
        let draft = Draft {
            kind: ArtifactKind::Trajectory,
            schema: SCHEMA,
            body: body.to_string(),
            files: vec![],
        };
        let how = How {
            of: Of::Family(family),
            recorded: Some(span),
            parents: vec![],
            maker: None,
        };
        let made = self.make(&lock, &state, how, vec![(draft, body)])?;
        Ok(made[0].clone())
    }

    /// The fresh run `run` of `case`, a task with an environment and a
    /// verifier, as a trajectory. It is of the family of its case, and is gone
    /// with it. Which version ran and on what plan is in its log.
    pub fn ran(
        &self,
        run: &ConversationId,
        case: &[ArtifactRef; 3],
        seed: u64,
    ) -> Result<ArtifactRef> {
        let lock = self.lock()?;
        let state = self.state()?;
        let mut known = Known::default();
        for r in case {
            self.living(&state, r, &mut known)?;
        }
        let family = one_family(&state, case)?;
        let log = self.log_of(run, true, &mut known)?.ok_or(Unavailable)?;
        let of = log.events.iter().find_map(|event| match &event.body {
            Body::RunStarted(began) => Some([&began.task, &began.environment]),
            _ => None,
        });
        if of != Some([&case[0].digest, &case[1].digest]) {
            return Err(Refused("the run is of another case".into()));
        }
        if log.gone.contains(&true) {
            return Err(Unavailable);
        }
        let last = log.lines.len() as Seq;
        let span = Span {
            conversation: run.clone(),
            first: 1,
            last,
            run: true,
            lines: line_digest(&log.lines.join(&b'\n')),
            snapshot: None,
        };
        let body = json!({
            "source": "fresh",
            "run": run,
            "first": 1,
            "last": last,
            "seed": seed,
        });
        let draft = Draft {
            kind: ArtifactKind::Trajectory,
            schema: SCHEMA,
            body: body.to_string(),
            files: vec![],
        };
        let parent = |r: &ArtifactRef| Parent {
            artifact: r.clone(),
            events: None,
        };
        let how = How {
            of: Of::Family(family),
            recorded: Some(span),
            parents: case.iter().map(parent).collect(),
            maker: None,
        };
        let made = self.make(&lock, &state, how, vec![(draft, body)])?;
        Ok(made[0].clone())
    }

    /// What you add yourself, such as a fixture, or what a run left.
    pub fn add(&self, draft: Draft, origin: Origin) -> Result<ArtifactRef> {
        let lock = self.lock()?;
        let state = self.state()?;
        let (of, parents) = match origin {
            Origin::Window(window) => (Of::Itself(window), vec![]),
            Origin::Parents(parents) => (Of::Family(one_family(&state, &parents)?), parents),
        };
        let mut known = Known::default();
        for r in &parents {
            self.living(&state, r, &mut known)?;
        }
        let body = checked(&draft, false, &parents, &Read::default(), u64::MAX);
        let body = body.map_err(Refused)?;
        let parent = |artifact| Parent {
            artifact,
            events: None,
        };
        let how = How {
            of,
            recorded: None,
            parents: parents.into_iter().map(parent).collect(),
            maker: None,
        };
        let made = self.make(&lock, &state, how, vec![(draft, body)])?;
        Ok(made[0].clone())
    }

    /// Begins one call of the plugin `maker`, which gets `inputs`. They are
    /// of one family, and `access` may name them all.
    pub fn making(
        self: &Arc<Self>,
        access: Access,
        maker: Maker,
        inputs: &[ArtifactRef],
    ) -> Result<Making> {
        let state = self.state()?;
        let mut known = Known::default();
        for r in inputs {
            self.named(&state, &access, r, &mut known)?;
        }
        one_family(&state, inputs)?;
        Ok(Making {
            registry: self.clone(),
            access,
            maker,
            inputs: inputs.to_vec(),
            read: Mutex::default(),
        })
    }

    /// Writes what `drafts` say, and then one line that has them all: if
    /// eft is stopped or can't write before that, none of them is there. The
    /// bytes that it wrote by then stay until a deletion sweeps them. All
    /// that can be refused is refused before the first of them.
    fn make(
        &self,
        lock: &Lock,
        state: &State,
        how: How,
        drafts: Vec<(Draft, Value)>,
    ) -> Result<Vec<ArtifactRef>> {
        let How {
            of,
            recorded,
            parents,
            maker,
        } = how;
        // What an artifact that a body names says itself. A trajectory that a
        // body names is there for its files.
        let says = |named: &str| {
            let digest = Digest(named.into());
            let content = state.find(&digest)?.0.content.0.clone();
            Some(self.started(&digest).unwrap_or(content))
        };
        let mut family = match &of {
            Of::Family(family) => Some(family.clone()),
            Of::Itself(_) => None,
        };
        let mut all = Vec::new();
        let mut new: Vec<Made> = Vec::new();
        let mut writes = Vec::new();
        let mut put = |bytes: Vec<u8>| {
            let blob = self.kept(&bytes)?;
            writes.push(bytes);
            Ok::<_, ArtifactError>(blob)
        };
        for (draft, body) in drafts {
            let mut files = Vec::new();
            for file in draft.files {
                files.push(SourceFile {
                    path: file.path,
                    data: put(file.data)?,
                    executable: file.executable,
                });
            }
            files.sort_by(|a, b| a.path.cmp(&b.path));
            let content = content((draft.kind, draft.schema), &body, &files, says);
            let manifest = Manifest {
                v: 1,
                kind: draft.kind,
                schema: draft.schema,
                // What was checked, and not the text that it came from: that
                // can have a key twice.
                body: put(body.to_string().into_bytes())?,
                files,
                recorded: recorded.clone(),
                parents: parents.clone(),
                maker: maker.clone(),
                eft: env!("CARGO_PKG_VERSION").into(),
            };
            let bytes = serde_json::to_vec(&manifest);
            let bytes = bytes.map_err(|e| event_log::Error::Corrupt(e.to_string()))?;
            let artifact = ArtifactRef {
                kind: draft.kind,
                digest: put(bytes)?.blob,
            };
            if let Of::Itself(window) = of {
                let digest = &artifact.digest;
                family = Some(Family::Added {
                    added: digest.clone(),
                    window,
                });
                let there = state.find(digest).map(|m| &m.1);
                if there.is_some_and(|there| Some(there) != family.as_ref()) {
                    let why = "it is there, in another window, and stays in that";
                    return Err(Refused(why.into()));
                }
            }
            all.push(artifact.clone());
            let there = state.find(&artifact.digest).is_some()
                || new.iter().any(|made| made.artifact == artifact);
            if !there {
                new.push(Made { artifact, content });
            }
        }
        for bytes in writes {
            self.blobs.put(&bytes)?;
        }
        if let (Some(family), false) = (family, new.is_empty()) {
            let by = maker.map_or(By::Kernel, |m| By::Plugin {
                plugin: m.plugin,
                artifact: m.artifact,
            });
            let made = ArtifactMade {
                family,
                artifacts: new,
            };
            lock.write(by, Body::ArtifactMade(made))?;
        }
        Ok(all)
    }

    /// What says which files the trajectory `digest` started from, if they
    /// were kept: their hash, or the commit of the snapshot.
    fn started(&self, digest: &Digest) -> Option<String> {
        let manifest = self.manifest(digest).ok()??;
        if manifest.kind != ArtifactKind::Trajectory {
            return None;
        }
        match self.files_of(manifest).ok()? {
            Files::Kept(files) => Some(line_digest(json!(files).to_string().as_bytes()).0),
            Files::Snapshot(commit) => Some(commit.0),
            Files::Unknown => None,
        }
    }

    /// The name of `bytes` if they may be kept. Those that a conversation had
    /// and that were redacted are not kept here either.
    fn kept(&self, bytes: &[u8]) -> Result<BlobRef> {
        let blob = line_digest(bytes);
        if self.redacted(&blob)? {
            return Err(Unavailable);
        }
        let size = bytes.len() as u64;
        Ok(BlobRef { blob, size })
    }

    /// Revokes all that was made from the conversation `c`, and deletes it.
    /// Nothing more is made from it. Call it before the conversation itself
    /// is deleted: from its line on, none of it is read, and to call it
    /// again finishes what was cut short.
    ///
    /// In most stores nothing was ever made. Then it returns false and does
    /// nothing. Something can be made until the conversation is deleted, so
    /// call it again after that.
    pub fn revoke(&self, c: &ConversationId) -> Result<bool> {
        self.revoke_after(c, |_| Ok(Vec::new()))
    }

    /// Whether something of the conversation `c` is still here: nothing is
    /// after [`revoke`](Registry::revoke) went to its end.
    pub fn holds(&self, c: &ConversationId) -> Result<bool> {
        for (made, family) in &self.state()?.made {
            if matches!(family, Family::Conversation { conversation, .. } if conversation == c)
                && self.blobs.get_prefix(&made.artifact.digest, 0)? != Content::Missing
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The same, but first `before` deletes what is kept elsewhere of the
    /// artifacts that are deleted here: it can ask of each whether it is one.
    /// It returns those that it could not do this for. They are not read
    /// either, but what says that they were revoked stays, for the next call:
    /// of one that a redaction revoked nothing else does.
    pub fn revoke_after<E: From<ArtifactError>>(
        &self,
        c: &ConversationId,
        before: impl FnOnce(&mut dyn FnMut(&Digest) -> bool) -> std::result::Result<Vec<Digest>, E>,
    ) -> std::result::Result<bool, E> {
        let there = self.log.exists(&self.stream);
        if !there.map_err(ArtifactError::from)? {
            return Ok(false);
        }
        let lock = self.lock()?;
        let mut state = self.state()?;
        if state.revoked.insert(c.clone()) {
            let revoked = ArtifactRevoked {
                conversation: c.clone(),
            };
            lock.write(By::Kernel, Body::ArtifactRevoked(revoked))?;
        }
        let mut known = Known::default();
        let left = before(&mut |digest| {
            state.find(digest).is_some()
                && matches!(self.alive(&state, digest, &mut known), Ok(false))
        })?;
        self.sweep(&state, &mut known, left)?;
        Ok(true)
    }

    /// Deletes every blob that no artifact has which may still be read: also
    /// those of one that a redaction revoked, and of a call that was cut
    /// short. Of those in `left` the manifests stay, and those of all that
    /// they were made from. The caller holds the registry.
    fn sweep(&self, state: &State, known: &mut Known, mut left: Vec<Digest>) -> Result<()> {
        let mut keep = HashSet::new();
        while let Some(digest) = left.pop() {
            if !keep.insert(digest.clone()) {
                continue;
            }
            match self.manifest(&digest) {
                Ok(Some(m)) => left.extend(m.parents.into_iter().map(|p| p.artifact.digest)),
                Ok(None) | Err(Changed(_)) => {}
                Err(e) => return Err(e),
            }
        }
        for (made, _) in &state.made {
            let digest = &made.artifact.digest;
            // One whose conversation can't be read is not revoked: what it
            // names stays, and the others go on.
            if let Ok(false) = self.alive(state, digest, known) {
                continue;
            }
            keep.insert(digest.clone());
            match self.manifest(digest) {
                Ok(Some(m)) => keep.extend(m.blobs().map(|blob| blob.blob.clone())),
                // It is lost: nothing says what it names.
                Ok(None) | Err(Changed(_)) => {}
                // It may be there the next time, and still names something.
                Err(e) => return Err(e),
            }
        }
        let mut drop = Vec::new();
        let mut dirs = vec![self.root.join(REGISTRY).join("blobs")];
        while let Some(dir) = dirs.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let blob = Digest(format!("sha256:{name}"));
                if entry.file_type()?.is_dir() {
                    dirs.push(entry.path());
                } else if !keep.contains(&blob) {
                    drop.push((state.at.get(&blob), entry.path()));
                }
            }
        }
        // The manifests go last, and what was made from an artifact before it:
        // if this is cut short, they still say what is to be deleted.
        drop.sort_by_key(|(at, _)| (at.is_some(), Reverse(*at)));
        for (_, path) in drop {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

/// The registry as it was when this was made: its log and each conversation
/// are read once. It does not see what is revoked after that, so keep it for
/// one call and no longer, and look again before you run what it gave you.
pub struct Now<'a> {
    registry: &'a Registry,
    state: State,
    known: RefCell<Known>,
}

impl Now<'_> {
    /// As [`Registry::get`].
    pub fn get(&self, access: &Access, r: &ArtifactRef) -> Result<Artifact> {
        let (registry, mut known) = (self.registry, self.known.borrow_mut());
        let manifest = registry.readable_in(&self.state, access, r, &mut known)?;
        registry.artifact(manifest).map_err(|e| access.hide(e))
    }

    /// As [`Registry::find`].
    pub fn find(&self, access: &Access, window: Window, kind: ArtifactKind) -> Vec<ArtifactRef> {
        let found = self.found(access, window, |k| k == kind);
        found.into_iter().map(|(r, _)| r).collect()
    }

    /// The tasks, environments and verifiers that are in `window`, as
    /// [`Registry::find`] has them, but those of each family together.
    pub fn families(&self, access: &Access, window: Window) -> Vec<Vec<ArtifactRef>> {
        let mut families: Vec<Vec<ArtifactRef>> = Vec::new();
        let mut at = HashMap::new();
        for (r, family) in self.found(access, window, |k| k != ArtifactKind::Trajectory) {
            let i = *at.entry(family).or_insert(families.len());
            if i == families.len() {
                families.push(Vec::new());
            }
            families[i].push(r);
        }
        families
    }

    fn found(
        &self,
        access: &Access,
        window: Window,
        of: impl Fn(ArtifactKind) -> bool,
    ) -> Vec<(ArtifactRef, Family)> {
        let (state, mut known) = (&self.state, self.known.borrow_mut());
        let mut found = Vec::new();
        for (made, family) in &state.made {
            let now = access.window(family);
            if !of(made.artifact.kind)
                || now != Some(window)
                || !kernel::may_name(access.reader, now)
            {
                continue;
            }
            if let Ok(true) = self
                .registry
                .alive(state, &made.artifact.digest, &mut known)
            {
                found.push((made.artifact.clone(), family.clone()));
            }
        }
        found
    }

    /// The window that a case, a task with an environment and a verifier, is
    /// in now. It is there only if the three are of one family. Where it is
    /// held back, it is not there either once a search has seen the same
    /// three in another family.
    pub fn case(&self, access: &Access, case: [&ArtifactRef; 3]) -> Result<Window> {
        use ArtifactKind::*;
        if case.map(|r| r.kind) != [Task, Environment, Verifier] {
            let why = "a case is a task, an environment and a verifier";
            return Err(Refused(why.into()));
        }
        let state = &self.state;
        for r in case {
            let mut known = self.known.borrow_mut();
            self.registry.named(state, access, r, &mut known)?;
        }
        let all: Vec<_> = case.iter().filter_map(|r| state.find(&r.digest)).collect();
        let family = &all[0].1;
        if all.iter().any(|m| m.1 != *family) {
            return Err(Refused(TWO_SOURCES.into()));
        }
        let window = access.window(family).ok_or(Unavailable)?;
        // Which of the three each family has that a search has seen.
        let mut others: HashMap<&Family, [bool; 3]> = HashMap::new();
        for (made, family) in &state.made {
            for (i, own) in all.iter().enumerate() {
                if made.content == own.0.content && access.seen(family) {
                    others.entry(family).or_default()[i] = true;
                }
            }
        }
        let seen = others.values().any(|has| *has == [true; 3]);
        match kernel::may_enter(window, seen) {
            true => Ok(window),
            false => Err(Unavailable),
        }
    }
}

/// Where what is made comes from.
struct How {
    of: Of,
    recorded: Option<Span>,
    parents: Vec<Parent>,
    maker: Option<Maker>,
}

enum Of {
    Family(Family),
    /// It starts a family of its own, in this window.
    Itself(Window),
}

/// The family that they are all of.
fn one_family(state: &State, all: &[ArtifactRef]) -> Result<Family> {
    let of = |r: &ArtifactRef| state.find(&r.digest).map(|m| m.1.clone());
    let family = all.first().ok_or_else(|| {
        let why = "it is made from nothing";
        Refused(why.into())
    })?;
    let family = of(family).ok_or(Unavailable)?;
    match all.iter().all(|r| of(r).as_ref() == Some(&family)) {
        true => Ok(family),
        false => Err(Refused(TWO_SOURCES.into())),
    }
}

/// One call of a plugin that makes artifacts. It reads its inputs through
/// this and nothing else, so eft knows what it read.
pub struct Making {
    registry: Arc<Registry>,
    access: Access,
    /// Its settings may still be told until [`finish`](Making::finish).
    pub maker: Maker,
    inputs: Vec<ArtifactRef>,
    read: Mutex<Read>,
}

impl Making {
    /// The manifest of an input. A generator reads a verifier too, also if a
    /// search asked for the call.
    fn input(&self, r: &ArtifactRef, known: &mut Known) -> Result<Manifest> {
        if !self.inputs.contains(r) {
            return Err(Unavailable);
        }
        self.registry
            .named(&self.registry.state()?, &self.access, r, known)
    }

    fn read(&self) -> MutexGuard<'_, Read> {
        self.read.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// As [`Registry::get`].
    pub fn get(&self, r: &ArtifactRef) -> Result<Artifact> {
        let artifact = self
            .registry
            .artifact(self.input(r, &mut Known::default())?);
        let artifact = artifact.map_err(|e| self.access.hide(e))?;
        // It may have the events in it.
        if r.kind == ArtifactKind::Trajectory
            && let Ok(body) = serde_json::from_str(&artifact.body)
            && let Ok(events) = events_in(&body)
        {
            self.reads(r, &events);
        }
        Ok(artifact)
    }

    /// As [`Registry::events`].
    pub fn events(&self, r: &ArtifactRef, start: Seq, limit: u32) -> Result<Vec<Event>> {
        let mut known = Known::default();
        let input = self.input(r, &mut known)?;
        let events = self
            .registry
            .events_checked(input, start, limit, &mut known);
        let events = events.map_err(|e| self.access.hide(e))?;
        self.reads(r, &events);
        Ok(events)
    }

    /// As [`Registry::events_shown`].
    pub fn shown(
        &self,
        r: &ArtifactRef,
        start: Seq,
        limit: u32,
        bytes: usize,
        keep_back: &dyn Fn(&Event, &str) -> bool,
    ) -> Result<Vec<(Event, String)>> {
        let mut known = Known::default();
        let input = self.input(r, &mut known)?;
        let shown = self
            .registry
            .shown_of(input, start, limit, bytes, &mut known, keep_back);
        let shown = shown.map_err(|e| self.access.hide(e))?;
        let events: Vec<Event> = shown.iter().map(|(event, _)| event.clone()).collect();
        self.reads(r, &events);
        Ok(shown)
    }

    /// As [`Registry::files`].
    pub fn files(&self, r: &ArtifactRef) -> Result<Files> {
        let input = self.input(r, &mut Known::default())?;
        let files = self.registry.files_of(input);
        files.map_err(|e| self.access.hide(e))
    }

    fn reads(&self, r: &ArtifactRef, events: &[Event]) {
        let (Some(first), Some(last)) = (events.first(), events.last()) else {
            return;
        };
        let mut read = self.read();
        let all = read.spans.entry(r.digest.clone());
        let all = all.or_insert((first.seq, last.seq));
        *all = (all.0.min(first.seq), all.1.max(last.seq));
        let place = |e: &Event| ((e.seq, e.conversation.clone()), e.clone());
        read.events.extend(events.iter().map(place));
        read.blobs.extend(blobs_of(events));
        for mut body in events.iter().filter_map(|e| e.body.to_json().ok()) {
            let _ = sizes_in(&mut body, &mut |blob, size| {
                // In the log or a derived trajectory, eft wrote it.
                read.sizes.extend(size.as_u64().map(|size| (blob, size)));
                Ok(())
            });
        }
    }

    /// As [`Registry::read_file`].
    pub fn read_file(
        &self,
        r: &ArtifactRef,
        path: &str,
        start: u64,
        max: usize,
    ) -> Result<Vec<u8>> {
        let file = self
            .registry
            .file(&self.input(r, &mut Known::default())?, path, start, max);
        file.map_err(|e| self.access.hide(e))
    }

    /// Makes what the plugin proposes: all of it, or nothing if one draft is
    /// wrong or an input was revoked since. One that is there already is the
    /// same artifact, and nothing says that it was.
    ///
    /// It is [`Unavailable`](ArtifactError::Unavailable) too if a file or a
    /// body is, byte for byte, something that was redacted in any
    /// conversation: such bytes are not kept again (F4).
    pub fn finish(self, drafts: Vec<Draft>) -> Result<Vec<ArtifactRef>> {
        if drafts.iter().map(|d| d.body.len()).sum::<usize>() > BODIES {
            return Err(Refused("its bodies are more than 2 MiB".into()));
        }
        let registry = &self.registry;
        let lock = registry.lock()?;
        let state = registry.state()?;
        let mut known = Known::default();
        for r in &self.inputs {
            registry.named(&state, &self.access, r, &mut known)?;
        }
        let read = std::mem::take(&mut *self.read());
        let mut left = MAKES;
        let checked = |draft: Draft| {
            let body = checked(&draft, true, &self.inputs, &read, left).map_err(Refused)?;
            let files = draft.files.iter().map(|f| f.path.len() + f.data.len());
            let size = body.to_string().len() + files.sum::<usize>();
            let rest = left.checked_sub(size as u64);
            left = rest.ok_or_else(|| Refused(TOO_LARGE.into()))?;
            Ok((draft, body))
        };
        let drafts = drafts.into_iter().map(checked).collect::<Result<_>>()?;
        let parent = |r: &ArtifactRef| Parent {
            artifact: r.clone(),
            events: read.spans.get(&r.digest).copied(),
        };
        let how = How {
            of: Of::Family(one_family(&state, &self.inputs)?),
            recorded: None,
            parents: self.inputs.iter().map(parent).collect(),
            maker: Some(self.maker.clone()),
        };
        registry.make(&lock, &state, how, drafts)
    }
}
