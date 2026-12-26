//! The gate window of a recipe that asks for fresh runs, with its cases
//! (docs/17, "What freezes, and what may change").
//!
//! The cases of a conversation are made once it can be in the next gate
//! window, and none of the test window are. What came of each is in the gate's
//! record, so that no conversation is tried twice with the same plugins, also
//! if eft is stopped. Once enough of them have a case, the window opens with
//! the cases that it has, and nothing of it is made or admitted again.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use event_log::{JsonlStore, LogStore, line_digest};
use gateway::Secrets;
use kernel::Window;
use serde_json::json;
use train::{Access, ArtifactError, Conversations, Gate, Held, Recipe, Recorded};
use types::{
    ArtifactKind, ArtifactRef, Commit, ConversationId, Digest, GateCases, GateHead, GateInputs,
    GateLeftOut, GateNotSetUp, NoCase, Seq,
};
use versions::Versions;

use crate::Error;
use crate::contents::Contents;
use crate::fresh::{Case, Runs};
use crate::harness::store;
use crate::index::Index;
use crate::makers::{Makers, Unmade};
use crate::trainer::Asks;

/// The conversations of a gate window, oldest first, each with its cases.
pub type Cases = Vec<(ConversationId, Vec<Case>)>;

/// The gate window of the agent at `source`, by `recipe`, that of `main`. One
/// that is open is returned if nothing that it froze changed, and is closed if
/// something did. Else the next one is opened, once it is full.
///
/// `None` if it is not full yet, or if `[budget] model_calls` was spent before
/// it was: the next call goes on. An error leaves all as it is, also one that
/// says that the provider of the workspaces or that of the model can't be
/// reached.
///
/// `tell` gets in words why a conversation has no case, or one less. The words
/// and those of an error can have some of what is held back: they are for the
/// owner alone, and not to be stored.
pub fn gate_cases(
    source: &Path,
    recipe: &Recipe,
    held: &Held,
    secrets: Arc<dyn Secrets>,
    tell: &mut dyn FnMut(String),
) -> Result<Option<Cases>, Error> {
    let versions = Versions::open(source)?;
    let main = versions.resolve("refs/heads/main")?;
    let file = versions.recipe_file(&main)?;
    let manifest = versions.manifest(&main)?;
    let root = store(source, manifest.store)?;
    let log = JsonlStore::new(&root);
    let gate = Gate {
        record: held,
        log: &log,
        ids: &log.conversations()?,
        recipe,
        at: &file.commit,
        closed: file.changed.get(1..).unwrap_or_default(),
    };
    let runs = Arc::new(Runs::open(source)?);
    let [resolver, grader] = runs.builds()?;
    let settings = json!(versions.settings(&main)?).to_string();
    let inputs = GateInputs {
        settings: line_digest(settings.as_bytes()),
        grader,
    };
    // Read once: what is said meanwhile moves no window.
    let all = Conversations::read(&log, gate.ids, recipe)?;
    let placed = |now: &Recorded| all.placed(recipe, gate.closed, now);

    let access = Access::host(held, &placed(&gate.now()?))?;
    let still = |window: &[GateHead]| {
        let family = |head: &GateHead| {
            let cases = head.cases.iter().map(|case| runs.again(&access, case));
            let cases = cases.collect::<Result<Option<Vec<_>>, Error>>()?;
            Ok::<_, Error>(cases.map(|cases| (head.conversation.clone(), cases)))
        };
        window.iter().map(family).collect::<Result<Option<_>, _>>()
    };
    if let Some(cases) = gate.window(&inputs, still)? {
        return Ok(Some(cases));
    }

    let contents = Arc::new(Contents::open(source, secrets.clone())?);
    let asks = Arc::new(Asks::open(source, Box::new(secrets))?);
    let maker = Maker {
        makers: Makers::asking(source, asks.clone(), contents.clone())?,
        asks,
        contents,
        runs: runs.clone(),
    };
    let with = with(
        &file.commit,
        &inputs,
        &resolver,
        &maker.makers.builds(),
        &maker.runs.version()?,
    );
    let mut ready: HashMap<ConversationId, Vec<Case>> = HashMap::new();
    loop {
        let now = gate.now()?;
        let placed = placed(&now);
        // The newest first: it is of the window however many count.
        let gated = placed.iter().rev().filter(|p| p.window == Window::Gate);
        let next = gated.into_iter().find(|p| !ready.contains_key(&p.id));
        let Some(next) = next else {
            let opened = gate.open(&placed, &now, Some(inputs))?;
            let family = |head: GateHead| {
                let cases = ready.remove(&head.conversation).unwrap_or_default();
                (head.conversation, cases)
            };
            return Ok(opened.map(|o| o.conversations.into_iter().map(family).collect()));
        };
        let access = Access::host(held, &placed)?;
        let head = log.head(&next.id)?;
        let tried = now.tried(&next.id, head, &with);
        let before = match tried {
            Some(tried) => {
                let again = tried.cases.iter().map(|case| runs.again(&access, case));
                let cases = again.collect::<Result<Option<Vec<_>>, _>>()?;
                cases.map(|cases| (tried, cases))
            }
            None => None,
        };
        let mut tell = |why| tell(format!("the conversation `{}`: {why}", next.id.0));
        let made = match before {
            Some((tried, cases)) => {
                let made = Made {
                    cases,
                    left_out: tried.left_out.clone(),
                    not_set_up: Vec::new(),
                };
                let pairs: Vec<_> = tried.not_set_up.iter().map(refs).collect();
                maker.admit(&access, &pairs, made, &mut tell)?
            }
            None => match maker.make(&access, &next.id, head, &mut tell)? {
                Some(made) => made,
                None => return Ok(None),
            },
        };
        let line = GateCases {
            conversation: next.id.clone(),
            head,
            with: with.clone(),
            cases: made.cases.iter().map(Case::named).collect(),
            not_set_up: made.not_set_up,
            left_out: made.left_out,
        };
        if tried != Some(&line) {
            held.tried(line)?;
        }
        ready.insert(next.id.clone(), made.cases);
    }
}

/// The hash of all that decides what is made of a conversation and admitted,
/// besides the conversation.
fn with(
    recipe: &Commit,
    inputs: &GateInputs,
    resolver: &Digest,
    makers: &[(&str, &Digest)],
    provider: &str,
) -> Digest {
    let all = json!([recipe, inputs, resolver, makers, provider]);
    line_digest(all.to_string().as_bytes())
}

fn refs(pair: &GateNotSetUp) -> [ArtifactRef; 3] {
    let of = |kind, digest: &Digest| ArtifactRef {
        kind,
        digest: digest.clone(),
    };
    [
        of(ArtifactKind::Task, &pair.task),
        of(ArtifactKind::Environment, &pair.environment),
        of(ArtifactKind::Verifier, &pair.verifier),
    ]
}

/// What came of one conversation.
#[derive(Default)]
struct Made {
    cases: Vec<Case>,
    not_set_up: Vec<GateNotSetUp>,
    /// Why there is no other.
    left_out: Vec<GateLeftOut>,
}

impl Made {
    fn none(why: NoCase, plugin: Option<String>) -> Made {
        Made {
            left_out: vec![GateLeftOut { why, plugin }],
            ..Made::default()
        }
    }
}

/// What makes the cases of a conversation, and admits them.
struct Maker {
    makers: Makers,
    asks: Arc<Asks>,
    contents: Arc<Contents>,
    runs: Arc<Runs>,
}

impl Maker {
    /// The cases of the conversation `of` up to `head`, and why there is no
    /// other. `None` if the calls of the model were spent on others before it.
    fn make(
        &self,
        access: &Access,
        of: &ConversationId,
        head: Seq,
        tell: &mut dyn FnMut(String),
    ) -> Result<Option<Made>, Error> {
        let registry = self.makers.registry();
        let from = match registry.record(of, 1, head) {
            Ok(from) => from,
            Err(ArtifactError::Store(e)) => return Err(e.into()),
            // A part of it was redacted, or it is gone.
            Err(e) => {
                tell(e.to_string());
                return Ok(Some(Made::none(NoCase::Gone, None)));
            }
        };
        let whole = self.asks.unasked();
        let made = match self.makers.family(access, &[from], 0) {
            Ok(made) => made,
            // With all of them it was not enough: it never is.
            Err((Unmade::Spent, ..)) if !whole => return Ok(None),
            Err((Unmade::Unanswered, _, why)) => return Err(Error::Unanswered(why)),
            Err((kind, name, why)) => {
                tell(format!("plugin `{name}`: {why}"));
                let why = match kind {
                    Unmade::Spent => NoCase::Budget,
                    _ => NoCase::Failed,
                };
                return Ok(Some(Made::none(why, Some(name))));
            }
        };
        // Only what the plugins of the recipe made now: with other ones they
        // may have made another case before.
        let pairs = self.index(access).pairs(&registry.now()?, &made);
        if pairs.is_empty() {
            tell("nothing that was made is a task with its check and an environment".into());
            return Ok(Some(Made::none(NoCase::Nothing, None)));
        }
        let made = self.admit(access, &pairs, Made::default(), tell)?;
        Ok(Some(made))
    }

    /// Adds to `made` what comes of `pairs`. No model is asked.
    fn admit(
        &self,
        access: &Access,
        pairs: &[[ArtifactRef; 3]],
        mut made: Made,
        tell: &mut dyn FnMut(String),
    ) -> Result<Made, Error> {
        let (index, now) = (self.index(access), self.makers.registry().now()?);
        for pair in pairs {
            let left_out = match index.case_in(&now, pair)? {
                Ok((_, case)) => {
                    made.cases.push(Arc::unwrap_or_clone(case));
                    continue;
                }
                Err(left_out) => left_out,
            };
            let [task, environment, verifier] = pair.each_ref().map(|r| r.digest.clone());
            tell(format!(
                "the case of the verifier {}: {}",
                verifier.0, left_out.why
            ));
            if left_out.not_set_up {
                made.not_set_up.push(GateNotSetUp {
                    task,
                    environment,
                    verifier,
                });
            } else {
                made.left_out.push(GateLeftOut {
                    why: NoCase::NotAdmitted,
                    plugin: None,
                });
            }
        }
        Ok(made)
    }

    fn index(&self, access: &Access) -> Index {
        Index::open(
            self.makers.registry().clone(),
            access.clone(),
            access.clone(),
            Some(self.runs.clone()),
            self.contents.clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With another of these, another case may come of a conversation.
    #[test]
    fn each_part_that_decides_of_a_case_changes_the_hash() {
        let d = |c: &str| Digest(c.into());
        let of = |parts: [&str; 7]| {
            let [recipe, settings, grader, resolver, maker, build, provider] = parts;
            let inputs = GateInputs {
                settings: d(settings),
                grader: d(grader),
            };
            let makers = [(maker, &d(build))];
            with(
                &Commit(recipe.into()),
                &inputs,
                &d(resolver),
                &makers,
                provider,
            )
        };
        let same = ["a"; 7];
        assert_eq!(of(same), of(same));
        let mut all = vec![of(same)];
        for i in 0..same.len() {
            let mut other = same;
            other[i] = "b";
            let other = of(other);
            assert!(!all.contains(&other), "part {i}");
            all.push(other);
        }
    }
}
