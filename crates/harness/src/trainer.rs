//! One step of training: what you answered says where the agent went
//! wrong, a plugin says what is to blame, another tries to do better, and
//! the gate decides (docs/11).
//!
//! The two plugins are the ones that `train.toml` names. All that they see
//! and do goes through [`Step`]: it knows the conversations of the train
//! and dev windows and no other (T3), and lets a search write in the crate
//! of one plugin (T2).

mod examples;

use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use agent_loop::LoadedPlugin;
use event_log::{BlobStore, Content, JsonlStore, LocalBlobStore, LogStore};
use gateway::{Gateway, SecretHeader, Secrets, UnconfinedBackend};
use host::{
    Attempt, BuildReport, Host, ModelAdapter, ModelRequest, Outcome, ParamInfo, Policy, Rejection,
    Request, Training,
};
use kernel::{Action, Budget, GateSettings, Grant, Param, Proposal, Turn, TurnInput};
use types::{
    BlobRef, Body, CallId, CandId, CandState, Claims, Commit, ConversationId, Event, PluginKind,
    Risk, Seq, Tier,
};
use versions::{Ledger, PluginFile, Rejected, Versions};

use crate::contents::Contents;
use crate::harness::{BASE, loader, own, store, submit, windows};
use crate::{Error, shipped};
use examples::{Examples, Tasks};

/// The most that a search writes in one candidate, in bytes.
const WRITES: usize = 1 << 20;

/// The most that a trace shows of one blob, in bytes.
const SHOWN: usize = 8 << 10;

/// The same of a call's arguments: cut, they are no JSON, and a search would
/// take a call that ran for one that says nothing against its rule.
const ARGS: usize = 256 << 10;

/// What a step of training did.
#[derive(Debug)]
pub enum Trained {
    /// Nothing: the gate has `has` of the `needs` conversations with an
    /// outcome that it measures a candidate on.
    Waits { has: usize, needs: usize },
    /// Nothing: with the policies of `main`, no conversation that a search
    /// may see goes against what you answered.
    NoFailure,
    /// The candidates that the search submitted, if any, and why it
    /// ended if it crashed after that.
    Tried(Vec<Tried>, Option<Error>),
}

/// A candidate that a search submitted.
#[derive(Debug)]
pub struct Tried {
    pub id: CandId,
    /// What it changes, as `policy.no-rm`.
    pub param: String,
    pub state: CandState,
    /// Why it was rejected, if that was before the gate of training (V6).
    pub reason: Option<String>,
    /// The tag of the version that it is, if it landed.
    pub tag: Option<String>,
    /// What it was learned from, as its `plugin.toml` says it.
    pub signal: String,
}

/// Trains the agent at `source` once, as `train.toml` of its `main` says.
/// The model that the plugins ask is the agent's own, with the key from
/// `secrets`.
///
/// It builds what the search wrote, with nobody watching. Where eft has no
/// sandbox for a build that is refused, unless `unconfined`. Where the
/// sandbox can't hold a build it always is.
///
/// `tell` gets what the owner has to know of the step, however it ends, and
/// no plugin does.
pub fn train(
    source: &Path,
    secrets: Box<dyn Secrets>,
    unconfined: bool,
    tell: &mut dyn FnMut(String),
) -> Result<Trained, Error> {
    if !unconfined && !gateway::confine::AVAILABLE {
        return Err(Error::Unconfined);
    }
    gateway::confine::check().map_err(Error::Sandbox)?;
    let versions = Versions::open(source)?;
    let main = versions.resolve("refs/heads/main")?;
    let recipe = train::Recipe::parse(&versions.recipe_file(&main)?.text)?;
    let lacks = |what: &str| Error::Recipe(format!("it lacks {what}, which training needs"));
    let trainers = recipe.plugins.clone();
    let trainers = trainers.ok_or_else(|| lacks("[plugins], with attributor and search"))?;
    if recipe.budget.is_none() {
        return Err(lacks("[budget], with model_calls"));
    }

    let manifest = versions.manifest(&main)?;
    let root = store(source, manifest.store.clone())?;
    // Held, so that no gate window opens before the record says what is
    // shown. Without a window to measure on, all that is tried would be
    // deferred.
    let record = train::Record::open(&root);
    let held = record.hold()?;
    let placed = windows(source)?;
    let gate = |p: &&train::Placed| p.counts && p.window == kernel::Window::Gate;
    let (has, needs) = (
        placed.iter().filter(gate).count(),
        recipe.windows.gate.get() as usize,
    );
    if has < needs {
        return Ok(Trained::Waits { has, needs });
    }
    // The windows move as conversations come and go, and with the recipe.
    // What a search has seen is never measured on (T3).
    let shown = placed.iter().rfind(|p| p.window < kernel::Window::Gate);
    if let Some(newest) = shown {
        held.shows(newest)?;
    }
    let access = [
        train::Access::search(&held, &placed)?,
        train::Access::host(&held, &placed)?,
    ];
    drop(held);
    let secrets: Arc<dyn Secrets> = secrets.into();

    let (host, kept) = loader(source, &versions)?;
    let built = shipped::built();
    let load = |name: &str| {
        let (_, bytes) = versions.plugin(&main, name, &kept, &built)?;
        Ok::<_, Error>(bytes)
    };
    let bad = |name: &str, e| Error::Plugin(name.into(), e);
    let attributor = host
        .attributor(&load(&trainers.attributor)?)
        .map_err(|e| bad(&trainers.attributor, e))?;
    let search = host
        .search(&load(&trainers.search)?)
        .map_err(|e| bad(&trainers.search, e))?;
    let policies = versions.plugins(&main, &host, &kept, &built)?.policies;

    let seen = placed.into_iter().filter_map(|p| match p.window {
        kernel::Window::Train => Some((p.id.0, host::Window::Train)),
        kernel::Window::Dev => Some((p.id.0, host::Window::Dev)),
        kernel::Window::Gate | kernel::Window::Test => None,
    });
    let allowed = recipe.fresh.as_ref().map_or(&[][..], |f| &f.secret_files);
    let contents = Arc::new(Contents::of(&manifest, secrets.clone(), allowed));
    for secret in contents.unknown() {
        tell(format!(
            "{secret}: nothing that the plugins read is searched for it."
        ));
    }
    let asks = Arc::new(Asks::open(source, Box::new(secrets.clone()))?);
    let step = Arc::new(Step {
        tasks: Tasks::open(
            source,
            &root,
            &recipe,
            access,
            (asks.clone(), contents.clone()),
            secrets,
        )?,
        contents,
        source: source.into(),
        ledger: Ledger::open(&root),
        log: JsonlStore::new(&root),
        blobs: LocalBlobStore::new(&root),
        seen: seen.collect(),
        asks,
        host,
        kept,
        versions,
        main,
        recipe,
        policies,
        state: Mutex::new(State {
            drafts: HashMap::new(),
            tried: Vec::new(),
            unanswered: None,
            failed: None,
        }),
    });
    let trained = tried(&step, &trainers, &attributor, &search);
    if let Some((n, first)) = step.contents.kept_back() {
        tell(format!(
            "What was kept back from the plugins, since it has a secret in it: {n} texts or \
             files. The first has {first} in it."
        ));
    }
    if let Some(why) = step.tasks.index.left_out() {
        tell(format!("A case was left out: {why}."));
    }
    trained
}

/// What the plugins do in one step, and what came of it.
fn tried(
    step: &Arc<Step>,
    trainers: &train::Trainers,
    attributor: &host::Attributor,
    search: &host::Search,
) -> Result<Trained, Error> {
    let failures = step.failures()?;
    if failures.is_empty() {
        return Ok(Trained::NoFailure);
    }
    let crashed = |name: &str, e: host::Crash| Error::Trainer(name.into(), e.to_string());
    let critiques = attributor
        .blame(step.clone(), &failures)
        .map_err(|e| crashed(&trainers.attributor, e))?;
    let searched = match critiques.is_empty() {
        true => Ok(()),
        false => {
            step.record()?;
            let examples = Arc::new(Examples(step.clone()));
            let index = step.tasks.index.clone();
            let searched = search.step(step.clone(), index, examples, &critiques);
            searched.map(drop)
        }
    };
    let crash = searched.err().map(|e| crashed(&trainers.search, e));
    let (unanswered, failed) = {
        let mut state = step.state();
        (state.unanswered.take(), state.failed.take())
    };
    let crash = crash.or(unanswered.map(Error::Unanswered)).or(failed);
    // What landed is told, also if the search crashed after it.
    match (step.end()?, crash) {
        (tried, Some(crash)) if tried.is_empty() => Err(crash),
        (tried, crash) => Ok(Trained::Tried(tried, crash)),
    }
}

/// What one step of training answers its plugins with.
struct Step {
    source: PathBuf,
    versions: Versions,
    ledger: Ledger,
    host: Host,
    kept: PathBuf,
    log: JsonlStore,
    blobs: LocalBlobStore,
    /// The commit of `main` that it started at: every candidate does.
    main: Commit,
    recipe: train::Recipe,
    /// Of `main`.
    policies: Vec<LoadedPlugin<Policy>>,
    /// The conversations that a plugin may see, oldest first (T3).
    seen: Vec<(String, host::Window)>,
    /// What no plugin gets.
    contents: Arc<Contents>,
    /// One count for all that the step asks the model.
    asks: Arc<Asks>,
    /// What a search may ask for besides replay.
    tasks: Tasks,
    state: Mutex<State>,
}

struct State {
    drafts: HashMap<String, Draft>,
    tried: Vec<Tried>,
    /// Why the model did not answer, if that is how the last call of it ended.
    unanswered: Option<String>,
    /// Why something that the search asked for failed, for you: the search
    /// is told that it did, and no more.
    failed: Option<Error>,
}

/// A candidate of this step: what the search wrote.
#[derive(Default)]
struct Draft {
    /// The one parameter that it changes (T2), once it wrote.
    param: Option<(PluginKind, String)>,
    /// Each file of its crate that was written, by its path in it.
    files: BTreeMap<String, String>,
}

fn text(e: impl ToString) -> String {
    e.to_string()
}

impl Step {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The conversation `id`, if a plugin may see it. What it says does
    /// not tell one that is held back from one that there is not.
    fn seen(&self, id: &str) -> Result<(ConversationId, host::Window), String> {
        let seen = self.seen.iter().find(|(c, _)| c == id);
        let (id, window) = seen
            .ok_or_else(|| format!("no conversation of the train or dev window is named `{id}`"))?;
        Ok((ConversationId(id.clone()), *window))
    }

    /// Conversation `c` up to its event `head`, decided again by `policies`.
    fn outcome(
        &self,
        (c, head): (&ConversationId, Seq),
        policies: &[LoadedPlugin<Policy>],
    ) -> Result<train::Outcome, train::Error> {
        let replay = train::replay(&self.log, &self.blobs, c, head, BASE, policies)?;
        Ok(replay.outcome())
    }

    /// The same for a plugin. One whose arguments were redacted has no
    /// checks: it says nothing, and does not end the step.
    fn scored(
        &self,
        c: (&ConversationId, Seq),
        policies: &[LoadedPlugin<Policy>],
    ) -> Result<Outcome, String> {
        match self.outcome(c, policies) {
            Ok(outcome) => Ok(Outcome {
                checks: outcome.checks,
                tokens: outcome.tokens,
            }),
            Err(train::Error::Args(_)) => Ok(Outcome {
                checks: vec![],
                tokens: 0,
            }),
            Err(e) => Err(text(e)),
        }
    }

    /// The conversations that a plugin may see and that fail with the
    /// policies of `main`, by the outcomes of the recipe.
    fn failures(&self) -> Result<Vec<String>, Error> {
        let mut failures = Vec::new();
        for (id, _) in &self.seen {
            let outcome =
                match self.outcome((&ConversationId(id.clone()), Seq::MAX), &self.policies) {
                    Ok(outcome) => outcome,
                    // Its arguments were redacted: it says nothing.
                    Err(train::Error::Args(_)) => continue,
                    Err(e) => return Err(e.into()),
                };
            let checks: Vec<_> = outcome.checks.iter().map(|c| (c.0.as_str(), c.1)).collect();
            if kernel::passes(&checks, &self.recipe.objective.outcomes) == Some(false) {
                failures.push(id.clone());
            }
        }
        Ok(failures)
    }

    /// Why no candidate changes the plugin `name`, if none does. The gate
    /// asks the same of what is submitted: this says it before anything is
    /// written.
    fn frozen(&self, kind: PluginKind, name: &str) -> Result<Option<String>, Error> {
        let slots = self.versions.manifest(&self.main)?.plugins;
        let trainers = self.recipe.plugins.as_ref();
        let trains = trainers.is_some_and(|t| t.names().any(|trainer| trainer == name));
        let why = if own()?.iter().any(|plugin| plugin.0 == name) {
            "eft ships it"
        } else if trains {
            "it trains the agent"
        } else if slots.policies.iter().any(|p| p == name) {
            "main binds this policy: write another one"
        } else if self.asks.model.adapter == name {
            "it is the model's adapter"
        } else {
            let tier = self.tier(kind, name)?;
            let lists = self.recipe.params.lists();
            return Ok(kernel::frozen(tier, kind, name, lists)
                .map(|_| "its tier or train.toml freezes it".into()));
        };
        Ok(Some(why.into()))
    }

    /// The tier of the plugin `name` on `main`. One that says none has the
    /// strictest of its kind, and one that is not there the loosest: the
    /// gate reads what a new one says.
    fn tier(&self, kind: PluginKind, name: &str) -> Result<Tier, Error> {
        let tiers = kernel::tiers(kind);
        let there = self.versions.installed(&self.main)?;
        if !there.iter().any(|plugin| plugin.name == name) {
            return Ok(tiers[tiers.len() - 1]);
        }
        let file = self.versions.plugin_file(&self.main, name)?;
        Ok(file.map_or(tiers[0], |file| file.tier))
    }

    /// The commit that holds what the search wrote in `cand`. The inner
    /// error is the search's to mend.
    fn commit(&self, cand: &str) -> Result<Result<Commit, String>, String> {
        let state = self.state();
        let draft = state.drafts.get(cand);
        let draft = draft.ok_or_else(|| format!("this step made no candidate `{cand}`"))?;
        let Some((kind, name)) = &draft.param else {
            return Ok(Err("nothing is written in it".into()));
        };
        // A learned plugin says what it was learned from, and that is
        // nothing that the search may not see.
        let Some(file) = draft.files.get("plugin.toml") else {
            return Ok(Err("it writes no plugin.toml".into()));
        };
        let file = match PluginFile::parse(file) {
            Ok(file) => file,
            Err(why) => return Ok(Err(format!("plugin.toml: {why}"))),
        };
        let Some(signal) = &file.signal else {
            return Ok(Err("plugin.toml lacks learned_from and signal".into()));
        };
        for id in &file.learned_from {
            if let Err(why) = self.seen(&id.0) {
                return Ok(Err(format!("plugin.toml: learned_from: {why}")));
            }
        }
        let message = format!("Learn {}.{name}\n\n{signal}", kind.name());
        let id = CandId(cand.into());
        let written = self
            .versions
            .learn(&id, &self.main, (*kind, name), &draft.files, &message);
        match written {
            Ok(commit) => Ok(Ok(commit)),
            Err(versions::Error::Manifest(why)) => Ok(Err(why)),
            Err(e) => Err(text(e)),
        }
    }

    /// The policies of a candidate's `commit`, once it is built and loads. The
    /// inner error is the search's to mend.
    fn policies_of(
        &self,
        commit: &Commit,
    ) -> Result<Result<Vec<LoadedPlugin<Policy>>, String>, String> {
        let plugins = self
            .versions
            .plugins(commit, &self.host, &self.kept, &shipped::built());
        match plugins {
            Ok(plugins) => Ok(Ok(plugins.policies)),
            Err(versions::Error::Build(_, why)) => Ok(Err(why)),
            Err(e @ versions::Error::Plugin(..)) => Ok(Err(text(e))),
            Err(e) => Err(text(e)),
        }
    }

    /// Ends the step: a candidate that was not submitted, or that `main`
    /// moved under, is removed. Those of a step that was stopped stay.
    fn end(&self) -> Result<Vec<Tried>, Error> {
        let mut state = self.state();
        for cand in self.versions.candidates(&self.ledger)? {
            if !state.drafts.contains_key(&cand.id.0) {
                continue;
            }
            use CandState::*;
            if !matches!(cand.state, Accepted | Rejected | Deferred | Asking) {
                self.versions.drop_candidate(&cand.id, &self.ledger)?;
            }
        }
        Ok(std::mem::take(&mut state.tried))
    }
}

/// The model of the agent, asked by what trains it: so many times and no
/// more.
pub(crate) struct Asks {
    gateway: Gateway,
    pub(crate) model: versions::ModelEntry,
    adapter: ModelAdapter,
    most: u32,
    calls: AtomicU32,
}

impl Asks {
    /// The model of the agent at `source`, as often as `[budget] model_calls`
    /// of its recipe says.
    pub(crate) fn open(source: &Path, secrets: Box<dyn Secrets>) -> Result<Asks, Error> {
        let versions = Versions::open(source)?;
        let main = versions.resolve("refs/heads/main")?;
        let recipe = train::Recipe::parse(&versions.recipe_file(&main)?.text)?;
        let model = versions.manifest(&main)?.model;
        let (host, kept) = loader(source, &versions)?;
        let (_, bytes) = versions.plugin(&main, &model.adapter, &kept, &shipped::built())?;
        let adapter = host.model_adapter(&bytes);
        let adapter = adapter.map_err(|e| Error::Plugin(model.adapter.clone(), e))?;
        Ok(Asks {
            gateway: Gateway::new(Box::new(UnconfinedBackend), secrets)?,
            model,
            adapter,
            most: recipe.budget.map_or(0, |budget| budget.model_calls),
            calls: AtomicU32::new(0),
        })
    }

    /// Whether it was not asked yet.
    pub(crate) fn unasked(&self) -> bool {
        self.calls.load(Relaxed) == 0
    }

    /// The model's reply, or why there is none. `None` once the budget is
    /// spent.
    pub(crate) fn complete(&self, request: &Request) -> Option<Result<String, NoReply>> {
        let one_more = |calls| (calls < self.most).then_some(calls + 1);
        let call = self.calls.try_update(Relaxed, Relaxed, one_more).ok()?;
        Some(self.ask(request, u64::from(call) + 1))
    }

    /// Asks the model of `main`, through the gateway. The kernel makes the
    /// grant, for the model's host alone, as it does for the loop.
    fn ask(&self, request: &Request, call: u64) -> Result<String, NoReply> {
        let m = &self.model;
        let request = ModelRequest {
            model: m.name.clone(),
            messages: request.messages.clone(),
            tools: "[]".into(),
            max_tokens: request.max_tokens.min(m.max_tokens),
            effort: m.effort.clone(),
            streaming: false,
        };
        let encoded = self.adapter.encode(&request).map_err(text)??;
        let mut http = gateway::HttpRequest::from(encoded);
        if let Some(url) = &m.url {
            http.url.clone_from(url);
        }
        let claims = Claims {
            reads: vec![gateway::host_key(&http.url).map_err(text)?],
            writes: vec![],
            risk: Risk::ReadOnly,
        };
        let gate = GateSettings {
            base: BASE,
            ask_ms: 0,
        };
        let turn = Mutex::new(Turn::new(ConversationId("train".into()), call, gate, 0));
        let proposal = Proposal {
            call: CallId(format!("{call}.model")),
            tool: agent_loop::MODEL_TOOL.into(),
            args: BlobRef {
                blob: event_log::line_digest(&http.body),
                size: http.body.len() as u64,
            },
            claims: Some(claims),
        };
        let grant = grant(&turn, proposal)?;
        let key = m.key.as_ref().map(|k| SecretHeader {
            secret: k.secret.clone(),
            header: k.header.clone(),
            prefix: k.prefix.clone(),
        });
        let left = Budget {
            tokens: Budget::UNLIMITED,
            cost_micro_usd: Budget::UNLIMITED,
            model_calls: 1,
            wall_ms: Budget::UNLIMITED,
        };
        let read = |_| Err("the reply is a stream, which was not asked for".into());
        let reply = self
            .gateway
            .model(&turn, &grant, &left, http, key.as_ref(), &read);
        let reply = reply.map_err(|e| NoReply {
            why: text(e),
            outage: true,
        })?;
        let failure = kernel::Failure {
            status: Some(reply.status),
            retry_after_ms: None,
        };
        let outage = !(200..300).contains(&reply.status) && kernel::outage(&failure);
        let reply = self.adapter.decode(&reply.into()).map_err(text);
        let reply = reply.and_then(|reply| reply);
        let reply = reply.map_err(|why| NoReply { why, outage })?;
        Ok(reply.content)
    }
}

/// Why the model gave no reply that can be used.
pub(crate) struct NoReply {
    pub(crate) why: String,
    /// Whether that is its provider's fault: the same may work later.
    pub(crate) outage: bool,
}

impl From<String> for NoReply {
    fn from(why: String) -> NoReply {
        NoReply { why, outage: false }
    }
}

/// The grant for `proposal` in `turn`, which the kernel makes as it does for
/// the loop. No policy votes: it is for a call that eft itself makes.
pub(crate) fn grant(turn: &Mutex<Turn>, proposal: Proposal) -> Result<Grant, String> {
    let on = |input| {
        let mut turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        turn.on(input).map_err(|e| format!("{e:?}"))
    };
    let mut actions = on(TurnInput::Propose(vec![proposal]))?;
    let mut seq = 0;
    loop {
        let mut next = Vec::new();
        let mut grant = None;
        for action in actions {
            match action {
                Action::Append { .. } => {
                    seq += 1;
                    next.extend(on(TurnInput::Durable(seq))?);
                }
                Action::CollectVotes(call) => {
                    next.extend(on(TurnInput::Voted(call, vec![]))?);
                }
                Action::Run(granted) => grant = Some(granted),
                Action::AskUser(_) => {}
            }
        }
        match grant {
            Some(grant) => return Ok(grant),
            None if next.is_empty() => return Err("the kernel grants no call".into()),
            None => actions = next,
        }
    }
}

/// Whether `path` is a file inside a crate, by its name alone. Cargo reads
/// a `.cargo` as its settings, and git keeps no `.git`.
fn inside(path: &str) -> bool {
    let plain = |c: Component| match c {
        Component::Normal(name) => ![".cargo", ".git"]
            .iter()
            .any(|own| name.eq_ignore_ascii_case(own)),
        _ => false,
    };
    !path.is_empty()
        && !path.contains(|c: char| c.is_control() || c == '\\')
        && path.split('/').all(|name| !name.is_empty())
        && Path::new(path).components().all(plain)
}

impl Training for Step {
    fn conversations(&self, window: host::Window) -> Result<Vec<String>, String> {
        let seen = self.seen.iter().filter(|(_, w)| *w == window);
        Ok(seen.map(|(id, _)| id.clone()).collect())
    }

    fn trace(&self, conversation: &str) -> Result<Vec<(Event, String)>, String> {
        let (id, _) = self.seen(conversation)?;
        let events = self.log.read(&id, 1, u32::MAX).map_err(text)?;
        let shown = |e: Event| {
            let mut body = e.body.to_json().map_err(text)?;
            let most = match &e.body {
                // A call of the model has the whole conversation in it.
                Body::CallDeclared(call) if call.tool != agent_loop::MODEL_TOOL => ARGS,
                _ => SHOWN,
            };
            let read = |blob: &types::Digest| match self.blobs.get(blob) {
                Ok(Content::Present(bytes)) => Ok(Some(bytes)),
                Ok(_) => Ok(None),
                Err(e) => Err(text(e)),
            };
            let keep_back = |text: &str| self.contents.text(text).is_some();
            train::show(&mut body, most, &read, &keep_back)?;
            Ok((e, self.contents.body(body.to_string()).0))
        };
        events.into_iter().map(shown).collect()
    }

    fn score(&self, conversation: &str, at: &str) -> Result<Outcome, String> {
        let (id, _) = self.seen(conversation)?;
        if at != "main" && at != self.main.0 {
            return Err(format!("`{at}` is not main, which this step started at"));
        }
        self.scored((&id, Seq::MAX), &self.policies)
    }

    fn params(&self) -> Result<Vec<ParamInfo>, String> {
        let slots = self.versions.manifest(&self.main).map_err(text)?.plugins;
        let mut all = vec![(PluginKind::Messages, slots.messages)];
        for (kind, names) in [
            (PluginKind::Projection, slots.context),
            (PluginKind::Policy, slots.policies),
            (PluginKind::Tool, slots.tools),
            (PluginKind::ModelAdapter, slots.models),
        ] {
            all.extend(names.into_iter().map(|name| (kind, name)));
        }
        let info = |(kind, name): (PluginKind, String)| {
            Ok(ParamInfo {
                name: format!("{}.{name}", kind.name()),
                kind: kind.name().into(),
                tier: self.tier(kind, &name).map_err(text)?.name().into(),
                trainable: self.frozen(kind, &name).map_err(text)?.is_none(),
                crate_path: format!("plugins/{name}"),
            })
        };
        all.into_iter().map(info).collect()
    }

    fn source(&self, param: &str) -> Result<String, String> {
        if !self.params()?.iter().any(|p| p.name == param) {
            return Err(format!("main binds no plugin that `{param}` names"));
        }
        let (_, name) = param.split_once('.').unwrap_or_default();
        let files = self.versions.crate_files(&self.main, name);
        let shown = |(path, bytes): (String, Vec<u8>)| {
            format!("=== {path}\n{}\n", String::from_utf8_lossy(&bytes))
        };
        Ok(files.map_err(text)?.into_iter().map(shown).collect())
    }

    fn attempts(&self) -> Result<Vec<Attempt>, String> {
        let mut all: Vec<Attempt> = Vec::new();
        // What each was last, and the main it was checked against.
        let mut last = HashMap::new();
        for entry in self.ledger.entries().map_err(text)? {
            let i = match all.iter().position(|a| a.id == entry.id.0) {
                Some(i) => i,
                None => {
                    all.push(Attempt {
                        id: entry.id.0.clone(),
                        param: String::new(),
                        state: String::new(),
                        reason: None,
                        accepted: None,
                    });
                    all.len() - 1
                }
            };
            let (a, change) = (&mut all[i], entry.change);
            // The bit is of the gate: a rejection from there has it, and
            // so has what came after an accept.
            a.accepted = match change.state {
                CandState::Accepted | CandState::Asking => Some(true),
                CandState::Rejected if a.state == CandState::Gating.name() => Some(false),
                CandState::Rejected if a.state == CandState::Asking.name() => Some(true),
                _ => None,
            };
            a.state = change.state.name().into();
            a.reason = change.reason;
            if let (Some(main), Some(commit)) = (change.main, change.commit)
                && main != commit
            {
                last.insert(i, (main, commit));
            }
        }
        // Once for each: it asks git.
        for (i, (main, commit)) in last {
            if let Some((kind, name)) = self.versions.changes(&main, &commit) {
                all[i].param = format!("{}.{name}", kind.name());
            }
        }
        Ok(all)
    }

    fn new_candidate(&self, base: &str) -> Result<String, String> {
        if base != "main" && base != self.main.0 {
            return Err(format!("`{base}` is not main, where a candidate starts"));
        }
        if self.versions.resolve("refs/heads/main").map_err(text)? != self.main {
            return Err("main moved since this step began".into());
        }
        let made = self.versions.new_candidate(None, &self.ledger);
        let id = made.map_err(text)?.id.0;
        self.state().drafts.insert(id.clone(), Draft::default());
        Ok(id)
    }

    fn write(
        &self,
        cand: &str,
        param: &str,
        path: &str,
        data: String,
    ) -> Result<Result<(), String>, String> {
        let named = Param::parse(param).and_then(|p| Some((p.kind, p.name?)));
        let Some((kind, name)) = named else {
            return Ok(Err(format!(
                "`{param}` names no plugin, as `policy.mine` does"
            )));
        };
        if !inside(path) {
            return Ok(Err(format!("`{path}` is no file inside the crate")));
        }
        if let Some(why) = self.frozen(kind, &name).map_err(text)? {
            return Ok(Err(format!("`{param}` is frozen: {why}")));
        }
        let mut state = self.state();
        let draft = state.drafts.get_mut(cand);
        let draft = draft.ok_or_else(|| format!("this step made no candidate `{cand}`"))?;
        match &draft.param {
            Some(own) if *own != (kind, name.clone()) => {
                let own = format!("{}.{}", own.0.name(), own.1);
                return Ok(Err(format!("this candidate changes `{own}` alone")));
            }
            _ => {}
        }
        let others = draft.files.iter().filter(|(p, _)| *p != path);
        let size: usize = others.map(|(_, text)| text.len()).sum();
        if size + data.len() > WRITES {
            return Ok(Err(format!("a candidate holds {WRITES} bytes at most")));
        }
        draft.param = Some((kind, name));
        draft.files.insert(path.into(), data);
        Ok(Ok(()))
    }

    fn build(&self, cand: &str) -> Result<Result<BuildReport, String>, String> {
        let commit = match self.commit(cand)? {
            Ok(commit) => commit,
            Err(why) => return Ok(Err(why)),
        };
        // It loads as what its slot needs, too.
        if let Err(why) = self.policies_of(&commit)? {
            return Ok(Err(why));
        }
        let shipped = shipped::built();
        let name = match &self.state().drafts[cand].param {
            Some((_, name)) => name.clone(),
            None => return Ok(Err("nothing is written in it".into())),
        };
        let built = self.versions.plugin(&commit, &name, &self.kept, &shipped);
        Ok(Ok(BuildReport {
            artifact_hash: built.map_err(text)?.0.0,
            // cargo does not hand on what it says of a crate that builds.
            warnings: vec![],
        }))
    }

    fn eval_dev(&self, cand: &str, on: &[String]) -> Result<Vec<Outcome>, String> {
        let commit = self.commit(cand)??;
        let policies = self.policies_of(&commit)??;
        let score = |id: &String| {
            let (c, window) = self.seen(id)?;
            if window != host::Window::Dev {
                return Err(format!("`{id}` is not of the dev window"));
            }
            self.scored((&c, Seq::MAX), &policies)
        };
        on.iter().map(score).collect()
    }

    fn submit(&self, cand: &str, param: &str) -> Result<Result<bool, Rejection>, String> {
        if let Err(why) = self.commit(cand)? {
            return Ok(Err(Rejection::Mechanical(why)));
        }
        let (own, signal) = {
            let draft = &self.state().drafts[cand];
            let own = draft.param.as_ref();
            let own = own.map(|(kind, name)| format!("{}.{name}", kind.name()));
            let file = PluginFile::parse(&draft.files["plugin.toml"]).ok();
            let signal = file.and_then(|file| file.signal);
            (own.unwrap_or_default(), signal.unwrap_or_default())
        };
        if own != param {
            let why = format!("it changes `{own}`, and not `{param}`");
            return Ok(Err(Rejection::Mechanical(why)));
        }
        let id = CandId(cand.into());
        let submitted = submit(&self.source, &id);
        // What became of it is read now: the search may write in it again.
        // The branch of one that landed is gone.
        let all = self.versions.candidates(&self.ledger).map_err(text)?;
        let now = all.into_iter().find(|c| c.id == id);
        let (now, reason) = now.map_or((CandState::Accepted, None), |c| (c.state, c.rejected));
        let mut state = self.state();
        state.tried.retain(|t| t.id != id);
        state.tried.push(Tried {
            id,
            param: own,
            state: now,
            reason,
            tag: submitted.as_ref().ok().cloned(),
            signal,
        });
        match submitted {
            Ok(_) => Ok(Ok(true)),
            Err(Error::Rejected(_, why)) => Ok(match why {
                Rejected::Gate => Ok(false),
                // The gate accepted it, and you did not answer yet.
                Rejected::Review => Ok(true),
                Rejected::Deferred => Err(Rejection::Deferred),
                Rejected::Build(_, why) => Err(Rejection::BuildFailed(why)),
                why @ Rejected::Validator(..) => Err(Rejection::Validator(text(why))),
                why => Err(Rejection::Mechanical(text(why))),
            }),
            Err(e) => Err(text(e)),
        }
    }

    fn complete(&self, request: &Request) -> Result<Result<String, String>, String> {
        let Some(reply) = self.asks.complete(request) else {
            return Ok(Err("the budget of model calls is spent".into()));
        };
        let reply = reply.map_err(|none| none.why);
        self.state().unanswered = reply.as_ref().err().cloned();
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::inside;

    #[test]
    fn a_search_writes_inside_one_crate() {
        for path in ["Cargo.toml", "src/lib.rs", "src/a/b.rs", ".gitignore"] {
            assert!(inside(path), "{path}");
        }
        for path in [
            "",
            "/etc/passwd",
            "../other/src/lib.rs",
            "src/../../other/lib.rs",
            "./src/lib.rs",
            "src//lib.rs",
            "src/",
            ".cargo/config.toml",
            ".Cargo/config.toml",
            ".git/x",
            "src\\lib.rs",
            "src/a\nb.rs",
        ] {
            assert!(!inside(path), "{path:?}");
        }
    }
}
