//! Fresh runs: a version of the agent does a task again, in a workspace of
//! its own (docs/17, "Fresh runs").
//!
//! [`Runs::plan`] turns an environment into an execution plan, with the
//! runtime that the resolver picked and the kernel admitted. [`Runs::run`]
//! carries it out: one turn of one version, and a report. [`Runs::admit`]
//! says whether the check of a task can be trusted, and [`Runs::measure`]
//! runs a version on a case whose check can, and grades what it left.
//!
//! Each run has a store of its own, `runs/logs/<id>` in the agent's store. So
//! no window of training holds one, and no list of yours, and to delete a run
//! touches no other.

mod check;

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use std::{fs, io};

use agent_loop::{AgentLoop, Inbox, InboxItem};
use event_log::{BlobStore, EventDraft, JsonlStore, LogStore, line_digest};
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

use crate::contents::Contents;
use crate::harness::{loader, new_id, now_ms, store};
use crate::snapshot::{self, Lost};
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
    /// are those that its digest names. An environment gets the files of what
    /// its `files_from` names too, but those in its `leave_out`: a file, or a
    /// directory with all that is in it. Its own go over them. Only a store
    /// that can't be read is another error than [`Error::Refused`].
    pub fn stored(registry: &Registry, access: &Access, r: &ArtifactRef) -> Result<Input, Error> {
        let of = |e| match e {
            Error::Refused(why) => Error::Refused(format!("the artifact {}: {why}", r.digest.0)),
            e => e,
        };
        let artifact = registry.get(access, r).map_err(|e| of(kept(e)))?;
        let files = files(registry, access, r, &artifact, &|_| false).map_err(of)?;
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

/// Only a store that can't be read is no reason to refuse.
fn kept(e: ArtifactError) -> Error {
    match e {
        ArtifactError::Store(_) => e.into(),
        e => Error::Refused(e.to_string()),
    }
}

/// The same of a snapshot.
fn lost(e: Lost) -> Error {
    match e {
        Lost::Gone(why) => Error::Refused(why),
        Lost::Unread(why) => Error::Snapshot(why),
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
) -> Result<Vec<File>, Error> {
    let no = Error::Refused;
    let file = |path: &str, data, executable| File {
        path: path.into(),
        data,
        executable,
        modified: None,
    };
    let own = match registry.files(access, r).map_err(kept)? {
        Files::Kept(files) => {
            let own = files.iter().filter(|f| !out(&f.path)).map(|f| {
                let data = registry.read_file(access, r, &f.path, 0, usize::MAX)?;
                Ok(file(&f.path, data, f.executable))
            });
            own.collect::<Result<Vec<_>, ArtifactError>>()
                .map_err(kept)?
        }
        Files::Snapshot(commit) => {
            let all = snapshot::list(registry.root(), &commit).map_err(lost)?;
            let all: Vec<_> = all.iter().filter(|f| !out(&f.path)).collect();
            if let Some(link) = all.iter().find(|f| f.link) {
                let path = &link.path;
                return Err(no(format!(
                    "`{path}` is a link, which a fresh run can't have: name it in `leave_out`"
                )));
            }
            let read = snapshot::read(registry.root(), &all).map_err(lost)?;
            let mut files = Vec::new();
            for (f, data) in all.into_iter().zip(read) {
                if registry.was_redacted(&data).map_err(kept)? {
                    let path = &f.path;
                    return Err(no(format!("`{path}` was redacted: name it in `leave_out`")));
                }
                files.push(file(&f.path, data, f.executable));
            }
            files
        }
        Files::Unknown => {
            let why = "it is not known which files this trajectory started from: eft keeps those \
                       of the start of a conversation alone";
            return Err(no(why.into()));
        }
    };
    let from = match r.kind {
        ArtifactKind::Environment => FilesFrom::of(&artifact.body).map_err(no)?,
        _ => return Ok(own),
    };
    let Some(digest) = from.files_from else {
        return Ok(own);
    };
    let mut parents = artifact.manifest.parents.iter().map(|p| &p.artifact);
    let parent = parents.find(|p| p.digest == digest);
    let parent =
        parent.ok_or_else(|| no("its `files_from` is nothing that it was made from".into()))?;
    let under = registry.get(access, parent).map_err(kept)?;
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
            return Err(no(format!(
                "its own file `{f}` can't be next to `{}` of the conversation: one would be in \
                 the place of the other. Name that in `leave_out`, or call its own as that",
                k.path
            )));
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
    /// Whether the model's provider gave no reply to the last call of the
    /// agent or of a sub-agent, also where the time was up first. A search
    /// takes that for a failed task.
    pub outage: bool,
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

/// A version of the agent, to run tasks with. Each run loads it anew, since
/// its plugins read the store of that run and no other.
#[derive(Clone)]
pub struct Agent {
    commit: Commit,
    secrets: Arc<dyn Secrets>,
    /// What none of its tasks may have in it.
    contents: Arc<Contents>,
    /// The tokens that whoever pays for a run has left.
    left: u64,
}

impl Agent {
    /// The same, whose runs are stopped once they took `left` tokens.
    pub(crate) fn within(&self, left: u64) -> Agent {
        Agent {
            left,
            ..self.clone()
        }
    }
}

/// What the recipe of an agent says of fresh runs, ready to run them.
pub struct Runs {
    source: PathBuf,
    /// The agent's store.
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

/// What the runs have of the agent whose store is `store`.
fn runs(store: PathBuf) -> PathBuf {
    store.join("runs")
}

/// Where each of them has a store of its own, by its id.
fn logs(store: PathBuf) -> PathBuf {
    train::run_stores(&store)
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

/// A run that there is: its log, and the task and the environment that it is
/// of.
struct Ran {
    id: ConversationId,
    log: JsonlStore,
    of: [Digest; 2],
}

impl Ran {
    /// All in the store at `store`. One that is damaged says not what it is
    /// of, and stands in the way of no other. One that can't be read now is an
    /// error: it may have what is to be deleted.
    fn all(store: &Path) -> Result<Vec<Ran>, Error> {
        let logs = logs(store.into());
        let failed = |at: &Path, e: io::Error| Error::Artifacts(format!("{}: {e}", at.display()));
        let entries = match fs::read_dir(&logs) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries.map_err(|e| failed(&logs, e))?,
        };
        let mut all = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| failed(&logs, e))?;
            let (dir, id) = (entry.path(), entry.file_name());
            match fs::metadata(&dir) {
                Ok(what) if what.is_dir() => {}
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(failed(&dir, e)),
            }
            let id = ConversationId(id.to_string_lossy().into_owned());
            let log = JsonlStore::new(&dir);
            let began = match log.read(&id, 1, 2) {
                Ok(events) => events,
                // Another eft deletes it.
                Err(event_log::Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(event_log::Error::Io(e)) => return Err(failed(&dir, e)),
                Err(_) => continue,
            };
            // One that has not written this yet looks itself, after that.
            let of = began.into_iter().find_map(|event| match event.body {
                Body::RunStarted(run) => Some([run.task, run.environment]),
                _ => None,
            });
            all.extend(of.map(|of| Ran { id, log, of }));
        }
        Ok(all)
    }

    /// Whether each of `all` is of something that was made from the
    /// conversation `c`.
    fn made_from(all: &[Ran], registry: &Registry, c: &ConversationId) -> Result<Vec<bool>, Error> {
        let of: Vec<_> = all.iter().flat_map(|run| &run.of).collect();
        let made = registry.made_from(&of, c)?;
        Ok(made.chunks(2).map(|of| of.contains(&true)).collect())
    }
}

/// Fails while a run is under way of something that was made from the
/// conversation `c` of the store at `store`.
pub(crate) fn idle(store: &Path, registry: &Registry, c: &ConversationId) -> Result<(), Error> {
    let all = Ran::all(store)?;
    for (run, made) in all.iter().zip(Ran::made_from(&all, registry, c)?) {
        if made && run.log.held(&run.id)? {
            return Err(Error::Running);
        }
    }
    Ok(())
}

/// Deletes the runs in the store at `store` of what is `gone`, since its
/// conversation is deleted or a part of it was redacted. If this is cut short,
/// the next call goes on. One that is under way stays: it is an error if it is
/// of `c`, which is deleted now. Else the next deletion takes it, and this
/// returns what it is of.
pub(crate) fn sweep(
    store: &Path,
    registry: &Registry,
    c: &ConversationId,
    gone: &mut dyn FnMut(&Digest) -> bool,
) -> Result<Vec<Digest>, Error> {
    let mut left = Vec::new();
    for run in Ran::all(store)? {
        if !run.of.iter().any(&mut *gone) {
            continue;
        }
        match run.log.delete_all(&run.id) {
            Err(event_log::Error::Leased) => left.push(run),
            // It starts right now, and has written no text yet. It looks once
            // more before it does, and then deletes what it has.
            Err(event_log::Error::Io(e)) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {}
            deleted => deleted?,
        }
    }
    match Ran::made_from(&left, registry, c)?.contains(&true) {
        true => Err(Error::Running),
        false => Ok(left.into_iter().flat_map(|run| run.of).collect()),
    }
}

/// Removes the workspaces that a run left when its eft was stopped, whatever
/// it was of. [`Error::Left`] names those that can't be.
pub(crate) fn clean(store: &Path) -> Result<(), Error> {
    let of = |name| provider(name, &runs(store.into()), store).clean().err();
    let left: Vec<_> = ProviderName::ALL.into_iter().filter_map(of).collect();
    let left: Vec<_> = left.iter().map(ToString::to_string).collect();
    match left.is_empty() {
        true => Ok(()),
        false => Err(Error::Left(left.join("; "))),
    }
}

fn other_plan() -> Error {
    let why = "the plan is not what the recipe and the provider would carry out now";
    Error::Refused(why.into())
}

/// What secret is in one of `all`, each with what it is: in a file, or in the
/// body. Of an environment it is also a file whose name often holds secrets.
pub(crate) fn secret_in(contents: &Contents, all: &[(&str, &Input)]) -> Option<String> {
    all.iter().find_map(|(what, input)| {
        let named =
            |f: &&File| *what == "environment" && may_hold_secret(&f.path, contents.allowed());
        let why = if let (_, Some(had)) = contents.body(input.body.clone()) {
            format!(" has {had} in it")
        } else if let Some(f) = input.files.iter().find(named) {
            format!(
                " has `{}`, whose name often holds secrets: leave it out, or name it in \
                 fresh.secret_files if the agent may read it",
                f.path
            )
        } else {
            let mut files = input.files.iter();
            let why = files.find_map(|f| contents.file(&f.path, &f.data))?;
            format!(": {why}")
        };
        Some(format!("the {what} {}{why}", input.digest.0))
    })
}

/// Refuses them if there is one. It comes before all that reads them: an
/// error can quote what it can't read.
fn no_secrets_in(contents: &Contents, all: &[(&str, &Input)]) -> Result<(), Error> {
    secret_in(contents, all).map_or(Ok(()), |why| Err(Error::Refused(why)))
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
        let provider = provider(fresh.provider, &runs(store.clone()), source);
        Ok(Runs {
            source: source.into(),
            registry,
            root: store,
            recipe: fresh,
            reproduce: recipe.gate.reproduce.get(),
            provider,
            resolver: (name, build, resolver),
            grader,
        })
    }

    /// The store of the run `id`.
    pub fn store(&self, id: &ConversationId) -> PathBuf {
        train::run_store(&self.root, id)
    }

    /// The version of the agent at `version`, as [`Harness::load`] has it,
    /// to run tasks with.
    pub fn agent(
        &self,
        version: Option<&Commit>,
        secrets: Arc<dyn Secrets>,
    ) -> Result<Agent, Error> {
        let agent = Harness::load(&self.source, version, secrets.clone())?;
        let commit = agent.version().clone();
        let manifest = Versions::open(&self.source)?.manifest(&commit)?;
        let contents = Contents::of(&manifest, secrets.clone(), &self.recipe.secret_files);
        Ok(Agent {
            commit,
            contents: Arc::new(contents),
            secrets,
            left: kernel::Budget::UNLIMITED,
        })
    }

    /// Refuses an artifact that was revoked since it was read, and one with a
    /// file that was redacted.
    fn readable(&self, all: &[&Input]) -> Result<(), Error> {
        let digests: Vec<_> = all.iter().map(|input| &input.digest).collect();
        match self.registry.unusable(&digests)? {
            None => self.unredacted(all),
            Some(digest) => Err(Error::Refused(format!(
                "the artifact {}: {}",
                digest.0,
                ArtifactError::Unavailable
            ))),
        }
    }

    /// Refuses a file that was redacted in any conversation since it was
    /// read. What was revoked doesn't say so of those of a snapshot.
    fn unredacted(&self, all: &[&Input]) -> Result<(), Error> {
        for input in all {
            for file in &input.files {
                if self.registry.was_redacted(&file.data)? {
                    let (digest, path) = (&input.digest.0, &file.path);
                    let why = format!("the artifact {digest}: `{path}` was redacted");
                    return Err(Error::Refused(why));
                }
            }
        }
        Ok(())
    }

    /// Refuses artifacts that were not made from one conversation.
    fn one_source(&self, all: &[&Input]) -> Result<(), Error> {
        let digests: Vec<_> = all.iter().map(|input| &input.digest).collect();
        match self.registry.one_source(&digests) {
            Err(ArtifactError::Refused(why)) => Err(Error::Refused(why)),
            one => Ok(one?),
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
        no_secrets_in(&self.formats(), &[("environment", environment)])?;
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

    /// The version of the provider. An error says that it can't be reached.
    pub(crate) fn version(&self) -> Result<String, Error> {
        Ok(self.provider.version()?)
    }

    /// What to look for where no agent is named, so that nobody's secrets are
    /// known.
    fn formats(&self) -> Contents {
        Contents::formats(&self.recipe.secret_files)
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
        let all = [("task", task), ("environment", environment)];
        no_secrets_in(&agent.contents, &all)?;
        let body: TaskBody = task.read("task")?;
        fits("task", &body.needs, environment)?;
        self.one_source(&[task, environment])?;
        self.readable(&[task, environment])?;
        let not_set_up = |why: gateway::GatewayError| Run {
            report: Report {
                end: RunEnd::SetupFailed,
                outage: false,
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
        let id = new_id();
        let loaded = Harness::load_in(
            &self.source,
            Some(&agent.commit),
            agent.secrets.clone(),
            |_| self.store(&id),
        )?;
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
        let run = (&id, &loaded, &workspace);
        let report = self.turn(run, agent.left, plan, task, &body.prompt, environment)?;
        Ok(Run {
            report,
            workspace: Some(workspace),
        })
    }

    /// One turn of an agent in a workspace, in the log `id` of a store of its
    /// own.
    fn turn(
        &self,
        (id, agent, workspace): (&ConversationId, &Harness, &Arc<dyn Workspace>),
        left: u64,
        plan: &ExecutionPlan,
        task: &Input,
        prompt: &str,
        environment: &Input,
    ) -> Result<Report, Error> {
        let shared = &agent.shared;
        let append = |body| -> Result<(), Error> {
            let draft = EventDraft {
                ts: Timestamp::from_ms(now_ms()),
                call: None,
                cand: None,
                by: By::Kernel,
                body,
            };
            let fence = shared.log.acquire(id)?;
            let appended = shared.log.append(id, draft, fence);
            shared.log.release(id, fence)?;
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
        let own = config.budget.tokens;
        config.budget.tokens = own.min(left);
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
        let recovered = agent.recover(id);
        if let Err(gone) = self.readable(&[task, environment]) {
            drop(agent);
            JsonlStore::new(self.store(id)).delete_all(id)?;
            return Err(gone);
        }
        recovered?;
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
            let ended = agent.turn(id, &inbox);
            drop(done);
            ended
        });
        let took = began.elapsed();
        let reason = ended?.expect("a message opens a turn");
        let outage = agent.unanswered().is_some_and(|f| kernel::outage(&f));
        // It gives up the lease.
        drop(agent);

        let events = shared.log.read(id, 1, u32::MAX)?;
        let tokens = events.iter().filter_map(|e| e.body.tokens());
        let tokens = tokens.map(|t| t.input + t.output);
        let ended = RunEnded {
            end: kernel::run_end(reason, took >= time),
            tokens: tokens.sum(),
            wall_ms: u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
        };
        append(Body::RunEnded(ended.clone()))?;
        Ok(Report {
            end: kernel::cut_short(ended.end, ended.tokens, left, own),
            outage,
            why: None,
            grade: None,
            trajectory: Some(id.clone()),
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
