//! What a search and a sampler find among the training artifacts, and the
//! call of the sampler (docs/17, "Fresh runs").
//!
//! An [`Index`] is for one step of training. It lists what is in the train
//! and dev windows, and the cases whose check can be trusted on the plan
//! that they have now. What is held back or was revoked is not there: no
//! list, count or error tells it from what never was.
//!
//! What a [`Sampler`] chooses is checked here. It starts nothing.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use host::{Example, FileEntry, RunCase, Training};
use kernel::{Exclusion, Window};
use serde_json::Value;
use train::{Access, ArtifactError, Files, Now, Registry};
use types::{ArtifactKind, ArtifactRef, Digest, Event};
use versions::Versions;

use crate::contents::Contents;
use crate::fresh::{Case, Input, Runs, secret_in};
use crate::harness::loader;
use crate::makers::{PAGE, listed, part, seen, started_from};
use crate::{Error, shipped};

/// What a search may find, and the cases that were admitted so far.
pub struct Index {
    registry: Arc<Registry>,
    search: Access,
    /// Only to admit a case: a search may not read its verifier.
    host: Access,
    runs: Option<Arc<Runs>>,
    contents: Arc<Contents>,
    /// Why the first case was left out that has a secret in it.
    left_out: Mutex<Option<String>>,
    admitted: Mutex<Admitted>,
}

/// The digests of a case, that of its plan, and the case if it was admitted
/// there, or why not.
type Admitted = HashMap<([Digest; 3], Digest), Result<Arc<Case>, LeftOut>>;

/// Why a case is not there. That is for the owner alone.
#[derive(Clone, Debug)]
pub(crate) struct LeftOut {
    pub(crate) why: String,
    /// Whether no workspace could be set up for its check, or the files for one
    /// could not be read. Nothing was found out then, and it may be there the
    /// next time.
    pub(crate) not_set_up: bool,
}

impl From<String> for LeftOut {
    fn from(why: String) -> LeftOut {
        LeftOut {
            why,
            not_set_up: false,
        }
    }
}

impl Index {
    /// `search` and `host` are of the same windows. Without `runs` there is
    /// no case: training is replay only. What `contents` finds is not there
    /// for a search, and nothing says so.
    pub fn open(
        registry: Arc<Registry>,
        search: Access,
        host: Access,
        runs: Option<Arc<Runs>>,
        contents: Arc<Contents>,
    ) -> Index {
        Index {
            registry,
            search,
            host,
            runs,
            contents,
            left_out: Mutex::default(),
            admitted: Mutex::default(),
        }
    }

    /// Why a case is not there, if that is since it has a secret in it: of the
    /// first one, and for the owner alone.
    pub fn left_out(&self) -> Option<String> {
        let why = self.left_out.lock();
        why.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The secret that one of a case has in it, if one has. The first is kept.
    fn leaves_out(&self, all: &[(&str, &Input)]) -> Option<String> {
        let why = secret_in(&self.contents, all)?;
        let first = self.left_out.lock();
        first
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(why.clone());
        Some(why)
    }

    /// The case of this task, environment and verifier, if a search may name
    /// them and it is admitted on the plan that it has now. `None` is the
    /// answer for all else alike. An error says that the provider can't be
    /// reached or that the resolver crashed.
    ///
    /// A case is tried once on each plan, also if it is left out: that runs
    /// its check many times. If the provider fails and still does after that,
    /// the case is tried again the next time.
    pub fn case(&self, case: &[ArtifactRef; 3]) -> Result<Option<Arc<Case>>, Error> {
        let case = self.case_in(&self.registry.now()?, case)?;
        Ok(case.ok().map(|(_, case)| case))
    }

    /// The same with the window that it is in, or why it is not there.
    pub(crate) fn case_in(
        &self,
        now: &Now,
        case: &[ArtifactRef; 3],
    ) -> Result<Result<(Window, Arc<Case>), LeftOut>, Error> {
        let [task, environment, verifier] = case;
        let named = [task, environment, verifier];
        // First, so that nothing of what is held back is read.
        let window = match now.case(&self.search, named) {
            Ok(window) => window,
            Err(e) => return Ok(Err(text(e).into())),
        };
        let Some(runs) = &self.runs else {
            return Ok(Err("the recipe has no [fresh]".to_string().into()));
        };
        // A plan goes by what the environment says, and not by its files.
        let says = match now.get(&self.host, environment) {
            Ok(says) => says,
            Err(e) => return Ok(Err(text(e).into())),
        };
        let says = Input {
            digest: environment.digest.clone(),
            schema: says.manifest.schema,
            body: says.body,
            files: Vec::new(),
        };
        // The resolver reads it too.
        if let Some(why) = self.leaves_out(&[("environment", &says)]) {
            return Ok(Err(why.into()));
        }
        let plan = || match runs.plan(&says) {
            Ok(plan) => Ok(Ok(plan)),
            Err(Error::Refused(why)) => Ok(Err(why)),
            Err(e) => Err(e),
        };
        let planned = match plan()? {
            Ok(plan) => plan,
            Err(why) => return Ok(Err(why.into())),
        };
        let key = (named.map(|r| r.digest.clone()), planned.digest());
        let admitted = || self.admitted.lock().unwrap_or_else(PoisonError::into_inner);
        let known = admitted().get(&key).cloned();
        if let Some(known) = known {
            // `now` says of the three that they may be read, and not of the
            // files that an environment has from a snapshot.
            return Ok(match known {
                Ok(case) if runs.still(&case)? => Ok((window, case)),
                Ok(_) => Err("a file of it was redacted".to_string().into()),
                Err(why) => Err(why),
            });
        }
        let read = |r| Input::stored(&self.registry, &self.host, r);
        let admit = || {
            let (task, environment) = (read(task)?, read(environment)?);
            let verifier = read(verifier)?;
            let all = [
                ("task", &task),
                ("environment", &environment),
                ("verifier", &verifier),
            ];
            if let Some(why) = self.leaves_out(&all) {
                return Ok(Err(why));
            }
            runs.admit(&planned, &task, &environment, &verifier).map(Ok)
        };
        let case = match admit() {
            Ok(Err(why)) => Err(why.into()),
            Ok(Ok(admission)) => {
                // It may be the provider that failed, and not the check.
                if let Err(Exclusion::NotSetUp(_) | Exclusion::NoGrade(_)) = admission.case {
                    let _ = plan()?;
                }
                admission.case.map(Arc::new).map_err(|e| LeftOut {
                    not_set_up: matches!(e, Exclusion::NotSetUp(_)),
                    why: text(e),
                })
            }
            // They don't fit, or the recipe names nothing that grades.
            Err(Error::Refused(why) | Error::Recipe(why)) => Err(why.into()),
            // It may be read the next time.
            Err(Error::Snapshot(why)) => {
                return Ok(Err(LeftOut {
                    why,
                    not_set_up: true,
                }));
            }
            Err(e) => return Err(e),
        };
        admitted().insert(key, case.clone());
        Ok(case.map(|case| (window, case)))
    }

    /// What in `family` could be a case: each verifier with the task that it
    /// checks, in each environment.
    pub(crate) fn pairs(&self, now: &Now, family: &[ArtifactRef]) -> Vec<[ArtifactRef; 3]> {
        use ArtifactKind::*;
        let of = |kind| family.iter().filter(move |r| r.kind == kind);
        let mut pairs = Vec::new();
        for verifier in of(Verifier) {
            let checks = self.checks(now, verifier);
            for task in of(Task).filter(|task| Some(&task.digest) == checks.as_ref()) {
                let pair = |environment| [task, environment, verifier].map(Clone::clone);
                pairs.extend(of(Environment).map(pair));
            }
        }
        pairs
    }

    /// The task that a verifier says it checks.
    fn checks(&self, now: &Now, verifier: &ArtifactRef) -> Option<Digest> {
        let body = now.get(&self.host, verifier).ok()?.body;
        let body: Value = serde_json::from_str(&body).ok()?;
        Some(Digest(body["task"].as_str()?.into()))
    }

    /// Whether `example` is of the window `w`, and can be used: as a replay
    /// that is a recorded trajectory, since you answered in no other.
    fn takes(&self, now: &Now, w: Window, example: &Example) -> Result<bool, Error> {
        match example {
            Example::Replay(r) => {
                let r = r.clone().into();
                let there = now.find(&self.search, w, ArtifactKind::Trajectory);
                let body = now.get(&self.search, &r).ok().map(|a| a.body);
                let body: Option<Value> = body.and_then(|b| serde_json::from_str(&b).ok());
                Ok(there.contains(&r) && body.is_some_and(|b| b["source"] == "recorded"))
            }
            Example::Fresh(case) => {
                let case = [&case.task, &case.environment, &case.verifier];
                let case = self.case_in(now, &case.map(|r| r.clone().into()))?;
                Ok(case.is_ok_and(|(window, _)| window == w))
            }
        }
    }
}

fn window(w: host::Window) -> Window {
    match w {
        host::Window::Train => Window::Train,
        host::Window::Dev => Window::Dev,
    }
}

fn text(e: impl ToString) -> String {
    e.to_string()
}

/// `None` for what may not be read, and for a file that is not there.
fn answer<T>(read: Result<T, ArtifactError>) -> Result<Option<T>, String> {
    match read {
        Ok(read) => Ok(Some(read)),
        Err(ArtifactError::Unavailable | ArtifactError::Refused(_)) => Ok(None),
        Err(e) => Err(text(e)),
    }
}

impl host::Reading for Index {
    fn get(&self, r: &ArtifactRef) -> Result<Option<host::Artifact>, String> {
        let artifact = answer(self.registry.get(&self.search, r))?;
        Ok(artifact.map(|mut a| {
            a.body = self.contents.body(a.body).0;
            seen(a)
        }))
    }

    fn events(
        &self,
        r: &ArtifactRef,
        start: u64,
        limit: u32,
    ) -> Result<Option<Vec<(Event, String)>>, String> {
        let registry = &self.registry;
        let keep_back = |_: &Event, text: &str| self.contents.text(text).is_some();
        let shown = registry.events_shown(&self.search, r, start, limit, PAGE, &keep_back);
        let shown = answer(shown)?;
        let look = |(event, body)| (event, self.contents.body(body).0);
        Ok(shown.map(|all| all.into_iter().map(look).collect()))
    }

    fn files(&self, r: &ArtifactRef) -> Result<Option<Vec<FileEntry>>, String> {
        match answer(self.registry.files(&self.search, r))? {
            Some(files) => listed(self.registry.root(), files),
            None => Ok(None),
        }
    }

    fn read_file(
        &self,
        r: &ArtifactRef,
        path: &str,
        start: u64,
        max: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        let registry = &self.registry;
        let whole = match registry.files(&self.search, r) {
            Ok(Files::Snapshot(commit)) => {
                started_from(registry, &commit, self.contents.allowed(), path)?
            }
            Ok(_) => registry.read_file(&self.search, r, path, 0, usize::MAX),
            Err(e) => Err(e),
        };
        answer(part(&self.contents, path, whole, (start, max), drop))
    }
}

impl host::Index for Index {
    fn find(&self, w: host::Window, kind: ArtifactKind) -> Result<Vec<ArtifactRef>, String> {
        let found = self.registry.find(&self.search, window(w), kind);
        found.map_err(text)
    }

    fn cases(&self, w: host::Window) -> Result<Vec<RunCase>, String> {
        let mut cases = Vec::new();
        // What is revoked while the checks run may still be read by this look:
        // what the environment says, for the resolver, and which task a
        // verifier says it checks. No check of it starts, since that looks
        // again. If it was admitted before, it is gone at the next call.
        let now = self.registry.now().map_err(text)?;
        for family in now.families(&self.search, window(w)) {
            for case in self.pairs(&now, &family) {
                if self.case_in(&now, &case).map_err(text)?.is_ok() {
                    let [task, environment, verifier] = &case;
                    cases.push(RunCase {
                        task: task.into(),
                        environment: environment.into(),
                        verifier: verifier.into(),
                    });
                }
            }
        }
        Ok(cases)
    }
}

/// The plugin of the recipe that chooses what a search looks at.
pub struct Sampler {
    name: String,
    plugin: host::Sampler,
}

impl Sampler {
    /// The one that `train.toml` of the `main` of the agent at `source`
    /// names, if it names one.
    pub fn open(source: &Path) -> Result<Option<Sampler>, Error> {
        let versions = Versions::open(source)?;
        let main = versions.resolve("refs/heads/main")?;
        let recipe = train::Recipe::parse(&versions.recipe_file(&main)?.text)?;
        let Some(name) = recipe.plugins.and_then(|plugins| plugins.sampler) else {
            return Ok(None);
        };
        let (host, kept) = loader(source, &versions)?;
        let (_, bytes) = versions.plugin(&main, &name, &kept, &shipped::built())?;
        match host.sampler(&bytes) {
            Ok(plugin) => Ok(Some(Sampler { name, plugin })),
            Err(e) => Err(Error::Plugin(name, e)),
        }
    }

    /// What it chooses of the window `w`, `want` examples at most. Each is
    /// another one, a recorded trajectory or a case that `index` lists there,
    /// or all are refused. An error is for you alone.
    pub fn sample(
        &self,
        training: Arc<dyn Training>,
        index: Arc<Index>,
        w: host::Window,
        want: u32,
        seed: u64,
    ) -> Result<Vec<Example>, Error> {
        let failed = |why: String| Error::Samples(self.name.clone(), why);
        let chosen = self.plugin.sample(training, index.clone(), w, want, seed);
        let chosen = chosen.map_err(|e| Error::Trainer(self.name.clone(), text(e)))?;
        let chosen = chosen.map_err(failed)?;
        if chosen.len() > want as usize {
            let n = chosen.len();
            return Err(failed(format!("it chose {n} examples, and not {want}")));
        }
        let now = index.registry.now()?;
        for (i, example) in chosen.iter().enumerate() {
            if chosen[..i].contains(example) {
                return Err(failed("it chose an example twice".into()));
            }
            if !index.takes(&now, window(w), example)? {
                let why = "it chose what is no recorded trajectory and no admitted case of the \
                           window";
                return Err(failed(why.into()));
            }
        }
        Ok(chosen)
    }
}
