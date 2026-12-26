//! A sub-agent: a conversation that a call of a tool starts, runs for one
//! turn and gets the last reply of.
//!
//! It is a conversation as any other, with a log, a context and votes of its
//! own, and these limits:
//!
//! - its calls lie inside the claims of the call that started it (W3), and
//!   the policies vote on each. What you allow in advance holds for it too,
//!   and nobody answers its asks;
//! - it may spend half of what the turn has left, and what it spends counts
//!   in the turn (L4);
//! - a stop of the turn stops it (V5);
//! - it starts no sub-agent.
//!
//! The log of the call has an `agent.started` before it and an
//! `agent.ended` with what it spent. After a crash it is not resumed: its
//! call is cancelled, and recovery logs the end.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use event_log::{Content, LogStore};
use kernel::Grant;
use serde_json::Value;
use types::{
    AgentEnded, AgentStarted, Allow, Body, By, CallState, ConversationId, ConversationStarted,
    EndReason, Event, Seq, Tokens,
};

use crate::{
    AgentLoop, Asker, Error, EventDraft, Inbox, InboxItem, Open, Timestamp, is_model_call, lock,
    now_ms,
};

/// How often the call that waits for a sub-agent looks for a stop.
const LOOK: Duration = Duration::from_millis(20);

/// Events read at a time.
const PAGE: u32 = 1024;

impl Asker {
    /// Runs a sub-agent on `task` with the tools named `tools`. The inner
    /// error is for the tool, the outer one ends the turn.
    pub(crate) fn delegate(
        &self,
        open: &mut Open,
        g: &Grant,
        task: &str,
        tools: &[String],
    ) -> Result<Result<String, String>, Error> {
        if self.nested {
            return Ok(Err("a sub-agent can't start another one".into()));
        }
        let budget = open.left(&self.config.budget).half();
        if budget.is_spent() {
            return Ok(Err("too little of the turn's budget is left".into()));
        }
        let mut plugins = self.plugins.clone();
        let named = |name: &String| {
            let mut all = plugins.tools.iter();
            all.any(|t| t.plugin.spec().name == *name)
        };
        if let Some(none) = tools.iter().find(|name| !named(name)) {
            return Ok(Err(format!("no tool is named `{none}`")));
        }
        plugins
            .tools
            .retain(|t| tools.contains(&t.plugin.spec().name));
        let mut config = self.config.clone();
        config.budget = budget;
        // Nobody is there to answer.
        config.gate.ask_ms = 0;

        let id = self.free(g)?;
        let started = AgentStarted {
            conversation: id.clone(),
        };
        self.append(open, g, By::Kernel, Body::AgentStarted(started))?;
        let (allow, workspace) = self.allowed.clone();
        self.begin(&id, workspace)?;
        let mut agent = AgentLoop::new(
            plugins,
            self.log.clone(),
            self.blobs.clone(),
            Arc::new(self.gateway.quiet()),
            config,
        )?;
        agent.within = Some(g.claims().clone());
        let inbox = Inbox::default();
        if allow != Allow::Ask {
            inbox.send(InboxItem::Allow(allow));
        }
        inbox.send(InboxItem::Message(task.into()));
        // On a thread of its own: this one's stack has the tool on it.
        let reason = thread::scope(|s| {
            let run = s.spawn(|| agent.turn(&id, &inbox));
            let mut told = false;
            while !run.is_finished() {
                if !told && self.live.inbox.stopping() {
                    inbox.send(InboxItem::Stop);
                    told = true;
                }
                thread::sleep(LOOK);
            }
            run.join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })?;
        if let Some(outage) = agent.unanswered().filter(kernel::outage) {
            *lock(&self.unanswered) = Some(outage);
        }
        // It gives up the lease.
        drop(agent);
        let reason = reason.unwrap_or(EndReason::Failed);
        let ended = ended(&*self.log, id.clone(), reason)?;
        self.append(open, g, By::Kernel, Body::AgentEnded(ended))?;
        Ok(match reason {
            EndReason::Completed => self.said(&id)?,
            EndReason::BudgetExhausted => {
                Err("the sub-agent spent its budget before it was done".into())
            }
            EndReason::StoppedByYou => Err("the sub-agent was stopped".into()),
            EndReason::Failed => Err(format!("the sub-agent failed: {}", self.why(&id)?)),
        })
    }

    /// The first id that no sub-agent of this call has.
    fn free(&self, g: &Grant) -> Result<ConversationId, Error> {
        let mut k = 1;
        loop {
            let id = event_log::agent_id(&self.c, g.call(), k);
            if self.log.head(&id)? == 0 {
                return Ok(id);
            }
            k += 1;
        }
    }

    /// Starts the log of the sub-agent `id`, which works in `workspace`.
    fn begin(&self, id: &ConversationId, workspace: String) -> Result<(), Error> {
        let draft = EventDraft {
            ts: Timestamp::from_ms(now_ms()),
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::ConversationStarted(ConversationStarted {
                workspace,
                snapshot: None,
            }),
        };
        let fence = self.log.acquire(id)?;
        let logged = self.log.append(id, draft, fence);
        self.log.release(id, fence)?;
        logged?;
        Ok(())
    }

    /// The text of the last reply in the log of `id`.
    fn said(&self, id: &ConversationId) -> Result<Result<String, String>, Error> {
        let mut last = None;
        each(&*self.log, id, |e| {
            if let Body::ModelResponse(r) = &e.body {
                last = Some(r.response.blob.clone());
            }
        })?;
        let reply = match last {
            Some(blob) => self.blobs.get(&blob)?,
            None => Content::Missing,
        };
        let text = match &reply {
            Content::Present(bytes) => serde_json::from_slice(bytes).unwrap_or(Value::Null),
            _ => Value::Null,
        };
        Ok(match text["content"].as_str().map(str::trim) {
            None | Some("") => Err("the sub-agent gave no answer".into()),
            Some(text) => Ok(text.into()),
        })
    }

    /// Why the turn in the log of `id` failed.
    fn why(&self, id: &ConversationId) -> Result<String, Error> {
        let mut why = None;
        each(&*self.log, id, |e| match &e.body {
            Body::CallState(s) if s.reason.is_some() => why.clone_from(&s.reason),
            Body::TurnEnded(t) if t.error.is_some() => why.clone_from(&t.error),
            _ => {}
        })?;
        Ok(why.unwrap_or_else(|| "its log doesn't say why".into()))
    }
}

/// Calls `f` with every event of `c`, in order.
fn each(
    log: &(dyn LogStore + Send + Sync),
    c: &ConversationId,
    mut f: impl FnMut(&Event),
) -> Result<(), Error> {
    let mut next: Seq = 1;
    loop {
        let events = log.read(c, next, PAGE)?;
        let Some(last) = events.last() else {
            return Ok(());
        };
        next = last.seq + 1;
        events.iter().for_each(&mut f);
    }
}

/// How the sub-agent `id` ended, with what its log says that it spent.
pub(crate) fn ended(
    log: &(dyn LogStore + Send + Sync),
    id: ConversationId,
    reason: EndReason,
) -> Result<AgentEnded, Error> {
    let mut tokens = Tokens {
        input: 0,
        output: 0,
        reasoning: 0,
    };
    let mut model_calls = 0;
    each(log, &id, |e| {
        if let Some(t) = e.body.tokens() {
            tokens.input += t.input;
            tokens.output += t.output;
            tokens.reasoning += t.reasoning;
        }
        // As `Open::observe` counts them.
        model_calls += match (&e.body, &e.call) {
            (Body::ModelRequest(_), _) => 1,
            (Body::CallState(s), Some(call)) if s.state == CallState::Enforcing => {
                u64::from(is_model_call(call))
            }
            _ => 0,
        };
    })?;
    Ok(AgentEnded {
        conversation: id,
        reason,
        model_calls,
        tokens,
    })
}
