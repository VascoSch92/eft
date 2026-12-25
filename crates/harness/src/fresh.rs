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
use event_log::{BlobStore, EventDraft, LogStore, line_digest};
use gateway::{
    Command, Container, Engine, ExecReport, File, Fixture, Gateway, Out, Provider, SandboxBackend,
    Secret, Secrets, Stop, Workspace, WorkspaceSpec,
};
use host::{Artifact, ProviderOffer, Resolver, RuntimeOffer, TaskVerifier};
use kernel::Grade;
use serde::{Deserialize, Serialize};
use train::{Access, ArtifactError, Files, ProviderName, Registry};
use types::{
    ArtifactKind, ArtifactRef, Body, By, Claims, Commit, ConversationId, ConversationStarted,
    Digest, RunEnd, RunEnded, RunStarted, Timestamp,
};
use versions::Versions;

use crate::harness::{loader, new_id, now_ms, store};
use crate::{Error, Harness, shipped, snapshot};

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
    /// are those that its digest names. An environment gets the files of what
    /// its `files_from` names too, but those in its `leave_out`: a file, or a
    /// directory with all that is in it. Its own go over them.
    pub fn stored(registry: &Registry, access: &Access, r: &ArtifactRef) -> Result<Input, Error> {
        let refused = |why: String| Error::Refused(format!("the artifact {}: {why}", r.digest.0));
        let artifact = registry
            .get(access, r)
            .map_err(|e| refused(e.to_string()))?;
        let files = files(registry, access, r, &artifact, &|_| false).map_err(refused)?;
        Ok(Input {
            digest: r.digest.clone(),
            schema: artifact.manifest.schema,
            body: artifact.body,
            files,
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

/// The files of the artifact `r`, or those that a trajectory started from,
/// without those that are `out`.
fn files(
    registry: &Registry,
    access: &Access,
    r: &ArtifactRef,
    artifact: &train::Artifact,
    out: &dyn Fn(&str) -> bool,
) -> Result<Vec<File>, String> {
    let text = |e: ArtifactError| e.to_string();
    let file = |path: &str, data, executable| File {
        path: path.into(),
        data,
        executable,
        modified: None,
    };
    let own = match registry.files(access, r).map_err(text)? {
        Files::Kept(files) => {
            let kept = files.iter().filter(|f| !out(&f.path)).map(|f| {
                let data = registry.read_file(access, r, &f.path, 0, usize::MAX)?;
                Ok(file(&f.path, data, f.executable))
            });
            kept.collect::<Result<Vec<_>, _>>().map_err(text)?
        }
        Files::Snapshot(commit) => {
            let kept = snapshot::list(registry.root(), &commit)?;
            let kept: Vec<_> = kept.iter().filter(|f| !out(&f.path)).collect();
            if let Some(link) = kept.iter().find(|f| f.link) {
                let path = &link.path;
                return Err(format!(
                    "`{path}` is a link, which a fresh run can't have: name it in `leave_out`"
                ));
            }
            let read = snapshot::read(registry.root(), &kept)?;
            let mut files = Vec::new();
            for (f, data) in kept.into_iter().zip(read) {
                if registry.was_redacted(&data).map_err(text)? {
                    let path = &f.path;
                    return Err(format!("`{path}` was redacted: name it in `leave_out`"));
                }
                files.push(file(&f.path, data, f.executable));
            }
            files
        }
        Files::Unknown => {
            let why = "it is not known which files this trajectory started from: eft keeps those \
                       of the start of a conversation alone";
            return Err(why.into());
        }
    };
    let from = match r.kind {
        ArtifactKind::Environment => FilesFrom::of(&artifact.body)?,
        _ => return Ok(own),
    };
    let Some(digest) = from.files_from else {
        return Ok(own);
    };
    let mut parents = artifact.manifest.parents.iter().map(|p| &p.artifact);
    let parent = parents.find(|p| p.digest == digest);
    let parent = parent.ok_or("its `files_from` is nothing that it was made from")?;
    let under = registry.get(access, parent).map_err(text)?;
    let below = |path: &str, dir: &str| path.strip_prefix(dir).is_some_and(|p| p.starts_with('/'));
    // A file of its own goes over one of the same path.
    let out = |path: &str| {
        let leaves = |name: &String| path == name || below(path, name);
        out(path) || from.leave_out.iter().any(leaves) || own.iter().any(|f| f.path == path)
    };
    let mut all = files(registry, access, parent, &under, &out)?;
    // No workspace could be opened with these.
    for f in own.iter().map(|f| &f.path) {
        // Some file systems tell no `a` from `A`.
        let clash = |k: &&File| {
            let (k, f) = (k.path.to_lowercase(), f.to_lowercase());
            k == f || below(&k, &f) || below(&f, &k)
        };
        if let Some(k) = all.iter().find(clash) {
            return Err(format!(
                "its own file `{f}` can't be next to `{}` of the conversation: one would be in \
                 the place of the other. Name that in `leave_out`, or call its own as that",
                k.path
            ));
        }
    }
    all.extend(own);
    Ok(all)
}

/// Whether the name of the file, or of a directory above it, often holds
/// secrets, and it is not one of `allowed`, which the owner named.
pub(crate) fn may_hold_secret(path: &str, allowed: &[String]) -> bool {
    path.split('/').any(gateway::often_secret) && !allowed.iter().any(|a| a == path)
}

/// Where an environment has files from, beside its own.
#[derive(Deserialize)]
struct FilesFrom {
    files_from: Option<Digest>,
    #[serde(default)]
    leave_out: Vec<String>,
}

impl FilesFrom {
    /// A name in `leave_out` that would match nothing, whatever there is, is
    /// an error: what it is to keep out would get in.
    fn of(body: &str) -> Result<FilesFrom, String> {
        let from: FilesFrom = serde_json::from_str(body).map_err(|e| e.to_string())?;
        let plain = |name: &&String| {
            let part = |part: &str| !matches!(part, "" | "." | "..");
            name.split('/').all(part) && !name.contains('*')
        };
        match from.leave_out.iter().find(|name| !plain(name)) {
            None => Ok(from),
            Some(name) => Err(format!(
                "its `leave_out` has `{name}`, which is no plain path: name a file or a directory \
                 as `a/b`, with no `/` around it, no `.` or `..`, and no `*`"
            )),
        }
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
        let workspaces = root.join("workspaces").join(fresh.provider.name());
        let provider: Box<dyn Provider> = match fresh.provider {
            ProviderName::Container => Box::new(Container::new(Engine::Docker, workspaces)),
            ProviderName::Podman => Box::new(Container::new(Engine::Podman, workspaces)),
            ProviderName::Fixture => Box::new(Fixture::new(workspaces, source)),
        };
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

    /// Refuses artifacts that were not made from one conversation.
    fn one_source(&self, all: &[&Input]) -> Result<(), Error> {
        let digests: Vec<_> = all.iter().map(|input| &input.digest).collect();
        let one = self.registry.one_source(&digests);
        one.map_err(|e| Error::Refused(e.to_string()))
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
        let secret = |f: &&File| may_hold_secret(&f.path, &self.recipe.secret_files);
        if let Some(f) = environment.files.iter().find(secret) {
            return Err(Error::Refused(format!(
                "the environment {} has `{}`, whose name often holds secrets: leave it out, or \
                 name it in fresh.secret_files if the agent may read it",
                environment.digest.0, f.path
            )));
        }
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
        self.one_source(&[task, environment])?;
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
        let tokens = events.iter().filter_map(|e| e.body.tokens());
        let tokens = tokens.map(|t| t.input + t.output);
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
