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

pub mod bindings;

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use bindings::model_adapter::{ModelAdapter as AdapterWorld, ModelAdapterPre};
use bindings::policy::{Policy as PolicyWorld, PolicyPre};
use bindings::projection::{Projection as ProjectionWorld, ProjectionPre};
use bindings::tool::harness::api::gateway as wit_gateway;
use bindings::tool::harness::api::{log_read, plugin_types, types as wit, wire_types};
use bindings::tool::{Tool as ToolWorld, ToolPre};
use gateway::{Gateway, GatewayError, Live};
use log::{BlobStore, Content, LogStore};
use types::{CallId, CallVote, Claims, ConversationId, Digest, Retention, Risk, Seq, Vote};
use wasmtime::component::types::ComponentItem;
use wasmtime::component::{Component, HasSelf, InstancePre, Linker, Resource, ResourceTable};
use wasmtime::{CallHook, Config, Engine, ResourceLimiter, Store, Trap, UpdateDeadline};

pub use bindings::Grant;
pub use bindings::tool::harness::api::plugin_types::ToolSpec;
pub use bindings::tool::harness::api::wire_types::{
    HttpRequest, HttpResponse, ModelRequest, ModelResponse,
};

/// How often the host checks the time limit.
const TICK_MS: u64 = 10;

const TYPES: &str = "harness:api/types@0.1.0";
const LOG_READ: &str = "harness:api/log-read@0.1.0";
const WIRE_TYPES: &str = "harness:api/wire-types@0.1.0";
const PLUGIN_TYPES: &str = "harness:api/plugin-types@0.1.0";
const GATEWAY: &str = "harness:api/gateway@0.1.0";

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
    /// A tool crashed in `spec`.
    Crash(Crash),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoadError::Invalid(e) => write!(f, "not a valid component: {e}"),
            LoadError::Import(name) => write!(f, "import `{name}` is not in the world"),
            LoadError::Export(name) => write!(f, "export `{name}` is not in the world"),
            LoadError::Mismatch(e) => write!(f, "does not match the world: {e}"),
            LoadError::Crash(c) => write!(f, "crashed while loading: {c}"),
        }
    }
}

impl std::error::Error for LoadError {}

/// A plugin call that trapped, ran out of fuel, time or memory, or that the
/// host could not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Crash {
    pub kind: CrashKind,
    /// The whole error chain.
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
    Crash {
        kind,
        msg: format!("{e:#}"),
    }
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

/// The state of one call: what its `log-read` import may see, for `invoke`
/// where its `gateway` import goes, and what it has used.
struct Ctx {
    log: Arc<dyn LogStore + Send + Sync>,
    blobs: Arc<dyn BlobStore + Send + Sync>,
    /// The conversation it reads, and the last seq it may see. `None` for a
    /// call with no conversation, which can't read.
    reads: Option<(ConversationId, Seq)>,
    /// The gateway, and the turn that says whether the grant is live.
    effects: Option<(Arc<Gateway>, Arc<dyn Live>)>,
    memory: Memory,
    clock: Clock,
    table: ResourceTable,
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

    pub fn projection(&self, wasm: &[u8]) -> Result<Projection, LoadError> {
        let c = self.check(wasm, &[TYPES, LOG_READ], &["view"])?;
        let pre = self.link(&c, |l| {
            ProjectionWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c)
        })?;
        Ok(Projection {
            shared: self.shared.clone(),
            limits: self.shared.limits,
            pre: ProjectionPre::new(pre).map_err(mismatch)?,
        })
    }

    pub fn policy(&self, wasm: &[u8]) -> Result<Policy, LoadError> {
        let c = self.check(wasm, &[TYPES, LOG_READ], &["vote-on"])?;
        let pre = self.link(&c, |l| {
            PolicyWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c)
        })?;
        Ok(Policy {
            shared: self.shared.clone(),
            limits: self.shared.limits,
            pre: PolicyPre::new(pre).map_err(mismatch)?,
        })
    }

    /// Loads a tool and calls its `spec` once.
    pub fn tool(&self, wasm: &[u8]) -> Result<Tool, LoadError> {
        let imports = [TYPES, LOG_READ, WIRE_TYPES, PLUGIN_TYPES, GATEWAY];
        let c = self.check(wasm, &imports, &["spec", "declare", "invoke"])?;
        let pre = self.link(&c, |l| ToolWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c))?;
        let pre = ToolPre::new(pre).map_err(mismatch)?;
        let spec = self
            .shared
            .run(&self.shared.limits, None, |store| {
                pre.instantiate(&mut *store)?.call_spec(store)
            })
            .map_err(LoadError::Crash)?;
        Ok(Tool {
            shared: self.shared.clone(),
            limits: self.shared.limits,
            pre,
            spec,
        })
    }

    pub fn model_adapter(&self, wasm: &[u8]) -> Result<ModelAdapter, LoadError> {
        let c = self.check(wasm, &[WIRE_TYPES], &["encode", "decode"])?;
        let pre = self.link(&c, |l| {
            AdapterWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c)
        })?;
        Ok(ModelAdapter {
            shared: self.shared.clone(),
            limits: self.shared.limits,
            pre: ModelAdapterPre::new(pre).map_err(mismatch)?,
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

    /// Checks the types of `c`'s imports against the world's, which `add`
    /// puts in the linker.
    fn link(
        &self,
        c: &Component,
        add: impl FnOnce(&mut Linker<Ctx>) -> wasmtime::Result<()>,
    ) -> Result<InstancePre<Ctx>, LoadError> {
        let mut linker = Linker::new(&self.shared.engine);
        add(&mut linker).map_err(mismatch)?;
        linker.instantiate_pre(c).map_err(mismatch)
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
            memory: Memory {
                used: 0,
                limit: limits.memory_bytes,
            },
            clock: Clock {
                limit,
                start: Instant::now(),
                in_host: Duration::ZERO,
                entered: None,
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
                CallHook::ReturningFromHost => {
                    if let Some(t) = clock.entered.take() {
                        clock.in_host += t.elapsed();
                    }
                }
                _ => {}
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
    fn reads_now(&self, c: &ConversationId) -> Result<Option<(ConversationId, Seq)>, Crash> {
        let head = self.log.head(c).map_err(|e| Crash {
            kind: CrashKind::Host,
            msg: e.to_string(),
        })?;
        Ok(Some((c.clone(), head)))
    }
}

macro_rules! with_limits {
    ($($kind:ty),*) => {$(
        impl $kind {
            /// The same plugin, run within `limits` instead of its host's.
            pub fn with_limits(mut self, limits: Limits) -> Self {
                self.limits = limits;
                self
            }
        }
    )*};
}

with_limits!(Projection, Policy, Tool, ModelAdapter);

/// A Projection: a pure function of the log (I2).
pub struct Projection {
    shared: Arc<Shared>,
    limits: Limits,
    pre: ProjectionPre<Ctx>,
}

impl Projection {
    /// The view of conversation `c` at seq `at`. The plugin reads no event
    /// after `at`.
    pub fn view(&self, c: &ConversationId, at: Seq, budget_tokens: u32) -> Result<String, Crash> {
        self.shared
            .run(&self.limits, Some((c.clone(), at)), |store| {
                self.pre
                    .instantiate(&mut *store)?
                    .call_view(store, at, budget_tokens)
            })
    }
}

/// A Policy: votes on one proposal (I4).
pub struct Policy {
    shared: Arc<Shared>,
    limits: Limits,
    pre: PolicyPre<Ctx>,
}

impl Policy {
    /// The policy's vote on a call in conversation `c`. A crash is a failed
    /// vote, which counts as deny (A2).
    pub fn vote(
        &self,
        c: &ConversationId,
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
        let vote = self.shared.reads_now(c).and_then(|reads| {
            self.shared.run(&self.limits, reads, |store| {
                self.pre.instantiate(&mut *store)?.call_vote_on(store, &p)
            })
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

/// A Tool: declares, then acts through the gateway with a grant (A5).
pub struct Tool {
    shared: Arc<Shared>,
    limits: Limits,
    pre: ToolPre<Ctx>,
    spec: ToolSpec,
}

impl Tool {
    pub fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    /// What a call with `args` in conversation `c` would read and write.
    pub fn declare(&self, c: &ConversationId, args: &str) -> Result<Claims, Crash> {
        let claims = self
            .shared
            .run(&self.limits, self.shared.reads_now(c)?, |store| {
                self.pre.instantiate(&mut *store)?.call_declare(store, args)
            })?;
        Ok(from_wit(claims))
    }

    /// Runs the call with the grant the kernel minted for it. Its effects
    /// go through `gateway`, which asks `live` whether the grant may still
    /// act before each one. The tool only borrows the grant, and the grant
    /// is dropped when the call returns. `Ok(Err(..))` is an error the tool
    /// returned; `Err` is a crash.
    pub fn invoke(
        &self,
        c: &ConversationId,
        args: &str,
        gateway: &Arc<Gateway>,
        live: Arc<dyn Live>,
        grant: Grant,
    ) -> Result<Result<ToolOutput, String>, Crash> {
        let reads = self.shared.reads_now(c)?;
        let out = self.shared.run(&self.limits, reads, |store| {
            store.data_mut().effects = Some((gateway.clone(), live));
            let g = store.data_mut().table.push(grant)?;
            self.pre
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
pub struct ModelAdapter {
    shared: Arc<Shared>,
    limits: Limits,
    pre: ModelAdapterPre<Ctx>,
}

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
}

fn to_wit(c: &Claims) -> wit::Claims {
    wit::Claims {
        reads: c.reads.clone(),
        writes: c.writes.clone(),
        risk: match c.risk {
            Risk::ReadOnly => wit::Risk::ReadOnly,
            Risk::Reversible => wit::Risk::Reversible,
            Risk::Destructive => wit::Risk::Destructive,
        },
    }
}

fn from_wit(c: wit::Claims) -> Claims {
    Claims {
        reads: c.reads,
        writes: c.writes,
        risk: match c.risk {
            wit::Risk::ReadOnly => Risk::ReadOnly,
            wit::Risk::Reversible => Risk::Reversible,
            wit::Risk::Destructive => Risk::Destructive,
        },
    }
}

impl wit::Host for Ctx {}

impl wit::HostGrant for Ctx {
    fn drop(&mut self, g: Resource<Grant>) -> wasmtime::Result<()> {
        self.table.delete(g)?;
        Ok(())
    }
}

impl wire_types::Host for Ctx {}

impl plugin_types::Host for Ctx {}

impl log_read::Host for Ctx {
    fn head(&mut self) -> wasmtime::Result<Seq> {
        let (c, upto) = self.reads()?;
        let head = self.log.head(c).map_err(|e| wasmtime::format_err!("{e}"))?;
        Ok(head.min(upto))
    }

    fn read(&mut self, start: Seq, limit: u32) -> wasmtime::Result<Vec<wit::Event>> {
        let (c, upto) = self.reads()?;
        if start > upto {
            return Ok(Vec::new());
        }
        // Ask the store for nothing past `upto`, so the host doesn't load it.
        let limit = (upto - start).saturating_add(1).min(u64::from(limit)) as u32;
        let events = self
            .log
            .read(c, start, limit)
            .map_err(|e| wasmtime::format_err!("{e}"))?;
        events
            .into_iter()
            .map(|e| {
                let at_ms = kernel::epoch_ms(&e.ts)
                    .ok_or_else(|| wasmtime::format_err!("bad timestamp `{}`", e.ts))?;
                let mut json = serde_json::to_value(&e)?;
                Ok(wit::Event {
                    seq: e.seq,
                    at_ms,
                    kind: e.kind().into(),
                    call: e.call.map(|c| c.0),
                    body: json["body"].take().to_string(),
                })
            })
            .collect()
    }

    /// Blobs are named by their content, so reading one keeps a call a
    /// function of the log.
    fn blob(&mut self, digest: String, max_bytes: u32) -> wasmtime::Result<Option<String>> {
        self.reads()?;
        let bytes = match self.blobs.get_prefix(&Digest(digest), max_bytes as usize) {
            Ok(Content::Present(bytes)) => bytes,
            Ok(Content::Redacted { .. } | Content::Missing) => return Ok(None),
            Err(log::Error::InvalidDigest(_)) => return Ok(None),
            Err(e) => wasmtime::bail!("{e}"),
        };
        // A character the cut split in two is left out, not shown as U+FFFD.
        let bytes = match std::str::from_utf8(&bytes) {
            Err(e) if e.error_len().is_none() => &bytes[..e.valid_up_to()],
            _ => &bytes[..],
        };
        let mut text = String::from_utf8_lossy(bytes).into_owned();
        let mut end = text.len().min(max_bytes as usize);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        Ok(Some(text))
    }
}

impl Ctx {
    fn reads(&self) -> wasmtime::Result<(&ConversationId, Seq)> {
        match &self.reads {
            Some((c, upto)) => Ok((c, *upto)),
            None => wasmtime::bail!("this call reads no conversation"),
        }
    }
}

impl Ctx {
    /// The gateway, the turn and the grant for one effect, or `None`
    /// outside `invoke`.
    fn effect(
        &self,
        g: &Resource<Grant>,
    ) -> wasmtime::Result<Option<(&Gateway, &dyn Live, &Grant)>> {
        let Some((gateway, live)) = &self.effects else {
            return Ok(None);
        };
        Ok(Some((gateway, &**live, self.table.get(g)?)))
    }
}

/// Every effect goes to the gateway, which checks the grant.
impl wit_gateway::Host for Ctx {
    fn read_file(
        &mut self,
        g: Resource<Grant>,
        path: String,
    ) -> wasmtime::Result<Result<(Vec<u8>, u64), wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        Ok(gateway.read_file(live, grant, &path).map_err(wit_error))
    }

    fn write_file(
        &mut self,
        g: Resource<Grant>,
        path: String,
        data: Vec<u8>,
        read_version: Option<u64>,
    ) -> wasmtime::Result<Result<u64, wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        let written = gateway.write_file(live, grant, &path, &data, read_version);
        Ok(written.map_err(wit_error))
    }

    fn exec(
        &mut self,
        g: Resource<Grant>,
        argv: Vec<String>,
        cwd: String,
        stdin: Vec<u8>,
        secrets: Vec<(String, String)>,
    ) -> wasmtime::Result<Result<wit_gateway::ExecReport, wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        let cmd = gateway::Command {
            argv,
            cwd,
            stdin,
            secrets,
        };
        Ok(gateway
            .exec(live, grant, &cmd)
            .map(|r| wit_gateway::ExecReport {
                exit_code: r.exit_code,
                stdout: r.stdout,
                stderr: r.stderr,
            })
            .map_err(wit_error))
    }

    fn fetch(
        &mut self,
        g: Resource<Grant>,
        req: HttpRequest,
    ) -> wasmtime::Result<Result<HttpResponse, wit_gateway::GatewayError>> {
        let Some((gateway, live, grant)) = self.effect(&g)? else {
            return Ok(Err(outside_invoke()));
        };
        let req = gateway::HttpRequest {
            method: req.method,
            url: req.url,
            headers: req.headers,
            body: req.body,
        };
        Ok(gateway
            .fetch(live, grant, req)
            .map(|r| HttpResponse {
                status: r.status,
                headers: r.headers,
                body: r.body,
            })
            .map_err(wit_error))
    }

    /// Refused: a tool has no model adapter or budget to call a model with.
    fn model(
        &mut self,
        _g: Resource<Grant>,
        _req: ModelRequest,
    ) -> wasmtime::Result<Result<ModelResponse, wit_gateway::GatewayError>> {
        let why = "a tool can't call a model yet".into();
        Ok(Err(wit_gateway::GatewayError::NotGranted(why)))
    }
}

fn outside_invoke() -> wit_gateway::GatewayError {
    wit_gateway::GatewayError::NotGranted("no grant outside invoke".into())
}

fn wit_error(e: GatewayError) -> wit_gateway::GatewayError {
    match e {
        GatewayError::NotGranted(what) => wit_gateway::GatewayError::NotGranted(what),
        GatewayError::StaleVersion(v) => wit_gateway::GatewayError::StaleVersion(v),
        GatewayError::SandboxRefused(why) => wit_gateway::GatewayError::SandboxRefused(why),
        GatewayError::Failed(why) => wit_gateway::GatewayError::Failed(why),
    }
}

#[cfg(test)]
mod tests {
    use kernel::epoch_ms;

    #[test]
    fn epoch_ms_reads_known_instants() {
        assert_eq!(epoch_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(epoch_ms("2000-02-29T00:00:00.000Z"), Some(951_782_400_000));
        assert_eq!(
            epoch_ms("2026-11-30T00:55:02.123Z"),
            Some(1_796_000_102_123)
        );
        assert_eq!(
            epoch_ms("9999-12-31T23:59:59.999Z"),
            Some(253_402_300_799_999)
        );
        assert_eq!(epoch_ms("2026-11-30 00:55:02.123Z"), None);
        assert_eq!(epoch_ms("2026-13-30T00:55:02.123Z"), None);
        // Non-ASCII of the right byte length is refused, not a panic.
        assert_eq!(epoch_ms("2026é12-03T10:15:02.12Z"), None);
    }
}
