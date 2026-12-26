//! What a training artifact is on disk, and what eft checks of a draft
//! (docs/17).
//!
//! An artifact is named by the hash of its [`Manifest`]. That has the hashes
//! of the content, and says what it was made from and by what. A plugin
//! writes none of it: it gives a [`Draft`].

use std::collections::{BTreeMap, HashMap, HashSet};

use event_log::line_digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use types::{ArtifactKind, ArtifactRef, BlobRef, Commit, ConversationId, Digest, Event, Seq};

/// The one schema that a body has so far, whatever its kind.
pub(crate) const SCHEMA: u32 = 1;

/// The most that one call may make, in bytes: its bodies as they are kept,
/// and its files.
pub const MAKES: u64 = 16 << 20;

/// The most that the bodies of one call may have, in bytes, as the plugin
/// gives them: room for a page of events, which has up to 1 MiB. Once
/// parsed, small objects take some hundred times that.
pub(crate) const BODIES: usize = 2 << 20;

/// What [`MAKES`] is counted for.
pub(crate) const TOO_LARGE: &str = "it makes too much, with what eft fills in";

/// The longest path of a file. No system that eft runs on opens a longer one.
const PATH: usize = 4096;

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

/// Events of a conversation or of a fresh run, from `first` to `last`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub conversation: ConversationId,
    pub first: Seq,
    pub last: Seq,
    /// It is a fresh run, whose log is in a store of its own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub run: bool,
    /// The hash of these lines of its log, as they are on disk.
    pub lines: Digest,
    /// The files that the first of these events started from, if they are
    /// known: eft keeps those that the conversation started from.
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

const ORDER: &str = "events: they are not in the order of their numbers";

/// What a derived trajectory has in its body, or one that was added.
pub(crate) fn events_in(body: &Value) -> Result<Vec<Event>, String> {
    let events = body.get("events").ok_or("its events are not in it")?;
    let events: Vec<Event> =
        Deserialize::deserialize(events).map_err(|e| format!("events: {e}"))?;
    match events.is_sorted_by(|a, b| a.seq < b.seq) {
        true => Ok(events),
        false => Err(ORDER.into()),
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
    /// Each event that was read, as it was the last time.
    pub(crate) events: BTreeMap<(Seq, ConversationId), Event>,
    /// The blobs that those events refer to.
    pub(crate) blobs: HashSet<Digest>,
    /// How large they are, where the events say it.
    pub(crate) sizes: HashMap<Digest, u64>,
}

/// Calls `f` with each blob in `value` and the size that is next to it. An
/// event of a kind that this eft does not know can have something else there.
pub(crate) fn sizes_in(
    value: &mut Value,
    f: &mut impl FnMut(Digest, &mut Value) -> Result<(), String>,
) -> Result<(), String> {
    match value {
        Value::Object(fields) => {
            if let Some(Value::String(blob)) = fields.get("blob")
                && is_digest(blob)
            {
                let blob = Digest(blob.clone());
                if let Some(size) = fields.get_mut("size").filter(|s| s.is_number()) {
                    f(blob, size)?;
                }
            }
            fields.values_mut().try_for_each(|v| sizes_in(v, f))
        }
        Value::Array(all) => all.iter_mut().try_for_each(|v| sizes_in(v, f)),
        _ => Ok(()),
    }
}

/// How many bytes are looked at after those that are shown: a secret that
/// starts in what is shown would else be cut, and not be found.
const MORE: usize = 4 << 10;

/// Puts the text of each blob that `value` refers to next to its hash: up to
/// `most` bytes of what `read` gives of it, or null if `keep_back` says so of
/// what there is before it is cut. Next to it is the size of the whole.
pub fn show<E>(
    value: &mut Value,
    most: usize,
    read: &impl Fn(&Digest, usize) -> Result<Option<Vec<u8>>, E>,
    keep_back: &impl Fn(&str) -> bool,
) -> Result<(), E> {
    match value {
        Value::Object(fields) => {
            if let Some(Value::String(blob)) = fields.get("blob")
                && is_digest(blob)
                && let Some(mut bytes) = read(&Digest(blob.clone()), most + MORE)?
            {
                bytes.truncate(most + MORE);
                let text = match keep_back(&String::from_utf8_lossy(&bytes)) {
                    true => Value::Null,
                    false => {
                        bytes.truncate(most);
                        String::from_utf8_lossy(&bytes).into()
                    }
                };
                fields.insert("text".into(), text);
            }
            fields
                .values_mut()
                .try_for_each(|v| show(v, most, read, keep_back))
        }
        Value::Array(all) => all
            .iter_mut()
            .try_for_each(|v| show(v, most, read, keep_back)),
        _ => Ok(()),
    }
}

/// Whether something in `value` has a text next to the hash of a blob.
fn has_text(value: &Value) -> bool {
    match value {
        Value::Object(fields) => {
            let own = fields.contains_key("blob") && fields.contains_key("text");
            own || fields.values().any(has_text)
        }
        Value::Array(all) => all.iter().any(has_text),
        _ => false,
    }
}

const NOT_READ: &str = "its events are not among those that it read";

/// Completes the events that a plugin gives. It sees less of an event than
/// the log has, so what it leaves out is as the call read it: the number
/// alone stands for the event as it is. All of them may have `left` bytes.
fn completed(body: &mut Value, read: &Read, mut left: u64) -> Result<(), String> {
    let events = body.get_mut("events").and_then(Value::as_array_mut);
    let mut last = None;
    for event in events.into_iter().flatten() {
        let Some(own) = event.as_object_mut() else {
            continue;
        };
        if own.get("body").is_some_and(has_text) {
            // It would be lost: whoever reads the event gets the blob's.
            return Err("an event has the `text` of a blob, which it can't change".into());
        }
        let Some(seq) = own.get("seq").and_then(Value::as_u64) else {
            continue;
        };
        // Before it is filled in: a short draft could name one event often.
        if last.replace(seq).is_some_and(|last| last >= seq) {
            return Err(ORDER.into());
        }
        let of = own.get("conversation").and_then(Value::as_str);
        let first = (seq, ConversationId(String::new()));
        let mut there = read.events.range(first..);
        let there = there.find(|((n, c), _)| *n != seq || of.is_none_or(|of| of == c.0));
        let Some((_, was)) = there.filter(|((n, _), _)| *n == seq) else {
            return Err(NOT_READ.into());
        };
        if let Ok(Value::Object(was)) = serde_json::to_value(was) {
            for (field, value) in was {
                own.entry(field).or_insert(value);
            }
        }
        let size = event.to_string().len() as u64;
        left = left.checked_sub(size).ok_or(TOO_LARGE)?;
    }
    Ok(())
}

/// The body of `draft`, or why it is none. Whoever reads an artifact later
/// is led on by what its body names. So whatever its kind, it names nothing
/// but `inputs`, what the call was given, and what it `read` of them. What
/// you add yourself is not `by_plugin`. It may have about `left` bytes: the
/// caller counts what it is in the end.
pub(crate) fn checked(
    draft: &Draft,
    by_plugin: bool,
    inputs: &[ArtifactRef],
    read: &Read,
    left: u64,
) -> Result<Value, String> {
    if draft.schema != SCHEMA {
        return Err(format!("this eft knows no schema {}", draft.schema));
    }
    let mut body: Value =
        serde_json::from_str(&draft.body).map_err(|e| format!("its body: {e}"))?;
    if !body.is_object() {
        return Err("its body is no JSON object".into());
    }
    if by_plugin && draft.kind == ArtifactKind::Trajectory {
        completed(&mut body, read, left)?;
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
            if by_plugin {
                // Each blob is an object there, so its size can be written.
                let events = serde_json::to_value(&events);
                body["events"] = events.map_err(|e| format!("events: {e}"))?;
            }
            // As they are read: a list can stand for an object there.
            blobs.extend(blobs_of(&events));
            let known = |e: &Event| read.events.contains_key(&(e.seq, e.conversation.clone()));
            if by_plugin && !events.iter().all(known) {
                return Err(NOT_READ.into());
            }
        }
    }
    if blobs.iter().any(|blob| !read.blobs.contains(blob)) {
        return Err("it refers to what it did not read".into());
    }
    if by_plugin {
        // How large a blob is, is not for a plugin to say.
        sizes_in(&mut body, &mut |blob, size| {
            let known = read.sizes.get(&blob);
            *size = json!(known.ok_or("it says the size of a blob that had none")?);
            Ok(())
        })?;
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
    path.len() <= PATH && !path.contains(['\\', '\0']) && path.split('/').all(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_is_looked_at_before_it_is_cut() {
        let blob = format!("sha256:{}", "0".repeat(64));
        let shown = |text: &str| {
            let read = |_: &Digest, most: usize| {
                let bytes = text.as_bytes();
                Ok::<_, ()>(Some(bytes[..most.min(bytes.len())].to_vec()))
            };
            let mut value = serde_json::json!({"blob": blob});
            let secret = |text: &str| text.contains("secret");
            show(&mut value, 10, &read, &secret).unwrap();
            value["text"].clone()
        };
        assert_eq!(shown("nothing is in here"), "nothing is");
        assert_eq!(shown("it is a secret"), Value::Null);
        assert_eq!(shown("a secret"), Value::Null);
    }
}
