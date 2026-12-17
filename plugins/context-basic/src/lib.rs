//! Default messages builder: the chat messages of the next request, built
//! from the log.
//!
//! - One system message: the fixed text, the workspace, then the
//!   projections' text.
//! - Each message and steer of yours as a user message, where it landed.
//! - Each reply as an assistant message with its calls, and right after it
//!   one tool message per call, in order, that says how the call ended: its
//!   output, or why it failed, was refused or did not finish. A call whose
//!   arguments you edited also says what they became. State changes stay out.
//! - An output longer than its share of the budget keeps its start and its
//!   end, with a line in the middle that says how much is cut and how to
//!   see it. Your messages are never cut.
//!
//! When the messages pass the budget, whole old blocks go, oldest first,
//! until they fill about half of it: a message of yours, or a reply with
//! the results of its calls. One line says what was left out. The current
//! turn's messages of yours and the newest block always stay. Sizes come
//! from the blob references, and the cut comes from one pass over the log
//! in order, so it moves only when the budget fills: the requests between
//! two cuts start the same, and the provider's prompt cache keeps working.
//! A token counts as four bytes.

wit_bindgen::generate!({ path: "../../wit", world: "harness:api/messages" });

use std::collections::HashMap;

use harness::api::log_read::{self, Event};
use serde_json::{Value, json};

/// The rules are those of Pi's system prompt that fit eft's tools
/// (github.com/earendil-works/pi at 1a6ac0b, MIT).
const SYSTEM: &str = "\
You are eft, a coding agent. You help the user inspect files, run commands and change code in \
their workspace. Each call says what it will touch, and some calls wait for the user's approval.

Rules:
- Read files with the file tool, not with cat or sed in the shell.
- Use the shell to list and search files, with ls, rg or find.
- Make targeted edits. Write a whole file only when it is new or needs a complete rewrite.
- Be concise in your answers.
- Show file paths clearly when you work with files.";

/// Events read at a time.
const PAGE: u64 = 256;

/// The most of one call's output a request holds. The outputs of one reply
/// also share at most a quarter of the budget.
const OUTPUT_BYTES: u64 = 32 << 10;
const OUTPUTS_SHARE: u64 = 4;

/// About what a message adds to its text.
const OVERHEAD: u64 = 40;

/// About the size of a line eft writes, such as why a call has no output.
const LINE: u64 = 200;

/// The tool a model call is logged under.
const MODEL_TOOL: &str = "model";

/// A payload, by its blob reference.
#[derive(Clone, Debug, PartialEq)]
struct Blob {
    digest: String,
    size: u64,
}

impl Blob {
    fn from(v: &Value) -> Option<Blob> {
        Some(Blob {
            digest: v["blob"].as_str()?.to_string(),
            size: v["size"].as_u64()?,
        })
    }

    /// Its text, whole.
    fn text(&self) -> Option<String> {
        log_read::blob(&self.digest, clamp(self.size))
    }
}

fn clamp(n: u64) -> u32 {
    n.min(u32::MAX as u64) as u32
}

/// What the log says about one tool call.
#[derive(Debug, Default)]
struct Call {
    /// The arguments of each `call.declared`: a second one means you
    /// edited them.
    args: Vec<Blob>,
    /// It started to run.
    ran: bool,
    /// Its final state, and why.
    end: Option<(String, Option<String>)>,
    output: Option<Blob>,
    /// Why the votes against it said no.
    denials: Vec<String>,
}

impl Call {
    /// The arguments you gave it, if you edited them.
    fn edited(&self) -> Option<&Blob> {
        match (self.args.first(), self.args.last()) {
            (Some(first), Some(last)) if first.digest != last.digest => Some(last),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq)]
enum Kind {
    /// A message or steer of yours.
    User(Blob),
    /// A reply: the model that sent it, its body, and the prefix of its
    /// calls' ids, `<turn>.<step>.`.
    Reply {
        model: String,
        response: Blob,
        prefix: String,
    },
}

/// What is kept or left out as a whole.
#[derive(Debug)]
struct Block {
    kind: Kind,
    /// The turn it is in, from 1.
    turn: u32,
    /// About how many bytes it adds.
    size: u64,
}

/// The log, read once.
#[derive(Default)]
struct History {
    workspace: Option<String>,
    blocks: Vec<Block>,
    calls: HashMap<String, Call>,
    /// How many calls each reply made, by prefix.
    count: HashMap<String, u64>,
}

/// Where the reading is in the log.
#[derive(Default)]
struct Reading {
    turn: u32,
    open: bool,
    /// The prefix of the last model call's id.
    prefix: Option<String>,
}

impl History {
    fn read(at: Seqno) -> History {
        let mut h = History::default();
        let mut r = Reading::default();
        let mut start = 1;
        let end = log_read::head().min(at);
        while start <= end {
            let n = (end - start + 1).min(PAGE);
            let events = log_read::read(start, n as u32);
            let Some(last) = events.last() else { break };
            start = last.seq + 1;
            for e in &events {
                h.event(e, &mut r);
            }
        }
        h
    }

    fn event(&mut self, e: &Event, r: &mut Reading) {
        let call = e.call.as_deref().unwrap_or("");
        // Most events are state changes and the model call's own: skip
        // them before parsing their body.
        let model_call = call.ends_with(MODEL_TOOL) && e.kind != "call.proposed";
        if model_call || e.kind == "conversation.state" || e.kind == "model.request" {
            return;
        }
        let body: Value = serde_json::from_str(&e.body).unwrap_or(Value::Null);
        match e.kind.as_str() {
            "conversation.started" => {
                self.workspace = body["workspace"].as_str().map(str::to_string);
            }
            "input.user" | "input.steer" => {
                if !r.open {
                    r.turn += 1;
                    r.open = true;
                }
                if let Some(b) = Blob::from(&body["message"]) {
                    self.push(Kind::User(b), r.turn);
                }
            }
            "turn.ended" => r.open = false,
            "model.response" => {
                let prefix = r.prefix.take().unwrap_or_else(|| format!("{}.", e.seq));
                if let Some(response) = Blob::from(&body["response"]) {
                    let model = body["model"].as_str().unwrap_or("").to_string();
                    let kind = Kind::Reply {
                        model,
                        response,
                        prefix,
                    };
                    self.push(kind, r.turn);
                }
            }
            "call.proposed" if body["tool"] == MODEL_TOOL => {
                r.prefix = call.strip_suffix(MODEL_TOOL).map(str::to_string);
            }
            _ if call.is_empty() || call.ends_with(MODEL_TOOL) => {}
            "call.proposed" => {
                let p = &call[..call.rfind('.').map_or(0, |i| i + 1)];
                *self.count.entry(p.to_string()).or_default() += 1;
                self.calls.entry(call.to_string()).or_default();
            }
            kind => {
                let Some(c) = self.calls.get_mut(call) else {
                    return;
                };
                match kind {
                    "call.declared" => c.args.extend(Blob::from(&body["args"])),
                    "call.vote" if matches!(body["vote"].as_str(), Some("deny" | "failed")) => {
                        c.denials
                            .extend(body["reason"].as_str().map(str::to_string));
                    }
                    "call.state" => {
                        let state = body["state"].as_str().unwrap_or("");
                        c.ran |= state == "Enforcing";
                        if matches!(state, "Done" | "Refused" | "Failed" | "Cancelled") {
                            let reason = body["reason"].as_str().map(str::to_string);
                            c.end = Some((state.to_string(), reason));
                        }
                    }
                    "call.result" => {
                        c.output = Blob::from(&body["output"]);
                        let state = body["state"].as_str().unwrap_or("Done");
                        c.end = Some((state.to_string(), None));
                    }
                    _ => {}
                }
            }
        }
    }

    fn push(&mut self, kind: Kind, turn: u32) {
        self.blocks.push(Block {
            kind,
            turn,
            size: 0,
        });
    }

    /// The most of each output of a reply that made `n` calls, in a
    /// budget of `budget` bytes.
    fn share(budget: u64, n: u64) -> u64 {
        OUTPUT_BYTES.min(budget / OUTPUTS_SHARE / n.max(1))
    }

    /// Sets each block's size from the blob references, without reading
    /// the blobs.
    fn measure(&mut self, budget: u64) {
        for b in &mut self.blocks {
            b.size = OVERHEAD
                + match &b.kind {
                    Kind::User(text) => text.size,
                    Kind::Reply {
                        response, prefix, ..
                    } => {
                        let n = self.count.get(prefix).copied().unwrap_or(0);
                        let share = History::share(budget, n);
                        let calls = (1..=n).map(|k| {
                            let call = self.calls.get(&format!("{prefix}{k}"));
                            OVERHEAD + call.map_or(LINE, |c| answer_size(c, share))
                        });
                        response.size + calls.sum::<u64>()
                    }
                };
        }
    }
}

fn answer_size(c: &Call, share: u64) -> u64 {
    let edit = c.edited().map_or(0, |a| a.size + LINE);
    let reasons: u64 = c.denials.iter().map(|r| r.len() as u64).sum();
    let reason = c.end.as_ref().and_then(|(_, r)| r.as_ref());
    edit + match &c.output {
        Some(o) if o.size > share => share + LINE,
        Some(o) => o.size,
        None => LINE + reasons + reason.map_or(0, |r| r.len() as u64),
    }
}

/// Which blocks stay, found in one pass over them in log order: when they
/// pass `room` bytes, the oldest go until they fill half of it. Your
/// blocks in the newest block's turn stay, and so does the newest block.
/// Returns whether each block stays, and how many bytes stay.
fn cut(blocks: &[Block], room: u64) -> (Vec<bool>, u64) {
    let mut keep = vec![true; blocks.len()];
    let mut total = 0;
    for (i, b) in blocks.iter().enumerate() {
        total += b.size;
        if total <= room {
            continue;
        }
        for (j, old) in blocks[..i].iter().enumerate() {
            if total <= room / 2 {
                break;
            }
            let yours = matches!(old.kind, Kind::User(_)) && old.turn == b.turn;
            if keep[j] && !yours {
                keep[j] = false;
                total -= old.size;
            }
        }
    }
    (keep, total)
}

fn plural(n: u64, what: &str) -> String {
    match n {
        1 => format!("1 {what}"),
        n => format!("{n} {what}s"),
    }
}

/// The line that stands for the blocks left out.
fn left_out(blocks: &[Block], keep: &[bool]) -> String {
    let gone = || {
        blocks
            .iter()
            .zip(keep)
            .filter(|(_, k)| !**k)
            .map(|(b, _)| b)
    };
    let yours = gone().filter(|b| matches!(b.kind, Kind::User(_))).count() as u64;
    let replies = gone().count() as u64 - yours;
    let tokens = gone().map(|b| b.size).sum::<u64>().div_ceil(4);
    let what = match (yours, replies) {
        (0, r) => plural(r, "earlier step"),
        (u, 0) => plural(u, "earlier message"),
        (u, r) => format!("{} and {}", plural(u, "earlier message"), plural(r, "step")),
    };
    format!(
        "[{what}, about {tokens} tokens, were left out here to fit the context. \
         Read again what you need from them.]"
    )
}

/// An output cut to `share` bytes: its start and its end, and a line
/// between them that says what is cut.
fn output(o: &Blob, share: u64) -> String {
    if o.size <= share {
        return o.text().unwrap_or_else(gone);
    }
    let half = clamp(share / 2);
    let head = log_read::blob(&o.digest, half);
    let tail = log_read::blob_range(&o.digest, o.size.saturating_sub(half.into()), half);
    let (Some(head), Some(tail)) = (head, tail) else {
        return gone();
    };
    let cut = o.size - head.len() as u64 - tail.len() as u64;
    format!(
        "{head}\n[eft cut {cut} of {} bytes here. To see them, ask for less at a time, \
         such as a range of lines, or write long output to a file and read it in parts.]\n{tail}",
        o.size
    )
}

fn gone() -> String {
    "[This text is no longer in the log.]".into()
}

/// The text that answers a call: how it ended.
fn answer(c: Option<&Call>, share: u64) -> String {
    let not_run = "[eft stopped before this call ran. It did not run.]".to_string();
    let Some(c) = c else { return not_run };
    let reason = c.end.as_ref().and_then(|(_, r)| r.clone());
    let text = match c.end.as_ref().map(|(s, _)| s.as_str()) {
        Some("Done") => match &c.output {
            Some(o) => output(o, share),
            None => "[The call is done.]".into(),
        },
        Some("Failed") => format!("[The call failed: {}]", reason.unwrap_or_default()),
        Some("Refused") => match reason.as_deref() {
            Some("denied by you") => "[The user refused this call. It did not run.]".into(),
            Some("the ask expired") => {
                "[The user did not answer in time, so this call did not run.]".into()
            }
            _ if !c.denials.is_empty() => format!(
                "[A policy refused this call: {}. It did not run.]",
                c.denials.join("; ")
            ),
            r => format!(
                "[This call was refused: {}. It did not run.]",
                r.unwrap_or("no reason given")
            ),
        },
        Some("Cancelled") => match (reason.is_some(), c.ran) {
            (false, false) => "[The user stopped the turn before this call ran. It did not run.]",
            (false, true) => {
                "[The user stopped the turn while this call ran. It may have done part of its work.]"
            }
            (true, false) => "[eft stopped before this call ran. It did not run.]",
            (true, true) => {
                "[eft stopped while this call ran. It may have done part or all of its work.]"
            }
        }
        .into(),
        _ => return not_run,
    };
    match c.edited() {
        Some(args) => format!(
            "[The user changed the arguments of this call to: {}]\n{text}",
            args.text().unwrap_or_else(gone)
        ),
        None => text,
    }
}

/// A reply as an assistant message, then its calls' answers.
fn reply(h: &History, model: &str, response: &Blob, prefix: &str, budget: u64) -> Vec<Value> {
    let Some(r) = response
        .text()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return vec![json!({"role": "assistant", "content": gone()})];
    };
    let content = r["content"].as_str().unwrap_or("");
    let calls = r["tool_calls"].as_array().map_or(&[][..], |c| &c[..]);
    // A reply with neither text nor calls says nothing.
    if content.is_empty() && calls.is_empty() {
        return Vec::new();
    }
    let share = History::share(budget, h.count.get(prefix).copied().unwrap_or(0));
    let mut tool_calls = Vec::new();
    let mut answers = Vec::new();
    for (k, c) in calls.iter().enumerate() {
        // The id is the log's, so it is unique in the conversation whatever
        // ids the provider sent, and it has only letters, digits and `_`.
        let call = format!("{prefix}{}", k + 1);
        let id = format!("call_{}", call.replace('.', "_"));
        tool_calls.push(json!({
            "id": id,
            "type": "function",
            "function": {"name": c["tool"], "arguments": c["args"]},
        }));
        let content = answer(h.calls.get(&call), share);
        answers.push(json!({"role": "tool", "tool_call_id": id, "content": content}));
    }
    let mut m = json!({"role": "assistant", "content": content});
    if !tool_calls.is_empty() {
        if content.is_empty() {
            m["content"] = Value::Null;
        }
        m["tool_calls"] = Value::Array(tool_calls);
    }
    if !r["echo"].is_null() {
        m["echo"] = json!({"model": model, "value": r["echo"]});
    }
    let mut out = vec![m];
    out.extend(answers);
    out
}

struct ContextBasic;

impl Guest for ContextBasic {
    fn build(at: Seqno, budget_tokens: u32, system: String) -> Result<String, String> {
        let budget = u64::from(budget_tokens) * 4;
        let mut h = History::read(at);
        let mut prompt = SYSTEM.to_string();
        if let Some(w) = &h.workspace {
            prompt.push_str(&format!("\n\nThe workspace is {w}."));
        }
        if !system.is_empty() {
            prompt.push_str("\n\n");
            prompt.push_str(&system);
        }
        h.measure(budget);
        let room = budget.saturating_sub(prompt.len() as u64 + OVERHEAD + LINE);
        let (keep, total) = cut(&h.blocks, room);
        if total > room {
            return Err(format!(
                "what must stay in the context (the system prompt, your messages of this \
                 turn and the last step) is about {} tokens, more than context_tokens = \
                 {budget_tokens}: raise it in eft.toml, or send a shorter message",
                (total + prompt.len() as u64).div_ceil(4)
            ));
        }
        let mut out = vec![json!({"role": "system", "content": prompt})];
        // The line goes where the last block left out was.
        let last_gone = keep.iter().rposition(|k| !k);
        for (i, b) in h.blocks.iter().enumerate() {
            if !keep[i] {
                if Some(i) == last_gone {
                    let line = left_out(&h.blocks, &keep);
                    out.push(json!({"role": "user", "content": line}));
                }
                continue;
            }
            match &b.kind {
                Kind::User(text) => {
                    let text = text.text().unwrap_or_else(gone);
                    out.push(json!({"role": "user", "content": text}));
                }
                Kind::Reply {
                    model,
                    response,
                    prefix,
                } => out.extend(reply(&h, model, response, prefix, budget)),
            }
        }
        Ok(Value::Array(out).to_string())
    }
}

export!(ContextBasic);

#[cfg(test)]
mod tests {
    use super::*;

    fn blob() -> Blob {
        Blob {
            digest: String::new(),
            size: 0,
        }
    }

    fn user(turn: u32, size: u64) -> Block {
        let kind = Kind::User(blob());
        Block { kind, turn, size }
    }

    fn step(turn: u32, size: u64) -> Block {
        let kind = Kind::Reply {
            model: String::new(),
            response: blob(),
            prefix: String::new(),
        };
        Block { kind, turn, size }
    }

    #[test]
    fn the_cut_moves_only_when_the_room_fills_and_keeps_your_turn() {
        let mut blocks = vec![user(1, 10), step(1, 10), user(2, 10)];
        blocks.extend((0..20).map(|_| step(2, 10)));
        let mut moves = 0;
        for n in 1..=blocks.len() {
            let (keep, total) = cut(&blocks[..n], 100);
            assert!(total <= 100);
            // Your message of the turn and the newest block stay.
            assert!(n < 3 || keep[2]);
            assert!(keep[n - 1]);
            let (before, _) = cut(&blocks[..n - 1], 100);
            if before[..] != keep[..n - 1] {
                moves += 1;
                // It moves only once the room is full, and to half of it.
                assert!(total <= 50, "{n}: {total}");
            }
        }
        assert_eq!(moves, 3);
    }

    #[test]
    fn what_must_stay_is_kept_even_past_the_room() {
        let blocks = [step(1, 10), user(2, 500), step(2, 10)];
        let (keep, total) = cut(&blocks, 100);
        assert_eq!(keep, [false, true, true]);
        assert_eq!(total, 510);
    }

    #[test]
    fn the_line_counts_what_was_left_out() {
        let blocks = [user(1, 8), step(1, 400), step(1, 400), user(2, 4)];
        let line = left_out(&blocks, &[false, false, false, true]);
        assert!(line.starts_with("[1 earlier message and 2 steps, about 202 tokens,"));
        let line = left_out(&blocks, &[true, false, true, true]);
        assert!(line.starts_with("[1 earlier step, about 100 tokens,"));
    }
}
