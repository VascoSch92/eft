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
use train::{Access, ArtifactError, Conversations, Gate, Held, Placed, Recipe, Recorded};
use types::{ConversationId, GateCases, GateHead, GateInputs};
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
/// reached. It can name what is held back, so it is for the owner alone.
pub fn gate_cases(
    source: &Path,
    recipe: &Recipe,
    held: &Held,
    secrets: Arc<dyn Secrets>,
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
        runs,
        log: &log,
    };
    let with = json!([
        file.commit,
        inputs,
        resolver,
        maker.makers.builds(),
        maker.runs.version()?,
    ]);
    let with = line_digest(with.to_string().as_bytes());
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
        if let Some(tried) = now.tried(&next.id, &with) {
            let again = tried.iter().map(|case| maker.runs.again(&access, case));
            if let Some(cases) = again.collect::<Result<Option<Vec<_>>, _>>()? {
                ready.insert(next.id.clone(), cases);
                continue;
            }
        }
        let Some(made) = maker.make(&access, next)? else {
            return Ok(None);
        };
        held.tried(GateCases {
            conversation: next.id.clone(),
            with: made.whole.then(|| with.clone()),
            cases: made.cases.iter().map(Case::named).collect(),
            left_out: made.left_out,
        })?;
        ready.insert(next.id.clone(), made.cases);
    }
}

/// What came of one conversation.
struct Made {
    cases: Vec<Case>,
    /// Why there is no other.
    left_out: Vec<String>,
    /// Whether that was found out of each: a workspace could be set up.
    whole: bool,
}

impl Made {
    fn none(why: String) -> Made {
        Made {
            cases: Vec::new(),
            left_out: vec![why],
            whole: true,
        }
    }
}

/// What makes the cases of a conversation, and admits them.
struct Maker<'a> {
    makers: Makers,
    asks: Arc<Asks>,
    contents: Arc<Contents>,
    runs: Arc<Runs>,
    log: &'a JsonlStore,
}

impl Maker<'_> {
    /// The cases of one conversation, and why there is no other. `None` if the
    /// calls of the model were spent on others before it.
    fn make(&self, access: &Access, of: &Placed) -> Result<Option<Made>, Error> {
        let none = |why: String| Ok(Some(Made::none(why)));
        let registry = self.makers.registry();
        let from = match registry.record(&of.id, 1, self.log.head(&of.id)?) {
            Ok(from) => from,
            Err(ArtifactError::Store(e)) => return Err(e.into()),
            // A part of it was redacted, or it is gone.
            Err(e) => return none(e.to_string()),
        };
        let whole = self.asks.unasked();
        let made = match self.makers.family(access, &[from], 0) {
            Ok(made) => made,
            // With all of them it was not enough: it never is.
            Err((Unmade::Spent, ..)) if !whole => return Ok(None),
            Err((Unmade::Unanswered, _, why)) => return Err(Error::Unanswered(why)),
            Err((_, name, why)) => return none(format!("plugin `{name}`: {why}")),
        };
        let index = Index::open(
            registry.clone(),
            access.clone(),
            access.clone(),
            Some(self.runs.clone()),
            self.contents.clone(),
        );
        let now = registry.now()?;
        // Only what the plugins of the recipe made now: with other ones they
        // may have made another case before.
        let pairs = index.pairs(&now, &made);
        if pairs.is_empty() {
            return none(
                "nothing that was made is a task with its check and an environment".into(),
            );
        }
        let mut made = Made {
            cases: Vec::new(),
            left_out: Vec::new(),
            whole: true,
        };
        for pair in &pairs {
            match index.case_in(&now, pair)? {
                Ok((_, case)) => made.cases.push(Arc::unwrap_or_clone(case)),
                Err(left_out) => {
                    let (verifier, why) = (&pair[2].digest.0, left_out.why);
                    made.left_out
                        .push(format!("the case of the verifier {verifier}: {why}"));
                    made.whole &= !left_out.not_set_up;
                }
            }
        }
        Ok(Some(made))
    }
}
