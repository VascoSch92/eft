//! The phases, the built-in driver, and runtime checks.
//!
//! [`AgentLoop::turn`] feeds inputs to the kernel's [`Turn`] and carries
//! out the actions it returns: it appends events, collects votes, asks
//! you, and runs granted calls through the gateway. It makes no decisions.
//! Each step goes through the phases of `docs/04-control-loop.md`:
//!
//! - **wake**: the queued messages open a turn;
//! - **budget**: the turn ends once a meter is spent (L4);
//! - **assemble**: the context plugins' views of the log;
//! - **call model**: a call like any other, logged and gated, whose grant
//!   claims to read the provider's host;
//! - **parse**: the model's calls, each with the claims its tool declares;
//! - **schedule, gate, execute, commit**: the kernel runs the calls one at
//!   a time in model order, and the loop collects votes, asks and runs as
//!   it says;
//! - **continue**: the kernel's continue rule (L6).
//!
//! A steer lands only between steps and never answers an ask (L5). Before
//! every effect the loop checks L1 and L2 on what it logged (see
//! [`Violation`]). [`AgentLoop::recover`] closes what a crash left open and
//! resumes the turn.

mod check;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gateway::{Gateway, HttpRequest, Live, ModelKey};
use host::{ModelAdapter, ModelRequest, Policy, Projection, Tool};
use kernel::{
    Action, Answer, Budget, Grant, Input, Next, Proposal, Rejected, State, ToolOutput, Turn, Vetoes,
};
use log::{BlobStore, EventDraft, Fence, LogStore};
use serde_json::{Value, json};
use types::{
    Body, By, CallId, CallState, CallStateChange, Claims, Commit, ConversationId,
    ConversationState, Digest, EndReason, Event, Retention, Risk, Seq, Tokens, TurnEnded, Vote,
};

use check::Checks;
pub use check::Violation;

/// The tool name a model call is logged under.
pub const MODEL_TOOL: &str = "model";

/// A loaded plugin, with the name and artifact hash its events carry.
pub struct Named<T> {
    pub name: String,
    pub artifact: Digest,
    pub plugin: T,
}

impl<T> Named<T> {
    fn by(&self) -> By {
        By::Plugin {
            plugin: self.name.clone(),
            artifact: self.artifact.clone(),
        }
    }
}

/// The plugins of one version, by slot (docs/17). The built-in loop is the
/// driver. Sources, the compactor, verifiers and stop voters have no host
/// type yet, so their slots come later.
pub struct Plugins {
    pub context: Vec<Named<Projection>>,
    pub models: HashMap<String, Named<ModelAdapter>>,
    pub tools: Vec<Named<Tool>>,
    pub policies: Vec<Named<Policy>>,
}

/// The model the loop calls.
pub struct Model {
    /// Its adapter's key in [`Plugins::models`].
    pub adapter: String,
    /// Its name at the provider.
    pub name: String,
    pub max_tokens: u32,
    /// Where the gateway finds the provider's key.
    pub key: ModelKey,
    /// Send the request here instead of to the adapter's URL, as for a
    /// server that speaks the same API elsewhere.
    pub url: Option<String>,
}

pub struct Config {
    pub limits: kernel::Limits,
    /// What one turn may spend.
    pub budget: Budget,
    /// The token budget of the assembled context.
    pub context_tokens: u32,
    pub model: Model,
    /// The harness commit the turns run (I6).
    pub commit: Commit,
}

/// Something you send a conversation.
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    /// Waits for the current turn to end, then opens the next.
    Message(String),
    /// Lands at the next step boundary (L5).
    Steer(String),
    /// Taken only by the call it names, while that call is asking (V1).
    Answer(CallId, Reply),
    /// Kills a running command, and is taken at the next step boundary,
    /// ask, or end of a tool call.
    Stop,
}

/// Your answer to an ask.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    Allow,
    Deny,
    /// Run the call with these arguments instead. It is declared and
    /// decided again (V3).
    Edit(String),
}

/// What you sent that the loop has not taken yet. Clones share the queue,
/// so another thread can send while a turn runs.
#[derive(Clone, Default)]
pub struct Inbox(Arc<(Mutex<VecDeque<Item>>, Condvar)>);

impl Inbox {
    pub fn send(&self, item: Item) {
        lock(&self.0.0).push_back(item);
        self.0.1.notify_all();
    }

    /// What is still waiting, in order.
    pub fn pending(&self) -> Vec<Item> {
        lock(&self.0.0).iter().cloned().collect()
    }

    /// Takes every item that `pick` matches, in order.
    fn take(&self, pick: impl Fn(&Item) -> bool) -> Vec<Item> {
        let mut q = lock(&self.0.0);
        let (taken, kept): (Vec<Item>, Vec<Item>) = q.drain(..).partition(|i| pick(i));
        *q = kept.into();
        taken
    }

    /// Takes every item that `pick` maps to a value, in order.
    fn take_map<T>(&self, pick: impl Fn(&Item) -> Option<T>) -> Vec<T> {
        let mut taken = Vec::new();
        lock(&self.0.0).retain(|i| match pick(i) {
            Some(t) => {
                taken.push(t);
                false
            }
            None => true,
        });
        taken
    }

    /// Whether a stop is waiting.
    fn stopping(&self) -> bool {
        lock(&self.0.0).contains(&Item::Stop)
    }

    /// Puts `items` back at the front of the queue, in order.
    fn put_back(&self, items: Vec<Item>) {
        let mut q = lock(&self.0.0);
        for item in items.into_iter().rev() {
            q.push_front(item);
        }
    }

    /// Takes the first item that `pick` matches, waiting for one until `until`.
    fn wait(&self, pick: impl Fn(&Item) -> bool, until: Instant) -> Option<Item> {
        let mut q = lock(&self.0.0);
        loop {
            if let Some(i) = q.iter().position(&pick) {
                return q.remove(i);
            }
            let now = Instant::now();
            if now >= until {
                return None;
            }
            q = self
                .0
                .1
                .wait_timeout(q, until - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Why a turn stopped without ending: the loop can't go on safely. The
/// next [`AgentLoop::turn`] recovers the conversation from its log first.
#[derive(Debug)]
pub enum Error {
    Log(log::Error),
    /// The kernel refused an input: a bug in the loop.
    Kernel(Rejected),
    Violation(Violation),
    /// No adapter is loaded under the model's key.
    NoAdapter(String),
    /// Two tools have this name.
    DuplicateTool(String),
    /// A finite cost budget: nothing meters cost yet, so it could not be
    /// kept. Set `cost_micro_usd` to `u64::MAX`.
    CostNotMetered,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Log(e) => write!(f, "log: {e}"),
            Error::Kernel(r) => write!(f, "the kernel refused an input: {r:?}"),
            Error::Violation(v) => v.fmt(f),
            Error::NoAdapter(key) => write!(f, "no model adapter `{key}`"),
            Error::DuplicateTool(name) => write!(f, "two tools are named `{name}`"),
            Error::CostNotMetered => {
                write!(f, "a cost budget can't be kept yet: nothing meters cost")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Log(e) => Some(e),
            Error::Violation(v) => Some(v),
            _ => None,
        }
    }
}

impl From<log::Error> for Error {
    fn from(e: log::Error) -> Self {
        Error::Log(e)
    }
}

impl From<Rejected> for Error {
    fn from(r: Rejected) -> Self {
        Error::Kernel(r)
    }
}

impl From<Violation> for Error {
    fn from(v: Violation) -> Self {
        Error::Violation(v)
    }
}

/// A turn in progress: the seq and time of its first event, its last
/// step, and what it spent apart from time.
struct Open {
    start: Seq,
    started_ms: u64,
    step: u32,
    used: Budget,
}

impl Open {
    fn new(e: &Event) -> Open {
        Open {
            start: e.seq,
            // An unreadable time starts the clock now.
            started_ms: kernel::epoch_ms(&e.ts).unwrap_or_else(now_ms),
            step: 0,
            used: NOTHING,
        }
    }

    /// Counts what `e`, an event of this turn, spent, and the step it
    /// starts. The loop feeds it every event it appends in a turn, and
    /// recovery every one it reads, so a resumed turn has spent what the
    /// live one had.
    fn observe(&mut self, e: &Event) {
        match (&e.body, &e.call) {
            (Body::ConversationState(ConversationState::Running { step }), _) => self.step = *step,
            (Body::ModelResponse(r), _) => self.used.tokens += r.tokens.input + r.tokens.output,
            // A model call is spent once it may run.
            (Body::CallState(s), Some(call))
                if s.state == CallState::Enforcing && *call == self.call_id("model") =>
            {
                self.used.model_calls += 1
            }
            _ => {}
        }
    }

    /// The id of call `k` of this step, from 1 in the model's order, or
    /// `model` for the model call.
    fn call_id(&self, k: impl fmt::Display) -> CallId {
        CallId(format!("{}.{}.{k}", self.start, self.step))
    }
}

const NOTHING: Budget = Budget {
    tokens: 0,
    cost_micro_usd: 0,
    model_calls: 0,
    wall_ms: 0,
};

/// What a call runs.
enum Target {
    Model(HttpRequest),
    Tool(usize),
    /// The model named a tool that is not loaded.
    Unknown,
}

struct Call {
    target: Target,
    tool: String,
    args: String,
    claims: Claims,
}

/// What a running tool's effects check: its grant is live in the turn,
/// and no stop is waiting. So a stop kills a running command, which the
/// gateway checks while it runs.
struct Running {
    turn: Arc<Mutex<Turn>>,
    inbox: Inbox,
}

impl Live for Running {
    fn live(&self, g: &Grant) -> bool {
        !self.inbox.stopping() && Live::live(&*self.turn, g)
    }
}

/// The loop's side of one kernel turn.
struct Run<'a> {
    c: &'a ConversationId,
    inbox: &'a Inbox,
    turn: Arc<Mutex<Turn>>,
    calls: HashMap<CallId, Call>,
    checks: Checks,
    open: Open,
    /// The model's reply in this step, once its call is done: its
    /// `model.response` body, and each call's tool and arguments.
    reply: Option<(types::ModelResponse, Vec<(String, String)>)>,
}

/// How a step starts.
enum StepStart {
    /// The calls the model proposed, in its order.
    Calls(Vec<Proposal>),
    /// The turn ends, with why it failed if no call's final state says it.
    End(EndReason, Option<String>),
}

/// The built-in loop: runs the turns of conversations with the plugins of
/// one version.
pub struct AgentLoop {
    plugins: Plugins,
    log: Arc<dyn LogStore + Send + Sync>,
    blobs: Arc<dyn BlobStore + Send + Sync>,
    gateway: Arc<Gateway>,
    config: Config,
    fences: HashMap<ConversationId, Fence>,
    /// Turns that recovery found open, resumed by the next `turn`.
    open: HashMap<ConversationId, Open>,
    /// The tools as the model sees them, and each tool's index by name.
    tool_list: String,
    tool_index: HashMap<String, usize>,
}

impl Drop for AgentLoop {
    fn drop(&mut self) {
        for (c, fence) in self.fences.drain() {
            let _ = self.log.release(&c, fence);
        }
    }
}

impl AgentLoop {
    /// Fails with [`Error::CostNotMetered`] for a finite cost budget,
    /// [`Error::NoAdapter`] if the model's adapter is not loaded, and
    /// [`Error::DuplicateTool`] if two tools have one name.
    pub fn new(
        plugins: Plugins,
        log: Arc<dyn LogStore + Send + Sync>,
        blobs: Arc<dyn BlobStore + Send + Sync>,
        gateway: Arc<Gateway>,
        config: Config,
    ) -> Result<AgentLoop, Error> {
        if config.budget.cost_micro_usd != u64::MAX {
            return Err(Error::CostNotMetered);
        }
        if !plugins.models.contains_key(&config.model.adapter) {
            return Err(Error::NoAdapter(config.model.adapter.clone()));
        }
        let mut tools = Vec::new();
        let mut tool_index = HashMap::new();
        for (i, t) in plugins.tools.iter().enumerate() {
            let s = t.plugin.spec();
            tools.push(
                json!({"name": s.name, "description": s.description, "parameters": s.parameters}),
            );
            if tool_index.insert(s.name.clone(), i).is_some() {
                return Err(Error::DuplicateTool(s.name.clone()));
            }
        }
        Ok(AgentLoop {
            plugins,
            log,
            blobs,
            gateway,
            config,
            fences: HashMap::new(),
            open: HashMap::new(),
            tool_list: Value::from(tools).to_string(),
            tool_index,
        })
    }

    /// Runs one turn of `c`: the one recovery found open, or else a new one
    /// on the messages in `inbox`. Returns how it ended, or `None` if there
    /// was nothing to do. Takes the conversation's lease, and recovers it
    /// first, on first use.
    ///
    /// It blocks until the turn ends: the gateway's HTTP client is blocking
    /// and an ask waits for your answer. From async code, call it on a
    /// blocking thread (`tokio::task::spawn_blocking`), never in a task.
    ///
    /// On an error the lease is dropped, as in a crash, and the next call
    /// recovers the conversation from its log.
    pub fn turn(&mut self, c: &ConversationId, inbox: &Inbox) -> Result<Option<EndReason>, Error> {
        let result = self.turn_inner(c, inbox);
        if result.is_err() {
            self.release(c);
        }
        result
    }

    fn turn_inner(
        &mut self,
        c: &ConversationId,
        inbox: &Inbox,
    ) -> Result<Option<EndReason>, Error> {
        if !self.fences.contains_key(c) {
            self.recover(c)?;
        }
        let open = match self.open.remove(c) {
            Some(open) => open,
            None => {
                // Wake: the queued messages open the turn. A message not
                // logged goes back to the inbox.
                let messages = inbox.take_map(|i| match i {
                    Item::Message(text) => Some(text.clone()),
                    _ => None,
                });
                let mut open = None;
                for (k, text) in messages.iter().enumerate() {
                    match self.wake(c, text) {
                        Ok(e) => {
                            open.get_or_insert_with(|| Open::new(&e));
                        }
                        Err(e) => {
                            inbox.put_back(
                                messages[k..].iter().cloned().map(Item::Message).collect(),
                            );
                            return Err(e);
                        }
                    }
                }
                let Some(open) = open else {
                    return Ok(None);
                };
                open
            }
        };
        let (reason, error) = self.steps(c, inbox, open)?;
        let commit = self.config.commit.clone();
        self.append(
            c,
            None,
            By::Kernel,
            Body::TurnEnded(TurnEnded {
                reason,
                commit,
                error,
            }),
        )?;
        self.state(c, ConversationState::Ended { reason })?;
        // Every call of the turn is final, so an answer left is for none.
        inbox.take(|i| matches!(i, Item::Answer(..)));
        Ok(Some(reason))
    }

    fn wake(&self, c: &ConversationId, text: &str) -> Result<Event, Error> {
        let message = self.blobs.put(text.as_bytes())?;
        self.append(
            c,
            None,
            By::Kernel,
            Body::InputUser(types::Input { message }),
        )
    }

    fn release(&mut self, c: &ConversationId) {
        if let Some(fence) = self.fences.remove(c) {
            let _ = self.log.release(c, fence);
        }
    }

    /// Rebuilds the state of `c` from its log after a crash: takes the
    /// lease, logs every call left without a final state as Cancelled
    /// (V4), and keeps the open turn, if any, for the next [`turn`] to
    /// resume at a new step. Returns whether a turn was open.
    ///
    /// The resumed turn keeps what it spent: every model call that started,
    /// even one a crash cut off, and the time since its first event.
    ///
    /// [`turn`]: AgentLoop::turn
    pub fn recover(&mut self, c: &ConversationId) -> Result<bool, Error> {
        let result = self.recover_inner(c);
        if result.is_err() {
            self.release(c);
        }
        result
    }

    fn recover_inner(&mut self, c: &ConversationId) -> Result<bool, Error> {
        if !self.fences.contains_key(c) {
            let fence = self.log.acquire(c)?;
            self.fences.insert(c.clone(), fence);
        }
        let mut open: Option<Open> = None;
        let mut unfinished: Vec<CallId> = Vec::new();
        let mut next = 1;
        loop {
            let events = self.log.read(c, next, 1024)?;
            let Some(last) = events.last() else { break };
            next = last.seq + 1;
            for e in &events {
                match (&e.body, &mut open) {
                    (Body::InputUser(_), None) => open = Some(Open::new(e)),
                    (Body::TurnEnded(_), _) => open = None,
                    (_, Some(o)) => o.observe(e),
                    _ => {}
                }
                match (&e.body, &e.call) {
                    (Body::CallProposed(_), Some(call)) => unfinished.push(call.clone()),
                    (Body::CallResult(_), Some(call)) => unfinished.retain(|u| u != call),
                    (Body::CallState(s), Some(call)) if is_final(s.state) => {
                        unfinished.retain(|u| u != call)
                    }
                    _ => {}
                }
            }
        }
        if open.is_none() && unfinished.is_empty() {
            return Ok(false);
        }
        self.state(c, ConversationState::Recovering)?;
        for call in unfinished {
            let body = Body::CallState(CallStateChange {
                state: CallState::Cancelled,
                verdict: None,
                reason: Some("the loop stopped before the call ended".into()),
                deadline: None,
            });
            self.append(c, Some(call), By::Kernel, body)?;
        }
        let was_open = open.is_some();
        if let Some(o) = open {
            self.open.insert(c.clone(), o);
        }
        Ok(was_open)
    }

    /// The steps of a turn, until the continue rule ends it. Returns how
    /// it ended, and why it failed if no call's final state says it.
    fn steps(
        &self,
        c: &ConversationId,
        inbox: &Inbox,
        open: Open,
    ) -> Result<(EndReason, Option<String>), Error> {
        let start = self.log.head(c)?;
        let turn = Turn::new(c.clone(), start, self.config.limits, now_ms());
        let mut run = Run {
            c,
            inbox,
            turn: Arc::new(Mutex::new(turn)),
            calls: HashMap::new(),
            checks: Checks::default(),
            open,
            reply: None,
        };
        loop {
            // A step boundary: a stop ends the turn, and steers land (L5).
            // A steer not logged goes back to the inbox.
            if !inbox.take(|i| *i == Item::Stop).is_empty() {
                return Ok((EndReason::StoppedByYou, None));
            }
            let steers = inbox.take_map(|i| match i {
                Item::Steer(text) => Some(text.clone()),
                _ => None,
            });
            for (k, text) in steers.iter().enumerate() {
                if let Err(e) = self.steer(&mut run, text) {
                    inbox.put_back(steers[k..].iter().cloned().map(Item::Steer).collect());
                    return Err(e);
                }
            }
            // Budget: checked before every model call (L4).
            if self.left(&run).is_spent() {
                return Ok((EndReason::BudgetExhausted, None));
            }
            let step = run.open.step + 1;
            let body = Body::ConversationState(ConversationState::Running { step });
            self.log(c, &mut run.open, None, By::Kernel, body)?;
            let proposals = match self.start_step(&mut run)? {
                StepStart::Calls(proposals) => proposals,
                StepStart::End(reason, error) => return Ok((reason, error)),
            };
            // Schedule, gate, execute, commit: the kernel says what to do.
            let made_calls = !proposals.is_empty();
            if made_calls {
                let actions = self.on(&run, Input::Propose(proposals))?;
                if self.drive(&mut run, actions)? {
                    return Ok((EndReason::StoppedByYou, None));
                }
            }
            // Continue (L6). There are no stop voters yet, so no vetoes.
            let vetoes = Vetoes {
                left: 0,
                vetoed: false,
            };
            if let Next::End(reason) = kernel::keep_going(&self.left(&run), made_calls, vetoes) {
                return Ok((reason, None));
            }
        }
    }

    fn steer(&self, run: &mut Run, text: &str) -> Result<Event, Error> {
        let message = self.blobs.put(text.as_bytes())?;
        let body = Body::InputSteer(types::Input { message });
        self.log(run.c, &mut run.open, None, By::Kernel, body)
    }

    /// Starts a step: assembles the context, runs the model call through
    /// the gate, and proposes the calls it parsed.
    fn start_step(&self, run: &mut Run) -> Result<StepStart, Error> {
        let (req, http) = match self.assemble(run.c)? {
            Ok(assembled) => assembled,
            Err(error) => return Ok(StepStart::End(EndReason::Failed, Some(error))),
        };
        if self.call_model(run, &req, http)? {
            return Ok(StepStart::End(EndReason::StoppedByYou, None));
        }
        // The model call's final state says why it did not end Done.
        let Some((response, calls)) = run.reply.take() else {
            return Ok(StepStart::End(EndReason::Failed, None));
        };
        let by = self.adapter().by();
        let body = Body::ModelResponse(response);
        self.log(run.c, &mut run.open, None, by, body)?;
        Ok(StepStart::Calls(self.propose(run, calls)?))
    }

    /// Assembles the context plugins' views into a model request, and
    /// encodes it with the adapter. `Err` says why a plugin failed.
    fn assemble(
        &self,
        c: &ConversationId,
    ) -> Result<Result<(ModelRequest, HttpRequest), String>, Error> {
        let m = &self.config.model;
        let adapter = self.adapter();
        let at = self.log.head(c)?;
        let mut views = Vec::new();
        for p in &self.plugins.context {
            match p.plugin.view(c, at, self.config.context_tokens) {
                Ok(view) => views.push(view),
                Err(crash) => {
                    let name = &p.name;
                    return Ok(Err(format!("the context plugin `{name}` crashed: {crash}")));
                }
            }
        }
        let req = ModelRequest {
            model: m.name.clone(),
            messages: json!([{"role": "user", "content": views.join("\n\n")}]).to_string(),
            tools: self.tool_list.clone(),
            max_tokens: m.max_tokens,
        };
        let name = &adapter.name;
        let http = match adapter.plugin.encode(&req) {
            Ok(Ok(http)) => http,
            Ok(Err(e)) => return Ok(Err(format!("the model adapter `{name}` failed: {e}"))),
            Err(crash) => return Ok(Err(format!("the model adapter `{name}` crashed: {crash}"))),
        };
        let http = HttpRequest {
            method: http.method,
            url: m.url.clone().unwrap_or(http.url),
            headers: http.headers,
            body: http.body,
        };
        Ok(Ok((req, http)))
    }

    /// Proposes the model call that sends `http`, and drives it through
    /// the gate. Returns whether you stopped the turn.
    fn call_model(
        &self,
        run: &mut Run,
        req: &ModelRequest,
        http: HttpRequest,
    ) -> Result<bool, Error> {
        // The model call is a call like any other: logged, gated, then run.
        let args = json!({
            "model": req.model,
            "messages": req.messages,
            "tools": req.tools,
            "max_tokens": req.max_tokens,
        })
        .to_string();
        let claims = Claims {
            reads: vec![format!("host:{}", host_of(&http.url))],
            writes: vec![],
            risk: Risk::ReadOnly,
        };
        let id = run.open.call_id("model");
        let proposal = Proposal {
            call: id.clone(),
            tool: MODEL_TOOL.into(),
            args: self.blobs.put(args.as_bytes())?,
            claims: Some(claims.clone()),
        };
        run.calls.insert(
            id,
            Call {
                target: Target::Model(http),
                tool: MODEL_TOOL.into(),
                args,
                claims,
            },
        );
        let actions = self.on(run, Input::Propose(vec![proposal]))?;
        self.drive(run, actions)
    }

    /// The model's calls, as proposals with the claims each tool declares.
    fn propose(&self, run: &mut Run, calls: Vec<(String, String)>) -> Result<Vec<Proposal>, Error> {
        let mut proposals = Vec::new();
        for (k, (tool, args)) in calls.into_iter().enumerate() {
            let id = run.open.call_id(k + 1);
            let target = self
                .tool_index
                .get(&tool)
                .map_or(Target::Unknown, |&i| Target::Tool(i));
            let claims = self.declare(run.c, &target, &args);
            proposals.push(Proposal {
                call: id.clone(),
                tool: tool.clone(),
                args: self.blobs.put(args.as_bytes())?,
                claims: claims.clone(),
            });
            let call = Call {
                target,
                tool,
                args,
                claims: claims.unwrap_or_else(kernel::undeclared),
            };
            run.calls.insert(id, call);
        }
        Ok(proposals)
    }

    /// The claims a call's tool declares; `None` for a crash or a tool
    /// that is not loaded, which counts as touching everything (P1).
    fn declare(&self, c: &ConversationId, target: &Target, args: &str) -> Option<Claims> {
        match target {
            Target::Tool(i) => self.plugins.tools[*i].plugin.declare(c, args).ok(),
            _ => None,
        }
    }

    /// Carries out the kernel's actions, and those they lead to, in order.
    /// Returns whether you stopped the turn.
    fn drive(&self, run: &mut Run, actions: Vec<Action>) -> Result<bool, Error> {
        let mut stopped = false;
        let mut queue = VecDeque::from(actions);
        while let Some(action) = queue.pop_front() {
            let more = match action {
                Action::Append { call, body } => {
                    let by = match (&body, run.calls.get(&call).map(|x| &x.target)) {
                        (Body::CallResult(_), Some(Target::Tool(i))) => self.plugins.tools[*i].by(),
                        (Body::CallResult(_), Some(Target::Model(_))) => self.adapter().by(),
                        _ => By::Kernel,
                    };
                    run.checks.may_log(&call, &body)?;
                    let e = self.log(run.c, &mut run.open, Some(call.clone()), by, body)?;
                    run.checks.logged(&call, &e.body);
                    self.on(run, Input::Durable(e.seq))?
                }
                Action::CollectVotes(id) => {
                    let votes = self.votes(run, &id)?;
                    let mut t = lock(&run.turn);
                    // The time now, so an ask's deadline counts from it.
                    let mut out = t.on(Input::Tick { now_ms: now_ms() })?;
                    out.extend(t.on(Input::Voted(id, votes))?);
                    out
                }
                Action::AskUser(id) => match self.ask(run, id)? {
                    Some(out) => out,
                    None => {
                        stopped = true;
                        self.on(run, Input::Stop)?
                    }
                },
                Action::Run(grant) => {
                    let id = grant.call().clone();
                    run.checks.may_run(&id)?;
                    let result = self.execute(run, grant)?;
                    run.checks.ran(&id);
                    // A stop that came while a tool ran killed what it ran:
                    // take it, so the call ends Cancelled, not Failed.
                    let mut out = Vec::new();
                    let tool = matches!(run.calls[&id].target, Target::Tool(_));
                    if tool && !run.inbox.take(|i| *i == Item::Stop).is_empty() {
                        stopped = true;
                        out = self.on(run, Input::Stop)?;
                    }
                    out.extend(self.on(run, Input::Finished(id, result))?);
                    out
                }
            };
            queue.extend(more);
        }
        Ok(stopped)
    }

    /// Every policy's vote on a call, each one logged. The model call goes
    /// to the host you configured, so only the kernel's base decides it. A
    /// tool that is not loaded is denied by the kernel, so you are never
    /// asked about it.
    fn votes(&self, run: &mut Run, id: &CallId) -> Result<Vec<Vote>, Error> {
        let call = &run.calls[id];
        match call.target {
            Target::Model(_) => return Ok(Vec::new()),
            Target::Unknown => {
                let vote = types::CallVote {
                    vote: Vote::Deny,
                    reason: Some(format!("no tool is named `{}`", call.tool)),
                };
                let body = Body::CallVote(vote);
                self.log(run.c, &mut run.open, Some(id.clone()), By::Kernel, body)?;
                return Ok(vec![Vote::Deny]);
            }
            Target::Tool(_) => {}
        }
        let mut votes = Vec::new();
        for p in &self.plugins.policies {
            let v = p
                .plugin
                .vote(run.c, id, &call.tool, &call.args, &call.claims);
            votes.push(v.vote);
            let body = Body::CallVote(v);
            self.log(run.c, &mut run.open, Some(id.clone()), p.by(), body)?;
        }
        Ok(votes)
    }

    /// Waits for your answer to a call until its deadline. Only an answer
    /// to this call or a stop is taken; a steer waits (L5). `None` if you
    /// stopped the turn.
    fn ask(&self, run: &mut Run, id: CallId) -> Result<Option<Vec<Action>>, Error> {
        let body = Body::ConversationState(ConversationState::AwaitingAnswer);
        self.log(run.c, &mut run.open, None, By::Kernel, body)?;
        let deadline_ms = match lock(&run.turn).state(&id) {
            Some(State::Asking { deadline_ms }) => deadline_ms,
            _ => 0,
        };
        let until = Instant::now() + Duration::from_millis(deadline_ms.saturating_sub(now_ms()));
        let pick = |i: &Item| match i {
            Item::Stop => true,
            Item::Answer(call, _) => *call == id,
            _ => false,
        };
        let actions = match run.inbox.wait(pick, until) {
            Some(Item::Stop) => return Ok(None),
            Some(Item::Answer(_, reply)) => {
                // The time first: an answer taken after the deadline is too
                // late, and the ask expires instead (V2).
                let mut out = self.on(run, Input::Tick { now_ms: now_ms() })?;
                if matches!(lock(&run.turn).state(&id), Some(State::Asking { .. })) {
                    let answer = match reply {
                        Reply::Allow => Answer::Allow,
                        Reply::Deny => Answer::Deny,
                        // The request was encoded before the ask, so an
                        // edit could not change what is sent: deny it.
                        Reply::Edit(_) if matches!(run.calls[&id].target, Target::Model(_)) => {
                            Answer::Deny
                        }
                        Reply::Edit(args) => {
                            let call = run.calls.get_mut(&id).expect("an asking call is known");
                            let claims = self.declare(run.c, &call.target, &args);
                            call.claims = claims.clone().unwrap_or_else(kernel::undeclared);
                            call.args = args;
                            let args = self.blobs.put(call.args.as_bytes())?;
                            Answer::Edit { args, claims }
                        }
                    };
                    out.extend(self.on(run, Input::Answered(id, answer))?);
                }
                out
            }
            // No answer by the deadline: the ask expires (V2).
            _ => self.on(
                run,
                Input::Tick {
                    now_ms: now_ms().max(deadline_ms),
                },
            )?,
        };
        let body = Body::ConversationState(ConversationState::Running {
            step: run.open.step,
        });
        self.log(run.c, &mut run.open, None, By::Kernel, body)?;
        Ok(Some(actions))
    }

    /// Runs a granted call: a tool through the gateway, or the model call.
    fn execute(&self, run: &mut Run, grant: Grant) -> Result<Result<ToolOutput, String>, Error> {
        let call = &run.calls[grant.call()];
        match &call.target {
            Target::Tool(i) => {
                let tool = &self.plugins.tools[*i];
                let live: Arc<dyn Live> = Arc::new(Running {
                    turn: run.turn.clone(),
                    inbox: run.inbox.clone(),
                });
                let ran = tool
                    .plugin
                    .invoke(run.c, &call.args, &self.gateway, live, grant);
                Ok(match ran {
                    Ok(Ok(out)) => Ok(ToolOutput {
                        output: self.blobs.put(out.content.as_bytes())?,
                        retention: out.retention,
                    }),
                    Ok(Err(e)) => Err(e),
                    Err(crash) => Err(format!("the tool crashed: {crash}")),
                })
            }
            Target::Model(req) => {
                let req = req.clone();
                // Its Enforcing event spent this call: what was left before it.
                let mut left = self.left(run);
                left.model_calls = left.model_calls.saturating_add(1);
                let key = &self.config.model.key;
                let resp = match self.gateway.model(&*run.turn, &grant, &left, req, key) {
                    Ok(resp) => resp,
                    Err(e) => return Ok(Err(e.to_string())),
                };
                let resp = host::HttpResponse {
                    status: resp.status,
                    headers: resp.headers,
                    body: resp.body,
                };
                let reply = match self.adapter().plugin.decode(&resp) {
                    Ok(Ok(reply)) => reply,
                    Ok(Err(e)) => return Ok(Err(e)),
                    Err(crash) => return Ok(Err(format!("the model adapter crashed: {crash}"))),
                };
                // Parse: a reply whose calls can't be read fails the call.
                let (calls, parsed) = match parse_calls(&reply.tool_calls) {
                    Ok(calls) => calls,
                    Err(e) => return Ok(Err(e)),
                };
                let text = json!({"content": reply.content, "tool_calls": calls}).to_string();
                let output = self.blobs.put(text.as_bytes())?;
                let response = types::ModelResponse {
                    model: self.config.model.name.clone(),
                    response: output.clone(),
                    tokens: Tokens {
                        input: reply.input_tokens.into(),
                        output: reply.output_tokens.into(),
                    },
                };
                run.reply = Some((response, parsed));
                Ok(Ok(ToolOutput {
                    output,
                    retention: Retention::Summarizable,
                }))
            }
            Target::Unknown => Ok(Err(format!("no tool is named `{}`", call.tool))),
        }
    }

    fn on(&self, run: &Run, input: Input) -> Result<Vec<Action>, Error> {
        Ok(lock(&run.turn).on(input)?)
    }

    /// The model's adapter, which `new` found loaded.
    fn adapter(&self) -> &Named<ModelAdapter> {
        &self.plugins.models[&self.config.model.adapter]
    }

    /// What is left of the turn's budget. Its time counts from its first
    /// event, so a turn resumed after a crash keeps the time it spent.
    fn left(&self, run: &Run) -> Budget {
        let mut used = run.open.used;
        used.wall_ms = now_ms().saturating_sub(run.open.started_ms);
        self.config.budget.left(&used)
    }

    fn append(
        &self,
        c: &ConversationId,
        call: Option<CallId>,
        by: By,
        body: Body,
    ) -> Result<Event, Error> {
        let draft = EventDraft {
            ts: kernel::rfc3339(now_ms()),
            call,
            cand: None,
            by,
            body,
        };
        Ok(self.log.append(c, draft, self.fences[c])?)
    }

    /// Appends an event of the open turn, and counts what it spent.
    fn log(
        &self,
        c: &ConversationId,
        open: &mut Open,
        call: Option<CallId>,
        by: By,
        body: Body,
    ) -> Result<Event, Error> {
        let e = self.append(c, call, by, body)?;
        open.observe(&e);
        Ok(e)
    }

    fn state(&self, c: &ConversationId, state: ConversationState) -> Result<Event, Error> {
        self.append(c, None, By::Kernel, Body::ConversationState(state))
    }
}

fn is_final(s: CallState) -> bool {
    matches!(
        s,
        CallState::Done | CallState::Refused | CallState::Failed | CallState::Cancelled
    )
}

fn now_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// An adapter's `tool_calls`, `[{"tool", "args"}, ..]` with the arguments
/// as a string: the JSON as it came, and each call's tool and arguments.
fn parse_calls(tool_calls: &str) -> Result<(Value, Vec<(String, String)>), String> {
    let bad = |why: String| format!("the model adapter's tool_calls {why}");
    let v: Value =
        serde_json::from_str(tool_calls).map_err(|e| bad(format!("are not JSON: {e}")))?;
    let calls = v
        .as_array()
        .ok_or_else(|| bad("are not an array".into()))?
        .iter()
        .map(|c| match (c["tool"].as_str(), c["args"].as_str()) {
            (Some(tool), Some(args)) => Ok((tool.to_string(), args.to_string())),
            _ => Err(bad(format!("hold {c}, without a string tool and args"))),
        })
        .collect::<Result<_, _>>()?;
    Ok((v, calls))
}

/// The host of a URL, as the gateway writes it in a `host:` key.
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    match host.find(']') {
        Some(end) if host.starts_with('[') => &host[..=end],
        _ => host.split(':').next().unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::{host_of, parse_calls};

    #[test]
    fn parse_calls_reads_each_call_or_says_why_it_cant() {
        let (_, calls) = parse_calls(r#"[{"id": "x", "tool": "fs", "args": "{}"}]"#).unwrap();
        assert_eq!(calls, [("fs".to_string(), "{}".to_string())]);
        for bad in [
            "nope",
            "{}",
            r#"[{"tool": "fs"}]"#,
            r#"[{"tool": 5, "args": "{}"}]"#,
        ] {
            let e = parse_calls(bad).unwrap_err();
            assert!(e.starts_with("the model adapter's tool_calls "), "{e}");
        }
    }

    #[test]
    fn host_of_reads_the_host_of_a_url() {
        assert_eq!(host_of("https://api.openai.com/v1/chat"), "api.openai.com");
        assert_eq!(host_of("http://127.0.0.1:8080/v1"), "127.0.0.1");
        assert_eq!(host_of("http://u:p@example.com:1?q#f"), "example.com");
        assert_eq!(host_of("http://[::1]:80/"), "[::1]");
    }
}
