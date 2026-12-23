//! The ledger: what happened to each candidate.
//!
//! It is a stream of the log store, next to the conversations and in their
//! format, with their hash chain (docs/19). Only the kernel writes it: no
//! call of a plugin reaches it. Each line is a state that a candidate came
//! to, with the commit it had then, and [`kernel::cand_next`] says which
//! state may follow which. A step that it does not have is refused, and
//! nothing is written.
//!
//! One run of a candidate starts as a draft and ends accepted, rejected
//! or cancelled, once. The same candidate may be submitted again: that is
//! another run, which starts as a draft again.

use std::collections::HashMap;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use event_log::{EventDraft, Fence, Integrity, JsonlStore, LEDGER, LogStore};
use kernel::{CandStep, cand_next};
use types::{Body, By, CandId, CandState, CandStateChange, Commit, ConversationId, Seq, Timestamp};

use crate::Error;

/// How long a write waits for another eft that writes the ledger.
const WAIT: Duration = Duration::from_secs(10);

/// How long a candidate waits for your review: a week.
const REVIEW: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The time now.
pub(crate) fn now() -> Timestamp {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    Timestamp::from_ms(now.map_or(0, |d| d.as_millis() as u64))
}

/// The ledger of one store.
pub struct Ledger {
    store: JsonlStore,
    stream: ConversationId,
}

/// A line of the ledger: a state that a candidate came to.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub seq: Seq,
    pub at: Timestamp,
    pub id: CandId,
    pub change: CandStateChange,
}

/// What the ledger holds for one candidate.
#[derive(Default)]
pub(crate) struct Record {
    /// Its last line.
    pub last: Option<Entry>,
    /// How often `main` moved under it since it was made, landed or was
    /// stopped: once for each commit it moved to.
    pub superseded: u32,
    /// The last commit of `main` that was counted for that, or that it
    /// was made at.
    pub seen: Option<Commit>,
}

/// Whether a run that came to `state` is over. Nothing follows Accepted
/// yet: no test window gives it a verdict.
pub(crate) fn over(state: CandState) -> bool {
    state.is_final() || state == CandState::Accepted
}

fn failed(e: event_log::Error) -> Error {
    Error::Ledger(e.to_string())
}

impl Ledger {
    /// The ledger of the store at `store`.
    pub fn open(store: &Path) -> Ledger {
        Ledger {
            store: JsonlStore::ledger(store),
            stream: ConversationId(LEDGER.into()),
        }
    }

    /// Every line, oldest first.
    pub fn entries(&self) -> Result<Vec<Entry>, Error> {
        let events = self.store.read(&self.stream, 1, u32::MAX);
        let entry = |e: types::Event| match (e.cand, e.body) {
            (Some(id), Body::CandidateState(change)) => Some(Entry {
                seq: e.seq,
                at: e.ts,
                id,
                change,
            }),
            _ => None,
        };
        Ok(events
            .map_err(failed)?
            .into_iter()
            .filter_map(entry)
            .collect())
    }

    /// What happened to the candidate `id`, oldest first. It is still
    /// here when the candidate is gone.
    pub fn history(&self, id: &CandId) -> Result<Vec<Entry>, Error> {
        let mut all = self.entries()?;
        all.retain(|e| &e.id == id);
        Ok(all)
    }

    /// Whether every line is as it was written (F2).
    pub fn verify(&self) -> Result<Integrity, Error> {
        self.store.verify(&self.stream).map_err(failed)
    }

    /// What it holds for each candidate.
    pub(crate) fn records(&self) -> Result<HashMap<CandId, Record>, Error> {
        let mut all: HashMap<CandId, Record> = HashMap::new();
        for entry in self.entries()? {
            let record = all.entry(entry.id.clone()).or_default();
            let change = &entry.change;
            match change.state {
                // It was made here, with no commit of its own: `main` has
                // not moved under it.
                CandState::Draft if record.last.is_none() && change.commit == change.main => {
                    record.seen = change.main.clone();
                }
                CandState::Superseded if change.main != record.seen => {
                    record.superseded += 1;
                    record.seen = change.main.clone();
                }
                // The others wait for it until it lands or is stopped
                // (W5).
                CandState::Accepted | CandState::Cancelled => {
                    record.superseded = 0;
                    record.seen = None;
                }
                _ => {}
            }
            record.last = Some(entry);
        }
        Ok(all)
    }

    /// Ends the run of every candidate whose time for your review is over:
    /// it is rejected (V2). Nothing of eft runs while you are away, so this
    /// is done when eft next looks at the candidates.
    pub fn expire(&self) -> Result<(), Error> {
        let late = |r: &Record| r.last.as_ref().is_some_and(|e| too_late(&e.change));
        if !self.records()?.values().any(late) {
            return Ok(());
        }
        let held = self.hold()?;
        for (id, record) in self.records()? {
            let Some(last) = record.last.filter(|e| too_late(&e.change)) else {
                continue;
            };
            if let (Some(commit), Some(main)) = (&last.change.commit, &last.change.main) {
                let at = At {
                    commit,
                    main,
                    reason: None,
                };
                held.step(&id, Some(last.seq), CandStep::Expire, at)?;
            }
        }
        Ok(())
    }

    /// Takes the ledger: until what it returns is dropped, no other eft
    /// writes it.
    pub(crate) fn hold(&self) -> Result<Held<'_>, Error> {
        let start = Instant::now();
        loop {
            match self.store.acquire(&self.stream) {
                Ok(fence) => {
                    return Ok(Held {
                        ledger: self,
                        fence,
                    });
                }
                Err(event_log::Error::Leased) if start.elapsed() < WAIT => {
                    sleep(Duration::from_millis(20));
                }
                Err(event_log::Error::Leased) => {
                    return Err(Error::Ledger("another eft is writing it".into()));
                }
                Err(e) => return Err(failed(e)),
            }
        }
    }

    /// Starts a run of the candidate `id`, as [`Held::begin`].
    pub(crate) fn begin(&self, id: &CandId, last: Option<Seq>, at: At) -> Result<Seq, Error> {
        self.hold()?.begin(id, last, at)
    }

    /// Takes `step` with the candidate `id`, as [`Held::step`].
    pub(crate) fn step(
        &self,
        id: &CandId,
        last: Option<Seq>,
        step: CandStep,
        at: At,
    ) -> Result<Seq, Error> {
        self.hold()?.step(id, last, step, at)
    }
}

/// Whether a candidate waits for your review, and the time for it is over.
pub(crate) fn too_late(change: &CandStateChange) -> bool {
    change.state == CandState::Asking && change.deadline.is_some_and(|until| until <= now())
}

/// What a line says besides the state.
pub(crate) struct At<'a> {
    /// The last commit of the candidate.
    pub commit: &'a Commit,
    /// The last commit of `main`.
    pub main: &'a Commit,
    pub reason: Option<String>,
}

/// The ledger, held to write it.
pub(crate) struct Held<'a> {
    ledger: &'a Ledger,
    fence: Fence,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let _ = self.ledger.store.release(&self.ledger.stream, self.fence);
    }
}

impl Held<'_> {
    /// The last line of the candidate `id`: where it is, while the
    /// ledger is held.
    pub(crate) fn last(&self, id: &CandId) -> Result<Option<Entry>, Error> {
        Ok(self.ledger.history(id)?.pop())
    }

    /// The state of the candidate `id`, whose last line must be `last`:
    /// the one that the caller left it at. With another, the candidate
    /// was stopped, or another eft took it up, and the caller's run of it
    /// is over.
    pub(crate) fn state(&self, id: &CandId, last: Option<Seq>) -> Result<Option<CandState>, Error> {
        let found = self.last(id)?;
        if found.as_ref().map(|e| e.seq) != last {
            let why = format!(
                "candidate `{}` is not where this eft left it: it was stopped, or \
                 submitted again",
                id.0
            );
            return Err(Error::Ledger(why));
        }
        Ok(found.map(|e| e.change.state))
    }

    /// Starts a run of the candidate `id`: it is a draft. Only one that
    /// the ledger does not know, or whose last run is over.
    pub(crate) fn begin(&self, id: &CandId, last: Option<Seq>, at: At) -> Result<Seq, Error> {
        if let Some(state) = self.state(id, last)?.filter(|state| !over(*state)) {
            let why = format!(
                "candidate `{}` is {}: its run is not over",
                id.0,
                state.name()
            );
            return Err(Error::Ledger(why));
        }
        self.write(id, CandState::Draft, at)
    }

    /// Takes `step` with the candidate `id`, and returns its new last
    /// line. Refused if the state machine has no such step from where the
    /// candidate is.
    pub(crate) fn step(
        &self,
        id: &CandId,
        last: Option<Seq>,
        step: CandStep,
        at: At,
    ) -> Result<Seq, Error> {
        let state = self.state(id, last)?;
        let Some(next) = state.and_then(|state| cand_next(state, step)) else {
            let state = state.map_or("unknown", CandState::name);
            let why = format!("candidate `{}` is {state}: no step {step:?}", id.0);
            return Err(Error::Ledger(why));
        };
        self.write(id, next, at)
    }

    fn write(&self, id: &CandId, state: CandState, at: At) -> Result<Seq, Error> {
        let ts = now();
        // Every ask has a time by which it is answered (V2).
        let until = ts.as_ms() + REVIEW.as_millis() as u64;
        let deadline = (state == CandState::Asking).then(|| Timestamp::from_ms(until));
        let draft = EventDraft {
            ts,
            call: None,
            cand: Some(id.clone()),
            by: By::Kernel,
            body: Body::CandidateState(CandStateChange {
                state,
                commit: Some(at.commit.clone()),
                main: Some(at.main.clone()),
                reason: at.reason,
                deadline,
            }),
        };
        let stream = &self.ledger.stream;
        let event = self.ledger.store.append(stream, draft, self.fence);
        Ok(event.map_err(failed)?.seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use CandStep as S;

    const STEPS: [CandStep; 17] = [
        S::Submit,
        S::Build,
        S::Pass,
        S::Fail,
        S::Ask,
        S::Allow,
        S::Deny,
        S::Edit,
        S::Expire,
        S::Defer,
        S::Resume,
        S::Supersede,
        S::Rebase,
        S::Wait,
        S::Run,
        S::Unbind,
        S::Stop,
    ];

    fn at<'a>(commit: &'a Commit, main: &'a Commit) -> At<'a> {
        At {
            commit,
            main,
            reason: None,
        }
    }

    /// Each state, with the steps that bring a draft to it.
    fn paths() -> Vec<(CandState, Vec<CandStep>)> {
        let mut found = vec![(CandState::Draft, Vec::new())];
        let mut n = 0;
        while n < found.len() {
            for step in STEPS {
                let (state, path) = found[n].clone();
                let next = cand_next(state, step);
                if let Some(next) = next.filter(|next| found.iter().all(|(s, _)| s != next)) {
                    found.push((next, [path, vec![step]].concat()));
                }
            }
            n += 1;
        }
        found
    }

    #[test]
    fn the_ledger_takes_the_steps_of_the_state_machine_and_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path());
        let commit = Commit("1".repeat(40));
        // Held once for all of it: each step is then one write.
        let held = ledger.hold().unwrap();
        let mut made = 0;
        // A new candidate, brought to a state by the steps that lead there.
        let mut reach = |path: &[CandStep]| {
            made += 1;
            let id = CandId(format!("c{made}"));
            let mut last = held.begin(&id, None, at(&commit, &commit)).unwrap();
            for step in path {
                let took = held.step(&id, Some(last), *step, at(&commit, &commit));
                last = took.unwrap();
            }
            (id, last)
        };
        let paths = paths();
        assert_eq!(paths.len(), 17);
        for (state, path) in &paths {
            let (mut id, mut last) = reach(path);
            for step in STEPS {
                let lines = ledger.entries().unwrap().len();
                let took = held.step(&id, Some(last), step, at(&commit, &commit));
                match cand_next(*state, step) {
                    Some(next) => {
                        let line = ledger.history(&id).unwrap().pop().unwrap();
                        assert_eq!((line.seq, line.change.state), (took.unwrap(), next));
                        (id, last) = reach(path);
                    }
                    // Refused, and nothing is written.
                    None => {
                        assert!(matches!(took, Err(Error::Ledger(_))), "{state:?} {step:?}");
                        assert_eq!(ledger.entries().unwrap().len(), lines);
                    }
                }
            }
            // It is a draft again only once its run is over.
            let again = held.begin(&id, Some(last), at(&commit, &commit));
            assert_eq!(again.is_ok(), over(*state), "{state:?}");
        }
        drop(held);
        // Every line is in the chain.
        let head = ledger.entries().unwrap().len() as Seq;
        let intact = Integrity::Intact {
            head,
            anchored: head,
        };
        assert_eq!(ledger.verify().unwrap(), intact);
    }

    #[test]
    fn a_step_is_taken_only_from_the_line_that_the_run_left() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path());
        let commit = Commit("1".repeat(40));
        let here = || at(&commit, &commit);
        let (a, b) = (CandId("a".into()), CandId("b".into()));
        // One that the ledger does not know takes no step.
        assert!(ledger.step(&a, None, S::Submit, here()).is_err());
        let made = ledger.begin(&a, None, here()).unwrap();
        let other = ledger.begin(&b, None, here()).unwrap();
        let submitted = ledger.step(&a, Some(made), S::Submit, here()).unwrap();
        // The lines of another candidate do not move it. From a line that
        // is no longer its last, or is not its own, nothing is taken.
        for stale in [None, Some(made), Some(other), Some(submitted + 1)] {
            assert!(ledger.step(&a, stale, S::Build, here()).is_err());
            assert!(ledger.step(&a, stale, S::Stop, here()).is_err());
            assert!(ledger.begin(&a, stale, here()).is_err());
        }
        assert_eq!(ledger.entries().unwrap().len(), 3);
        ledger.step(&a, Some(submitted), S::Build, here()).unwrap();
        ledger.step(&b, Some(other), S::Submit, here()).unwrap();
        let states = |id| {
            let lines = ledger.history(id).unwrap();
            let states = lines.into_iter().map(|line| line.change.state);
            states.collect::<Vec<_>>()
        };
        use CandState::*;
        assert_eq!(states(&a), [Draft, Submitted, Building]);
        assert_eq!(states(&b), [Draft, Submitted]);
    }

    #[test]
    fn main_moving_under_a_candidate_is_counted_once_for_each_commit() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(dir.path());
        let id = CandId("a".into());
        let mains: Vec<Commit> = (0..4).map(|n| Commit(n.to_string().repeat(40))).collect();
        let count = || {
            let record = ledger.records().unwrap().remove(&id).unwrap();
            (record.superseded, record.seen)
        };
        let last = std::cell::Cell::new(0);
        last.set(ledger.begin(&id, None, at(&mains[0], &mains[0])).unwrap());
        let take = |step, main: usize| {
            let took = ledger.step(&id, Some(last.get()), step, at(&mains[0], &mains[main]));
            last.set(took.unwrap());
        };
        take(S::Submit, 0);
        // It does not start at main, which never moved.
        take(S::Supersede, 0);
        assert_eq!(count(), (0, Some(mains[0].clone())));
        for (main, n) in [(1, 1), (1, 1), (2, 2)] {
            take(S::Supersede, main);
            assert_eq!(count(), (n, Some(mains[main].clone())));
        }
        // A run more does not forget it.
        take(S::Rebase, 2);
        take(S::Fail, 2);
        let again = ledger.begin(&id, Some(last.get()), at(&mains[0], &mains[3]));
        last.set(again.unwrap());
        assert_eq!(count(), (2, Some(mains[2].clone())));
        take(S::Submit, 3);
        take(S::Supersede, 3);
        assert_eq!(count(), (3, Some(mains[3].clone())));
        // Until it is stopped.
        take(S::Stop, 3);
        assert_eq!(count(), (0, None));

        // One that the ledger first has with a commit of its own: where
        // it was made is not known, and `main` moved under it.
        let id = CandId("b".into());
        let count = || {
            let record = ledger.records().unwrap().remove(&id).unwrap();
            (record.superseded, record.seen)
        };
        last.set(ledger.begin(&id, None, at(&mains[1], &mains[2])).unwrap());
        let take = |step| {
            let took = ledger.step(&id, Some(last.get()), step, at(&mains[1], &mains[2]));
            last.set(took.unwrap());
        };
        take(S::Submit);
        take(S::Supersede);
        assert_eq!(count(), (1, Some(mains[2].clone())));
        // Until it lands.
        for step in [S::Rebase, S::Pass, S::Pass, S::Pass] {
            take(step);
            assert_eq!(count().0, 1);
        }
        take(S::Pass);
        assert_eq!(count(), (0, None));
    }
}
