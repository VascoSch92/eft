//! Event envelope and kinds, claims, decision, vote, ids.
//!
//! One event is one JSONL line of a conversation log, as fixed in
//! `docs/19-log-and-trace-format.md` of the architecture repo. Payloads never
//! appear inline: a body holds [`BlobRef`]s (F1). Readers ignore unknown
//! fields, and an unknown `kind` parses as [`Body::Unknown`], so old readers
//! keep working when schemas grow (F5).

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod event;
mod timestamp;

pub use event::Event;
pub use timestamp::Timestamp;

/// The envelope version written by this crate (`v`).
pub const ENVELOPE_VERSION: u32 = 1;

/// Gapless event number in a conversation log (O2).
pub type Seq = u64;

/// A typed resource key, such as `file:/abs/a.py` or `host:api.example.com`.
pub type Key = String;

macro_rules! id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);
    };
}

id!(
    /// A conversation id, such as `conv_01JE7Q`.
    ConversationId
);
id!(
    /// A tool call id, unique in its conversation.
    CallId
);
id!(
    /// A candidate self-edit id.
    CandId
);
id!(
    /// A content hash written as `sha256:<64 hex>`.
    Digest
);
id!(
    /// A git commit of the harness source (I6).
    Commit
);

/// A payload in the blob store, referenced by hash and size (F1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    pub blob: Digest,
    pub size: u64,
}

/// Provenance of an event: the kernel, or a plugin and the hash of its built artifact.
///
/// Written as `{"kernel":true}` or `{"plugin":"tool-fs","artifact":"sha256:…"}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ByRepr", into = "ByRepr")]
pub enum By {
    Kernel,
    Plugin { plugin: String, artifact: Digest },
}

#[derive(Serialize, Deserialize)]
struct ByRepr {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    kernel: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    artifact: Option<Digest>,
}

impl TryFrom<ByRepr> for By {
    type Error = &'static str;

    fn try_from(r: ByRepr) -> Result<Self, Self::Error> {
        match r {
            ByRepr {
                kernel: true,
                plugin: None,
                artifact: None,
            } => Ok(By::Kernel),
            ByRepr {
                kernel: false,
                plugin: Some(plugin),
                artifact: Some(artifact),
            } => Ok(By::Plugin { plugin, artifact }),
            _ => Err(r#"`by` must be {"kernel":true} or {"plugin":…,"artifact":…}"#),
        }
    }
}

impl From<By> for ByRepr {
    fn from(by: By) -> Self {
        match by {
            By::Kernel => ByRepr {
                kernel: true,
                plugin: None,
                artifact: None,
            },
            By::Plugin { plugin, artifact } => ByRepr {
                kernel: false,
                plugin: Some(plugin),
                artifact: Some(artifact),
            },
        }
    }
}

/// The outcome of a meet over votes, ordered deny < ask < allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Deny,
    Ask,
    Allow,
}

/// A policy's vote as logged. `Failed` is written by the kernel for a trap,
/// timeout or malformed vote, and counts as deny (A2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vote {
    Deny,
    Ask,
    Allow,
    Abstain,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Risk {
    ReadOnly,
    Reversible,
    Destructive,
}

/// How a call's output may leave what the model sees, as its tool says. It
/// is logged for a compactor; nothing acts on it yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Retention {
    /// Only you can drop it.
    Pinned,
    /// The model can get it again, as a file it read.
    Refetchable,
    /// A summary can replace it, as for the output of a command.
    Summarizable,
    /// Dropped first, as progress messages.
    Ephemeral,
}

/// What one call would read and write, and how risky it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub reads: Vec<Key>,
    pub writes: Vec<Key>,
    pub risk: Risk,
}

/// The states of a tool call after it was declared (docs/15, level 1).
/// `Proposed` and `Declared` have their own kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallState {
    Scheduled,
    Deciding,
    Asking,
    Granted,
    Enforcing,
    Done,
    Refused,
    Failed,
    Cancelled,
}

impl CallState {
    /// Done, Refused, Failed and Cancelled are final: nothing follows them.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            CallState::Done | CallState::Refused | CallState::Failed | CallState::Cancelled
        )
    }
}

/// The states of a candidate: a change to the agent that goes to the gate
/// (docs/15, level 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandState {
    /// It is being changed, on its branch.
    Draft,
    /// It was handed to the gate.
    Submitted,
    /// The kernel builds it.
    Building,
    /// What was built is checked: it loads as what its slots need.
    Mechanical,
    /// Your validators run on it.
    Validating,
    /// It is at the gate of training.
    Gating,
    /// It waits for your review.
    Asking,
    /// It is on `main`, with a tag.
    Accepted,
    /// It waits for the next turn to begin.
    Pending,
    /// It runs your conversations.
    Live,
    Kept,
    RolledBack,
    Rejected,
    /// `main` moved under it. It is rebased and built again.
    Superseded,
    /// It no longer works with what a new eft ships, and is bound no more.
    Unbound,
    /// The gate window is spent. It waits for the next one.
    Deferred,
    /// It was stopped before it was accepted.
    Cancelled,
}

impl CandState {
    /// Kept, RolledBack, Rejected, Unbound and Cancelled are final: nothing
    /// follows them (V4).
    pub fn is_final(self) -> bool {
        use CandState::*;
        matches!(self, Kept | RolledBack | Rejected | Unbound | Cancelled)
    }

    /// Its name, as eft shows it.
    pub fn name(self) -> &'static str {
        use CandState::*;
        match self {
            Draft => "draft",
            Submitted => "submitted",
            Building => "building",
            Mechanical => "mechanical",
            Validating => "validating",
            Gating => "gating",
            Asking => "asking",
            Accepted => "accepted",
            Pending => "pending",
            Live => "live",
            Kept => "kept",
            RolledBack => "rolled-back",
            Rejected => "rejected",
            Superseded => "superseded",
            Unbound => "unbound",
            Deferred => "deferred",
            Cancelled => "cancelled",
        }
    }
}

/// What a plugin is: the WIT world that its component fills (docs/17).
/// These are the kinds that a slot of `eft.toml` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginKind {
    Messages,
    Projection,
    Policy,
    Tool,
    ModelAdapter,
}

impl PluginKind {
    pub const ALL: [PluginKind; 5] = [
        PluginKind::Messages,
        PluginKind::Projection,
        PluginKind::Policy,
        PluginKind::Tool,
        PluginKind::ModelAdapter,
    ];

    /// Its name, as a `plugin.toml` has it: that of its WIT world.
    pub fn name(self) -> &'static str {
        match self {
            PluginKind::Messages => "messages",
            PluginKind::Projection => "projection",
            PluginKind::Policy => "policy",
            PluginKind::Tool => "tool",
            PluginKind::ModelAdapter => "model-adapter",
        }
    }
}

/// Who changes a plugin (docs/10).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tier {
    /// Only you change it: no candidate does (T1).
    Kernel,
    /// A candidate changes it.
    Gated,
    /// A candidate changes it, and it can do less than a gated one.
    Free,
}

impl Tier {
    /// Its name, as a `plugin.toml` has it.
    pub fn name(self) -> &'static str {
        match self {
            Tier::Kernel => "kernel",
            Tier::Gated => "gated",
            Tier::Free => "free",
        }
    }
}

/// Why a turn, or the conversation, ended (docs/15, level 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndReason {
    Completed,
    BudgetExhausted,
    StoppedByYou,
    Failed,
}

/// Body of `conversation.state` (docs/15, level 0).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state")]
pub enum ConversationState {
    Idle,
    Running { step: u32 },
    AwaitingAnswer,
    Ended { reason: EndReason },
    Recovering,
}

/// Body of `conversation.started`, the first event of a conversation: the
/// directory it works in, as an absolute, canonical path. Plugins learn it
/// from the log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationStarted {
    pub workspace: String,
    /// The files the workspace held. `None` in a log from before they were
    /// kept, and in a fresh run, whose `run.started` names its environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Snapshot>,
}

/// Body of `context.files`: the files that the context plugins asked for and
/// that the log did not have yet, as they were then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextFiles {
    pub files: Vec<ContextFile>,
    /// The patterns they asked for, such as `.agents/skills/*/SKILL.md`. The
    /// files that match are in `files`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
}

/// One of them. With neither `content` nor `error`, it was not there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextFile {
    /// Its path in the workspace, as the plugin gave it or as its pattern
    /// matched it. One in your home folder starts with `~/`. It is the
    /// pattern itself in an error that is about no single file.
    pub path: String,
    /// Its absolute, canonical path, if a pattern matched it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub real: Option<String>,
    /// Its start, or all of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<BlobRef>,
    /// How many bytes after `content` are left out.
    #[serde(default)]
    pub left_out: u64,
    /// Why eft did not read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The files a conversation started from: a commit in the store's
/// `snapshots.git`, or why there is none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<Commit>,
    /// How many files and directories are not in it: those not in git whose
    /// names often hold secrets, other repos, and what can't be read.
    #[serde(default)]
    pub left_out: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What you let a conversation do without asking: an answer you give in
/// advance to every ask it covers. It never turns a deny into an allow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Allow {
    /// Nothing: every ask waits for your answer.
    #[default]
    Ask,
    /// Reading and writing files inside the workspace, but no file that
    /// often holds secrets.
    Edits,
    /// Everything.
    All,
}

impl Allow {
    /// Its name, as you type it.
    pub fn name(self) -> &'static str {
        match self {
            Allow::Ask => "ask",
            Allow::Edits => "edits",
            Allow::All => "all",
        }
    }
}

/// Body of `input.allow`: what you allow from now on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputAllow {
    pub allow: Allow,
}

/// Body of `input.user` and `input.steer`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputBody {
    pub message: BlobRef,
}

impl Body {
    /// The tokens of a finished model call: a reply to the agent, or the
    /// answer to a tool's question. Or those of all the calls of a sub-agent,
    /// or about how many a reply that broke off took.
    pub fn tokens(&self) -> Option<&Tokens> {
        match self {
            Body::ModelResponse(r) | Body::ModelAnswer(r) => Some(&r.tokens),
            Body::AgentEnded(a) => Some(&a.tokens),
            Body::ModelRetry(r) => r.tokens.as_ref(),
            _ => None,
        }
    }
}

/// Body of `model.request`: what a tool asks the model during its call. The
/// agent's own model calls are calls, with the request as their arguments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRequest {
    pub model: String,
    pub request: BlobRef,
}

/// Body of `model.response`, a reply to the agent, and of `model.answer`,
/// the answer to the `model.request` of a tool's call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub model: String,
    pub response: BlobRef,
    pub tokens: Tokens,
    /// The model's reasoning as text, if it gave any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<BlobRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    #[serde(rename = "in")]
    pub input: u64,
    #[serde(rename = "out")]
    pub output: u64,
    /// Of `output`, those spent reasoning. 0 if the provider doesn't say.
    #[serde(default)]
    pub reasoning: u64,
}

/// Body of `agent.started`: the call of this event starts a sub-agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStarted {
    /// The conversation of the sub-agent, with a log of its own.
    pub conversation: ConversationId,
}

/// Body of `agent.ended`: the sub-agent that the call of this event started
/// has ended, and what it spent, which counts in the turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEnded {
    pub conversation: ConversationId,
    /// `Failed` too if eft crashed while it ran.
    pub reason: EndReason,
    pub model_calls: u64,
    pub tokens: Tokens,
}

/// Body of `model.retry`: the model call just before it failed, as its final
/// state says, and the model is called again after a wait.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRetry {
    /// The HTTP status it failed with, or the one that a stream gave with its
    /// error. `None` if the connection failed, or the reply ended halfway.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    pub wait_ms: u64,
    /// If a part of the reply came: about what it took, since the provider
    /// counts only a whole one. One token for every four bytes of the request
    /// and of the text and the reasoning that came. Its calls are not counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
}

/// Body of `call.proposed`: the model emitted a call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallProposed {
    pub tool: String,
    pub args: BlobRef,
}

/// Body of `call.declared`: the tool's claims came back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallDeclared {
    pub tool: String,
    pub claims: Claims,
    pub args: BlobRef,
}

/// Body of `call.vote`: one policy's vote on one call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallVote {
    pub vote: Vote,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Body of `call.state`: a kernel transition of one call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallStateChange {
    pub state: CallState,
    /// The meet of the votes, once decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<Decision>,
    /// Why a call was refused or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When an ask expires (V2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<Timestamp>,
}

/// Body of `candidate.state`: a kernel transition of one candidate, in the
/// ledger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandStateChange {
    pub state: CandState,
    /// The last commit of the candidate then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<Commit>,
    /// The last commit of `main` then: where the candidate was made, what
    /// moved under it, or what it landed on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<Commit>,
    /// Why it was rejected, if that may be told (V6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When the time for your review is over (V2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<Timestamp>,
}

/// A conversation of a gate window, and how far the gate reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateHead {
    pub conversation: ConversationId,
    /// Its last event when the gate first read the window. What it grows
    /// by after that is not read.
    pub head: Seq,
    /// Its cases, if the recipe asks for fresh runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cases: Vec<GateCase>,
}

/// A case that the gate may run: the digests of a task, an environment and a
/// verifier, and the execution plan that they were admitted on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateCase {
    pub task: Digest,
    pub environment: Digest,
    pub verifier: Digest,
    pub plan: Value,
}

/// What a gate window is measured with, besides its cases and the recipe: with
/// another, the window is closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateInputs {
    /// The hash of `eft.toml` on `main` without `[plugins]`.
    pub settings: Digest,
    /// The build of the plugin that grades.
    pub grader: Digest,
}

/// Body of `gate.opened`: the gate of training reads a gate window for
/// the first time (docs/11, T5). The window is these conversations until
/// it closes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateOpened {
    /// The last commit that changed the recipe: with another, the window
    /// is closed.
    pub recipe: Commit,
    pub conversations: Vec<GateHead>,
    /// `None` if nothing is run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<GateInputs>,
}

/// Body of `gate.cases`: eft tried to make cases from a conversation that is
/// held back, for the gate window. The last one of a conversation holds. It is
/// for you.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateCases {
    pub conversation: ConversationId,
    /// Up to which event it was read. With more of them it is tried again.
    pub head: Seq,
    /// The hash of all else that decides what is made and admitted. With
    /// another, it is tried again.
    pub with: Digest,
    pub cases: Vec<GateCase>,
    /// What no workspace could be set up for, so that nothing was found out of
    /// it. Only that is tried again the next time, and nothing is made anew.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_set_up: Vec<GateNotSetUp>,
    /// Why there is no other case.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<GateLeftOut>,
}

/// The digests of what may be a case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateNotSetUp {
    pub task: Digest,
    pub environment: Digest,
    pub verifier: Digest,
}

/// Why there is no case. It has no words of a plugin: they can have some of
/// the conversation, and would stay here after that was deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateLeftOut {
    pub why: NoCase,
    /// The plugin that made nothing, by its name in the recipe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoCase {
    /// The conversation can't be read, as after a redaction.
    Gone,
    /// The plugin failed.
    Failed,
    /// The plugin needs more calls of the model than `[budget]` has.
    Budget,
    /// Nothing that was made is a task with its check and an environment.
    Nothing,
    /// One was made, and was not admitted.
    NotAdmitted,
}

/// Body of `gate.query`: what the gate measured of one candidate on the
/// gate window, and what it said. It is for you: the search gets
/// `accepted`, and nothing else (T3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateQuery {
    /// The last commit of the candidate.
    pub commit: Commit,
    /// The last commit of `main`, which it is measured against.
    pub main: Commit,
    /// The conversations that fail with `main` and pass with it.
    pub fixed: Vec<ConversationId>,
    /// The conversations that pass with `main` and fail with it.
    pub broken: Vec<ConversationId>,
    pub accepted: bool,
}

/// Why a gate window closed (T4, T5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GateClosing {
    /// It accepted as many candidates as its cap.
    Cap,
    /// It was asked as often as it may be.
    Queries,
    /// You changed the recipe.
    Recipe,
    /// Something else that it froze changed, or a case of it is gone.
    Changed,
}

/// Body of `gate.closed`: the gate window that the gate read closed, and
/// what it held is shown. Those conversations are never held back again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateClosed {
    pub reason: GateClosing,
    pub shown: Vec<ConversationId>,
}

/// Body of `gate.shown`: training began to read, up to this conversation and
/// the time it began. It and all that began before are never held back again,
/// also if it is no longer in the store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateShown {
    pub began: Timestamp,
    pub conversation: ConversationId,
}

/// One of the four windows of training, oldest first (docs/11, T5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Window {
    /// The search reads its traces.
    Train,
    /// The search sees its scores.
    Dev,
    /// The gate decides on it, and the search learns one bit (T3).
    Gate,
    /// The newest. Nothing of it is shown while the agent trains.
    Test,
}

/// What a training artifact is (docs/17).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArtifactKind {
    /// What one attempt did.
    Trajectory,
    /// What the agent is asked to do.
    Task,
    /// What a workspace starts from, and what it has to offer.
    Environment,
    /// How the result of a task is checked.
    Verifier,
}

/// Names one version of a training artifact for good: `digest` is that of
/// the manifest that eft wrote. It is no permission to read it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub kind: ArtifactKind,
    pub digest: Digest,
}

/// All that is made from one source. It lies in one window as a whole.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Family {
    /// A conversation, and when it began: its window is worked out each
    /// time, as windows move.
    Conversation {
        conversation: ConversationId,
        began: Timestamp,
    },
    /// What you added yourself, by its first artifact. You said its window.
    Added { added: Digest, window: Window },
}

/// An artifact that was made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Made {
    #[serde(flatten)]
    pub artifact: ArtifactRef,
    /// The hash of what it says, wherever it came from: two families can
    /// have the same.
    pub content: Digest,
}

/// Body of `artifact.made`: all that one call made, so that there is all of
/// it or nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactMade {
    pub family: Family,
    pub artifacts: Vec<Made>,
}

/// Body of `artifact.revoked`: what was made from this conversation is not
/// read again, and nothing more is made from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRevoked {
    pub conversation: ConversationId,
}

/// Body of `call.result`: the call's final state and its output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallResult {
    pub state: CallState,
    pub output: BlobRef,
    pub retention: Retention,
}

/// Body of `turn.ended`. Carries the harness commit the turn ran (I6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEnded {
    pub reason: EndReason,
    pub commit: Commit,
    /// Why the turn failed, when no call's final state says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// How a fresh run ended (docs/17).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunEnd {
    /// The agent's turn ended, also if it failed.
    Finished,
    /// The run reached its limit of time or tokens.
    Limit,
    /// The workspace could not be set up. The agent did nothing, so this
    /// is in a report and in no log.
    SetupFailed,
    /// The budget that paid for it was spent. This is in a report alone: the
    /// log of one that had begun says `limit`.
    CutShort,
    /// What checks the task gave no answer, so this is no failed task. The
    /// log ends before the check: this is in a report too, and in no log.
    Ungraded,
}

/// Body of `run.started`: the conversation is a fresh run of a task, in a
/// workspace of its own (docs/17).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStarted {
    pub task: Digest,
    pub environment: Digest,
    /// The execution plan. Its digest is that of the blob.
    pub plan: BlobRef,
    /// The version of the agent.
    pub commit: Commit,
    /// The recipe's answer to every ask: nobody is there to give one.
    pub allow: Allow,
}

/// Body of `run.ended`: how a fresh run ended, and what it spent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEnded {
    pub end: RunEnd,
    /// In and out.
    pub tokens: u64,
    pub wall_ms: u64,
}

/// Body of `redacted`: a blob was deleted (F4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redacted {
    pub blob: Digest,
    pub reason: String,
}

macro_rules! kinds {
    ($($kind:literal => $variant:ident($ty:ty),)*) => {
        /// The kind-specific part of an event: `kind` and `body` together.
        #[derive(Clone, Debug, PartialEq)]
        pub enum Body {
            $($variant($ty),)*
            /// A kind this reader does not know, kept as it was read. Also any
            /// body to write as given, as `eft log` does with inlined blobs.
            Unknown { kind: String, body: Value },
        }

        impl Body {
            /// Every kind this crate knows.
            pub const KINDS: &[&str] = &[$($kind),*];

            /// The `kind` string written in the envelope.
            pub fn kind(&self) -> &str {
                match self {
                    $(Body::$variant(_) => $kind,)*
                    Body::Unknown { kind, .. } => kind,
                }
            }

            pub(crate) fn from_parts(kind: String, body: Value) -> Result<Self, serde_json::Error> {
                Ok(match kind.as_str() {
                    $($kind => Body::$variant(serde_json::from_value(body)?),)*
                    _ => Body::Unknown { kind, body },
                })
            }

            /// The body as JSON, as the envelope writes it.
            pub fn to_json(&self) -> Result<Value, serde_json::Error> {
                match self {
                    $(Body::$variant(b) => serde_json::to_value(b),)*
                    Body::Unknown { body, .. } => Ok(body.clone()),
                }
            }

            pub(crate) fn serialize_body<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self {
                    $(Body::$variant(b) => b.serialize(s),)*
                    Body::Unknown { body, .. } => body.serialize(s),
                }
            }
        }
    };
}

kinds! {
    "conversation.started" => ConversationStarted(ConversationStarted),
    "conversation.state" => ConversationState(ConversationState),
    "context.files" => ContextFiles(ContextFiles),
    "input.user" => InputUser(InputBody),
    "input.steer" => InputSteer(InputBody),
    "input.allow" => InputAllow(InputAllow),
    "model.request" => ModelRequest(ModelRequest),
    "model.response" => ModelResponse(ModelResponse),
    "model.answer" => ModelAnswer(ModelResponse),
    "model.retry" => ModelRetry(ModelRetry),
    "agent.started" => AgentStarted(AgentStarted),
    "agent.ended" => AgentEnded(AgentEnded),
    "call.proposed" => CallProposed(CallProposed),
    "call.declared" => CallDeclared(CallDeclared),
    "call.vote" => CallVote(CallVote),
    "call.state" => CallState(CallStateChange),
    "call.result" => CallResult(CallResult),
    "turn.ended" => TurnEnded(TurnEnded),
    "candidate.state" => CandidateState(CandStateChange),
    "gate.cases" => GateCases(GateCases),
    "gate.opened" => GateOpened(GateOpened),
    "gate.query" => GateQuery(GateQuery),
    "gate.closed" => GateClosed(GateClosed),
    "gate.shown" => GateShown(GateShown),
    "artifact.made" => ArtifactMade(ArtifactMade),
    "artifact.revoked" => ArtifactRevoked(ArtifactRevoked),
    "run.started" => RunStarted(RunStarted),
    "run.ended" => RunEnded(RunEnded),
    "redacted" => Redacted(Redacted),
}
