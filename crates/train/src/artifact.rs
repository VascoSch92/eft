//! What a training artifact is on disk, and what eft checks of a draft
//! (docs/17).
//!
//! An artifact is named by the hash of its [`Manifest`]. That has the hashes
//! of the content, and says what it was made from and by what. A plugin
//! writes none of it: it gives a [`Draft`].

use std::collections::HashSet;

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

/// The digests of the blobs that `value` refers to.
pub(crate) fn blobs_in(value: &Value, all: &mut Vec<Digest>) {
    match value {
        Value::Object(fields) => {
            if let Some(Value::String(blob)) = fields.get("blob") {
                all.push(Digest(blob.clone()));
            }
            fields.values().for_each(|v| blobs_in(v, all));
        }
        Value::Array(values) => values.iter().for_each(|v| blobs_in(v, all)),
        _ => {}
    }
}

/// The body of `draft`, or why it is none. Whoever reads an artifact later
/// is led on by the digests that its body names. So it names nothing but
/// `inputs`, what the call was given, and `shown`, the blobs of the events
/// that it read.
pub(crate) fn checked(
    draft: &Draft,
    by_plugin: bool,
    inputs: &[ArtifactRef],
    shown: &HashSet<Digest>,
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
        if !paths.insert(path) {
            return Err(format!("`{path}` is there twice"));
        }
    }
    let given = |field: &str, kinds: &[ArtifactKind]| {
        let named = body.get(field).and_then(Value::as_str);
        let is = |i: &&ArtifactRef| Some(i.digest.0.as_str()) == named && kinds.contains(&i.kind);
        match inputs.iter().any(|i| is(&i)) {
            true => Ok(()),
            false => Err(format!("its `{field}` is nothing that it was made from")),
        }
    };
    use ArtifactKind::*;
    match draft.kind {
        Trajectory => {
            // Only eft says what was recorded, or run.
            let source = body.get("source").and_then(Value::as_str);
            if source == Some("recorded") || by_plugin && source != Some("derived") {
                return Err("its `source` is not for it to say".into());
            }
            if by_plugin || body.get("events").is_some() {
                events_in(&body)?;
            }
            let mut named = Vec::new();
            blobs_in(&body, &mut named);
            if named.iter().any(|blob| !shown.contains(blob)) {
                return Err("its events refer to what it did not read".into());
            }
        }
        Task => {}
        Environment if body.get("files_from").is_some() => {
            given("files_from", &[Trajectory, Environment])?;
        }
        Environment => {}
        Verifier => given("task", &[Task])?,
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
    let plain = |name: &str| !matches!(name, "" | "." | "..");
    !path.contains(['\\', '\0']) && path.split('/').all(plain)
}
