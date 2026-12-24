//! Fresh runs: a version of the agent does a task again, in a workspace of
//! its own (docs/17, "Fresh runs").
//!
//! [`Runs::plan`] turns an environment into an execution plan, with the
//! runtime that the resolver picked and the kernel admitted. [`Runs::run`]
//! carries it out: one turn of one version, and a report. [`Runs::admit`]
//! says whether the check of a task can be trusted, and [`Runs::measure`]
//! runs a version on a case whose check can, and grades what it left.
//!
//! The logs of the runs are in a store of their own, `runs` in the agent's
//! store. So no window of training holds one, and no list of yours.

mod check;

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use agent_loop::{AgentLoop, Inbox, InboxItem};
use event_log::{BlobStore, EventDraft, JsonlStore, LogStore, line_digest};
use gateway::{
    Command, Container, Engine, ExecReport, File, Fixture, Gateway, Out, Provider, SandboxBackend,
    Secret, Secrets, Stop, Workspace, WorkspaceSpec,
};
use host::{Artifact, ProviderOffer, Resolver, RuntimeOffer, TaskVerifier};
use kernel::Grade;
use serde::{Deserialize, Serialize};
use train::{Access, ArtifactError, ProviderName, Registry};
use types::{
    ArtifactRef, Body, By, Claims, Commit, ConversationId, ConversationStarted, Digest, RunEnd,
    RunEnded, RunStarted, Timestamp,
};
use versions::Versions;

use crate::harness::{loader, new_id, now_ms, store};
use crate::{Error, Harness, shipped};

pub use check::{Admission, Case};

/// The version of the schema of a task, of an environment and of a verifier
/// that this eft reads.
const SCHEMA: u32 = 1;

/// A task, an environment or a verifier, as it is stored: the digest is that
/// of its manifest. [`Input::stored`] checks it, and else it is taken as
/// given.
#[derive(Clone, Debug)]
pub struct Input {
    pub digest: Digest,
    /// The version of the schema of `body`.
    pub schema: u32,
    /// JSON.
    pub body: String,
    /// All that an environment starts from, or the tests and the fixes of a
    /// verifier. A task has none.
    pub files: Vec<File>,
}

impl Input {
    /// The artifact `r` of the registry, if `access` may read it: its bytes
    /// are those that its digest names.
    pub fn stored(registry: &Registry, access: &Access, r: &ArtifactRef) -> Result<Input, Error> {
        let refused =
            |e: ArtifactError| Error::Refused(format!("the artifact {}: {e}", r.digest.0));
        let artifact = registry.get(access, r).map_err(refused)?;
        let body: serde_json::Value = serde_json::from_str(&artifact.body).unwrap_or_default();
        if body.get("files_from").is_some() {
            let why = "eft can't take files from another artifact yet";
            return Err(refused(ArtifactError::Refused(why.into())));
        }
        let files = artifact.manifest.files.into_iter().map(|file| {
            let data = registry.read_file(access, r, &file.path, 0, usize::MAX)?;
            Ok(File {
                path: file.path,
                data,
                executable: file.executable,
                modified: None,
            })
        });
        Ok(Input {
            digest: r.digest.clone(),
            schema: artifact.manifest.schema,
            body: artifact.body,
            files: files.collect::<Result<_, _>>().map_err(refused)?,
        })
    }

    /// The body, if it is of the schema that this eft reads.
    fn read<'a, T: Deserialize<'a>>(&'a self, what: &str) -> Result<T, Error> {
        let wrong = |why: String| Error::Refused(format!("the {what} {}: {why}", self.digest.0));
        if self.schema != SCHEMA {
            return Err(wrong(format!(
                "its schema is {}, not {SCHEMA}",
                self.schema
            )));
        }
        serde_json::from_str(&self.body).map_err(|e| wrong(e.to_string()))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskBody {
    prompt: String,
    #[serde(default)]
    needs: Vec<String>,
}

/// An unknown key is an error: a limit that is spelt wrong must not be
/// passed over.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvironmentBody {
    /// Where its files are from, which [`Input::files`] holds already.
    #[serde(rename = "files_from")]
    _files_from: Option<String>,
    #[serde(default, rename = "leave_out")]
    _leave_out: Vec<String>,
    requires: Vec<String>,
    limits: Limits,
}

/// What a run may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub seconds: std::num::NonZeroU32,
    /// Of its commands, in MiB.
    pub memory_mb: std::num::NonZeroU32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderVersion {
    pub name: String,
    pub version: String,
}

/// Where and how a run of an environment goes. The host writes it, and it
/// may be kept: both versions of a comparison run on one plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPlan {
    pub environment: Digest,
    pub provider: ProviderVersion,
    pub runtime: String,
    /// The hosts that the run may reach: those that the environment asks
    /// for.
    pub hosts: Vec<String>,
    pub limits: Limits,
    /// The build of the plugin that picked the runtime.
    pub resolver: Digest,
}

impl ExecutionPlan {
    fn json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a plan is JSON")
    }

    /// The hash of the plan as JSON.
    pub fn digest(&self) -> Digest {
        line_digest(&self.json())
    }
}

/// What a run did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub end: RunEnd,
    /// Why the workspace could not be set up, why there is no grade, or why
    /// what the run left was not even tried.
    pub why: Option<String>,
    /// Of [`Runs::measure`] alone, if the check gave one.
    pub grade: Option<Grade>,
    /// Its log in the store of the runs, if the agent began.
    pub trajectory: Option<ConversationId>,
    pub plan: Digest,
    /// In and out.
    pub tokens: u64,
    pub wall_ms: u64,
}

/// A run that ended. Its workspace is there, for a check of what it left,
/// until this is dropped.
pub struct Run {
    pub report: Report,
    /// `None` if it could not be set up.
    pub workspace: Option<Arc<dyn Workspace>>,
}

/// A version of the agent whose logs are those of runs.
pub struct Agent(Harness);

/// What the recipe of an agent says of fresh runs, ready to run them.
pub struct Runs {
    source: PathBuf,
    /// The store of their logs.
    root: PathBuf,
    /// Says whether what a run is of may still be read.
    registry: Registry,
    recipe: train::Fresh,
    /// How often the recipe has each conversation measured.
    reproduce: u32,
    provider: Box<dyn Provider>,
    /// The resolver's name, its build and the plugin.
    resolver: (String, Digest, Resolver),
    /// The same of the task verifier, if the recipe names one.
    grader: Option<(String, Digest, TaskVerifier)>,
}

/// The store of the runs of the agent whose store is `store`.
fn runs(store: PathBuf) -> PathBuf {
    store.join("runs")
}

/// The provider `name`, with its workspaces in the store of the runs at
/// `root`. The answers of a fixture are in `source`.
fn provider(name: ProviderName, root: &Path, source: &Path) -> Box<dyn Provider> {
    let workspaces = root.join("workspaces").join(name.name());
    match name {
        ProviderName::Container => Box::new(Container::new(Engine::Docker, workspaces)),
        ProviderName::Podman => Box::new(Container::new(Engine::Podman, workspaces)),
        ProviderName::Fixture => Box::new(Fixture::new(workspaces, source)),
    }
}

/// The runs in `log` of an artifact that may not be read any more, or would
/// not be without the conversation `deleted`.
fn gone(
    log: &JsonlStore,
    registry: &Registry,
    deleted: Option<&ConversationId>,
) -> Result<Vec<ConversationId>, Error> {
    let (mut runs, mut of) = (Vec::new(), Vec::new());
    for id in log.conversations()? {
        // A log that can't be read says not what it is of. It stands in the
        // way of no other.
        for event in log.read(&id, 1, 2).into_iter().flatten() {
            // One that has not written this yet looks itself, after that.
            if let Body::RunStarted(run) = event.body {
                runs.push(id.clone());
                of.extend([run.task, run.environment]);
            }
        }
    }
    let gone = registry.gone(&of, deleted);
    let gone = gone.map_err(|e| Error::Artifacts(e.to_string()))?;
    let runs = runs.into_iter().zip(gone.chunks(2));
    let runs = runs.filter(|(_, gone)| gone.contains(&true));
    Ok(runs.map(|(id, _)| id).collect())
}

/// Fails while a run is under way of something that was made from the
/// conversation `id` of the store at `store`.
pub(crate) fn idle(store: &Path, registry: &Registry, id: &ConversationId) -> Result<(), Error> {
    let log = JsonlStore::new(runs(store.into()));
    for run in gone(&log, registry, Some(id))? {
        if log.held(&run)? {
            return Err(under_way());
        }
    }
    Ok(())
}

fn under_way() -> Error {
    let why = "a fresh run of a task that was made from it is under way: try it again after that";
    Error::Refused(why.into())
}

/// Deletes the runs in the store at `store` of what may not be read any more,
/// since its conversation is deleted or a part of it was redacted, and the
/// workspaces that a run left when its eft was stopped. If this is cut short,
/// the next call goes on.
pub(crate) fn sweep(store: &Path, registry: &Registry) -> Result<(), Error> {
    let root = runs(store.into());
    let log = JsonlStore::new(&root);
    for run in gone(&log, registry, None)? {
        log.delete(&run).map_err(|e| match e {
            event_log::Error::Leased => under_way(),
            e => e.into(),
        })?;
    }
    for name in ProviderName::ALL {
        provider(name, &root, store).clean()?;
    }
    Ok(())
}

fn other_plan() -> Error {
    let why = "the plan is not what the recipe and the provider would carry out now";
    Error::Refused(why.into())
}

/// Refuses a task or a verifier whose `needs` the environment does not
/// require.
fn fits(what: &str, needs: &[String], environment: &Input) -> Result<(), Error> {
    let requires = environment.read::<EnvironmentBody>("environment")?.requires;
    match kernel::unmet(needs, &requires) {
        None => Ok(()),
        Some(name) => Err(Error::Refused(format!(
            "the {what} needs `{name}`, which the environment does not require"
        ))),
    }
}

impl Runs {
    /// The runs of the agent at `source`, as `train.toml` of its `main` says.
    pub fn open(source: &Path) -> Result<Runs, Error> {
        let versions = Versions::open(source)?;
        let main = versions.resolve("refs/heads/main")?;
        let recipe = train::Recipe::parse(&versions.recipe_file(&main)?.text)?;
        let lacks = || Error::Recipe("it lacks [fresh], which a fresh run needs".into());
        let fresh = recipe.fresh.ok_or_else(lacks)?;
        let plugins = recipe.plugins.ok_or_else(lacks)?;
        let name = plugins.resolver.ok_or_else(lacks)?;
        let (host, kept) = loader(source, &versions)?;
        let plugin = |name: &str| versions.plugin(&main, name, &kept, &shipped::built());
        let (build, bytes) = plugin(&name)?;
        let resolver = host
            .resolver(&bytes)
            .map_err(|e| Error::Plugin(name.clone(), e))?;
        let grader = match plugins.task_verifier {
            Some(name) => {
                let (build, bytes) = plugin(&name)?;
                let grader = host.task_verifier(&bytes);
                let grader = grader.map_err(|e| Error::Plugin(name.clone(), e))?;
                Some((name, build, grader))
            }
            None => None,
        };
        let store = store(source, versions.manifest(&main)?.store)?;
        let registry = Registry::open(&store);
        let root = runs(store);
        let provider = provider(fresh.provider, &root, source);
        Ok(Runs {
            source: source.into(),
            registry,
            root,
            recipe: fresh,
            reproduce: recipe.gate.reproduce.get(),
            provider,
            resolver: (name, build, resolver),
            grader,
        })
    }

    /// The store of their logs.
    pub fn store(&self) -> &Path {
        &self.root
    }

    /// The version of the agent at `version`, as [`Harness::load`] has it,
    /// to run tasks with.
    pub fn agent(
        &self,
        version: Option<&Commit>,
        secrets: Arc<dyn Secrets>,
    ) -> Result<Agent, Error> {
        Harness::load_in(&self.source, version, secrets, runs).map(Agent)
    }

    /// Refuses an artifact that was revoked since it was read.
    fn readable(&self, all: &[&Input]) -> Result<(), Error> {
        let digests: Vec<_> = all.iter().map(|input| input.digest.clone()).collect();
        let gone = self.registry.gone(&digests, None);
        let gone = gone.map_err(|e| Error::Artifacts(e.to_string()))?;
        match gone.iter().position(|gone| *gone) {
            None => Ok(()),
            Some(i) => Err(Error::Refused(format!(
                "the artifact {}: {}",
                digests[i].0,
                ArtifactError::Unavailable
            ))),
        }
    }

    /// The runtimes that the recipe allows and the provider can open.
    fn runtimes(&self) -> Vec<(String, Vec<String>)> {
        let of = self.recipe.runtimes.iter();
        of.filter(|(runtime, _)| self.provider.takes(runtime))
            .map(|(runtime, has)| (runtime.clone(), has.clone()))
            .collect()
    }

    /// Where a run of `environment` goes: the plan, or
    /// [`Error::Refused`] with the requirement that is not met. An error of
    /// the gateway says that the provider can't be reached. Nothing is
    /// opened.
    pub fn plan(&self, environment: &Input) -> Result<ExecutionPlan, Error> {
        let version = self.provider.version()?;
        let runtimes = self.runtimes();
        let offer = ProviderOffer {
            name: self.recipe.provider.name().into(),
            version: version.clone(),
            runs_programs: self.provider.capabilities().runs_programs,
            runtimes: runtimes
                .into_iter()
                .map(|(runtime, provides)| RuntimeOffer { runtime, provides })
                .collect(),
            hosts: self.recipe.hosts.clone(),
        };
        let asked = Artifact {
            schema: environment.schema,
            body: environment.body.clone(),
            parents: Vec::new(),
        };
        let (name, _, resolver) = &self.resolver;
        let picked = resolver
            .resolve(&asked, &offer)
            .map_err(|e| Error::Trainer(name.clone(), e.to_string()))?
            .map_err(Error::Refused)?;
        self.planned(environment, version, &picked)
    }

    /// The plan for `environment` on the provider at `version` and on
    /// `runtime`, if the kernel admits it there.
    fn planned(
        &self,
        environment: &Input,
        version: String,
        runtime: &str,
    ) -> Result<ExecutionPlan, Error> {
        let body: EnvironmentBody = environment.read("environment")?;
        let offer = kernel::Offer {
            can: self.provider.capabilities(),
            runtimes: &self.runtimes(),
            hosts: &self.recipe.hosts,
        };
        let hosts = kernel::admit(&body.requires, &offer, runtime).map_err(Error::Refused)?;
        Ok(ExecutionPlan {
            environment: environment.digest.clone(),
            provider: ProviderVersion {
                name: self.recipe.provider.name().into(),
                version,
            },
            runtime: runtime.into(),
            hosts,
            limits: body.limits,
            resolver: self.resolver.1.clone(),
        })
    }

    /// Runs `agent` on `task` once, by `plan`, in a new workspace with the
    /// files of `environment`. It returns when the turn ended, at the latest
    /// at the limit of time and the end of the model call that is under way
    /// then.
    ///
    /// [`Error::Refused`] if the three don't fit, or if the plan is not what
    /// this recipe and this provider would carry out now. A workspace that
    /// can't be set up is no error, and no failed task: the report says so.
    pub fn run(
        &self,
        agent: &Agent,
        plan: &ExecutionPlan,
        task: &Input,
        environment: &Input,
    ) -> Result<Run, Error> {
        let body: TaskBody = task.read("task")?;
        fits("task", &body.needs, environment)?;
        self.readable(&[task, environment])?;
        let not_set_up = |why: gateway::GatewayError| Run {
            report: Report {
                end: RunEnd::SetupFailed,
                why: Some(why.to_string()),
                grade: None,
                trajectory: None,
                plan: plan.digest(),
                tokens: 0,
                wall_ms: 0,
            },
            workspace: None,
        };
        let version = match self.provider.version() {
            Ok(version) => version,
            Err(why) => return Ok(not_set_up(why)),
        };
        if self.planned(environment, version, &plan.runtime)? != *plan {
            return Err(other_plan());
        }
        let spec = WorkspaceSpec {
            files: &environment.files,
            under: &[],
            runtime: &plan.runtime,
            memory_mb: plan.limits.memory_mb.get(),
        };
        let workspace: Arc<dyn Workspace> = match self.provider.open(&spec) {
            Ok(workspace) => workspace.into(),
            Err(why) => return Ok(not_set_up(why)),
        };
        let report = self.turn(agent, plan, task, &body.prompt, environment, &workspace)?;
        Ok(Run {
            report,
            workspace: Some(workspace),
        })
    }

    /// One turn of `agent` in `workspace`, in a log of its own.
    fn turn(
        &self,
        agent: &Agent,
        plan: &ExecutionPlan,
        task: &Input,
        prompt: &str,
        environment: &Input,
        workspace: &Arc<dyn Workspace>,
    ) -> Result<Report, Error> {
        let shared = &agent.0.shared;
        let id = new_id();
        let append = |body| -> Result<(), Error> {
            let draft = EventDraft {
                ts: Timestamp::from_ms(now_ms()),
                call: None,
                cand: None,
                by: By::Kernel,
                body,
            };
            let fence = shared.log.acquire(&id)?;
            let appended = shared.log.append(&id, draft, fence);
            shared.log.release(&id, fence)?;
            appended?;
            Ok(())
        };
        append(Body::ConversationStarted(ConversationStarted {
            workspace: workspace.dir().into(),
            snapshot: None,
        }))?;
        append(Body::RunStarted(RunStarted {
            task: task.digest.clone(),
            environment: environment.digest.clone(),
            plan: shared.blobs.put(&plan.json())?,
            commit: shared.config.commit.clone(),
            allow: self.recipe.allow,
        }))?;

        let time = Duration::from_secs(plan.limits.seconds.get().into());
        let gateway = Gateway::new(
            Box::new(In(workspace.clone())),
            Box::new(shared.secrets.clone()),
        )?
        .with_bounds(workspace.dir(), &plan.hosts)
        .with_http_timeout(time);
        let mut config = shared.config.clone();
        // Nobody is there to answer an ask that the recipe does not.
        config.gate.ask_ms = 0;
        let mut agent = AgentLoop::new(
            shared.plugins.clone(),
            shared.log.clone(),
            shared.blobs.clone(),
            Arc::new(gateway),
            config,
        )?;
        // It takes the lease. From here on a deletion sees that the run goes
        // on. One that came before is seen here, and then no text of the task
        // was written yet.
        agent.recover(&id)?;
        if let Err(gone) = self.readable(&[task, environment]) {
            drop(agent);
            JsonlStore::new(&self.root).delete(&id)?;
            return Err(gone);
        }
        let inbox = Inbox::default();
        inbox.send(InboxItem::Allow(self.recipe.allow));
        inbox.send(InboxItem::Message(prompt.into()));
        let began = Instant::now();
        let ended = thread::scope(|s| {
            let (done, clock) = mpsc::channel::<()>();
            let stops = inbox.clone();
            s.spawn(move || {
                if clock.recv_timeout(time) == Err(mpsc::RecvTimeoutError::Timeout) {
                    stops.send(InboxItem::Stop);
                }
            });
            let ended = agent.turn(&id, &inbox);
            drop(done);
            ended
        });
        let took = began.elapsed();
        let reason = ended?.expect("a message opens a turn");
        // It gives up the lease.
        drop(agent);

        let events = shared.log.read(&id, 1, u32::MAX)?;
        let tokens = events.iter().map(|e| match &e.body {
            Body::ModelResponse(r) => r.tokens.input + r.tokens.output,
            _ => 0,
        });
        let ended = RunEnded {
            end: kernel::run_end(reason, took >= time),
            tokens: tokens.sum(),
            wall_ms: u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
        };
        append(Body::RunEnded(ended.clone()))?;
        Ok(Report {
            end: ended.end,
            why: None,
            grade: None,
            trajectory: Some(id),
            plan: plan.digest(),
            tokens: ended.tokens,
            wall_ms: ended.wall_ms,
        })
    }
}

/// The workspace of a run, as its gateway has it. The run keeps it too, for
/// what comes after the turn.
struct In(Arc<dyn Workspace>);

impl SandboxBackend for In {
    fn exec(
        &self,
        cmd: &Command,
        claims: &Claims,
        env: &[(String, Secret)],
        stop: Stop,
        out: Out,
    ) -> gateway::Result<ExecReport> {
        self.0.exec(cmd, claims, env, stop, out)
    }
}
