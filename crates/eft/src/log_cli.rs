//! `eft log`: show, verify and tail a conversation log.

use std::collections::HashMap;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use clap::{Args, Subcommand};
use event_log::{
    BlobStore, Break, Content, Integrity, JsonlStore, LocalBlobStore, Problem, line_digest,
};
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
    /// The store [default: ~/.eft/store].
    #[arg(long, global = true, value_name = "DIR")]
    store: Option<PathBuf>,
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
        /// One JSON object per line: each line exactly as stored. With
        /// --inline-blobs, the event is written out again and each blob ref
        /// gains `text`, `redacted`, `missing`, `binary` or `corrupt`.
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
        /// Print the result as one JSON object.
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

impl From<event_log::Error> for Failure {
    fn from(e: event_log::Error) -> Self {
        Failure::Message(e.to_string())
    }
}

pub fn run(args: LogArgs) -> ExitCode {
    let Some(root) = args.store.or_else(event_log::default_store) else {
        eprintln!("eft: HOME is not set; pass --store DIR");
        return ExitCode::FAILURE;
    };
    let result = match args.command {
        LogCommand::Show {
            conversation,
            kind,
            inline_blobs,
            json,
        } => open(&root, &conversation)
            .and_then(|(store, conv)| show(&store, &conv, &kind, inline_blobs, json)),
        LogCommand::Verify { conversation, json } => {
            open(&root, &conversation).and_then(|(store, conv)| verify(&store, &conv, json))
        }
        LogCommand::Tail { conversation } => {
            open(&root, &conversation).and_then(|(store, conv)| tail(&store, &conv))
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

/// How `show` prints an event.
enum Output {
    /// `seq  time  kind  [call=…]  body`, with blob contents if there is an inliner.
    Text(Option<Inliner>),
    /// Each line exactly as stored.
    Raw,
    /// The event written out again, each blob ref with what it shows.
    Json(Inliner),
}

fn show(
    store: &JsonlStore,
    conv: &ConversationId,
    kinds: &[String],
    inline_blobs: bool,
    json: bool,
) -> Result<ExitCode, Failure> {
    for kind in kinds {
        if !Body::KINDS.contains(&kind.as_str()) {
            eprintln!("eft: `{kind}` is not a kind this version of eft knows");
        }
    }
    let output = match (json, inline_blobs) {
        (false, false) => Output::Text(None),
        (false, true) => Output::Text(Some(Inliner::new(store, conv)?)),
        (true, false) => Output::Raw,
        (true, true) => Output::Json(Inliner::new(store, conv)?),
    };
    let mut out = BufWriter::new(io::stdout().lock());
    each_event(store, conv, 1, Seq::MAX, |event, line| {
        if !kinds.is_empty() && !kinds.iter().any(|k| k == event.kind()) {
            return Ok(());
        }
        match &output {
            Output::Text(inliner) => writeln!(out, "{}", text_line(event, inliner.as_ref())?)?,
            Output::Raw => {
                out.write_all(line)?;
                out.write_all(b"\n")?;
            }
            Output::Json(inliner) => writeln!(out, "{}", json_line(event, inliner)?)?,
        }
        Ok(())
    })?;
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

/// Exits 4 on a broken log, even when stdout is already closed.
fn verify(store: &JsonlStore, conv: &ConversationId, json: bool) -> Result<ExitCode, Failure> {
    let integrity = store.verify(conv)?;
    let code = match integrity {
        Integrity::Intact { .. } => ExitCode::SUCCESS,
        Integrity::Broken(_) => ExitCode::from(BROKEN),
    };
    match print_integrity(&integrity, json) {
        Ok(()) | Err(Failure::Pipe) => Ok(code),
        Err(e) => Err(e),
    }
}

fn print_integrity(integrity: &Integrity, json: bool) -> Result<(), Failure> {
    let mut out = io::stdout().lock();
    match integrity {
        Integrity::Intact { head, anchored } if json => writeln!(
            out,
            "{}",
            json!({"intact": true, "head": head, "anchored": anchored})
        )?,
        Integrity::Intact { head: 0, .. } => writeln!(out, "intact: the log is empty")?,
        Integrity::Intact { head, anchored } if anchored == head => {
            writeln!(out, "intact: {head} events, the head file matches")?
        }
        Integrity::Intact { head, anchored } => writeln!(
            out,
            "intact: {head} events, but the head file only anchors up to seq {anchored}: \
            the last {} chain correctly and nothing vouches for them",
            head - anchored
        )?,
        Integrity::Broken(Break { seq, problem }) => {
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
    Ok(())
}

/// Print every event, then poll the store for new ones. The subscriptions
/// of [`event_log::Log`] only see appends made in the writer's process, so a
/// reader in another process reads the store. Stops when stdout is closed,
/// as by `| head`, even while no event comes.
///
/// Reads only up to the seq the head file names: a line past it may not be
/// durable yet, and a failed append takes it back and reuses its seq.
fn tail(store: &JsonlStore, conv: &ConversationId) -> Result<ExitCode, Failure> {
    let mut out = io::stdout().lock();
    let mut next = 1;
    loop {
        let anchored = store.anchored(conv)?;
        next = each_event(store, conv, next, anchored, |event, _| {
            writeln!(out, "{}", text_line(event, None)?)?;
            Ok(())
        })?;
        out.flush()?;
        if stdout_closed() {
            return Ok(ExitCode::SUCCESS);
        }
        thread::sleep(POLL);
    }
}

/// Whether the reader of stdout is gone, without writing to it.
#[cfg(unix)]
fn stdout_closed() -> bool {
    let mut fd = libc::pollfd {
        fd: libc::STDOUT_FILENO,
        events: libc::POLLOUT,
        revents: 0,
    };
    // macOS reports a closed pipe only for an fd polled for writing.
    // SAFETY: one valid `pollfd`, and a timeout of 0.
    let n = unsafe { libc::poll(&mut fd, 1, 0) };
    n > 0 && fd.revents & (libc::POLLERR | libc::POLLHUP) != 0
}

#[cfg(not(unix))]
fn stdout_closed() -> bool {
    false
}

/// Call `f` on each event with `from <= seq <= to`, in order, with its
/// line as stored. Returns the seq after the last one. A line that can't be
/// read ends it with an error naming its seq, after the lines before it.
fn each_event(
    store: &JsonlStore,
    conv: &ConversationId,
    mut from: Seq,
    to: Seq,
    mut f: impl FnMut(&Event, &[u8]) -> Result<(), Failure>,
) -> Result<Seq, Failure> {
    let bad = |seq: Seq, e: &dyn std::fmt::Display| {
        Failure::Message(format!("seq {seq} can't be read: {e}"))
    };
    while from <= to {
        let limit = (to - from + 1).min(Seq::from(PAGE)) as u32;
        // The store parses only the first line of a page, so a bad line
        // later in it comes back as it is, and the lines before it show.
        let page = store
            .read_raw(conv, from, limit)
            .map_err(|e| bad(from, &e))?;
        if page.is_empty() {
            break;
        }
        for line in &page {
            let event: Event = serde_json::from_slice(line).map_err(|e| bad(from, &e))?;
            f(&event, line)?;
            // `max`: a line out of order in a broken log can't send us back.
            from = from.max(event.seq + 1);
        }
    }
    Ok(from)
}

/// `seq  time  kind  [call=…]  body`, with blob contents if there is an inliner.
fn text_line(event: &Event, inliner: Option<&Inliner>) -> Result<String, Failure> {
    let mut body = serde_json::to_value(event).map_err(encode)?["body"].take();
    if let Some(inliner) = inliner {
        inliner.inline(&mut body, false);
    }
    let call = match &event.call {
        Some(call) => format!("  call={}", clean(&call.0)),
        None => String::new(),
    };
    Ok(format!(
        "{:>6}  {}  {:<18}{call}  {body}",
        event.seq,
        event.ts,
        clean(event.kind())
    ))
}

/// The event as JSON, each blob ref with what it shows.
fn json_line(event: &Event, inliner: &Inliner) -> Result<String, Failure> {
    let mut body = serde_json::to_value(event).map_err(encode)?["body"].take();
    inliner.inline(&mut body, true);
    // An unknown body keeps the kind and writes the body as given.
    let mut event = event.clone();
    event.body = Body::Unknown {
        kind: event.kind().to_owned(),
        body,
    };
    serde_json::to_string(&event).map_err(encode)
}

fn encode(e: serde_json::Error) -> Failure {
    Failure::Message(e.to_string())
}

/// `s` with its control characters escaped, and those that change the
/// direction of text, so a log can't move the cursor, change the
/// terminal's colours or show a line in another order. The body is JSON,
/// already escaped.
pub(crate) fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let turns = matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        if c.is_control() || turns {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// Puts blob contents into bodies for `--inline-blobs`.
struct Inliner {
    blobs: LocalBlobStore,
    /// Blobs the conversation's `redacted` events name, with the reason:
    /// [`event_log::redactions`].
    redacted: HashMap<Digest, String>,
}

/// What a blob ref shows.
enum Shown {
    Text(String),
    Binary(u64),
    Redacted(String),
    Missing,
    /// The bytes don't hash to the blob's digest.
    Corrupt,
    Unreadable(String),
}

impl Inliner {
    fn new(store: &JsonlStore, conv: &ConversationId) -> Result<Self, Failure> {
        let mut redacted = HashMap::new();
        each_event(store, conv, 1, Seq::MAX, |event, _| {
            redacted.extend(event_log::redactions([event]));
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
                    Shown::Corrupt => ("corrupt", json!(true)),
                    Shown::Unreadable(e) => ("unreadable", json!(e)),
                };
                value[key] = v;
            } else {
                *value = json!(match shown {
                    Shown::Text(text) => text,
                    Shown::Binary(size) => format!("[{size} bytes, not UTF-8]"),
                    Shown::Redacted(reason) => format!("[redacted: {reason}]"),
                    Shown::Missing => "[missing]".to_owned(),
                    Shown::Corrupt => "[does not match its digest]".to_owned(),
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
            Ok(Content::Present(bytes)) if line_digest(&bytes) != *blob => Shown::Corrupt,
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
