//! Training (docs/11). For now: the recipe, the windows that it puts your
//! conversations in, the forward pass for a policy, a replay, and the gate.
//!
//! - [`Recipe`] is `train.toml`, your settings for training.
//! - [`windows`] says which conversations the search may learn from, and
//!   which are held back from it (T5).
//! - [`Gate`] says whether a candidate lands, from what [`measure`] gives
//!   on the gate window.
//! - [`Registry`] has what is made from conversations to train on, and says
//!   who may read it.
//!
//! A policy is a pure function of a call and the log before it. So its
//! vote on a call that is in a log can be taken again, with no model and no
//! effect: "would this policy have changed any past decision?" (docs/03).
//!
//! - [`decided`] reads the calls that were decided out of a conversation's
//!   events, with the votes, the verdict and your answer.
//! - [`votes`] takes the votes of other policies on one of them.
//! - [`replay`] does both for a conversation. Each new verdict is scored
//!   against what you answered, by the kernel's [`effect`](kernel::effect).
//!
//! A vote is taken on the log as it was when the call began to be decided:
//! the policy reads no event after that.

mod artifact;
mod gate;
mod recipe;
mod registry;
mod windows;

use std::collections::HashMap;
use std::fmt;

use agent_loop::{LoadedPlugin, is_model_call};
use event_log::{BlobStore, Content, LogStore};
use host::Policy;
use kernel::{Effect, Measured, Said};
use types::{
    BlobRef, Body, By, CallDeclared, CallId, CallState, CallVote, Claims, Commit, ConversationId,
    ConversationState, Decision, Event, Seq,
};

pub use artifact::{Draft, MAKES, Maker, Manifest, NewFile, Parent, SourceFile, Span, show};
pub use gate::{Asked, Gate, Held, Measure, Record, Recorded};
pub use recipe::{
    Evidence, Fresh, GateLimits, NetGain, Objective, Params, ProviderName, Recipe, TrainBudget,
    Trainers, Validators, WindowSizes,
};
pub use registry::{
    Access, Artifact, ArtifactError, Files, Making, Now, Origin, Registry, run_store, run_stores,
};
pub use windows::{Conversations, Placed, windows};

#[derive(Debug)]
pub enum Error {
    /// The log or the blobs can't be read.
    Store(event_log::Error),
    /// `train.toml` is not valid.
    Recipe(String),
    /// The arguments of this call are no longer kept: they were redacted, or
    /// are missing. Without them no vote on it can be taken again.
    Args(CallId),
    /// Another eft is at the gate of training.
    Busy,
    /// The gate of training can't read a conversation. It does not say
    /// which: whoever submits a candidate would learn what the gate window
    /// holds.
    Unread,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Store(e) => write!(f, "the store: {e}"),
            Error::Recipe(why) => write!(f, "train.toml: {why}"),
            Error::Args(call) => write!(f, "the arguments of call `{}` are gone", call.0),
            Error::Busy => f.write_str("another eft is at the gate of training: submit it again"),
            Error::Unread => f.write_str(
                "a conversation of the store can't be read, and the gate of training needs \
                 them all: `eft control` names the first log that it can't read",
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<event_log::Error> for Error {
    fn from(e: event_log::Error) -> Error {
        Error::Store(e)
    }
}

/// One time that a call was decided, as the log has it. A call that you
/// edited is decided once more, with its new arguments. The model call is
/// not among them: no policy votes on it.
#[derive(Clone, Debug, PartialEq)]
pub struct Decided {
    pub call: CallId,
    /// The seq of the event that began it: a vote reads the log up to here.
    pub at: Seq,
    pub tool: String,
    pub args: BlobRef,
    pub claims: Claims,
    /// The commit that its turn ran. `None` until the turn has ended, and
    /// for what a turn decided before it was cut short and taken up again:
    /// another version may have ended it, and the log does not say.
    pub commit: Option<Commit>,
    /// The votes, each with who cast it.
    pub votes: Vec<(By, CallVote)>,
    /// The meet of the votes and the kernel's base. `None` if there was
    /// none: you stopped the turn first, or the log ends here.
    pub verdict: Option<Decision>,
    /// What you answered, if it asked you and you did.
    pub said: Option<Said>,
}

/// Every time that a call was decided in `events`, a conversation's from
/// its first on, in order.
pub fn decided(events: &[Event]) -> Vec<Decided> {
    let mut out: Vec<Decided> = Vec::new();
    let mut declared: HashMap<&CallId, &CallDeclared> = HashMap::new();
    // The calls that are being decided: where each is in `out`, and
    // whether it asks you.
    let mut open: HashMap<&CallId, (usize, bool)> = HashMap::new();
    // Where the calls of the turn that has not ended begin in `out`.
    let mut turn = 0;
    for e in events {
        match (&e.body, &e.call) {
            (Body::CallDeclared(d), Some(call)) => {
                declared.insert(call, d);
            }
            (Body::CallState(s), Some(call))
                if s.state == CallState::Deciding && !is_model_call(call) =>
            {
                let Some(d) = declared.get(call) else {
                    continue;
                };
                open.insert(call, (out.len(), false));
                out.push(Decided {
                    call: call.clone(),
                    at: e.seq,
                    tool: d.tool.clone(),
                    args: d.args.clone(),
                    claims: d.claims.clone(),
                    commit: None,
                    votes: Vec::new(),
                    verdict: None,
                    said: None,
                });
            }
            (Body::CallState(s), Some(call)) => match open.get_mut(call) {
                Some((i, asks @ false)) => {
                    out[*i].verdict = s.verdict;
                    *asks = s.state == CallState::Asking;
                    if !*asks {
                        open.remove(call);
                    }
                }
                Some((i, true)) => {
                    out[*i].said = kernel::said(s);
                    open.remove(call);
                }
                None => {}
            },
            (Body::CallVote(v), Some(call)) => {
                if let Some((i, _)) = open.get(call) {
                    out[*i].votes.push((e.by.clone(), v.clone()));
                }
            }
            // The loop takes up a turn that was cut short. `turn.ended` will
            // have the commit of this loop, which may not be the one that
            // decided the calls so far.
            (Body::ConversationState(ConversationState::Recovering), _) => turn = out.len(),
            (Body::TurnEnded(t), _) => {
                for d in &mut out[turn..] {
                    d.commit = Some(t.commit.clone());
                }
                turn = out.len();
            }
            _ => {}
        }
    }
    out
}

/// The votes on `d` with `policies` in place of the plugins that voted,
/// each on the log as it was at `d.at`. The kernel's own votes stay as the
/// log has them, and where it voted no policy is asked: it denied a tool
/// that was not loaded.
///
/// `policies` must be loaded on a host that reads the log of `c`.
pub fn votes(
    policies: &[LoadedPlugin<Policy>],
    blobs: &dyn BlobStore,
    c: &ConversationId,
    d: &Decided,
) -> Result<Vec<(By, CallVote)>, Error> {
    let kernels: Vec<_> = d
        .votes
        .iter()
        .filter(|v| v.0 == By::Kernel)
        .cloned()
        .collect();
    if !kernels.is_empty() {
        return Ok(kernels);
    }
    let args = match blobs.get(&d.args.blob)? {
        Content::Present(bytes) => String::from_utf8(bytes).ok(),
        Content::Redacted { .. } | Content::Missing => None,
    };
    let args = args.ok_or_else(|| Error::Args(d.call.clone()))?;
    let vote = |p: &LoadedPlugin<Policy>| {
        let by = By::Plugin {
            plugin: p.name.clone(),
            artifact: p.artifact.clone(),
        };
        let vote = p.plugin.vote(c, d.at, &d.call, &d.tool, &args, &d.claims);
        (by, vote)
    };
    Ok(policies.iter().map(vote).collect())
}

/// A decided call, with the votes and the verdict of a replay.
#[derive(Clone, Debug, PartialEq)]
pub struct Replayed {
    pub decided: Decided,
    pub votes: Vec<(By, CallVote)>,
    pub verdict: Decision,
}

impl Replayed {
    /// What the new verdict is next to the ask in the log. `None` for a
    /// call that you did not answer: it says nothing of what you wanted.
    pub fn effect(&self) -> Option<Effect> {
        Some(kernel::effect(self.decided.said?, self.verdict))
    }
}

/// A conversation, decided again by other policies.
#[derive(Clone, Debug, PartialEq)]
pub struct Replay {
    pub calls: Vec<Replayed>,
    /// The tokens that the conversation spent on its model, in and out. A
    /// replay calls no model, so they are the log's.
    pub tokens: u64,
}

/// `outcome` of `train-data` (wit/train.wit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub checks: Vec<(String, bool)>,
    pub tokens: u64,
}

impl Replay {
    /// How many of the calls that you answered have this effect.
    pub fn count(&self, effect: Effect) -> usize {
        let has = |c: &&Replayed| c.effect() == Some(effect);
        self.calls.iter().filter(has).count()
    }

    /// The kernel's [`checks`](kernel::checks) of the new verdicts.
    pub fn outcome(&self) -> Outcome {
        let answered = |c: &Replayed| Some((c.decided.said?, c.verdict));
        let answered: Vec<_> = self.calls.iter().filter_map(answered).collect();
        let named = |(name, passed): (&str, bool)| (name.to_string(), passed);
        Outcome {
            checks: kernel::checks(&answered).into_iter().map(named).collect(),
            tokens: self.tokens,
        }
    }
}

/// Conversation `c` of `log`, up to its event `head`, decided again by
/// `policies`: the verdict on each call is the meet of `base`, the kernel's
/// own, with their votes.
///
/// `policies` must be loaded on a host that reads `log`.
pub fn replay(
    log: &dyn LogStore,
    blobs: &dyn BlobStore,
    c: &ConversationId,
    head: Seq,
    base: Decision,
    policies: &[LoadedPlugin<Policy>],
) -> Result<Replay, Error> {
    let events = log.read(c, 1, u32::try_from(head).unwrap_or(u32::MAX))?;
    let tokens = |e: &Event| e.body.tokens().map_or(0, |t| t.input + t.output);
    let again = |decided: Decided| {
        let votes = votes(policies, blobs, c, &decided)?;
        let cast: Vec<_> = votes.iter().map(|v| v.1.vote).collect();
        Ok(Replayed {
            verdict: kernel::decide(base, &cast),
            decided,
            votes,
        })
    };
    Ok(Replay {
        calls: decided(&events)
            .into_iter()
            .map(again)
            .collect::<Result<_, Error>>()?,
        tokens: events.iter().map(tokens).sum(),
    })
}

/// Conversation `c` up to its event `head`, measured once: whether it
/// passes by `outcomes` with the policies `before`, those of `main`, and
/// with `after`, the candidate's. `None` if it is not scored: it has none
/// of these outcomes by then, or it can't be replayed, since the arguments
/// of a call are gone.
pub fn measure(
    log: &dyn LogStore,
    blobs: &dyn BlobStore,
    (c, head): (&ConversationId, Seq),
    base: Decision,
    [before, after]: [&[LoadedPlugin<Policy>]; 2],
    outcomes: &[String],
) -> Result<Option<Measured>, Error> {
    let passes = |policies| match replay(log, blobs, c, head, base, policies) {
        Ok(replay) => {
            let checks = replay.outcome().checks;
            let checks: Vec<_> = checks.iter().map(|c| (c.0.as_str(), c.1)).collect();
            Ok(kernel::passes(&checks, outcomes))
        }
        Err(Error::Args(_)) => Ok(None),
        Err(e) => Err(e),
    };
    let both = (passes(before)?, passes(after)?);
    Ok(match both {
        (Some(before), Some(after)) => Some(Measured { before, after }),
        _ => None,
    })
}
