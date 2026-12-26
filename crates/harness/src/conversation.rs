//! A handle on one conversation, and the worker that runs its turns.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};

use agent_loop::{AgentLoop, Config, Inbox, InboxItem, UserAnswer};
use event_log::{BlobStore, Content, LogStore, Subscription};
use gateway::{Gateway, Pipe, SandboxBackend};
use kernel::Budget;
use types::{Allow, BlobRef, Body, CallId, CallState, ConversationId, ConversationState, Seq};

use crate::Error;
use crate::harness::Shared;

/// Events read from the log at a time.
const PAGE: u32 = 1024;

/// A piece of what a call puts out while it runs: what a command prints,
/// or the text and the reasoning a model writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub pipe: Pipe,
    pub bytes: Vec<u8>,
}

/// A handle on one conversation. The conversation itself is its log, so it
/// outlives the handle.
///
/// The first [`send`](Self::send), [`steer`](Self::steer) or
/// [`answer`](Self::answer) takes the conversation's lease and starts a
/// worker thread that runs its turns. Dropping the handle stops the turn
/// that runs, waits for the worker to end, and gives up the lease.
pub struct Conversation {
    id: ConversationId,
    shared: Arc<Shared>,
    config: Config,
    gateway: Arc<Gateway>,
    inbox: Inbox,
    running: Arc<Mutex<Running>>,
    worker: Mutex<Option<Worker>>,
}

/// What the worker shares with the handle and the gateway's tap.
#[derive(Default)]
struct Running {
    /// A turn may be running.
    busy: bool,
    /// The handle is being dropped: start no more turns.
    closing: bool,
    /// The streams of the calls since the last message was sent.
    streams: HashMap<CallId, Feed>,
}

/// What a call puts out, on its way to who asks for its stream.
enum Feed {
    /// Nobody asked yet: what it put out so far, for the first who does.
    Kept(Vec<Chunk>),
    /// Who gets what it puts out next.
    Live(Vec<Sender<Chunk>>),
}

struct Worker {
    wake: Sender<()>,
    thread: JoinHandle<Option<agent_loop::Error>>,
}

impl Conversation {
    pub(crate) fn new(
        shared: Arc<Shared>,
        id: ConversationId,
        sandbox: Box<dyn SandboxBackend>,
        budget: Budget,
    ) -> Result<Conversation, Error> {
        let running = Arc::new(Mutex::new(Running::default()));
        let tapped = running.clone();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let gateway = Gateway::new(sandbox, Box::new(shared.secrets.clone()))?
            .with_home(home.as_deref())
            .with_tap(Box::new(move |call, pipe, bytes| {
                let chunk = Chunk {
                    pipe,
                    bytes: bytes.to_vec(),
                };
                let mut running = lock(&tapped);
                let feed = running.streams.entry(call.clone());
                match feed.or_insert_with(|| Feed::Kept(Vec::new())) {
                    Feed::Kept(kept) => kept.push(chunk),
                    Feed::Live(to) => to.retain(|s| s.send(chunk.clone()).is_ok()),
                }
            }));
        let mut config = shared.config.clone();
        config.budget = budget;
        Ok(Conversation {
            id,
            shared,
            config,
            gateway: Arc::new(gateway),
            inbox: Inbox::default(),
            running,
            worker: Mutex::new(None),
        })
    }

    pub fn id(&self) -> &ConversationId {
        &self.id
    }

    /// Starts the worker now, and not at the first message: it takes the
    /// lease and recovers the conversation. Who has another version to
    /// go back to learns here that this one can't run the conversation.
    pub fn start(&self) -> Result<(), Error> {
        self.worker().map(drop)
    }

    /// Queues a message. It opens the next turn, once the one that runs
    /// has ended. It is logged only then, so a message still queued when the
    /// handle is dropped is lost.
    pub fn send(&self, text: &str) -> Result<(), Error> {
        let wake = self.worker()?;
        // What was kept for the streams nobody asked for is dropped.
        lock(&self.running)
            .streams
            .retain(|_, feed| matches!(feed, Feed::Live(_)));
        self.inbox.send(InboxItem::Message(text.into()));
        let _ = wake.send(());
        Ok(())
    }

    /// Queues a steer. It lands at the next step boundary (L5).
    pub fn steer(&self, text: &str) -> Result<(), Error> {
        self.worker()?;
        self.inbox.send(InboxItem::Steer(text.into()));
        Ok(())
    }

    /// What the conversation may do from now on without asking you: an
    /// answer you give in advance to every ask it covers. A deny stays a
    /// deny. It is logged as `input.allow` at once if no turn runs, else at
    /// the next step boundary, and at the latest when the handle is
    /// dropped. It lasts until you change it, across turns and resumes.
    pub fn allow(&self, allow: Allow) -> Result<(), Error> {
        let wake = self.worker()?;
        self.inbox.send(InboxItem::Allow(allow));
        let _ = wake.send(());
        Ok(())
    }

    /// Answers the call's ask. Fails unless the call is asking (V1); an
    /// answer that comes after the ask's deadline is too late, and the
    /// call is refused (V2).
    pub fn answer(&self, call: &CallId, answer: UserAnswer) -> Result<(), Error> {
        self.worker()?;
        if self.call_state(call)? != Some(CallState::Asking) {
            return Err(Error::NotAsking(call.clone()));
        }
        self.inbox.send(InboxItem::Answer(call.clone(), answer));
        Ok(())
    }

    /// Stops the turn this handle runs: it ends at the next step boundary
    /// or ask, and a running command, a request to the model or the wait
    /// before the next one ends at once (C5, V5). A handle that runs
    /// nothing has nothing to stop.
    pub fn stop(&self) -> Result<(), Error> {
        if lock(&self.worker).is_some() {
            self.inbox.send(InboxItem::Stop);
        }
        Ok(())
    }

    /// Every event from seq `from` on: the stored ones, then each one this
    /// harness appends (O1–O3). To resume, pass the last seq you saw plus
    /// one.
    pub fn subscribe(&self, from: Seq) -> Result<Subscription, Error> {
        Ok(self.shared.log.subscribe(&self.id, from)?)
    }

    /// A payload an event refers to, such as a call's arguments or a
    /// model's reply: its bytes, or why they are gone.
    pub fn blob(&self, blob: &BlobRef) -> Result<Content, Error> {
        Ok(self.shared.blobs.get(&blob.blob)?)
    }

    /// The conversation's state now, then each change.
    pub fn watch(&self) -> Result<Watch, Error> {
        let head = self.shared.log.head(&self.id)?;
        let now = state_at(&*self.shared.log, &self.id, head)?;
        Ok(Watch {
            now: Some(now),
            events: self.subscribe(head + 1)?,
        })
    }

    /// The conversation's state, as its last `conversation.state` event
    /// says; `Idle` before the first.
    pub fn state(&self) -> Result<ConversationState, Error> {
        let head = self.shared.log.head(&self.id)?;
        state_at(&*self.shared.log, &self.id, head)
    }

    /// What `call` puts out, as it does: what its command prints, or what
    /// the model writes if it is a model call whose reply comes as a
    /// stream. The log keeps only the whole output, so this is all you see
    /// of it live. A command that gets a secret is not streamed.
    ///
    /// The first to ask gets all the call put out so far, which is kept
    /// until the next message is sent; who asks later gets what it puts
    /// out from then on. A stream ends when the call's turn ends, and at
    /// once unless this handle runs a turn.
    pub fn stream(&self, call: &CallId) -> Receiver<Chunk> {
        let (tx, rx) = mpsc::channel();
        let mut running = lock(&self.running);
        let mut to = match running.streams.remove(call) {
            Some(Feed::Kept(kept)) => {
                for chunk in kept {
                    let _ = tx.send(chunk);
                }
                Vec::new()
            }
            Some(Feed::Live(to)) => to,
            None => Vec::new(),
        };
        if running.busy {
            to.push(tx);
            running.streams.insert(call.clone(), Feed::Live(to));
        }
        rx
    }

    /// The error the worker stopped on, if it did: returned once. A turn
    /// that stops this way logs no end, so who waits for one asks here.
    pub fn failure(&self) -> Option<Error> {
        stopped(&mut lock(&self.worker))
    }

    /// The worker, started if it is not running: it takes the lease and
    /// recovers the conversation first. If it stopped on an error, returns
    /// that error once, and the next call starts it again.
    fn worker(&self) -> Result<Sender<()>, Error> {
        let mut slot = lock(&self.worker);
        if let Some(e) = stopped(&mut slot) {
            return Err(e);
        }
        if let Some(w) = slot.as_ref() {
            return Ok(w.wake.clone());
        }
        let s = &self.shared;
        let mut agent = AgentLoop::new(
            s.plugins.clone(),
            s.log.clone(),
            s.blobs.clone(),
            self.gateway.clone(),
            self.config.clone(),
        )?;
        agent.recover(&self.id)?;
        let (wake, woken) = mpsc::channel();
        let (id, inbox, running) = (self.id.clone(), self.inbox.clone(), self.running.clone());
        let thread = thread::spawn(move || run(agent, &id, &inbox, &woken, &running));
        *slot = Some(Worker {
            wake: wake.clone(),
            thread,
        });
        Ok(wake)
    }

    /// The call's last state in the log.
    fn call_state(&self, call: &CallId) -> Result<Option<CallState>, Error> {
        let mut state = None;
        let mut next = 1;
        loop {
            let events = self.shared.log.read(&self.id, next, PAGE)?;
            let Some(last) = events.last() else {
                return Ok(state);
            };
            next = last.seq + 1;
            for e in events.iter().filter(|e| e.call.as_ref() == Some(call)) {
                match &e.body {
                    Body::CallState(s) => state = Some(s.state),
                    Body::CallResult(r) => state = Some(r.state),
                    _ => {}
                }
            }
        }
    }
}

/// Takes a worker that has stopped out of `slot`, and returns its error.
fn stopped(slot: &mut Option<Worker>) -> Option<Error> {
    let w = slot.take_if(|w| w.thread.is_finished())?;
    match w.thread.join() {
        Ok(e) => e.map(Error::from),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

impl Drop for Conversation {
    fn drop(&mut self) {
        let Some(w) = self
            .worker
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        lock(&self.running).closing = true;
        self.inbox.send(InboxItem::Stop);
        drop(w.wake);
        let _ = w.thread.join();
    }
}

/// The worker: runs a turn whenever there is one to run, until the handle
/// is dropped or a turn fails.
fn run(
    mut agent: AgentLoop,
    id: &ConversationId,
    inbox: &Inbox,
    woken: &Receiver<()>,
    running: &Mutex<Running>,
) -> Option<agent_loop::Error> {
    loop {
        {
            let mut r = lock(running);
            if r.closing {
                drop(r);
                // What you allow is never lost, as a message may be.
                return agent.log_allowed(id, inbox).err();
            }
            r.busy = true;
        }
        let ended = agent.turn(id, inbox);
        {
            let mut r = lock(running);
            r.busy = false;
            // The streams end; what nobody asked for yet is kept.
            r.streams.retain(|_, feed| matches!(feed, Feed::Kept(_)));
        }
        match ended {
            Err(e) => return Some(e),
            // Another message may be waiting.
            Ok(Some(_)) => {}
            Ok(None) => {
                if woken.recv().is_err() {
                    return agent.log_allowed(id, inbox).err();
                }
            }
        }
    }
}

/// The state at seq `head`: the last `conversation.state` event up to it.
fn state_at(
    log: &dyn LogStore,
    id: &ConversationId,
    head: Seq,
) -> Result<ConversationState, Error> {
    let mut end = head;
    while end > 0 {
        let start = end.saturating_sub(Seq::from(PAGE) - 1).max(1);
        let events = log.read(id, start, (end - start + 1) as u32)?;
        let last = events.iter().rev().find_map(|e| match &e.body {
            Body::ConversationState(s) => Some(s.clone()),
            _ => None,
        });
        if let Some(s) = last {
            return Ok(s);
        }
        end = start - 1;
    }
    Ok(ConversationState::Idle)
}

/// A conversation's state, then each change: what [`Conversation::watch`]
/// returns.
pub struct Watch {
    now: Option<ConversationState>,
    events: Subscription,
}

impl Watch {
    /// The state when watching began, then each new state, or `None` once
    /// the harness is gone.
    pub async fn next(&mut self) -> Option<Result<ConversationState, Error>> {
        if let Some(now) = self.now.take() {
            return Some(Ok(now));
        }
        loop {
            match self.events.next().await? {
                Ok(event_log::SubscriptionItem::Event(e)) => {
                    if let Body::ConversationState(s) = e.body {
                        return Some(Ok(s));
                    }
                }
                // It goes on from storage.
                Ok(event_log::SubscriptionItem::Lagged { .. }) => {}
                Err(e) => return Some(Err(e.into())),
            }
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
