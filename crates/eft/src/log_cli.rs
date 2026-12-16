//! `eft log`: show, verify and tail a conversation log.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use clap::{Args, Subcommand};
use log::{BlobStore, Break, Content, JsonlStore, LocalBlobStore, LogStore, Problem, Verdict};
use serde_json::{Value, json};
use types::{Body, ConversationId, Digest, Event, Seq};

use crate::exit_codes;

/// Events read from the store at a time.
const PAGE: u32 = 256;

/// Bytes of a blob `--inline-blobs` shows before it cuts the text.
const INLINE_BYTES: usize = 200;

/// How often `tail` reads the store for new events.
const POLL: Duration = Duration::from_millis(100);

/// The exit code of `verify` on a broken log.
const BROKEN: u8 = 4;

#[derive(Args)]
#[command(after_help = concat!(
    "Examples:\n",
    "  eft log show conv_01JE7Q --kind call.proposed,call.result\n",
    "  eft log verify conv_01JE7Q\n",
    "  eft log tail conv_01JE7Q\n\n",
    exit_codes!()
))]
pub struct LogArgs {
    #[command(subcommand)]
    command: LogCommand,
}

#[derive(Subcommand)]
enum LogCommand {
    /// Print a conversation's events, one per line: seq, time, kind, call, body.
    #[command(after_help = "Examples:\n  \
        eft log show conv_01JE7Q --kind input.user --kind call.result\n  \
        eft log show conv_01JE7Q --inline-blobs\n  \
        eft log show conv_01JE7Q --json | jq .body")]
    Show {
        /// The conversation id, such as conv_01JE7Q.
        conversation: String,
        /// Only events of these kinds. Repeat it, or separate kinds with commas.
        #[arg(long, value_name = "KIND", value_delimiter = ',')]
        kind: Vec<String>,
        /// Show each blob a body references as its text, cut after 200 bytes.
        /// A redacted, missing or binary blob is shown as such.
        #[arg(long)]
        inline_blobs: bool,
        /// One JSON object per line, each event as stored. With
        /// --inline-blobs, each blob ref gains `text`, `redacted`, `missing`
        /// or `binary`.
        #[arg(long)]
        json: bool,
    },
    /// Re-hash the chain and check the head file. Exits 4 if the log is broken.
    #[command(after_help = concat!(
        "Example:\n  eft log verify conv_01JE7Q --json\n\n",
        exit_codes!()
    ))]
    Verify {
        /// The conversation id, such as conv_01JE7Q.
        conversation: String,
        /// Print the verdict as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Print the events, then each new one as it is appended. Ctrl-C stops it
    /// (exit status 130).
    #[command(after_help = "Example:\n  eft log tail conv_01JE7Q")]
    Tail {
        /// The conversation id, such as conv_01JE7Q.
        conversation: String,
    },
}

/// Why a command stopped early.
enum Failure {
    /// Stdout was closed, as by `| head`: not an error.
    Pipe,
    Message(String),
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::BrokenPipe {
            Failure::Pipe
        } else {
            Failure::Message(e.to_string())
        }
    }
}

impl From<log::Error> for Failure {
    fn from(e: log::Error) -> Self {
        Failure::Message(e.to_string())
    }
}

pub fn run(root: &Path, args: LogArgs) -> ExitCode {
    let result = match args.command {
        LogCommand::Show {
            conversation,
            kind,
            inline_blobs,
            json,
        } => open(root, &conversation)
            .and_then(|(store, conv)| show(&store, &conv, &kind, inline_blobs, json)),
        LogCommand::Verify { conversation, json } => {
            open(root, &conversation).and_then(|(store, conv)| verify(&store, &conv, json))
        }
        LogCommand::Tail { conversation } => {
            open(root, &conversation).and_then(|(store, conv)| tail(&store, &conv))
        }
    };
    match result {
        Ok(code) => code,
        Err(Failure::Pipe) => ExitCode::SUCCESS,
        Err(Failure::Message(m)) => {
            eprintln!("eft: {m}");
            ExitCode::FAILURE
        }
    }
}

/// The store, and the conversation if the store has it.
fn open(root: &Path, conversation: &str) -> Result<(JsonlStore, ConversationId), Failure> {
    let store = JsonlStore::new(root);
    let conv = ConversationId(conversation.to_owned());
    if !store.exists(&conv)? {
        return Err(Failure::Message(format!(
            "no conversation `{conversation}` in {}",
            root.display()
        )));
    }
    Ok((store, conv))
}

fn show(
    store: &JsonlStore,
    conv: &ConversationId,
    kinds: &[String],
    inline_blobs: bool,
    json: bool,
) -> Result<ExitCode, Failure> {
    let inliner = if inline_blobs {
        Some(Inliner::new(store, conv)?)
    } else {
        None
    };
    let mut out = io::stdout().lock();
    each_event(store, conv, 1, |event| {
        if kinds.is_empty() || kinds.iter().any(|k| k == event.kind()) {
            writeln!(out, "{}", format_event(event, inliner.as_ref(), json)?)?;
        }
        Ok(())
    })?;
    Ok(ExitCode::SUCCESS)
}

fn verify(store: &JsonlStore, conv: &ConversationId, json: bool) -> Result<ExitCode, Failure> {
    let verdict = store.verify(conv)?;
    let mut out = io::stdout().lock();
    match &verdict {
        Verdict::Intact { head } if json => {
            writeln!(out, "{}", json!({"intact": true, "head": head}))?
        }
        Verdict::Intact { head } => writeln!(out, "intact: {head} events, the head file matches")?,
        Verdict::Broken(Break { seq, problem }) => {
            let (name, reason) = match problem {
                Problem::Unreadable => (
                    "unreadable",
                    "the line is not a JSON object with a seq".to_owned(),
                ),
                Problem::WrongSeq { found } => (
                    "wrong_seq",
                    format!("found seq {found} here: a line is missing, repeated or out of order"),
                ),
                Problem::Edited => (
                    "edited",
                    "the line was changed: its hash does not match what the next line's prev \
                    or the head file recorded"
                        .to_owned(),
                ),
                Problem::Missing => (
                    "missing",
                    "the head file names this seq or a later one, but the log ends before it: \
                    lines were cut off the end"
                        .to_owned(),
                ),
                Problem::NoHead => (
                    "no_head",
                    "the log has lines but no readable head file".to_owned(),
                ),
            };
            if json {
                let mut v = json!({"intact": false, "seq": seq, "problem": name, "reason": reason});
                if let Problem::WrongSeq { found } = problem {
                    v["found"] = json!(found);
                }
                writeln!(out, "{v}")?;
            } else {
                writeln!(out, "broken at seq {seq}: {reason}")?;
            }
        }
    }
    Ok(match verdict {
        Verdict::Intact { .. } => ExitCode::SUCCESS,
        Verdict::Broken(_) => ExitCode::from(BROKEN),
    })
}

/// Print every event, then poll the store for new ones. The subscriptions
/// of [`log::Log`] only see appends made in the writer's process, so a
/// reader in another process reads the store.
fn tail(store: &JsonlStore, conv: &ConversationId) -> Result<ExitCode, Failure> {
    let mut out = io::stdout().lock();
    let mut next = 1;
    loop {
        next = each_event(store, conv, next, |event| {
            writeln!(out, "{}", format_event(event, None, false)?)?;
            Ok(())
        })?;
        out.flush()?;
        thread::sleep(POLL);
    }
}

/// Call `f` on each event with `seq >= from`, in order. Returns the seq after the last one.
fn each_event(
    store: &JsonlStore,
    conv: &ConversationId,
    mut from: Seq,
    mut f: impl FnMut(&Event) -> Result<(), Failure>,
) -> Result<Seq, Failure> {
    loop {
        let page = store.read(conv, from, PAGE)?;
        let Some(last) = page.last() else {
            return Ok(from);
        };
        from = last.seq + 1;
        page.iter().try_for_each(&mut f)?;
    }
}

/// One line of output: the event as JSON, or `seq  time  kind  [call=…]  body`.
fn format_event(event: &Event, inliner: Option<&Inliner>, json: bool) -> Result<String, Failure> {
    let encode = |e: serde_json::Error| Failure::Message(e.to_string());
    if json && inliner.is_none() {
        return serde_json::to_string(event).map_err(encode);
    }
    let mut body = serde_json::to_value(event).map_err(encode)?["body"].take();
    if let Some(inliner) = inliner {
        inliner.inline(&mut body, json);
    }
    if json {
        // An unknown body keeps the kind and writes the body as given.
        let mut event = event.clone();
        event.body = Body::Unknown {
            kind: event.kind().to_owned(),
            body,
        };
        return serde_json::to_string(&event).map_err(encode);
    }
    let call = match &event.call {
        Some(call) => format!("  call={}", call.0),
        None => String::new(),
    };
    Ok(format!(
        "{:>6}  {}  {:<18}{call}  {body}",
        event.seq,
        event.ts,
        event.kind()
    ))
}

/// Puts blob contents into bodies for `--inline-blobs`.
struct Inliner {
    blobs: LocalBlobStore,
    /// Blobs the conversation's `redacted` events name, with the reason.
    /// They count as redacted even if the bytes are still there (F4).
    redacted: HashMap<Digest, String>,
}

/// What a blob ref shows.
enum Shown {
    Text(String),
    Binary(u64),
    Redacted(String),
    Missing,
    Unreadable(String),
}

impl Inliner {
    fn new(store: &JsonlStore, conv: &ConversationId) -> Result<Self, Failure> {
        let mut redacted = HashMap::new();
        each_event(store, conv, 1, |event| {
            if let Body::Redacted(r) = &event.body {
                redacted.insert(r.blob.clone(), r.reason.clone());
            }
            Ok(())
        })?;
        Ok(Inliner {
            blobs: LocalBlobStore::new(store.root()),
            redacted,
        })
    }

    /// Replace each blob ref (`{"blob":…,"size":…}`) in `value`: by a
    /// string, or, for `json`, by the ref with one more field.
    fn inline(&self, value: &mut Value, json: bool) {
        if let Some(blob) = blob_ref(value) {
            let shown = self.show(&blob);
            if json {
                let (key, v) = match shown {
                    Shown::Text(text) => ("text", json!(text)),
                    Shown::Binary(_) => ("binary", json!(true)),
                    Shown::Redacted(reason) => ("redacted", json!(reason)),
                    Shown::Missing => ("missing", json!(true)),
                    Shown::Unreadable(e) => ("unreadable", json!(e)),
                };
                value[key] = v;
            } else {
                *value = json!(match shown {
                    Shown::Text(text) => text,
                    Shown::Binary(size) => format!("[{size} bytes, not UTF-8]"),
                    Shown::Redacted(reason) => format!("[redacted: {reason}]"),
                    Shown::Missing => "[missing]".to_owned(),
                    Shown::Unreadable(e) => format!("[unreadable: {e}]"),
                });
            }
            return;
        }
        match value {
            Value::Array(items) => items.iter_mut().for_each(|v| self.inline(v, json)),
            Value::Object(map) => map.values_mut().for_each(|v| self.inline(v, json)),
            _ => {}
        }
    }

    fn show(&self, blob: &Digest) -> Shown {
        if let Some(reason) = self.redacted.get(blob) {
            return Shown::Redacted(reason.clone());
        }
        match self.blobs.get(blob) {
            Ok(Content::Present(bytes)) => match String::from_utf8(bytes) {
                Ok(text) => Shown::Text(cut(text)),
                Err(e) => Shown::Binary(e.as_bytes().len() as u64),
            },
            Ok(Content::Redacted { reason }) => Shown::Redacted(reason),
            Ok(Content::Missing) => Shown::Missing,
            Err(e) => Shown::Unreadable(e.to_string()),
        }
    }
}

/// The digest, if `value` is a blob ref: exactly `blob` and `size`.
fn blob_ref(value: &Value) -> Option<Digest> {
    let map = value.as_object()?;
    if map.len() != 2 || !map.get("size")?.is_u64() {
        return None;
    }
    Some(Digest(map.get("blob")?.as_str()?.to_owned()))
}

/// `text`, cut after [`INLINE_BYTES`] at a char boundary, with a marker.
fn cut(mut text: String) -> String {
    if text.len() <= INLINE_BYTES {
        return text;
    }
    let mut end = INLINE_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let rest = text.len() - end;
    text.truncate(end);
    text.push_str(&format!("…[{rest} more bytes]"));
    text
}
