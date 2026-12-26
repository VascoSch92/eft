//! Wasmtime component host: plugins per WIT world, fuel and epoch, memory limits.
//!
//! [`Host`] loads a plugin as a component of one kind and checks it against
//! that kind's world in `wit/agent.wit`: it may import only the world's
//! interfaces and export only the world's functions. So a WASI import, or a
//! Projection that imports the gateway, fails to load (I2, I3, I5).
//!
//! Every call gets a fresh instance, so a plugin remembers nothing outside
//! the log. Every call runs with fuel, a time limit and a memory limit. A
//! trap, a timeout or running out of fuel is a [`Crash`]: a failed vote for
//! a Policy, which counts as deny, and a failed call for the other kinds
//! (A2, W1). An error a tool or model adapter returns is its answer, not a
//! crash.

mod bindings;
mod examples;
mod imports;
mod making;
mod sampling;
mod training;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use bindings::messages::{Messages as MessagesWorld, MessagesPre};
use bindings::model_adapter::{ModelAdapter as AdapterWorld, ModelAdapterPre};
use bindings::policy::{Policy as PolicyWorld, PolicyPre};
use bindings::projection::{Projection as ProjectionWorld, ProjectionPre};
use bindings::resolver::{Resolver as ResolverWorld, ResolverPre};
use bindings::task_verifier::{TaskVerifier as TaskVerifierWorld, TaskVerifierPre};
use bindings::tool::harness::api::types as wit;
use bindings::tool::{Tool as ToolWorld, ToolPre};
use bindings::validator::ValidatorPre;
use bindings::validator::exports::harness::api::check::{CheckRequest, Verdict};
use event_log::{BlobStore, LogStore};
use gateway::{Gateway, Live};
use imports::{Ctx, from_wit, to_wit};
use types::{CallId, CallVote, Claims, ConversationId, Retention, Seq, Vote};
use wasmtime::component::types::ComponentItem;
use wasmtime::component::{Component, HasSelf, InstancePre, Linker, ResourceTable};
use wasmtime::{CallHook, Config, Engine, ResourceLimiter, Store, Trap, UpdateDeadline};

pub use bindings::Grant;
pub use bindings::resolver::harness::api::task_types::{Artifact, Grade};
pub use bindings::resolver::{ProviderOffer, RuntimeOffer};
pub use bindings::task_verifier::{CommandReport, GradingCommand};
pub use bindings::tool::harness::api::plugin_types::ToolSpec;
pub use bindings::tool::harness::api::wire_types::{
    HttpRequest, HttpResponse, ModelPiece, ModelRequest, ModelResponse,
};
pub use examples::{Evaluation, Examples, RequestError, RunEnd, RunReport, Version};
pub use making::{ArtifactDraft, FileEntry, Generator, Making, NewFile, Reading, Transformer};
pub use sampling::{Example, Index, RunCase, Sampler};
pub use training::{
    Attempt, Attributor, BuildReport, Critique, Outcome, ParamInfo, Rejection, Request, Search,
    SearchOutcome, Training, Window,
};

/// The most files of the workspace that one projection may ask for.
pub const CONTEXT_FILES: usize = 16;

/// How often the host checks the time limit.
const TICK_MS: u64 = 10;

const TYPES: &str = "harness:api/types@0.1.0";
const LOG_READ: &str = "harness:api/log-read@0.1.0";
const WIRE_TYPES: &str = "harness:api/wire-types@0.1.0";
const PLUGIN_TYPES: &str = "harness:api/plugin-types@0.1.0";
const GATEWAY: &str = "harness:api/gateway@0.1.0";
const SIDE_MODEL: &str = "harness:api/side-model@0.1.0";
const SUB_AGENT: &str = "harness:api/sub-agent@0.1.0";
const SETTINGS: &str = "harness:api/settings@0.1.0";
const CHECK: &str = "harness:api/check@0.1.0";
const TRAIN_DATA: &str = "harness:api/train-data@0.1.0";
const TRAIN_TYPES: &str = "harness:api/train-types@0.1.0";
const LEDGER: &str = "harness:api/ledger@0.1.0";
const CANDIDATES: &str = "harness:api/candidates@0.1.0";
const TASK_TYPES: &str = "harness:api/task-types@0.1.0";
const ARTIFACT_READ: &str = "harness:api/artifact-read@0.1.0";
const ARTIFACT_INDEX: &str = "harness:api/artifact-index@0.1.0";
const EXAMPLES: &str = "harness:api/examples@0.1.0";
const GENERATOR_SETTINGS: &str = "harness:api/generator-settings@0.1.0";
const PROPOSER_MODEL: &str = "harness:api/proposer-model@0.1.0";

/// What one plugin call may use. A plugin gets its host's limits unless it
/// is given its own with `with_limits` (W1).
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// About one unit per Wasm instruction.
    pub fuel: u64,
    /// Wall time in the plugin's own code, checked every 10 ms. Time in host
    /// calls, such as the gateway's effects, doesn't count.
    pub time_ms: u64,
    /// Every linear memory and table of the call's instance together. A
    /// table element counts as the size of a pointer.
    pub memory_bytes: usize,
}

/// Why a plugin failed to load.
#[derive(Debug)]
pub enum LoadError {
    /// Not a component this host can compile.
    Invalid(String),
    /// An import the world of its kind doesn't have.
    Import(String),
    /// An export the world of its kind doesn't have.
    Export(String),
    /// An import or export with the wrong type, or a missing export.
    Mismatch(String),
    /// A tool crashed in `spec`, or a projection in `files`.
    Crash(Crash),
    /// A projection asks for this many files, more than [`CONTEXT_FILES`].
    Files(usize),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Invalid(e) => write!(f, "not a valid component: {e}"),
            LoadError::Import(name) => write!(f, "import `{name}` is not in the world"),
            LoadError::Export(name) => write!(f, "export `{name}` is not in the world"),
            LoadError::Mismatch(e) => write!(f, "does not match the world: {e}"),
            LoadError::Crash(c) => write!(f, "crashed while loading: {c}"),
            LoadError::Files(n) => {
                write!(f, "asks for {n} files, more than {CONTEXT_FILES}")
            }
        }
    }
}

impl std::error::Error for LoadError {}

/// A plugin call that trapped, ran out of fuel, time or memory, or that the
/// host could not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crash {
    pub kind: CrashKind,
    /// The whole error chain, or its root cause if the host failed.
    pub msg: String,
}

/// Why a plugin call crashed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrashKind {
    OutOfFuel,
    /// Over its time limit.
    Timeout,
    /// Over its memory limit.
    Memory,
    /// Any other trap, such as `unreachable`.
    Trap,
    /// The host failed, such as reading the log for an import.
    Host,
}

impl fmt::Display for Crash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.msg)
    }
}

impl fmt::Display for CrashKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CrashKind::OutOfFuel => "out of fuel",
            CrashKind::Timeout => "out of time",
            CrashKind::Memory => "over the memory limit",
            CrashKind::Trap => "trapped",
            CrashKind::Host => "host error",
        })
    }
}

impl std::error::Error for Crash {}

fn crash(e: wasmtime::Error) -> Crash {
    let kind = match e.downcast_ref::<Trap>() {
        Some(Trap::OutOfFuel) => CrashKind::OutOfFuel,
        Some(Trap::Interrupt) => CrashKind::Timeout,
        Some(_) => CrashKind::Trap,
        None if e.downcast_ref::<OverLimit>().is_some() => CrashKind::Memory,
        None => CrashKind::Host,
    };
    let msg = match kind {
        // What is above it is where the plugin was, which is not why.
        CrashKind::Host => e.root_cause().to_string(),
        _ => format!("{e:#}"),
    };
    Crash { kind, msg }
}

fn mismatch(e: wasmtime::Error) -> LoadError {
    LoadError::Mismatch(format!("{e:#}"))
}

/// Loads plugins and runs their calls.
pub struct Host {
    shared: Arc<Shared>,
}

struct Shared {
    engine: Engine,
    log: Arc<dyn LogStore + Send + Sync>,
    blobs: Arc<dyn BlobStore + Send + Sync>,
    limits: Limits,
    /// Stops the thread that moves the engine's epoch.
    stop: Arc<AtomicBool>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Counts every memory and table of a call against one budget, so more
/// memories or a large table don't get around it.
struct Memory {
    used: usize,
    limit: usize,
}

/// The error a call gets when it grows past its memory limit.
#[derive(Debug)]
struct OverLimit(String);

impl fmt::Display for OverLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OverLimit {}

impl Memory {
    fn grow(
        &mut self,
        what: &str,
        current: usize,
        desired: usize,
        unit: usize,
    ) -> wasmtime::Result<bool> {
        let total = desired
            .saturating_sub(current)
            .saturating_mul(unit)
            .saturating_add(self.used);
        if total > self.limit {
            return Err(wasmtime::Error::new(OverLimit(format!(
                "growing {what} to {total} bytes in all, over the limit of {} bytes",
                self.limit
            ))));
        }
        self.used = total;
        Ok(true)
    }
}

impl ResourceLimiter for Memory {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.grow("memory", current, desired, 1)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        _: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.grow("tables", current, desired, size_of::<usize>())
    }
}

/// The wall time a call has spent in its own code: since it started, less
/// the time in host calls.
struct Clock {
    limit: Duration,
    start: Instant,
    in_host: Duration,
    entered: Option<Instant>,
    /// The host call has the plugin's allocator make room for what it
    /// returns: until that is done, the plugin's own code runs.
    allocates: bool,
}

impl Clock {
    fn left(&self) -> Option<Duration> {
        let used = self.start.elapsed().saturating_sub(self.in_host);
        self.limit.checked_sub(used).filter(|d| !d.is_zero())
    }
}

/// Epoch ticks that last at least `d`.
fn ticks(d: Duration) -> u64 {
    u64::try_from(d.as_millis())
        .unwrap_or(u64::MAX)
        .div_ceil(TICK_MS)
        + 1
}

impl Host {
    /// A host whose plugins read `log` and the payloads in `blobs`, and
    /// run within `limits`.
    pub fn new(
        log: Arc<dyn LogStore + Send + Sync>,
        blobs: Arc<dyn BlobStore + Send + Sync>,
        limits: Limits,
    ) -> wasmtime::Result<Host> {
        let mut config = Config::new();
        config.consume_fuel(true).epoch_interruption(true);
        let engine = Engine::new(&config)?;
        let stop = Arc::new(AtomicBool::new(false));
        let (ticker, stopped) = (engine.clone(), stop.clone());
        thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(TICK_MS));
                ticker.increment_epoch();
            }
        });
        Ok(Host {
            shared: Arc::new(Shared {
                engine,
                log,
                blobs,
                limits,
                stop,
            }),
        })
    }

    /// Loads a projection and calls its `files` once.
    pub fn projection(&self, wasm: &[u8]) -> Result<Projection, LoadError> {
        let Plugin {
            shared,
            limits,
            pre,
        } = self.load(
            wasm,
            &[TYPES, LOG_READ],
            &["files", "view"],
            |l| ProjectionWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            ProjectionPre::new,
        )?;
        let files = shared
            .run(&limits, None, |store| {
                pre.instantiate(&mut *store)?.call_files(store)
            })
            .map_err(LoadError::Crash)?;
        if files.len() > CONTEXT_FILES {
            return Err(LoadError::Files(files.len()));
        }
        Ok(Plugin {
            shared,
            limits,
            pre: (pre, files),
        })
    }

    pub fn messages(&self, wasm: &[u8]) -> Result<Messages, LoadError> {
        self.load(
            wasm,
            &[TYPES, LOG_READ],
            &["build"],
            |l| MessagesWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            MessagesPre::new,
        )
    }

    pub fn policy(&self, wasm: &[u8]) -> Result<Policy, LoadError> {
        self.load(
            wasm,
            &[TYPES, LOG_READ],
            &["vote-on"],
            |l| PolicyWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            PolicyPre::new,
        )
    }

    /// Loads a tool that has no settings, and calls its `spec` once.
    pub fn tool(&self, wasm: &[u8]) -> Result<Tool, LoadError> {
        self.tool_with(wasm, ToolSettings::default())
    }

    /// The same for a tool that may read `settings`.
    pub fn tool_with(&self, wasm: &[u8], settings: ToolSettings) -> Result<Tool, LoadError> {
        let Plugin {
            shared,
            limits,
            pre,
        } = self.load(
            wasm,
            &[
                TYPES,
                LOG_READ,
                WIRE_TYPES,
                PLUGIN_TYPES,
                GATEWAY,
                SIDE_MODEL,
                SUB_AGENT,
                SETTINGS,
            ],
            &["spec", "declare", "invoke"],
            |l| ToolWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            ToolPre::new,
        )?;
        let spec = shared
            .run(&limits, None, |store| {
                store.data_mut().settings = settings.clone();
                pre.instantiate(&mut *store)?.call_spec(store)
            })
            .map_err(LoadError::Crash)?;
        Ok(Plugin {
            shared,
            limits,
            pre: (pre, spec, settings),
        })
    }

    pub fn model_adapter(&self, wasm: &[u8]) -> Result<ModelAdapter, LoadError> {
        self.load(
            wasm,
            &[WIRE_TYPES],
            &["encode", "decode", "piece"],
            |l| AdapterWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            ModelAdapterPre::new,
        )
    }

    /// Loads a validator. Its world imports nothing.
    pub fn validator(&self, wasm: &[u8]) -> Result<Validator, LoadError> {
        self.load(wasm, &[], &[CHECK], |_| Ok(()), ValidatorPre::new)
    }

    /// Loads a resolver. Its world imports nothing but types.
    pub fn resolver(&self, wasm: &[u8]) -> Result<Resolver, LoadError> {
        self.load(
            wasm,
            &[TYPES, TASK_TYPES],
            &["resolve"],
            |l| ResolverWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            ResolverPre::new,
        )
    }

    /// Loads a task verifier. Its world imports nothing but types.
    pub fn task_verifier(&self, wasm: &[u8]) -> Result<TaskVerifier, LoadError> {
        self.load(
            wasm,
            &[TYPES, TASK_TYPES],
            &["plan", "grade"],
            |l| TaskVerifierWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            TaskVerifierPre::new,
        )
    }

    /// Checks `wasm` against a world, whose interfaces `add` puts in the
    /// linker, and makes the world's `P` from it with `pre`.
    fn load<P>(
        &self,
        wasm: &[u8],
        imports: &[&str],
        exports: &[&str],
        add: impl FnOnce(&mut Linker<Ctx>) -> wasmtime::Result<()>,
        pre: impl FnOnce(InstancePre<Ctx>) -> wasmtime::Result<P>,
    ) -> Result<Plugin<P>, LoadError> {
        let c = self.check(wasm, imports, exports)?;
        // Checks the types of `c`'s imports against the world's.
        let mut linker = Linker::new(&self.shared.engine);
        add(&mut linker).map_err(mismatch)?;
        let pre = pre(linker.instantiate_pre(&c).map_err(mismatch)?).map_err(mismatch)?;
        Ok(Plugin {
            shared: self.shared.clone(),
            limits: self.shared.limits,
            pre,
        })
    }

    /// Compiles `wasm` and checks every imported interface and exported
    /// function by name against the world of its kind. Types carry no
    /// capability, so they are left to the linker's type check.
    fn check(
        &self,
        wasm: &[u8],
        imports: &[&str],
        exports: &[&str],
    ) -> Result<Component, LoadError> {
        let engine = &self.shared.engine;
        let c = Component::new(engine, wasm).map_err(|e| LoadError::Invalid(format!("{e:#}")))?;
        let ty = c.component_type();
        let is_type = |item: &ComponentItem| {
            matches!(item, ComponentItem::Type(_) | ComponentItem::Resource(_))
        };
        for (name, item) in ty.imports(engine) {
            if !is_type(&item.ty) && !imports.contains(&name) {
                return Err(LoadError::Import(name.into()));
            }
        }
        for (name, item) in ty.exports(engine) {
            if !is_type(&item.ty) && !exports.contains(&name) {
                return Err(LoadError::Export(name.into()));
            }
        }
        Ok(c)
    }
}

impl Shared {
    /// Runs `f` in a fresh store within `limits`.
    fn run<R>(
        &self,
        limits: &Limits,
        reads: Option<(ConversationId, Seq)>,
        f: impl FnOnce(&mut Store<Ctx>) -> wasmtime::Result<R>,
    ) -> Result<R, Crash> {
        let limit = Duration::from_millis(limits.time_ms);
        let ctx = Ctx {
            log: self.log.clone(),
            blobs: self.blobs.clone(),
            reads,
            effects: None,
            side_model: None,
            settings: ToolSettings::default(),
            training: None,
            making: None,
            index: None,
            examples: None,
            memory: Memory {
                used: 0,
                limit: limits.memory_bytes,
            },
            clock: Clock {
                limit,
                start: Instant::now(),
                in_host: Duration::ZERO,
                entered: None,
                allocates: false,
            },
            table: ResourceTable::new(),
        };
        let mut store = Store::new(&self.engine, ctx);
        store.limiter(|c| &mut c.memory);
        store.set_fuel(limits.fuel).map_err(crash)?;
        store.call_hook(|mut s, hook| {
            let clock = &mut s.data_mut().clock;
            match hook {
                CallHook::CallingHost => clock.entered = Some(Instant::now()),
                CallHook::ReturningFromHost | CallHook::CallingWasm => {
                    if let Some(t) = clock.entered.take() {
                        clock.in_host += t.elapsed();
                        clock.allocates = matches!(hook, CallHook::CallingWasm);
                    }
                }
                CallHook::ReturningFromWasm => {
                    if std::mem::take(&mut clock.allocates) {
                        clock.entered = Some(Instant::now());
                    }
                }
            }
            Ok(())
        });
        store.epoch_deadline_callback(|s| {
            Ok(match s.data().clock.left() {
                Some(left) => UpdateDeadline::Continue(ticks(left)),
                None => UpdateDeadline::Interrupt,
            })
        });
        store.set_epoch_deadline(ticks(limit));
        f(&mut store).map_err(crash)
    }

    /// What a call in `c` may read: the log up to its head now.
    fn reads_now(&self, c: &ConversationId) -> Result<(ConversationId, Seq), Crash> {
        let head = self.log.head(c).map_err(|e| Crash {
            kind: CrashKind::Host,
            msg: e.to_string(),
        })?;
        Ok((c.clone(), head))
    }
}

/// A plugin of one kind, loaded by [`Host`]. Every call gets a fresh
/// instance of it, so a clone is the same plugin, without compiling it again.
#[derive(Clone)]
pub struct Plugin<P> {
    shared: Arc<Shared>,
    limits: Limits,
    pre: P,
}

impl<P> Plugin<P> {
    /// The same plugin, run within `limits` instead of its host's.
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }
}

/// A Projection: a pure function of the log (I2). It keeps the files it
/// asked for when it was loaded.
pub type Projection = Plugin<(ProjectionPre<Ctx>, Vec<String>)>;

impl Projection {
    /// The files of the workspace that its view needs from the log.
    pub fn files(&self) -> &[String] {
        &self.pre.1
    }

    /// The view of conversation `c` at seq `at`. The plugin reads no event
    /// after `at`.
    pub fn view(&self, c: &ConversationId, at: Seq, budget_tokens: u32) -> Result<String, Crash> {
        self.shared
            .run(&self.limits, Some((c.clone(), at)), |store| {
                self.pre
                    .0
                    .instantiate(&mut *store)?
                    .call_view(store, at, budget_tokens)
            })
    }
}

/// A messages builder: a pure function of the log (I2).
pub type Messages = Plugin<MessagesPre<Ctx>>;

impl Messages {
    /// The messages of the next request in conversation `c` at seq `at`,
    /// with `system`, the projections' text. The plugin reads no event
    /// after `at`. `Ok(Err(..))` is an error the plugin returned; `Err` is
    /// a crash.
    pub fn build(
        &self,
        c: &ConversationId,
        at: Seq,
        budget_tokens: u32,
        system: &str,
    ) -> Result<Result<String, String>, Crash> {
        self.shared
            .run(&self.limits, Some((c.clone(), at)), |store| {
                self.pre
                    .instantiate(&mut *store)?
                    .call_build(store, at, budget_tokens, system)
            })
    }
}

/// A validator: a check of yours on a candidate (C2).
pub type Validator = Plugin<ValidatorPre<Ctx>>;

impl Validator {
    /// What it says of the candidate that `payload` describes, as JSON.
    /// `Ok(Err(..))` is why it refuses it; `Err` is a crash or a timeout,
    /// which counts as a failed check (C2).
    pub fn check(&self, payload: &str) -> Result<Result<(), String>, Crash> {
        let request = CheckRequest {
            subject: "candidate".into(),
            payload: payload.into(),
        };
        let verdict = self.shared.run(&self.limits, None, |store| {
            let validator = self.pre.instantiate(&mut *store)?;
            validator.harness_api_check().call_check(store, &request)
        })?;
        Ok(match verdict {
            Verdict::Pass => Ok(()),
            Verdict::Fail(why) => Err(why),
        })
    }
}

impl bindings::resolver::harness::api::task_types::Host for Ctx {}

/// A resolver: picks the runtime for an environment. It opens nothing, and
/// whoever asks checks its pick (docs/17).
pub type Resolver = Plugin<ResolverPre<Ctx>>;

impl Resolver {
    /// The runtime of `offer` that it picks for `environment`.
    /// `Ok(Err(..))` says which requirement can't be met; `Err` is a crash.
    pub fn resolve(
        &self,
        environment: &Artifact,
        offer: &ProviderOffer,
    ) -> Result<Result<String, String>, Crash> {
        let draft = self.shared.run(&self.limits, None, |store| {
            self.pre
                .instantiate(&mut *store)?
                .call_resolve(store, environment, offer)
        })?;
        Ok(draft.map(|draft| draft.runtime))
    }
}

/// A task verifier: grades what a fresh run left, for one task (docs/17). It
/// runs nothing itself. It is not the `verifier` of a step of the agent, nor
/// a validator of a candidate, and neither loads as one.
pub type TaskVerifier = Plugin<TaskVerifierPre<Ctx>>;

impl TaskVerifier {
    /// The commands to run for `check`, in order. `Ok(Err(..))` says why it
    /// has none; `Err` is a crash.
    pub fn plan(&self, check: &Artifact) -> Result<Result<Vec<GradingCommand>, String>, Crash> {
        self.shared.run(&self.limits, None, |store| {
            self.pre.instantiate(&mut *store)?.call_plan(store, check)
        })
    }

    /// Its grade, from one report for each command. `Ok(Err(..))` is no
    /// grade, and no failed task; `Err` is a crash.
    pub fn grade(
        &self,
        check: &Artifact,
        reports: &[CommandReport],
    ) -> Result<Result<Grade, String>, Crash> {
        self.shared.run(&self.limits, None, |store| {
            self.pre
                .instantiate(&mut *store)?
                .call_grade(store, check, reports)
        })
    }
}

/// A Policy: votes on one proposal (I4).
pub type Policy = Plugin<PolicyPre<Ctx>>;

impl Policy {
    /// The policy's vote on a call in conversation `c`. The plugin reads
    /// no event after `at`, so the vote can be taken again later on the log
    /// as it was. A crash is a failed vote, which counts as deny (A2).
    pub fn vote(
        &self,
        c: &ConversationId,
        at: Seq,
        call: &CallId,
        tool: &str,
        args: &str,
        claims: &Claims,
    ) -> CallVote {
        let p = wit::Proposal {
            call: call.0.clone(),
            tool: tool.into(),
            args: args.into(),
            claims: to_wit(claims),
        };
        let vote = self
            .shared
            .run(&self.limits, Some((c.clone(), at)), |store| {
                self.pre.instantiate(&mut *store)?.call_vote_on(store, &p)
            });
        match vote {
            Ok(wit::Vote::Cast((d, reason))) => CallVote {
                vote: match d {
                    wit::Decision::Deny => Vote::Deny,
                    wit::Decision::Ask => Vote::Ask,
                    wit::Decision::Allow => Vote::Allow,
                },
                reason: Some(reason),
            },
            Ok(wit::Vote::Abstain) => CallVote {
                vote: Vote::Abstain,
                reason: None,
            },
            Err(c) => CallVote {
                vote: Vote::Failed,
                reason: Some(c.to_string()),
            },
        }
    }
}

/// What a tool returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: String,
    pub retention: Retention,
}

/// A Tool: declares, then acts through the gateway with a grant (A5). It
/// keeps the spec it returned when it was loaded.
pub type Tool = Plugin<(ToolPre<Ctx>, ToolSpec, ToolSettings)>;

/// What tools may read of `eft.toml`: tables as JSON, by name.
pub type ToolSettings = Arc<BTreeMap<String, String>>;

/// What answers a tool's questions to the model, the `side-model` import, and
/// runs its sub-agents, the `sub-agent` import. `g` is the grant of the call
/// that asks.
pub trait SideModel: Send + Sync {
    fn ask(&self, g: &Grant, instructions: &str, text: &str) -> Result<String, String>;

    /// The last reply of a sub-agent that did `task` with these tools.
    fn run_agent(&self, _g: &Grant, _task: &str, _tools: &[String]) -> Result<String, String> {
        Err("no sub-agent can run here".into())
    }
}

impl Tool {
    pub fn spec(&self) -> &ToolSpec {
        &self.pre.1
    }

    /// What a call with `args` in conversation `c` would read and write.
    pub fn declare(&self, c: &ConversationId, args: &str) -> Result<Claims, Crash> {
        let claims = self
            .shared
            .run(&self.limits, Some(self.shared.reads_now(c)?), |store| {
                store.data_mut().settings = self.pre.2.clone();
                self.pre
                    .0
                    .instantiate(&mut *store)?
                    .call_declare(store, args)
            })?;
        Ok(from_wit(claims))
    }

    /// Runs the call with the grant the kernel minted for it. Its effects
    /// go through `gateway`, which asks `live` whether the grant may still
    /// act before each one, and its questions to the model through `model`.
    /// The tool only borrows the grant, and the grant is dropped when the
    /// call returns. `Ok(Err(..))` is an error the tool
    /// returned; `Err` is a crash.
    pub fn invoke(
        &self,
        c: &ConversationId,
        args: &str,
        gateway: &Arc<Gateway>,
        live: Arc<dyn Live>,
        model: Arc<dyn SideModel>,
        grant: Grant,
    ) -> Result<Result<ToolOutput, String>, Crash> {
        let reads = self.shared.reads_now(c)?;
        let out = self.shared.run(&self.limits, Some(reads), |store| {
            store.data_mut().effects = Some((gateway.clone(), live));
            store.data_mut().side_model = Some(model);
            store.data_mut().settings = self.pre.2.clone();
            let g = store.data_mut().table.push(grant)?;
            self.pre
                .0
                .instantiate(&mut *store)?
                .call_invoke(store, args, g)
        })?;
        Ok(out.map(|out| ToolOutput {
            content: out.content,
            retention: match out.retention {
                wit::Retention::Pinned => Retention::Pinned,
                wit::Retention::Refetchable => Retention::Refetchable,
                wit::Retention::Summarizable => Retention::Summarizable,
                wit::Retention::Ephemeral => Retention::Ephemeral,
            },
        }))
    }
}

/// A model adapter: translates between the normalized request and one
/// provider's HTTP format. It imports nothing.
pub type ModelAdapter = Plugin<ModelAdapterPre<Ctx>>;

impl ModelAdapter {
    /// The HTTP request for `req`. `Ok(Err(..))` is an error the adapter
    /// returned; `Err` is a crash.
    pub fn encode(&self, req: &ModelRequest) -> Result<Result<HttpRequest, String>, Crash> {
        self.shared.run(&self.limits, None, |store| {
            self.pre.instantiate(&mut *store)?.call_encode(store, req)
        })
    }

    /// The model's answer in `resp`, such as a refusal of a 429, which the
    /// loop can retry. `Ok(Err(..))` is an error the adapter returned; `Err`
    /// is a crash.
    pub fn decode(&self, resp: &HttpResponse) -> Result<Result<ModelResponse, String>, Crash> {
        self.shared.run(&self.limits, None, |store| {
            self.pre.instantiate(&mut *store)?.call_decode(store, resp)
        })
    }

    /// What the adapter shows and keeps of `events`, some events of a
    /// reply that comes as an event stream. `Ok(Err(..))` is an error the
    /// adapter returned; `Err` is a crash.
    pub fn piece(&self, events: &[String]) -> Result<Result<ModelPiece, String>, Crash> {
        self.shared.run(&self.limits, None, |store| {
            self.pre.instantiate(&mut *store)?.call_piece(store, events)
        })
    }
}
