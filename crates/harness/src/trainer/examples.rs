//! What a search may ask for besides replay (docs/17, "Fresh runs"):
//! examples from the sampler, artifacts from a generator, and how a version
//! does on examples. `[budget]` pays for all of it.
//!
//! What the search is told has no reason that a plugin or a provider gave:
//! that can have the check of a task in it. You get the last one.

use std::path::Path;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use event_log::LogStore;
use gateway::Secrets;
use host::{Evaluation, Example, RequestError, RunReport, Version, Window};
use kernel::RunBudget;
use train::{Access, ArtifactError, Recipe, Registry};
use types::{ArtifactKind, ArtifactRef, Commit, ConversationId, RunEnd, Seq};

use super::{Asks, Step};
use crate::Error;
use crate::contents::Contents;
use crate::fresh::{Agent, Case, Runs};
use crate::index::{Index, Sampler};
use crate::makers::{Makers, Unmade};

/// How often a search may ask for artifacts in one step. A generator need
/// not call the model, and all that it makes is kept.
const GENERATES: u32 = 64;

/// How many examples one call may evaluate.
const EVALUATES: usize = 64;

/// The tasks of one step, and what is left to spend on them.
pub(super) struct Tasks {
    pub(super) index: Arc<Index>,
    registry: Arc<Registry>,
    /// Of a search: it names nothing that is held back (T3).
    access: Access,
    makers: Makers,
    sampler: Option<Sampler>,
    runs: Option<Arc<Runs>>,
    secrets: Arc<dyn Secrets>,
    left: Mutex<RunBudget>,
    generates: AtomicU32,
    /// Whether the recipe has something that uses trajectories.
    used: bool,
}

impl Tasks {
    /// `access` is that of a search, and that of the host.
    pub(super) fn open(
        source: &Path,
        root: &Path,
        recipe: &Recipe,
        [access, host]: [Access; 2],
        (asks, contents): (Arc<Asks>, Arc<Contents>),
        secrets: Arc<dyn Secrets>,
    ) -> Result<Tasks, Error> {
        let registry = Arc::new(Registry::open(root));
        let plugins = recipe.plugins.as_ref();
        let resolves = plugins.is_some_and(|p| p.resolver.is_some());
        let runs = match recipe.fresh.is_some() && resolves {
            true => Some(Arc::new(Runs::open(source)?)),
            false => None,
        };
        let sampler = Sampler::open(source)?;
        let generates = plugins.is_some_and(|p| !p.generators.is_empty());
        let index = Index::open(
            registry.clone(),
            access.clone(),
            host,
            runs.clone(),
            contents.clone(),
        );
        Ok(Tasks {
            index: Arc::new(index),
            registry,
            access,
            makers: Makers::asking(source, asks, contents)?,
            used: runs.is_some() || sampler.is_some() || generates,
            sampler,
            runs,
            secrets,
            left: Mutex::new(RunBudget {
                runs: recipe.budget.map_or(0, |b| b.fresh_runs),
                tokens: recipe.budget.map_or(0, |b| b.fresh_tokens),
            }),
            generates: AtomicU32::new(0),
        })
    }

    fn left(&self) -> MutexGuard<'_, RunBudget> {
        self.left.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// An example that may be evaluated.
enum Ready {
    /// A conversation up to this event.
    Replay(ConversationId, Seq),
    Run([ArtifactRef; 3], Arc<Case>),
}

impl Step {
    /// Records the conversations of the train and dev windows as they are
    /// now: all artifacts are made from those. Nothing is written where the
    /// recipe has no use for them.
    pub(super) fn record(&self) -> Result<(), Error> {
        for (id, _) in self.seen.iter().filter(|_| self.tasks.used) {
            let id = ConversationId(id.clone());
            let last = self.log.head(&id)?;
            // One that was redacted or deleted is no trajectory.
            if let Err(ArtifactError::Store(e)) = self.tasks.registry.record(&id, 1, last) {
                return Err(e.into());
            }
        }
        Ok(())
    }

    /// Keeps `why` for you. The search is told only that it failed.
    fn failed(&self, why: Error) -> RequestError {
        self.state().failed = Some(why);
        RequestError::Failed("it failed: eft tells the owner why".into())
    }

    /// `e` of an artifact that the search named. Its text can name others, so
    /// it is for you alone.
    fn unread(&self, e: ArtifactError) -> RequestError {
        match e {
            ArtifactError::Unavailable => RequestError::Unavailable,
            e => self.failed(e.into()),
        }
    }

    /// The conversation that the trajectory `r` is of, up to an event.
    fn recorded(&self, r: &ArtifactRef) -> Result<Ready, RequestError> {
        let refused = |why: &str| Err(RequestError::Refused(why.into()));
        let read = self.tasks.registry.get(&self.tasks.access, r);
        let manifest = read.map_err(|e| self.unread(e))?.manifest;
        if manifest.kind != ArtifactKind::Trajectory {
            return refused("it is no trajectory");
        }
        match manifest.recorded.filter(|span| !span.run) {
            None => refused("you answered nothing in it: only a conversation can be replayed"),
            Some(span) if span.first != 1 => {
                refused("a replay starts at the first event of a conversation")
            }
            Some(span) => Ok(Ready::Replay(span.conversation, span.last)),
        }
    }

    /// That each of `on` may be evaluated, and whether one of them is a run. A
    /// case that is not there, that is held back and that was not admitted are
    /// not told apart.
    fn ready(&self, on: &[Example]) -> Result<bool, RequestError> {
        if on.len() > EVALUATES {
            let why = format!("one call evaluates {EVALUATES} examples at most");
            return Err(RequestError::Refused(why));
        }
        let fresh = on.iter().any(|e| matches!(e, Example::Fresh(_)));
        // To admit a case takes many runs of its check.
        if fresh && self.tasks.left().start().is_none() {
            return Err(RequestError::BudgetSpent);
        }
        for example in on {
            self.example(example)?;
        }
        Ok(fresh)
    }

    /// The same of one, as it is now.
    fn example(&self, example: &Example) -> Result<Ready, RequestError> {
        match example {
            Example::Replay(r) => self.recorded(&r.clone().into()),
            Example::Fresh(case) => {
                let of = [&case.task, &case.environment, &case.verifier];
                let of = of.map(|r| r.clone().into());
                match self.tasks.index.case(&of) {
                    Ok(Some(case)) => Ok(Ready::Run(of, case)),
                    Ok(None) => Err(RequestError::Unavailable),
                    Err(e) => Err(self.failed(e)),
                }
            }
        }
    }

    /// One fresh run of `agent`, if the budget has one more. What it did is a
    /// new trajectory.
    fn run(
        &self,
        (runs, agent): (&Runs, &Agent),
        example: &Example,
        (of, case): (&[ArtifactRef; 3], &Case),
        seed: u64,
    ) -> Result<RunReport, RequestError> {
        let started = self.tasks.left().start();
        let Some(left) = started else {
            return Ok(RunReport {
                end: host::RunEnd::CutShort,
                grade: None,
                trajectory: None,
                tokens: 0,
            });
        };
        // Of one that ends with an error nothing says how many it took.
        *self.tasks.left() = RunBudget { tokens: 0, ..left };
        let report = match runs.measure(&agent.within(left.tokens), case) {
            Ok(run) => run.report,
            // It may be revoked since the last look.
            Err(e @ Error::Refused(_)) => {
                // It never began.
                *self.tasks.left() = left;
                self.example(example)?;
                return Err(self.failed(e));
            }
            Err(e) => return Err(self.failed(e)),
        };
        *self.tasks.left() = left.after(report.tokens);
        let trajectory = report.trajectory.map(|id| {
            let ran = self.tasks.registry.ran(&id, of, seed);
            ran.map_err(|e| self.unread(e))
        });
        Ok(RunReport {
            end: match report.end {
                RunEnd::Finished => host::RunEnd::Finished,
                RunEnd::Limit => host::RunEnd::Limit,
                RunEnd::SetupFailed => host::RunEnd::SetupFailed,
                RunEnd::CutShort => host::RunEnd::CutShort,
                RunEnd::Ungraded => host::RunEnd::Ungraded,
            },
            grade: report.grade.map(|grade| host::Grade {
                passed: grade.passed,
                checks: grade.checks,
            }),
            trajectory: trajectory.transpose()?.as_ref().map(Into::into),
            tokens: report.tokens,
        })
    }
}

/// What answers `examples` in a step.
pub(super) struct Examples(pub(super) Arc<Step>);

impl host::Examples for Examples {
    fn sample(
        &self,
        window: Window,
        want: u32,
        seed: u64,
    ) -> Result<Result<Vec<Example>, RequestError>, String> {
        let (step, tasks) = (&self.0, &self.0.tasks);
        let Some(sampler) = &tasks.sampler else {
            let why = "the recipe names no sampler";
            return Ok(Err(RequestError::Refused(why.into())));
        };
        let chosen = sampler.sample(step.clone(), tasks.index.clone(), window, want, seed);
        Ok(chosen.map_err(|e| step.failed(e)))
    }

    fn generate(
        &self,
        generator: &str,
        inputs: &[ArtifactRef],
        seed: u64,
    ) -> Result<Result<Vec<ArtifactRef>, RequestError>, String> {
        let (step, tasks) = (&self.0, &self.0.tasks);
        if tasks.generates.fetch_add(1, Relaxed) >= GENERATES {
            return Ok(Err(RequestError::BudgetSpent));
        }
        let made = tasks
            .makers
            .generate(&tasks.access, generator, inputs, seed);
        Ok(made.map_err(|(kind, why)| match kind {
            Unmade::Unavailable => RequestError::Unavailable,
            Unmade::Refused => RequestError::Refused(why),
            Unmade::Spent => RequestError::BudgetSpent,
            Unmade::Unanswered | Unmade::Failed => step.failed(Error::Makes(generator.into(), why)),
        }))
    }

    fn evaluate(
        &self,
        version: &Version,
        on: &[Example],
        seed: u64,
    ) -> Result<Result<Vec<Evaluation>, RequestError>, String> {
        let (step, tasks) = (&self.0, &self.0.tasks);
        let learned: (Commit, _);
        let (commit, policies) = match version {
            Version::Main => (&step.main, &step.policies),
            Version::Candidate(cand) => {
                let commit = match step.commit(cand)? {
                    Ok(commit) => commit,
                    Err(why) => return Ok(Err(RequestError::Refused(why))),
                };
                let policies = match step.policies_of(&commit)? {
                    Ok(policies) => policies,
                    Err(why) => return Ok(Err(RequestError::Refused(why))),
                };
                learned = (commit, policies);
                (&learned.0, &learned.1)
            }
        };
        let fresh = match step.ready(on) {
            Ok(fresh) => fresh,
            Err(e) => return Ok(Err(e)),
        };
        let runs = match tasks.runs.as_ref().filter(|_| fresh) {
            Some(runs) => match runs.agent(Some(commit), tasks.secrets.clone()) {
                Ok(agent) => Some((&**runs, agent)),
                Err(e) => return Ok(Err(step.failed(e))),
            },
            None => None,
        };
        let mut all = Vec::new();
        for example in on {
            // Those before it take time, and it may be revoked by now.
            let ready = match step.example(example) {
                Ok(ready) => ready,
                Err(e) => return Ok(Err(e)),
            };
            let evaluated = match (&ready, &runs) {
                (Ready::Replay(c, head), _) => {
                    let outcome = step.scored((c, *head), policies)?;
                    Ok(Evaluation::Replayed(outcome))
                }
                (Ready::Run(of, case), Some((runs, agent))) => {
                    let report = step.run((runs, agent), example, (of, case), seed);
                    report.map(Evaluation::Ran)
                }
                // Without them no case was admitted.
                (Ready::Run(..), None) => Err(RequestError::Unavailable),
            };
            match evaluated {
                Ok(evaluation) => all.push(evaluation),
                Err(e) => return Ok(Err(e)),
            }
        }
        Ok(Ok(all))
    }
}
