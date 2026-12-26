//! The gate of training (docs/11, T3–T6): it measures a candidate on the
//! gate window, and says accept, reject or defer. The kernel's
//! [`gate`](kernel::gate) decides. Here is what it decides on, and the
//! record of it.
//!
//! The record is a stream of the log store of its own, `<store>/gate`. It
//! has the cases that were made for a gate window, the windows that were read,
//! what was measured of each candidate, and what was shown when a window
//! closed. It is for you. It
//! is not in the ledger, which a search may read: there is only whether
//! the candidate was accepted.

use std::collections::HashMap;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use event_log::{EventDraft, Fence, GATE, JsonlStore, LogStore};
use kernel::{Judged, Measured, Spent, Verdict, Window, broken, fixed};
use types::{
    Body, By, CandId, Commit, ConversationId, Digest, GateCase, GateCases, GateClosed, GateClosing,
    GateHead, GateInputs, GateOpened, GateQuery, GateShown, Seq, Timestamp,
};

use crate::{Conversations, Error, Placed, Recipe};

/// How long the gate waits for another eft that is at it.
const WAIT: Duration = Duration::from_secs(10);

/// The record of the gate of one store.
pub struct Record {
    store: JsonlStore,
    stream: ConversationId,
}

/// Where the gate is, by its record.
#[derive(Debug, Default)]
pub struct Recorded {
    /// The conversations of every gate window that closed.
    pub(crate) shown: Vec<ConversationId>,
    /// The newest conversation that training could read, and when it began.
    pub(crate) read: Option<(Timestamp, ConversationId)>,
    /// The gate window that it reads.
    pub(crate) open: Option<Open>,
    /// What was tried of each conversation that was held back.
    cases: HashMap<ConversationId, GateCases>,
    /// A window that is closed, and whose line is not there yet.
    unsaid: Option<GateClosed>,
}

#[derive(Debug)]
pub(crate) struct Open {
    pub(crate) window: GateOpened,
    spent: Spent,
}

impl Recorded {
    /// The cases that were made from this conversation when it was held back.
    pub(crate) fn cases(&self, id: &ConversationId) -> &[GateCase] {
        self.cases.get(id).map_or(&[], |tried| &tried.cases)
    }

    /// What was tried of the conversation up to `head`, and with this. `None`
    /// if it is to be tried.
    pub fn tried(&self, id: &ConversationId, head: Seq, with: &Digest) -> Option<&GateCases> {
        let tried = self.cases.get(id)?;
        (tried.head == head && tried.with == *with).then_some(tried)
    }
}

impl Open {
    fn closed(self, reason: GateClosing) -> GateClosed {
        let shown = self
            .window
            .conversations
            .into_iter()
            .map(|c| c.conversation);
        GateClosed {
            reason,
            shown: shown.collect(),
        }
    }
}

impl Record {
    /// The record of the store at `root`.
    pub fn open(root: &std::path::Path) -> Record {
        Record {
            store: JsonlStore::gate(root),
            stream: ConversationId(GATE.into()),
        }
    }

    /// Where the gate is now, with `recipe`, which the commit `at` wrote.
    /// A window that spent its cap or its queries, or that was opened with
    /// another recipe, is closed, whether its line is there or not.
    pub fn now(&self, recipe: &Recipe, at: &Commit) -> Result<Recorded, Error> {
        let mut now = Recorded::default();
        for event in self.store.read(&self.stream, 1, u32::MAX)? {
            match event.body {
                Body::GateCases(c) => {
                    now.cases.insert(c.conversation.clone(), c);
                }
                Body::GateOpened(window) => {
                    now.open = Some(Open {
                        window,
                        spent: Spent::default(),
                    });
                }
                Body::GateQuery(q) => {
                    if let Some(open) = &mut now.open {
                        open.spent.queries += 1;
                        open.spent.accepts += u32::from(q.accepted);
                    }
                }
                Body::GateClosed(c) => {
                    now.shown.extend(c.shown);
                    now.open = None;
                }
                Body::GateShown(s) => {
                    // `shows` writes only what is newer than the last.
                    now.read = Some((s.began, s.conversation));
                }
                _ => {}
            }
        }
        let reason = now.open.as_ref().and_then(|open| {
            if open.window.recipe != *at {
                return Some(GateClosing::Recipe);
            }
            spent(recipe, open.spent)
        });
        if let Some(reason) = reason
            && let Some(open) = now.open.take()
        {
            let closed = open.closed(reason);
            now.shown.extend(closed.shown.iter().cloned());
            now.unsaid = Some(closed);
        }
        Ok(now)
    }

    /// Takes the record: until what it returns is dropped, no other eft
    /// is at the gate, so none spends what this one counts on. Whoever
    /// judges a candidate keeps it until the ledger has the answer: the
    /// next eft then finds the candidate where this one brought it.
    pub fn hold(&self) -> Result<Held<'_>, Error> {
        match lease(&self.store, &self.stream, WAIT) {
            Ok(fence) => Ok(Held {
                record: self,
                fence,
            }),
            Err(event_log::Error::Leased) => Err(Error::Busy),
            Err(e) => Err(e.into()),
        }
    }
}

/// Takes the lease on `stream`, and waits up to `wait` for one who has it.
pub(crate) fn lease(
    store: &JsonlStore,
    stream: &ConversationId,
    wait: Duration,
) -> event_log::Result<Fence> {
    let start = Instant::now();
    loop {
        match store.acquire(stream) {
            Err(event_log::Error::Leased) if start.elapsed() < wait => {
                sleep(Duration::from_millis(20));
            }
            done => return done,
        }
    }
}

/// The time now, for an event.
pub(crate) fn now() -> Timestamp {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    Timestamp::from_ms(now.map_or(0, |d| d.as_millis() as u64))
}

/// Why a window that spent this is closed, if it is.
fn spent(recipe: &Recipe, spent: Spent) -> Option<GateClosing> {
    match recipe.gate.budget() {
        budget if budget.left(spent) => None,
        budget if spent.accepts >= budget.cap => Some(GateClosing::Cap),
        _ => Some(GateClosing::Queries),
    }
}

/// An error of the conversations, without the name of one.
fn unread(e: Error) -> Error {
    match e {
        Error::Store(_) => Error::Unread,
        e => e,
    }
}

/// The record, held to be at the gate.
pub struct Held<'a> {
    record: &'a Record,
    fence: Fence,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let _ = self.record.store.release(&self.record.stream, self.fence);
    }
}

impl Held<'_> {
    /// Whether the gate accepted this candidate already, as it is and on
    /// this `main`.
    fn accepted(&self, cand: &Asked) -> Result<bool, Error> {
        let Record { store, stream } = self.record;
        let events = store.read(stream, 1, u32::MAX)?;
        Ok(events.iter().any(|event| match &event.body {
            Body::GateQuery(q) => {
                q.accepted
                    && event.cand.as_ref() == Some(cand.id)
                    && (&q.commit, &q.main) == (cand.commit, cand.main)
            }
            _ => false,
        }))
    }

    /// Writes that training reads all up to `newest`. It is on disk before a
    /// plugin sees any of it, so none of it is held back again.
    pub fn shows(&self, newest: &Placed) -> Result<(), Error> {
        let place = (newest.began, newest.id.clone());
        if self.shown()?.is_some_and(|last| last >= place) {
            return Ok(());
        }
        let shown = GateShown {
            began: newest.began,
            conversation: newest.id.clone(),
        };
        self.write(None, Body::GateShown(shown))
    }

    /// The newest conversation that training could read, and when it began.
    pub(crate) fn shown(&self) -> Result<Option<(Timestamp, ConversationId)>, Error> {
        let Record { store, stream } = self.record;
        let shown = |event: types::Event| match event.body {
            Body::GateShown(s) => Some((s.began, s.conversation)),
            _ => None,
        };
        let events = store.read(stream, 1, u32::MAX)?;
        Ok(events.into_iter().filter_map(shown).max())
    }

    /// Writes what was tried of one conversation, before the next is.
    pub fn tried(&self, cases: GateCases) -> Result<(), Error> {
        self.write(None, Body::GateCases(cases))
    }

    fn write(&self, cand: Option<&CandId>, body: Body) -> Result<(), Error> {
        let draft = EventDraft {
            ts: now(),
            call: None,
            cand: cand.cloned(),
            by: By::Kernel,
            body,
        };
        let Record { store, stream } = self.record;
        store.append(stream, draft, self.fence)?;
        Ok(())
    }
}

/// The gate of training of one store, as the recipe on `main` sets it.
pub struct Gate<'a> {
    pub record: &'a Held<'a>,
    /// The conversations, and which there are.
    pub log: &'a dyn LogStore,
    pub ids: &'a [ConversationId],
    pub recipe: &'a Recipe,
    /// The last commit that changed the recipe.
    pub at: &'a Commit,
    /// When the recipe changed since it was written: each closed a gate
    /// window.
    pub closed: &'a [Timestamp],
}

/// Measures the candidate once on a conversation, up to an event of it.
/// `None` is for one that is not scored.
pub type Measure<'a> = &'a dyn Fn(&ConversationId, Seq) -> Result<Option<Measured>, Error>;

/// A candidate at the gate: its last commit, and the last of `main`.
pub struct Asked<'a> {
    pub id: &'a CandId,
    pub commit: &'a Commit,
    pub main: &'a Commit,
}

impl Gate<'_> {
    /// Whether `cand` lands. Each conversation of the window is measured
    /// as often as the recipe says, and all of that is one query: the
    /// answer is one bit.
    ///
    /// One that was accepted and did not land, since eft was stopped or
    /// git refused, is accepted still while neither it nor `main` changed.
    /// That accept is spent already: nothing is measured and nothing is
    /// written, also if the window is closed by now. One that was rejected
    /// is measured again, as another query.
    ///
    /// The window is read only if it is full: the recipe's size is what
    /// the bound of docs/11, 11.9, is worked out with. Until then a
    /// candidate is deferred, and nothing is measured or spent.
    ///
    /// The caller has checked, with the record held, that `cand` is still
    /// where it left it and that `cand.main` is still the commit of `main`.
    pub fn judge(&self, cand: Asked, measure: Measure) -> Result<Judged, Error> {
        let judged = |verdict| Judged {
            verdict,
            commit: cand.commit.clone(),
            main: cand.main.clone(),
        };
        let held = self.record;
        if held.accepted(&cand)? {
            return Ok(judged(Verdict::Accept));
        }
        let mut now = self.now()?;
        let mut open = match now.open.take() {
            Some(open) => open,
            None => {
                let all = Conversations::read(self.log, self.ids, self.recipe);
                let placed = all.map_err(unread)?;
                let placed = placed.placed(self.recipe, self.closed, &now);
                match self.open(&placed, &now, None)? {
                    Some(window) => Open {
                        window,
                        spent: Spent::default(),
                    },
                    None => return Ok(judged(Verdict::Defer)),
                }
            }
        };

        let (mut fixes, mut breaks) = (Vec::new(), Vec::new());
        let heads = &open.window.conversations;
        for (conversation, head) in heads.iter().map(|h| (&h.conversation, &h.head)) {
            let again = 0..self.recipe.gate.reproduce.get();
            let measured = again.map(|_| measure(conversation, *head).map_err(unread));
            // One that is not scored is neither.
            let Some(measured) = measured.collect::<Result<Option<Vec<_>>, _>>()? else {
                continue;
            };
            if fixed(&measured) {
                fixes.push(conversation.clone());
            }
            if broken(&measured) {
                breaks.push(conversation.clone());
            }
        }
        let rule = self.recipe.gate.rule();
        let holds = rule.holds(fixes.len() as u32, breaks.len() as u32);
        // What is frozen did not come here: the mechanical gate refused it.
        let verdict = kernel::gate(false, open.spent, self.recipe.gate.budget(), holds);
        let accepted = verdict == Verdict::Accept;
        let query = GateQuery {
            commit: cand.commit.clone(),
            main: cand.main.clone(),
            fixed: fixes,
            broken: breaks,
            accepted,
        };
        // On disk before anyone gets the bit.
        held.write(Some(cand.id), Body::GateQuery(query))?;
        open.spent.queries += 1;
        open.spent.accepts += u32::from(accepted);
        if let Some(reason) = spent(self.recipe, open.spent) {
            held.write(None, Body::GateClosed(open.closed(reason)))?;
        }
        Ok(judged(verdict))
    }

    /// Where the gate is now. A window that is closed has its line then.
    pub fn now(&self) -> Result<Recorded, Error> {
        let mut now = self.record.record.now(self.recipe, self.at)?;
        if let Some(closed) = now.unsaid.take() {
            self.record.write(None, Body::GateClosed(closed))?;
        }
        Ok(now)
    }

    /// The window that is open, if it was opened with `inputs` and `still` says
    /// of what it holds that it can be measured as it was. Else it is closed,
    /// and what it held is shown. An error leaves it as it is.
    pub fn window<T, E: From<Error>>(
        &self,
        inputs: &GateInputs,
        still: impl FnOnce(&[GateHead]) -> Result<Option<T>, E>,
    ) -> Result<Option<T>, E> {
        let Some(open) = self.now()?.open else {
            return Ok(None);
        };
        if open.window.inputs.as_ref() == Some(inputs)
            && let Some(still) = still(&open.window.conversations)?
        {
            return Ok(Some(still));
        }
        let closed = open.closed(GateClosing::Changed);
        self.record.write(None, Body::GateClosed(closed))?;
        Ok(None)
    }

    /// Opens the gate window of `placed`, if it is full: where the gate is
    /// `now`, with none open. Each conversation is read up to where it is now,
    /// or up to where its cases were made from.
    pub fn open(
        &self,
        placed: &[Placed],
        now: &Recorded,
        inputs: Option<GateInputs>,
    ) -> Result<Option<GateOpened>, Error> {
        let gate: Vec<_> = placed.iter().filter(|p| p.window == Window::Gate).collect();
        let count = gate.iter().filter(|p| p.counts).count();
        if count < self.recipe.windows.gate.get() as usize {
            return Ok(None);
        }
        let fresh = self.recipe.gate.evidence.fresh;
        let head = |p: &Placed| {
            let tried = now.cases.get(&p.id).filter(|_| fresh);
            Ok(GateHead {
                head: match tried {
                    Some(tried) => tried.head,
                    None => self.log.head(&p.id).map_err(|_| Error::Unread)?,
                },
                conversation: p.id.clone(),
                cases: tried.map_or_else(Vec::new, |tried| tried.cases.clone()),
            })
        };
        let window = GateOpened {
            recipe: self.at.clone(),
            conversations: gate.into_iter().map(head).collect::<Result<_, Error>>()?,
            inputs,
        };
        self.record.write(None, Body::GateOpened(window.clone()))?;
        Ok(Some(window))
    }
}
