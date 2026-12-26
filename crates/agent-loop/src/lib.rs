//! The phases, the built-in driver, and runtime checks.
//!
//! [`AgentLoop::turn`] feeds inputs to the kernel's [`Turn`] and carries
//! out the actions it returns: it appends events, collects votes, asks
//! you, and runs granted calls through the gateway. It makes no decisions.
//! Each step goes through the phases of `docs/04-control-loop.md`:
//!
//! - **wake**: the queued messages open a turn;
//! - **budget**: the turn ends once a meter is spent (L4);
//! - **load files**: the loop reads the files of the workspace that the
//!   context plugins ask for, and logs those that the log does not have;
//! - **assemble**: the messages plugin builds the messages from the log,
//!   with the context plugins' views in the system message, and the loop
//!   checks that every call in them is answered once, right after it;
//! - **call model**: a call like any other, logged and gated, whose grant
//!   claims to read the provider's host. After a rate limit, a server error
//!   or a connection that failed, the kernel says how long to wait, and the
//!   next step calls the model again: each attempt is a call of its own,
//!   with its own grant, and spends a model call of the budget;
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
mod error;
mod inbox;
mod sub_agent;

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use event_log::{BlobStore, EventDraft, Fence, LogStore};
use gateway::{Gateway, GatewayError, HttpRequest, Live, Piece, SecretHeader};
use host::{
    Messages, ModelAdapter, ModelRequest, ModelResponse, Policy, Projection, SideModel, Tool,
};
use kernel::{
    Action, Answer, Budget, Failure, Grant, Next, Proposal, RetrySettings, State, ToolOutput, Turn,
    TurnInput, Vetoes,
};
use serde_json::{Value, json};
use types::{
    Allow, BlobRef, Body, By, CallId, CallState, CallStateChange, Claims, Commit, ConversationId,
    ConversationState, Digest, EndReason, Event, Retention, Risk, Seq, Timestamp, Tokens,
    TurnEnded, Vote,
};

use check::Checks;
pub use check::Violation;
pub use error::Error;
use inbox::lock;
pub use inbox::{Inbox, InboxItem, UserAnswer};

/// The tool name a model call is logged under.
pub const MODEL_TOOL: &str = "model";

/// Whether `call` is the model call of its step. Its id says so, and its
/// tool's name does not: the model may ask for a tool of that name.
pub fn is_model_call(call: &CallId) -> bool {
    call.0.ends_with(".model")
}

/// A loaded plugin, with the name and artifact hash its events carry.
#[derive(Clone)]
pub struct LoadedPlugin<T> {
    pub name: String,
    pub artifact: Digest,
    pub plugin: T,
}

impl<T> LoadedPlugin<T> {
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
#[derive(Clone)]
pub struct Plugins {
    /// Builds the messages of each request.
    pub messages: LoadedPlugin<Messages>,
    /// Each adds its view to the system message.
    pub context: Vec<LoadedPlugin<Projection>>,
    pub models: HashMap<String, LoadedPlugin<ModelAdapter>>,
    pub tools: Vec<LoadedPlugin<Tool>>,
    pub policies: Vec<LoadedPlugin<Policy>>,
}

impl Plugins {
    /// Whether a loop can start with these and the model adapter
    /// `adapter`: [`Error::NoAdapter`] if that is none of them, and
    /// [`Error::DuplicateTool`] if two tools have one name.
    pub fn check(&self, adapter: &str) -> Result<(), Error> {
        if !self.models.contains_key(adapter) {
            return Err(Error::NoAdapter(adapter.into()));
        }
        let mut names = HashSet::new();
        for tool in &self.tools {
            let name = &tool.plugin.spec().name;
            if !names.insert(name) {
                return Err(Error::DuplicateTool(name.clone()));
            }
        }
        Ok(())
    }
}

/// The model the loop calls.
#[derive(Clone)]
pub struct Model {
    /// Its adapter's key in [`Plugins::models`].
    pub adapter: String,
    /// Its name at the provider.
    pub name: String,
    pub max_tokens: u32,
    /// How hard it reasons, as the provider names it. `None` is its default.
    pub effort: Option<String>,
    /// Ask for each reply as a stream, so it is shown while it is written.
    pub stream: bool,
    /// Where the gateway finds the provider's key. `None` for a server
    /// that takes none, as one on this machine.
    pub key: Option<SecretHeader>,
    /// Send the request here instead of to the adapter's URL, as for a
    /// server that speaks the same API elsewhere.
    pub url: Option<String>,
}

#[derive(Clone)]
pub struct Config {
    pub gate: kernel::GateSettings,
    /// What one turn may spend.
    pub budget: Budget,
    /// How a failed model call is tried again.
    pub retry: RetrySettings,
    /// The token budget of the messages.
    pub context_tokens: u32,
    pub model: Model,
    /// The harness commit the turns run (I6).
    pub commit: Commit,
}

/// A turn in progress: the seq and time of its first event, its last
/// step, what it spent apart from time, and how many model calls failed in
/// a row and were to be tried again.
#[derive(Clone)]
struct Open {
    start: Seq,
    started_ms: u64,
    step: u32,
    used: Budget,
    retries: u32,
}

impl Open {
    fn new(e: &Event) -> Open {
        Open {
            start: e.seq,
            started_ms: e.ts.as_ms(),
            step: 0,
            used: NOTHING,
            retries: 0,
        }
    }

    /// Counts what `e`, an event of this turn, spent, and the step it
    /// starts. The loop feeds it every event it appends in a turn, and
    /// recovery every one it reads, so a resumed turn has spent what the
    /// live one had.
    fn observe(&mut self, e: &Event) {
        match (&e.body, &e.call) {
            (Body::ConversationState(ConversationState::Running { step }), _) => self.step = *step,
            // A tool's question to the model, spent once it may be sent.
            (Body::ModelRequest(_), _) => self.used.model_calls += 1,
            (Body::ModelAnswer(r), _) => self.used.tokens += r.tokens.input + r.tokens.output,
            (Body::ModelResponse(r), _) => {
                self.used.tokens += r.tokens.input + r.tokens.output;
                self.retries = 0;
            }
            (Body::ModelRetry(r), _) => {
                self.used.tokens += r.tokens.as_ref().map_or(0, |t| t.input + t.output);
                self.retries += 1;
            }
            // All that a sub-agent spent, once it ended.
            (Body::AgentEnded(a), _) => {
                self.used.model_calls += a.model_calls;
                self.used.tokens += a.tokens.input + a.tokens.output;
            }
            // A model call is spent once it may run.
            (Body::CallState(s), Some(call))
                if s.state == CallState::Enforcing && *call == self.call_id("model") =>
            {
                self.used.model_calls += 1
            }
            _ => {}
        }
    }

    /// What it leaves of `budget`. Its time counts from its first event.
    fn left(&self, budget: &Budget) -> Budget {
        let mut used = self.used;
        used.wall_ms = now_ms().saturating_sub(self.started_ms);
        budget.left(&used)
    }

    /// The id of call `k` of this step, from 1 in the model's order, or
    /// `model` for the model call.
    fn call_id(&self, k: impl fmt::Display) -> CallId {
        CallId(format!("{}.{}.{k}", self.start, self.step))
    }
}

/// The most of one file of the workspace that the log keeps for the context
/// plugins.
const CONTEXT_FILE_BYTES: u64 = 64 << 10;

/// The same for a file that a pattern matches: of a skill, the log needs
/// only what it says of itself at its start.
pub const MATCHING_FILE_BYTES: u64 = 8 << 10;

/// The most files that one pattern matches.
pub const MATCHING_FILES: usize = 100;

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

/// What a running call's effects check: its grant is live in the turn,
/// and no stop is waiting. So a stop kills a running command and ends a
/// request, which the gateway checks while they run.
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
    /// How the model call of this step failed, if the model gave no whole
    /// reply, and about what the part that came took.
    failure: Option<(Failure, Option<Tokens>)>,
}

impl Run<'_> {
    /// Feeds `input` to the kernel's turn.
    fn on(&self, input: TurnInput) -> Result<Vec<Action>, Error> {
        Ok(lock(&self.turn).on(input)?)
    }
}

/// How a step starts.
enum StepStart {
    /// The calls the model proposed, in its order.
    Calls(Vec<Proposal>),
    /// The model call failed, and the next step tries again after this wait.
    Retry(Duration),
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
    /// What you allow in each conversation without asking, and the
    /// workspace it is about: from the log, as recovery found it, then as
    /// the loop logs it.
    allowed: Mutex<HashMap<ConversationId, (Allow, String)>>,
    /// The files of the workspace that each conversation's log has for the
    /// context plugins, kept as `allowed` is.
    files: Mutex<HashMap<ConversationId, HashSet<String>>>,
    /// The tools as the model sees them, and each tool's index by name.
    tool_list: String,
    tool_index: HashMap<String, usize>,
    /// See [`unanswered`](Self::unanswered).
    unanswered: Mutex<Option<Failure>>,
    /// The same of a sub-agent of the turn, if the provider was to blame.
    agent_unanswered: Arc<Mutex<Option<Failure>>>,
    /// For a sub-agent, the claims of the call that started it, which all
    /// its calls lie inside of (W3).
    within: Option<Claims>,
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
    /// [`Error::UnlimitedModelCalls`] for an unlimited `model_calls`,
    /// [`Error::NoAdapter`] if the model's adapter is not loaded, and
    /// [`Error::DuplicateTool`] if two tools have one name.
    pub fn new(
        plugins: Plugins,
        log: Arc<dyn LogStore + Send + Sync>,
        blobs: Arc<dyn BlobStore + Send + Sync>,
        gateway: Arc<Gateway>,
        config: Config,
    ) -> Result<AgentLoop, Error> {
        if Budget::is_limited(config.budget.cost_micro_usd) {
            return Err(Error::CostNotMetered);
        }
        if !Budget::is_limited(config.budget.model_calls) {
            return Err(Error::UnlimitedModelCalls);
        }
        plugins.check(&config.model.adapter)?;
        let mut tools = Vec::new();
        let mut tool_index = HashMap::new();
        for (i, t) in plugins.tools.iter().enumerate() {
            let s = t.plugin.spec();
            tools.push(
                json!({"name": s.name, "description": s.description, "parameters": s.parameters}),
            );
            tool_index.insert(s.name.clone(), i);
        }
        Ok(AgentLoop {
            plugins,
            log,
            blobs,
            gateway,
            config,
            fences: HashMap::new(),
            open: HashMap::new(),
            allowed: Mutex::default(),
            files: Mutex::default(),
            tool_list: Value::from(tools).to_string(),
            tool_index,
            unanswered: Mutex::default(),
            agent_unanswered: Arc::default(),
            within: None,
        })
    }

    /// Runs one turn of `c`: the one recovery found open, or else a new one
    /// on the messages in `inbox`. Returns how it ended, or `None` if there
    /// was nothing to do. Takes the conversation's lease, and recovers it
    /// first, on first use.
    ///
    /// It blocks until the turn ends: it waits for the model's reply, and an
    /// ask waits for your answer. From async code, call it on a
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
                // Wake: what you allow lands first, then the queued
                // messages open the turn. A message not logged goes back
                // to the inbox. A stop before them came after the last
                // turn ended.
                self.allow(c, inbox, None)?;
                let messages = inbox.take_messages();
                let mut open = None;
                for (k, text) in messages.iter().enumerate() {
                    match self.wake(c, text) {
                        Ok(e) => {
                            open.get_or_insert_with(|| Open::new(&e));
                        }
                        Err(e) => {
                            inbox.put_back(
                                messages[k..]
                                    .iter()
                                    .cloned()
                                    .map(InboxItem::Message)
                                    .collect(),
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
        *lock(&self.unanswered) = None;
        *lock(&self.agent_unanswered) = None;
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
        inbox.take(|i| matches!(i, InboxItem::Answer(..)));
        Ok(Some(reason))
    }

    /// How the last model call of the last turn failed, if it did: it gave no
    /// reply that could be used, whatever its status. One that you stopped
    /// failed too, unless the model had begun to stream its reply.
    ///
    /// An outage that ended a sub-agent stays, whatever came after it: the
    /// turn went on without the answer.
    pub fn unanswered(&self) -> Option<Failure> {
        lock(&self.agent_unanswered).or(*lock(&self.unanswered))
    }

    /// Logs what you allow that is still in the inbox, outside a turn: for
    /// a handle that closes, so that none is lost. Without the lease it
    /// logs nothing.
    pub fn log_allowed(&mut self, c: &ConversationId, inbox: &Inbox) -> Result<(), Error> {
        if !self.fences.contains_key(c) {
            return Ok(());
        }
        self.allow(c, inbox, None).map(drop)
    }

    /// Logs what you allow, in the order you sent it, and returns where it
    /// ends, if you sent any. What is not logged goes back to the inbox.
    fn allow(
        &self,
        c: &ConversationId,
        inbox: &Inbox,
        mut open: Option<&mut Open>,
    ) -> Result<Option<(Allow, String)>, Error> {
        let sent = inbox.take_map(|i| match i {
            InboxItem::Allow(a) => Some(*a),
            _ => None,
        });
        for (k, &allow) in sent.iter().enumerate() {
            let body = Body::InputAllow(types::InputAllow { allow });
            let logged = match open.as_deref_mut() {
                Some(open) => self.log(c, open, None, By::Kernel, body),
                None => self.append(c, None, By::Kernel, body),
            };
            if let Err(e) = logged {
                inbox.put_back(sent[k..].iter().copied().map(InboxItem::Allow).collect());
                return Err(e);
            }
            lock(&self.allowed).entry(c.clone()).or_default().0 = allow;
        }
        Ok((!sent.is_empty()).then(|| lock(&self.allowed)[c].clone()))
    }

    fn wake(&self, c: &ConversationId, text: &str) -> Result<Event, Error> {
        let message = self.blobs.put(text.as_bytes())?;
        self.append(
            c,
            None,
            By::Kernel,
            Body::InputUser(types::InputBody { message }),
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
        let mut allowed = (Allow::Ask, String::new());
        let mut files = HashSet::new();
        // The sub-agent that ran, and the call that waited for it.
        let mut agent: Option<(Option<CallId>, ConversationId)> = None;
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
                match &e.body {
                    Body::ConversationStarted(s) => allowed.1 = s.workspace.clone(),
                    Body::InputAllow(a) => allowed.0 = a.allow,
                    Body::ContextFiles(f) => {
                        files.extend(f.files.iter().map(|f| f.path.clone()));
                        files.extend(f.patterns.iter().cloned());
                    }
                    Body::AgentStarted(a) => agent = Some((e.call.clone(), a.conversation.clone())),
                    Body::AgentEnded(_) => agent = None,
                    _ => {}
                }
                match (&e.body, &e.call) {
                    (Body::CallProposed(_), Some(call)) => unfinished.push(call.clone()),
                    (Body::CallResult(_), Some(call)) => unfinished.retain(|u| u != call),
                    (Body::CallState(s), Some(call)) if s.state.is_final() => {
                        unfinished.retain(|u| u != call)
                    }
                    _ => {}
                }
            }
        }
        lock(&self.allowed).insert(c.clone(), allowed);
        lock(&self.files).insert(c.clone(), files);
        if open.is_none() && unfinished.is_empty() {
            return Ok(false);
        }
        self.state(c, ConversationState::Recovering)?;
        // What it spent counts in the turn, as if it had ended before the
        // crash.
        if let Some((call, id)) = agent {
            let ended = sub_agent::ended(&*self.log, id, EndReason::Failed)?;
            let e = self.append(c, call, By::Kernel, Body::AgentEnded(ended))?;
            if let Some(o) = &mut open {
                o.observe(&e);
            }
        }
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
        let mut turn = Turn::new(c.clone(), start, self.config.gate, now_ms());
        if let Some((allow, workspace)) = lock(&self.allowed).get(c) {
            turn.allow(*allow, workspace);
        }
        let mut run = Run {
            c,
            inbox,
            turn: Arc::new(Mutex::new(turn)),
            calls: HashMap::new(),
            checks: Checks::default(),
            open,
            reply: None,
            failure: None,
        };
        loop {
            // A step boundary: a stop ends the turn, and steers land (L5).
            // A steer not logged goes back to the inbox.
            if !inbox.take(|i| *i == InboxItem::Stop).is_empty() {
                return Ok((EndReason::StoppedByYou, None));
            }
            let steers = inbox.take_map(|i| match i {
                InboxItem::Steer(text) => Some(text.clone()),
                _ => None,
            });
            for (k, text) in steers.iter().enumerate() {
                if let Err(e) = self.steer(&mut run, text) {
                    inbox.put_back(steers[k..].iter().cloned().map(InboxItem::Steer).collect());
                    return Err(e);
                }
            }
            if let Some((allow, workspace)) = self.allow(c, inbox, Some(&mut run.open))? {
                lock(&run.turn).allow(allow, &workspace);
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
                StepStart::Retry(wait) => {
                    if inbox.stopped(Instant::now() + wait) {
                        return Ok((EndReason::StoppedByYou, None));
                    }
                    continue;
                }
                StepStart::End(reason, error) => return Ok((reason, error)),
            };
            // Schedule, gate, execute, commit: the kernel says what to do.
            let made_calls = !proposals.is_empty();
            if made_calls {
                let actions = run.on(TurnInput::Propose(proposals))?;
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
        let body = Body::InputSteer(types::InputBody { message });
        self.log(run.c, &mut run.open, None, By::Kernel, body)
    }

    /// Reads the files that the context plugins ask for and the log does not
    /// have, and logs them: a view is a function of the log
    /// (I2), so what the model saw of a file stays when the file changes.
    fn load_files(&self, run: &mut Run) -> Result<(), Error> {
        let mut paths: Vec<String> = Vec::new();
        {
            let files = lock(&self.files);
            let logged = files.get(run.c);
            for path in self.plugins.context.iter().flat_map(|p| p.plugin.files()) {
                if !paths.contains(path) && !logged.is_some_and(|l| l.contains(path)) {
                    paths.push(path.clone());
                }
            }
        }
        if paths.is_empty() {
            return Ok(());
        }
        let workspace = lock(&self.allowed)
            .get(run.c)
            .map_or_else(String::new, |(_, workspace)| workspace.clone());
        let mut files = Vec::new();
        let (patterns, exact): (Vec<String>, Vec<String>) = paths
            .iter()
            .cloned()
            .partition(|p| p.starts_with("~/") || p.split('/').any(|part| part == "*"));
        for path in &exact {
            let mut file = types::ContextFile {
                path: path.clone(),
                real: None,
                content: None,
                left_out: 0,
                error: None,
            };
            match self
                .gateway
                .workspace_file(&workspace, path, CONTEXT_FILE_BYTES)
            {
                Ok(Some((data, left_out))) if !is_text(&data, left_out > 0) => {
                    file.error = Some(format!("{path} is not UTF-8 text"));
                }
                Ok(Some((data, left_out))) => {
                    file.content = Some(self.blobs.put(&data)?);
                    file.left_out = left_out;
                }
                Ok(None) => {}
                Err(e) => file.error = Some(e.to_string()),
            }
            files.push(file);
        }
        for pattern in &patterns {
            self.load_matching(&workspace, pattern, &mut files)?;
        }
        let body = Body::ContextFiles(types::ContextFiles { files, patterns });
        self.log(run.c, &mut run.open, None, By::Kernel, body)?;
        lock(&self.files)
            .entry(run.c.clone())
            .or_default()
            .extend(paths);
        Ok(())
    }

    /// Adds to `files` those that `pattern` matches.
    fn load_matching(
        &self,
        workspace: &str,
        pattern: &str,
        files: &mut Vec<types::ContextFile>,
    ) -> Result<(), Error> {
        let failed = |path: &str, error: String| types::ContextFile {
            path: path.into(),
            real: None,
            content: None,
            left_out: 0,
            error: Some(error),
        };
        let (limit, most) = (MATCHING_FILE_BYTES, MATCHING_FILES);
        let found = match self.gateway.matching_files(workspace, pattern, limit, most) {
            Ok(found) => found,
            Err(e) => {
                files.push(failed(pattern, e.to_string()));
                return Ok(());
            }
        };
        for file in found.files {
            let path = file.path;
            files.push(match file.read {
                Ok(start) if !is_text(&start.data, start.left_out > 0) => {
                    failed(&path, format!("{path} is not UTF-8 text"))
                }
                Ok(start) => types::ContextFile {
                    path,
                    real: Some(start.real),
                    content: Some(self.blobs.put(&start.data)?),
                    left_out: start.left_out,
                    error: None,
                },
                Err(e) => failed(&path, e.to_string()),
            });
        }
        if found.more {
            files.push(failed(
                pattern,
                format!("only the first {most} files that match {pattern} are read"),
            ));
        }
        Ok(())
    }

    /// Starts a step: assembles the context, runs the model call through
    /// the gate, and proposes the calls it parsed.
    fn start_step(&self, run: &mut Run) -> Result<StepStart, Error> {
        self.load_files(run)?;
        let (req, http) = match self.assemble(run.c)? {
            Ok(assembled) => assembled,
            Err(error) => return Ok(StepStart::End(EndReason::Failed, Some(error))),
        };
        // The call claims its URL's host as the gateway reads it.
        let host = match gateway::host_key(&http.url) {
            Ok(host) => host,
            Err(e) => {
                let error = format!("the model's URL can't be used: {e}");
                return Ok(StepStart::End(EndReason::Failed, Some(error)));
            }
        };
        if self.call_model(run, &req, http, host)? {
            return Ok(StepStart::End(EndReason::StoppedByYou, None));
        }
        // The model call's final state says why it did not end Done.
        let failure = run.failure.take();
        let Some((response, calls)) = run.reply.take() else {
            return match failure {
                Some((failure, tokens)) => self.retry(run, failure, tokens),
                None => Ok(StepStart::End(EndReason::Failed, None)),
            };
        };
        let by = self.adapter().by();
        let body = Body::ModelResponse(response);
        self.log(run.c, &mut run.open, None, by, body)?;
        Ok(StepStart::Calls(self.propose(run, calls)?))
    }

    /// Asks the kernel whether the model is called again after `failure`,
    /// and logs the wait before it starts. `tokens` is what a part of a reply
    /// took.
    fn retry(
        &self,
        run: &mut Run,
        failure: Failure,
        tokens: Option<Tokens>,
    ) -> Result<StepStart, Error> {
        let (settings, tried) = (&self.config.retry, run.open.retries + 1);
        let random = RandomState::new().hash_one(tried);
        let mut left = self.left(run);
        let took = tokens.as_ref().map_or(0, |t| t.input + t.output);
        left.tokens = left.tokens.saturating_sub(took);
        let wait = kernel::retry(settings, &failure, tried, &left, random);
        let Some(wait_ms) = wait else {
            return Ok(StepStart::End(EndReason::Failed, None));
        };
        let body = Body::ModelRetry(types::ModelRetry {
            status: failure.status,
            wait_ms,
            tokens,
        });
        self.log(run.c, &mut run.open, None, By::Kernel, body)?;
        Ok(StepStart::Retry(Duration::from_millis(wait_ms)))
    }

    /// Builds the messages of a model request, with the context plugins'
    /// views, checks them, and encodes the request with the adapter. `Err`
    /// says why a plugin failed or the messages are wrong.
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
                Ok(view) if view.is_empty() => {}
                Ok(view) => views.push(view),
                Err(crash) => {
                    let name = &p.name;
                    return Ok(Err(format!("the context plugin `{name}` crashed: {crash}")));
                }
            }
        }
        let builder = &self.plugins.messages;
        let name = &builder.name;
        let built = builder
            .plugin
            .build(c, at, self.config.context_tokens, &views.join("\n\n"));
        let messages = match built {
            Ok(Ok(messages)) => messages,
            Ok(Err(e)) => return Ok(Err(format!("the messages plugin `{name}` failed: {e}"))),
            Err(crash) => {
                return Ok(Err(format!(
                    "the messages plugin `{name}` crashed: {crash}"
                )));
            }
        };
        if let Err(e) = check::messages(&messages) {
            return Ok(Err(format!(
                "the messages plugin `{name}` built wrong messages: {e}"
            )));
        }
        let req = ModelRequest {
            model: m.name.clone(),
            messages,
            tools: self.tool_list.clone(),
            max_tokens: m.max_tokens,
            effort: m.effort.clone(),
            streaming: m.stream,
        };
        Ok(encode(adapter, m, &req).map(|http| (req, http)))
    }

    /// Proposes the model call that sends `http`, claiming to read `host`,
    /// and drives it through the gate. Returns whether you stopped the turn.
    fn call_model(
        &self,
        run: &mut Run,
        req: &ModelRequest,
        http: HttpRequest,
        host: String,
    ) -> Result<bool, Error> {
        // The model call is a call like any other: logged, gated, then run.
        let args = record(req);
        let claims = Claims {
            reads: vec![host],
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
        let actions = run.on(TurnInput::Propose(vec![proposal]))?;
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
                    run.on(TurnInput::Durable(e.seq))?
                }
                Action::CollectVotes(id) => {
                    let votes = self.votes(run, &id)?;
                    let mut t = lock(&run.turn);
                    // The time now, so an ask's deadline counts from it.
                    let mut out = t.on(TurnInput::Tick { now_ms: now_ms() })?;
                    out.extend(t.on(TurnInput::Voted(id, votes))?);
                    out
                }
                Action::AskUser(id) => match self.ask(run, id)? {
                    Some(out) => out,
                    None => {
                        stopped = true;
                        run.on(TurnInput::Stop)?
                    }
                },
                Action::Run(grant) => {
                    let id = grant.call().clone();
                    run.checks.may_run(&id)?;
                    let result = self.execute(run, grant)?;
                    run.checks.ran(&id);
                    // A stop that came while a call ran ended what it ran:
                    // take it, so the call ends Cancelled, not Failed.
                    let mut out = Vec::new();
                    if !run.inbox.take(|i| *i == InboxItem::Stop).is_empty() {
                        stopped = true;
                        out = run.on(TurnInput::Stop)?;
                    }
                    out.extend(run.on(TurnInput::Finished(id, result))?);
                    out
                }
            };
            queue.extend(more);
        }
        Ok(stopped)
    }

    /// Every policy's vote on a call, each one logged. Each votes on the
    /// log as it was when the call began to be decided, so none reads the
    /// vote of another (I4). The model call goes to the host you
    /// configured, so only the kernel's base decides it. A tool that is not
    /// loaded is denied by the kernel, so you are never asked about it. So
    /// is one of a sub-agent that leaves the claims of the call that started
    /// it (W3).
    fn votes(&self, run: &mut Run, id: &CallId) -> Result<Vec<Vote>, Error> {
        let call = &run.calls[id];
        let outside = |w: &Claims| !kernel::within(&call.claims, w);
        let denied = match call.target {
            Target::Model(_) => return Ok(Vec::new()),
            Target::Unknown => Some(format!("no tool is named `{}`", call.tool)),
            Target::Tool(_) if self.within.as_ref().is_some_and(outside) => {
                Some("a sub-agent may do only what the call that started it may".into())
            }
            Target::Tool(_) => None,
        };
        if denied.is_some() {
            let vote = types::CallVote {
                vote: Vote::Deny,
                reason: denied,
            };
            let body = Body::CallVote(vote);
            self.log(run.c, &mut run.open, Some(id.clone()), By::Kernel, body)?;
            return Ok(vec![Vote::Deny]);
        }
        let at = self.log.head(run.c)?;
        let mut votes = Vec::new();
        for p in &self.plugins.policies {
            let v = p
                .plugin
                .vote(run.c, at, id, &call.tool, &call.args, &call.claims);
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
        let state = lock(&run.turn).state(&id);
        let deadline_ms = match state {
            Some(State::Asking { deadline_ms }) => deadline_ms,
            _ => 0,
        };
        let until = Instant::now() + Duration::from_millis(deadline_ms.saturating_sub(now_ms()));
        let pick = |i: &InboxItem| match i {
            InboxItem::Stop => true,
            InboxItem::Answer(call, _) => *call == id,
            _ => false,
        };
        let actions = match run.inbox.wait(pick, until) {
            Some(InboxItem::Stop) => return Ok(None),
            Some(InboxItem::Answer(_, answer)) => {
                // The time first: an answer taken after the deadline is too
                // late, and the ask expires instead (V2).
                let mut out = run.on(TurnInput::Tick { now_ms: now_ms() })?;
                if matches!(lock(&run.turn).state(&id), Some(State::Asking { .. })) {
                    let answer = match answer {
                        UserAnswer::Allow => Answer::Allow,
                        UserAnswer::Deny => Answer::Deny,
                        // The request was encoded before the ask, so an
                        // edit could not change what is sent: deny it.
                        UserAnswer::Edit(_)
                            if matches!(run.calls[&id].target, Target::Model(_)) =>
                        {
                            Answer::Deny
                        }
                        UserAnswer::Edit(args) => {
                            let call = run.calls.get_mut(&id).expect("an asking call is known");
                            let claims = self.declare(run.c, &call.target, &args);
                            call.claims = claims.clone().unwrap_or_else(kernel::undeclared);
                            call.args = args;
                            let args = self.blobs.put(call.args.as_bytes())?;
                            Answer::Edit { args, claims }
                        }
                    };
                    out.extend(run.on(TurnInput::Answered(id, answer))?);
                }
                out
            }
            // No answer by the deadline: the ask expires (V2).
            _ => run.on(TurnInput::Tick {
                now_ms: now_ms().max(deadline_ms),
            })?,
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
        let live = Arc::new(Running {
            turn: run.turn.clone(),
            inbox: run.inbox.clone(),
        });
        match &call.target {
            Target::Tool(i) => {
                let tool = &self.plugins.tools[*i];
                let asker = Arc::new(Asker {
                    c: run.c.clone(),
                    fence: self.fences[run.c],
                    tool: tool.by(),
                    log: self.log.clone(),
                    blobs: self.blobs.clone(),
                    gateway: self.gateway.clone(),
                    plugins: self.plugins.clone(),
                    config: self.config.clone(),
                    allowed: lock(&self.allowed)[run.c].clone(),
                    nested: self.within.is_some(),
                    unanswered: self.agent_unanswered.clone(),
                    live: live.clone(),
                    asked: Mutex::new((run.open.clone(), None)),
                });
                let ran = tool.plugin.invoke(
                    run.c,
                    &call.args,
                    &self.gateway,
                    live,
                    asker.clone(),
                    grant,
                );
                let (open, broken) = &mut *lock(&asker.asked);
                run.open = open.clone();
                if let Some(e) = broken.take() {
                    return Err(e);
                }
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
                let key = self.config.model.key.as_ref();
                let adapter = &self.adapter().plugin;
                let began = Cell::new(false);
                let (sent, came) = (req.body.len(), Cell::new(0));
                let read = |events| {
                    began.set(true);
                    let piece = piece(adapter, events)?;
                    came.set(came.get() + piece.text.len() + piece.reasoning.len());
                    Ok(piece)
                };
                let about = |bytes: usize| u64::try_from(bytes).unwrap_or(u64::MAX).div_ceil(4);
                // Of a reply that broke off.
                let took = || {
                    Some(Tokens {
                        input: about(sent),
                        output: about(came.get()),
                        reasoning: 0,
                    })
                };
                // Until there is a reply that can be used.
                let mut failure = Failure {
                    status: None,
                    retry_after_ms: None,
                };
                *lock(&self.unanswered) = Some(failure);
                let resp = match self.gateway.model(&*live, &grant, &left, req, key, &read) {
                    Ok(resp) => resp,
                    Err(e) => {
                        run.failure = match e {
                            GatewayError::NoResponse(_) => Some((failure, None)),
                            GatewayError::BrokeOff(_) => Some((failure, took())),
                            _ => None,
                        };
                        if began.get() && run.inbox.stopping() {
                            *lock(&self.unanswered) = None;
                        }
                        return Ok(Err(e.to_string()));
                    }
                };
                failure.status = Some(resp.status);
                *lock(&self.unanswered) = Some(failure);
                if !(200..300).contains(&resp.status) {
                    failure.retry_after_ms = retry_after_ms(&resp.headers, SystemTime::now());
                    run.failure = Some((failure, None));
                }
                let reply = match adapter.decode(&resp.into()) {
                    Ok(Ok(reply)) => reply,
                    Ok(Err(e)) => {
                        if let Some(status) = broke_off(&e) {
                            failure.status = status;
                            *lock(&self.unanswered) = Some(failure);
                            run.failure = Some((failure, took()));
                        }
                        return Ok(Err(e));
                    }
                    Err(crash) => return Ok(Err(format!("the model adapter crashed: {crash}"))),
                };
                // Parse: a reply whose calls can't be read fails the call.
                let (calls, parsed) = match parse_calls(&reply.tool_calls) {
                    Ok(calls) => calls,
                    Err(e) => return Ok(Err(e)),
                };
                let mut text = json!({"content": reply.content, "tool_calls": calls});
                if !reply.echo.is_empty() {
                    match serde_json::from_str::<Value>(&reply.echo) {
                        Ok(echo) => text["echo"] = echo,
                        Err(e) => {
                            return Ok(Err(format!("the model adapter's echo is not JSON: {e}")));
                        }
                    }
                }
                let text = text.to_string();
                let output = self.blobs.put(text.as_bytes())?;
                let model = &self.config.model.name;
                let response = response(&*self.blobs, model, output.clone(), &reply)?;
                run.reply = Some((response, parsed));
                *lock(&self.unanswered) = None;
                Ok(Ok(ToolOutput {
                    output,
                    retention: Retention::Summarizable,
                }))
            }
            Target::Unknown => Ok(Err(format!("no tool is named `{}`", call.tool))),
        }
    }

    /// The model's adapter, which `new` found loaded.
    fn adapter(&self) -> &LoadedPlugin<ModelAdapter> {
        &self.plugins.models[&self.config.model.adapter]
    }

    /// What is left of the turn's budget. Its time counts from its first
    /// event, so a turn resumed after a crash keeps the time it spent.
    fn left(&self, run: &Run) -> Budget {
        run.open.left(&self.config.budget)
    }

    fn append(
        &self,
        c: &ConversationId,
        call: Option<CallId>,
        by: By,
        body: Body,
    ) -> Result<Event, Error> {
        let draft = EventDraft {
            ts: Timestamp::from_ms(now_ms()),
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

/// Answers the questions that one call of a tool asks the model, and runs
/// its sub-agents.
struct Asker {
    c: ConversationId,
    fence: Fence,
    tool: By,
    log: Arc<dyn LogStore + Send + Sync>,
    blobs: Arc<dyn BlobStore + Send + Sync>,
    gateway: Arc<Gateway>,
    plugins: Plugins,
    config: Config,
    /// What you allow in the conversation, and its workspace.
    allowed: (Allow, String),
    /// The conversation is a sub-agent's.
    nested: bool,
    /// Where the outage of a sub-agent goes.
    unanswered: Arc<Mutex<Option<Failure>>>,
    live: Arc<Running>,
    /// The turn with what the call spent on them, and why something could
    /// not be logged, which ends the turn.
    asked: Mutex<(Open, Option<Error>)>,
}

impl SideModel for Asker {
    fn ask(&self, g: &Grant, instructions: &str, text: &str) -> Result<String, String> {
        let (open, broken) = &mut *lock(&self.asked);
        self.answer(open, g, instructions, text)
            .unwrap_or_else(|e| {
                let why = e.to_string();
                *broken = Some(e);
                Err(why)
            })
    }

    fn run_agent(&self, g: &Grant, task: &str, tools: &[String]) -> Result<String, String> {
        let (open, broken) = &mut *lock(&self.asked);
        self.delegate(open, g, task, tools).unwrap_or_else(|e| {
            let why = e.to_string();
            *broken = Some(e);
            Err(why)
        })
    }
}

impl Asker {
    /// Logs the question, sends it, and logs the answer.
    fn answer(
        &self,
        open: &mut Open,
        g: &Grant,
        instructions: &str,
        text: &str,
    ) -> Result<Result<String, String>, Error> {
        // Before it is logged, which spends a model call (L4).
        let left = open.left(&self.config.budget);
        if left.is_spent() {
            return Ok(Err("the turn's budget is spent".into()));
        }
        let m = &self.config.model;
        let adapter = &self.plugins.models[&m.adapter];
        let messages = json!([
            {"role": "system", "content": instructions},
            {"role": "user", "content": text},
        ]);
        let req = ModelRequest {
            model: m.name.clone(),
            messages: messages.to_string(),
            tools: "[]".into(),
            max_tokens: m.max_tokens,
            effort: m.effort.clone(),
            streaming: m.stream,
        };
        let http = match encode(adapter, m, &req) {
            Ok(http) => http,
            Err(e) => return Ok(Err(e)),
        };
        let request = types::ModelRequest {
            model: m.name.clone(),
            request: self.blobs.put(record(&req).as_bytes())?,
        };
        self.append(open, g, self.tool.clone(), Body::ModelRequest(request))?;
        // Nothing of the answer is shown as it comes: it is not the agent's.
        let read = |events| {
            piece(&adapter.plugin, events).map(|p| Piece {
                text: String::new(),
                reasoning: String::new(),
                keep: p.keep,
            })
        };
        let key = m.key.as_ref();
        let resp = match self
            .gateway
            .side_model(&*self.live, g, &left, http, key, &read)
        {
            Ok(resp) => resp,
            Err(e) => return Ok(Err(e.to_string())),
        };
        let reply = match adapter.plugin.decode(&resp.into()) {
            Ok(Ok(reply)) => reply,
            Ok(Err(e)) => return Ok(Err(e)),
            Err(crash) => return Ok(Err(format!("the model adapter crashed: {crash}"))),
        };
        let content = json!({"content": reply.content, "tool_calls": []}).to_string();
        let output = self.blobs.put(content.as_bytes())?;
        let answer = response(&*self.blobs, &m.name, output, &reply)?;
        self.append(open, g, adapter.by(), Body::ModelAnswer(answer))?;
        Ok(match reply.content.trim() {
            "" => Err("the model gave no text".into()),
            _ => Ok(reply.content),
        })
    }

    fn append(&self, open: &mut Open, g: &Grant, by: By, body: Body) -> Result<(), Error> {
        let draft = EventDraft {
            ts: Timestamp::from_ms(now_ms()),
            call: Some(g.call().clone()),
            cand: None,
            by,
            body,
        };
        open.observe(&self.log.append(&self.c, draft, self.fence)?);
        Ok(())
    }
}

/// `req` as the log keeps it.
fn record(req: &ModelRequest) -> String {
    json!({
        "model": req.model,
        "messages": req.messages,
        "tools": req.tools,
        "max_tokens": req.max_tokens,
        "effort": req.effort,
        "stream": req.streaming,
    })
    .to_string()
}

/// The HTTP request that sends `req` to `m`. `Err` says why the adapter
/// made none.
fn encode(
    adapter: &LoadedPlugin<ModelAdapter>,
    m: &Model,
    req: &ModelRequest,
) -> Result<HttpRequest, String> {
    let name = &adapter.name;
    let mut http: HttpRequest = match adapter.plugin.encode(req) {
        Ok(Ok(http)) => http.into(),
        Ok(Err(e)) => return Err(format!("the model adapter `{name}` failed: {e}")),
        Err(crash) => return Err(format!("the model adapter `{name}` crashed: {crash}")),
    };
    if let Some(url) = &m.url {
        http.url.clone_from(url);
    }
    Ok(http)
}

/// Whether `error`, of an adapter's `decode`, says that only a part of the
/// reply came, in the words that the WIT gives, and the status it names.
fn broke_off(error: &str) -> Option<Option<u16>> {
    let how = error.strip_prefix("the reply broke off ")?;
    if how.starts_with("halfway") {
        return Some(None);
    }
    let status = how.strip_prefix("with status ")?;
    let status = status.split(|c: char| !c.is_ascii_digit()).next()?;
    status.parse().ok().map(Some)
}

/// What the adapter makes of some events of a streamed reply.
fn piece(adapter: &ModelAdapter, events: Vec<String>) -> Result<Piece, String> {
    match adapter.piece(&events) {
        Ok(Ok(p)) => Ok(Piece {
            text: p.content,
            reasoning: p.reasoning,
            keep: p.keep,
        }),
        Ok(Err(e)) => Err(e),
        Err(crash) => Err(format!("the model adapter crashed: {crash}")),
    }
}

/// The event body of `reply`, whose text is in the blob `response`.
fn response(
    blobs: &dyn BlobStore,
    model: &str,
    response: BlobRef,
    reply: &ModelResponse,
) -> Result<types::ModelResponse, Error> {
    let reasoning = match reply.reasoning.as_str() {
        "" => None,
        text => Some(blobs.put(text.as_bytes())?),
    };
    Ok(types::ModelResponse {
        model: model.into(),
        response,
        tokens: Tokens {
            input: reply.input_tokens.into(),
            output: reply.output_tokens.into(),
            reasoning: reply.reasoning_tokens.into(),
        },
        reasoning,
    })
}

/// Whether `data`, the start of a file or all of it, is text that a prompt
/// can hold as it is. With `cut`, its last character may be split.
fn is_text(data: &[u8], cut: bool) -> bool {
    let utf8 = match std::str::from_utf8(data) {
        Ok(_) => true,
        Err(e) => cut && e.error_len().is_none(),
    };
    utf8 && !data.contains(&0)
}

fn now_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// How long after `now` a `Retry-After` header says to wait: it has a number
/// of seconds or a date.
fn retry_after_ms(headers: &[(String, String)], now: SystemTime) -> Option<u64> {
    let (_, value) = headers.iter().find(|(name, _)| name == "retry-after")?;
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds.saturating_mul(1000));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    let wait = at.duration_since(now).unwrap_or_default();
    u64::try_from(wait.as_millis()).ok()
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

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::{is_text, parse_calls, retry_after_ms};

    #[test]
    fn a_text_may_be_cut_in_a_character_but_holds_no_other_bytes() {
        let e = "é".as_bytes();
        for (data, cut, text) in [
            (e, false, true),
            (&e[..1], true, true),
            (&e[..1], false, false),
            // Latin-1, then UTF-16.
            (b"\xe9t\xe9", true, false),
            (b"U\0s\0e\0", false, false),
        ] {
            assert_eq!(is_text(data, cut), text, "{data:?} {cut}");
        }
    }

    #[test]
    fn retry_after_is_a_number_of_seconds_or_a_date() {
        // A second before the date below.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_445_412_479);
        let wait = |value: &str| retry_after_ms(&[("retry-after".into(), value.into())], now);
        assert_eq!(wait("8"), Some(8000));
        assert_eq!(wait("0"), Some(0));
        assert_eq!(wait(&u64::MAX.to_string()), Some(u64::MAX));
        assert_eq!(wait("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1000));
        // One that has passed.
        assert_eq!(wait("Wed, 21 Oct 2015 07:00:00 GMT"), Some(0));
        assert_eq!(wait("soon"), None);
        assert_eq!(retry_after_ms(&[], now), None);
    }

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
}
