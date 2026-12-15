//! The envelope: one JSONL line.

use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

use crate::{Body, By, CallId, CandId, ConversationId, Digest, Seq};

/// One event, as written on one line of the log.
///
/// Fields are written in the order of docs/19: `v`, `seq`, `ts`,
/// `conversation`, `kind`, `call`, `cand`, `by`, `body`, `prev`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(try_from = "WireIn")]
pub struct Event {
    /// Envelope version.
    pub v: u32,
    pub seq: Seq,
    /// UTC time, RFC 3339, milliseconds: `2026-12-03T10:15:02.123Z`.
    pub ts: String,
    pub conversation: ConversationId,
    /// The call this event belongs to, if any.
    pub call: Option<CallId>,
    /// The candidate this event belongs to, if any.
    pub cand: Option<CandId>,
    pub by: By,
    /// `kind` and `body`.
    pub body: Body,
    /// SHA-256 of the previous line's raw bytes (F2). `None` on the first line.
    pub prev: Option<Digest>,
}

impl Event {
    pub fn kind(&self) -> &str {
        self.body.kind()
    }
}

#[derive(Serialize)]
struct WireOut<'a> {
    v: u32,
    seq: Seq,
    ts: &'a str,
    conversation: &'a ConversationId,
    kind: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    call: Option<&'a CallId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cand: Option<&'a CandId>,
    by: &'a By,
    #[serde(serialize_with = "serialize_body")]
    body: &'a Body,
    #[serde(skip_serializing_if = "Option::is_none")]
    prev: Option<&'a Digest>,
}

fn serialize_body<S: Serializer>(body: &&Body, s: S) -> Result<S::Ok, S::Error> {
    body.serialize_body(s)
}

impl Serialize for Event {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        WireOut {
            v: self.v,
            seq: self.seq,
            ts: &self.ts,
            conversation: &self.conversation,
            kind: self.body.kind(),
            call: self.call.as_ref(),
            cand: self.cand.as_ref(),
            by: &self.by,
            body: &self.body,
            prev: self.prev.as_ref(),
        }
        .serialize(s)
    }
}

#[derive(Deserialize)]
struct WireIn {
    v: u32,
    seq: Seq,
    ts: String,
    conversation: ConversationId,
    kind: String,
    #[serde(default)]
    call: Option<CallId>,
    #[serde(default)]
    cand: Option<CandId>,
    by: By,
    body: Value,
    #[serde(default)]
    prev: Option<Digest>,
}

impl TryFrom<WireIn> for Event {
    type Error = String;

    fn try_from(w: WireIn) -> Result<Self, Self::Error> {
        let kind = w.kind;
        let body =
            Body::from_parts(kind.clone(), w.body).map_err(|e| format!("body of `{kind}`: {e}"))?;
        Ok(Event {
            v: w.v,
            seq: w.seq,
            ts: w.ts,
            conversation: w.conversation,
            call: w.call,
            cand: w.cand,
            by: w.by,
            body,
            prev: w.prev,
        })
    }
}
