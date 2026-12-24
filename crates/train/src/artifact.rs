//! What a training artifact is on disk, and what eft checks of a draft
//! (docs/17).
//!
//! An artifact is named by the hash of its [`Manifest`]. That has the hashes
//! of the content, and says what it was made from and by what. A plugin
//! writes none of it: it gives a [`Draft`].

use std::collections::{HashMap, HashSet};

use event_log::line_digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use types::{ArtifactKind, ArtifactRef, BlobRef, Commit, ConversationId, Digest, Event, Seq};

/// The one schema that a body has so far, whatever its kind.
pub(crate) const SCHEMA: u32 = 1;

/// Names an artifact: its hash is the artifact's digest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// The version of this format.
    pub v: u32,
    pub kind: ArtifactKind,
    /// The version of the schema of the body, for its kind.
    pub schema: u32,
    pub body: BlobRef,
    /// By path.
    pub files: Vec<SourceFile>,
    /// The part of a log that a recorded trajectory is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded: Option<Span>,
    /// What it was made from.
    pub parents: Vec<Parent>,
    /// The plugin that made it. `None` for what eft or you did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker: Option<Maker>,
    /// The version of eft that wrote this.
    pub eft: String,
}

/// A file of an artifact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceFile {
    pub path: String,
    #[serde(flatten)]
    pub data: BlobRef,
    pub executable: bool,
}

/// Events of a conversation, from `first` to `last`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub conversation: ConversationId,
    pub first: Seq,
    pub last: Seq,
    /// The hash of these lines of its log, as they are on disk.
    pub lines: Digest,
    /// The files that the conversation started from, if they were kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Commit>,
}

/// An artifact that a call was given.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parent {
    #[serde(flatten)]
    pub artifact: ArtifactRef,
    /// The first and the last of its events that the call read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<(Seq, Seq)>,
}

/// The plugin that made it, as eft ran it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Maker {
    pub plugin: String,
    /// The hash of its component.
    pub artifact: Digest,
    /// Its own settings.
    pub config: Value,
    pub seed: u64,
}

/// What a plugin proposes, or what you add.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    pub kind: ArtifactKind,
    pub schema: u32,
    /// JSON.
    pub body: String,
    pub files: Vec<NewFile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewFile {
    /// Relative to the workspace.
    pub path: String,
    pub data: Vec<u8>,
    pub executable: bool,
}

impl Manifest {
    pub(crate) fn blobs(&self) -> impl Iterator<Item = &BlobRef> {
        [&self.body]
            .into_iter()
            .chain(self.files.iter().map(|f| &f.data))
    }
}

/// What a derived trajectory has in its body, or one that was added.
pub(crate) fn events_in(body: &Value) -> Result<Vec<Event>, String> {
    let events = body.get("events").ok_or("its events are not in it")?;
    let events: Vec<Event> =
        Deserialize::deserialize(events).map_err(|e| format!("events: {e}"))?;
    match events.is_sorted_by(|a, b| a.seq < b.seq) {
        true => Ok(events),
        false => Err("events: they are not in the order of their numbers".into()),
    }
}

/// The digests of the blobs that `value` refers to. Events of a kind that
/// this eft does not know can have something else there.
pub(crate) fn blobs_in(value: &Value, all: &mut Vec<Digest>) {
    match value {
        Value::Object(fields) => {
            if let Some(Value::String(blob)) = fields.get("blob")
                && is_digest(blob)
            {
                all.push(Digest(blob.clone()));
            }
            fields.values().for_each(|v| blobs_in(v, all));
        }
        Value::Array(values) => values.iter().for_each(|v| blobs_in(v, all)),
        _ => {}
    }
}

fn is_digest(name: &str) -> bool {
    let hex = |h: &str| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    name.strip_prefix("sha256:").is_some_and(hex)
}

/// The blobs that the bodies of `events` refer to.
pub(crate) fn blobs_of(events: &[Event]) -> Vec<Digest> {
    let mut all = Vec::new();
    for body in events.iter().filter_map(|e| e.body.to_json().ok()) {
        blobs_in(&body, &mut all);
    }
    all
}

/// What a call read of the events of its inputs.
#[derive(Default)]
pub(crate) struct Read {
    /// The first and the last event that was read of an input.
    pub(crate) spans: HashMap<Digest, (Seq, Seq)>,
    /// Each event that was read, by its conversation.
    pub(crate) events: HashSet<(ConversationId, Seq)>,
    /// The blobs that those events refer to.
    pub(crate) blobs: HashSet<Digest>,
}

/// The body of `draft`, or why it is none. Whoever reads an artifact later
/// is led on by what its body names. So whatever its kind, it names nothing
/// but `inputs`, what the call was given, and what it `read` of them. What
/// you add yourself is not `by_plugin`.
pub(crate) fn checked(
    draft: &Draft,
    by_plugin: bool,
    inputs: &[ArtifactRef],
    read: &Read,
) -> Result<Value, String> {
    if draft.schema != SCHEMA {
        return Err(format!("this eft knows no schema {}", draft.schema));
    }
    let body: Value = serde_json::from_str(&draft.body).map_err(|e| format!("its body: {e}"))?;
    if !body.is_object() {
        return Err("its body is no JSON object".into());
    }
    let mut paths = HashSet::new();
    for NewFile { path, .. } in &draft.files {
        if !inside(path) {
            return Err(format!("`{path}` is no file inside a workspace"));
        }
        if !paths.insert(path.as_str()) {
            return Err(format!("`{path}` is there twice"));
        }
    }
    for path in &paths {
        let mut above = path.match_indices('/').map(|(i, _)| &path[..i]);
        if let Some(file) = above.find(|dir| paths.contains(dir)) {
            return Err(format!("`{file}` is a file and a directory"));
        }
    }
    use ArtifactKind::*;
    for (field, kinds) in [
        ("files_from", &[Trajectory, Environment][..]),
        ("task", &[Task]),
    ] {
        let Some(named) = body.get(field) else {
            continue;
        };
        let is = |i: &ArtifactRef| *named == json!(i.digest) && kinds.contains(&i.kind);
        if !inputs.iter().any(is) {
            return Err(format!("its `{field}` is nothing that it was made from"));
        }
    }
    let mut blobs = Vec::new();
    blobs_in(&body, &mut blobs);
    if draft.kind == Trajectory {
        // Only eft says what was recorded, or run.
        let source = body.get("source").and_then(Value::as_str);
        if source == Some("recorded") || by_plugin && source != Some("derived") {
            return Err("its `source` is not for it to say".into());
        }
        let span = ["conversation", "first", "last"];
        if by_plugin && span.iter().any(|field| body.get(field).is_some()) {
            return Err("it has events of its own, and is no part of a conversation".into());
        }
        if by_plugin || body.get("events").is_some() {
            let events = events_in(&body)?;
            // As they are read: a list can stand for an object there.
            blobs.extend(blobs_of(&events));
            let known = |e: &Event| read.events.contains(&(e.conversation.clone(), e.seq));
            if by_plugin && !events.iter().all(known) {
                return Err("its events are not among those that it read".into());
            }
        }
    }
    if blobs.iter().any(|blob| !read.blobs.contains(blob)) {
        return Err("it refers to what it did not read".into());
    }
    if draft.kind == Verifier && body.get("task").is_none() {
        return Err("it names no `task`".into());
    }
    Ok(body)
}

/// The hash of what an artifact says, wherever it was made. `of` gives that
/// of an artifact that the body names.
pub(crate) fn content(
    (kind, schema): (ArtifactKind, u32),
    body: &Value,
    files: &[SourceFile],
    of: impl Fn(&str) -> Option<String>,
) -> Digest {
    let mut body = body.clone();
    for field in ["files_from", "task"] {
        let named = body.get(field).and_then(Value::as_str);
        if let Some(content) = named.and_then(&of) {
            body[field] = content.into();
        }
    }
    let all = json!({ "kind": kind, "schema": schema, "body": body, "files": files });
    line_digest(all.to_string().as_bytes())
}

/// Whether `path` names a file inside a workspace, by its name alone.
fn inside(path: &str) -> bool {
    let plain = |name: &str| !matches!(name, "" | "." | "..") && !name.eq_ignore_ascii_case(".git");
    !path.contains(['\\', '\0']) && path.split('/').all(plain)
}
