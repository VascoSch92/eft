//! Subscriptions: catch up from storage, then live, without polling (docs/16).
//!
//! [`Log`] wraps a [`LogStore`]. Each append through it is published to the
//! conversation's subscribers once the store has made it durable (O1).
//!
//! A [`Subscription`] owes its reader one seq at a time, starting at `from`,
//! and delivers only that seq: from storage while it is behind, from its live
//! queue once it has caught up and the next event published is its own (O2). Because it never skips a seq and never
//! goes back, a reader sees no gaps and no duplicates, however the two
//! sources interleave.
//!
//! The live queue is bounded. When a reader falls more than the buffer behind,
//! publishing stops filling its queue, the reader gets
//! [`SubscriptionItem::Lagged`], and it catches up from storage (O3).
//! Publishing only ever pushes to a queue or drops it, so a reader that stops
//! reading never slows `append`.

use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::sync::{Arc as StoreArc, PoisonError};
use std::task::{Context, Poll, Waker};

use types::{ConversationId, Event, Seq};

use crate::{Error, EventDraft, Fence, LogStore, Result};

#[cfg(loom)]
use loom::sync::{Arc, Mutex, MutexGuard};
#[cfg(not(loom))]
use std::sync::{Arc, Mutex, MutexGuard};

/// Events a subscriber can fall behind before it gets [`SubscriptionItem::Lagged`].
const DEFAULT_BUFFER: usize = 1024;

/// Events read from storage at a time while a subscriber catches up.
const PAGE: u32 = 256;

/// A [`LogStore`] that publishes each durable append to subscribers.
///
/// Only appends made through this `Log` are published, so it must be the
/// conversation's writer. Readers in other processes read the store.
pub struct Log {
    store: StoreArc<dyn LogStore + Send + Sync>,
    topics: Mutex<HashMap<ConversationId, Arc<Mutex<Topic>>>>,
    buffer: usize,
}

/// One conversation's subscribers. Its lock is held from the store's append
/// to the end of publishing, so subscribers get events in seq order.
#[derive(Default)]
struct Topic {
    /// The last seq in the log, once known.
    head: Option<Seq>,
    inboxes: Vec<Arc<Mutex<Inbox>>>,
}

/// What publishing shares with one subscription.
struct Inbox {
    /// Live events, in seq order, at most the buffer.
    queue: VecDeque<Event>,
    /// The last seq published, or the head when the subscription started.
    head: Seq,
    mode: Mode,
    /// The `Log` is gone: once caught up, the subscription ends.
    closed: bool,
    /// The subscription was dropped: publishing forgets this inbox.
    gone: bool,
    waker: Option<Waker>,
}

/// Whether publishing fills an inbox's queue.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Caught up: publishing pushes to the queue.
    Live,
    /// Behind: publishing skips the queue, and the reader catches up from storage.
    Behind,
    /// Behind because the queue overflowed, and the reader hasn't been told yet.
    Lagged,
}

/// What a subscription yields.
#[derive(Debug, PartialEq)]
#[expect(
    clippy::large_enum_variant,
    reason = "nearly every item is an event; boxing it would allocate per event"
)]
pub enum SubscriptionItem {
    Event(Event),
    /// The reader fell more than the buffer behind. Nothing is lost: the
    /// subscription goes on from `resume_from`, read from storage.
    Lagged {
        resume_from: Seq,
    },
}

/// Events of one conversation from a given seq: stored ones first, then live.
pub struct Subscription {
    store: StoreArc<dyn LogStore + Send + Sync>,
    conversation: ConversationId,
    /// Keeps the topic in [`Log`]'s map while this subscription lives.
    _topic: Arc<Mutex<Topic>>,
    inbox: Arc<Mutex<Inbox>>,
    /// The seq this subscription delivers next.
    next: Seq,
    /// Events read from storage and not yet delivered.
    batch: VecDeque<Event>,
}

impl Log {
    pub fn new(store: StoreArc<dyn LogStore + Send + Sync>) -> Self {
        Log {
            store,
            topics: Mutex::new(HashMap::new()),
            buffer: DEFAULT_BUFFER,
        }
    }

    /// Each subscriber's live buffer, in events (at least 1; 1024 by default).
    pub fn with_buffer(mut self, events: usize) -> Self {
        self.buffer = events.max(1);
        self
    }

    /// Every event with `seq >= from`, in order: the stored ones, then each
    /// new one as it is appended. To resume after a disconnect, pass the last
    /// seq you saw plus one.
    pub fn subscribe(&self, conversation: &ConversationId, from: Seq) -> Result<Subscription> {
        let held = self.topic(conversation);
        let mut topic = lock(&held);
        let head = match topic.head {
            Some(head) => head,
            None => {
                let head = self.store.head(conversation)?;
                topic.head = Some(head);
                head
            }
        };
        let inbox = Arc::new(Mutex::new(Inbox {
            queue: VecDeque::new(),
            head,
            // Live events are of no use until the reader has caught up.
            mode: Mode::Behind,
            closed: false,
            gone: false,
            waker: None,
        }));
        topic.inboxes.push(Arc::clone(&inbox));
        drop(topic);
        Ok(Subscription {
            store: StoreArc::clone(&self.store),
            conversation: conversation.clone(),
            _topic: held,
            inbox,
            next: from.max(1),
            batch: VecDeque::new(),
        })
    }

    /// The conversation's topic. Before adding one, drops the topics that no
    /// subscription or append holds any more, so the map doesn't keep every
    /// conversation. A topic is only handed out under the map's lock, so no
    /// one can take one while it is dropped.
    fn topic(&self, conversation: &ConversationId) -> Arc<Mutex<Topic>> {
        let mut topics = lock(&self.topics);
        if !topics.contains_key(conversation) {
            topics.retain(|_, topic| Arc::strong_count(topic) > 1);
        }
        Arc::clone(topics.entry(conversation.clone()).or_default())
    }
}

impl LogStore for Log {
    fn acquire(&self, conversation: &ConversationId) -> Result<Fence> {
        self.store.acquire(conversation)
    }

    fn release(&self, conversation: &ConversationId, fence: Fence) -> Result<()> {
        self.store.release(conversation, fence)
    }

    /// Appends, then publishes the stored event. Nothing is published unless
    /// the store has made the event durable (O1).
    fn append(&self, conversation: &ConversationId, ev: EventDraft, fence: Fence) -> Result<Event> {
        let topic = self.topic(conversation);
        let mut topic = lock(&topic);
        let event = self.store.append(conversation, ev, fence)?;
        topic.head = Some(event.seq);
        topic.inboxes.retain(|inbox| {
            let mut inbox = lock(inbox);
            if inbox.gone {
                return false;
            }
            inbox.head = event.seq;
            if inbox.mode == Mode::Live {
                if inbox.queue.len() < self.buffer {
                    inbox.queue.push_back(event.clone());
                } else {
                    inbox.queue.clear();
                    inbox.mode = Mode::Lagged;
                }
            }
            let waker = inbox.waker.take();
            drop(inbox);
            if let Some(waker) = waker {
                waker.wake();
            }
            true
        });
        Ok(event)
    }

    fn read(&self, conversation: &ConversationId, start: Seq, limit: u32) -> Result<Vec<Event>> {
        self.store.read(conversation, start, limit)
    }

    fn head(&self, conversation: &ConversationId) -> Result<Seq> {
        self.store.head(conversation)
    }
}

impl Drop for Log {
    /// Ends every subscription once it has caught up.
    fn drop(&mut self) {
        for topic in lock(&self.topics).values() {
            for inbox in &lock(topic).inboxes {
                let mut inbox = lock(inbox);
                inbox.closed = true;
                let waker = inbox.waker.take();
                drop(inbox);
                if let Some(waker) = waker {
                    waker.wake();
                }
            }
        }
    }
}

impl Subscription {
    /// The next item, or `None` once the [`Log`] is dropped and every event
    /// it published has been delivered.
    ///
    /// While catching up this reads the store, which blocks on the disk.
    pub async fn next(&mut self) -> Option<Result<SubscriptionItem>> {
        poll_fn(|cx| self.poll_next(cx)).await
    }

    /// The seq this subscription delivers next: where to resume after a
    /// disconnect.
    pub fn resume_from(&self) -> Seq {
        self.next
    }

    /// [`next`](Self::next) as a poll, for executors and stream adapters.
    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<SubscriptionItem>>> {
        loop {
            if let Some(event) = self.batch.pop_front() {
                self.next = event.seq + 1;
                return Poll::Ready(Some(Ok(SubscriptionItem::Event(event))));
            }
            let mut inbox = lock(&self.inbox);
            if inbox.mode == Mode::Lagged {
                inbox.mode = Mode::Behind;
                return Poll::Ready(Some(Ok(SubscriptionItem::Lagged {
                    resume_from: self.next,
                })));
            }
            if inbox.queue.front().is_some_and(|e| e.seq == self.next)
                && let Some(event) = inbox.queue.pop_front()
            {
                self.next += 1;
                return Poll::Ready(Some(Ok(SubscriptionItem::Event(event))));
            }
            if self.next <= inbox.head {
                // Behind: what `next` needs is only in storage.
                let head = inbox.head;
                inbox.mode = Mode::Behind;
                inbox.queue.clear();
                drop(inbox);
                if let Err(e) = self.fill(head) {
                    return Poll::Ready(Some(Err(e)));
                }
                continue;
            }
            // Caught up. Take live events once the next one published is
            // ours; a reader that asked for a later seq waits without a queue.
            if self.next == inbox.head + 1 {
                inbox.mode = Mode::Live;
            }
            if inbox.closed {
                return Poll::Ready(None);
            }
            match &mut inbox.waker {
                Some(waker) => waker.clone_from(cx.waker()),
                None => inbox.waker = Some(cx.waker().clone()),
            }
            return Poll::Pending;
        }
    }

    /// Read the next page from storage, up to `head`, the last published seq.
    ///
    /// A line can be in the file before it is durable, and a failed append
    /// takes it back, so nothing past `head` is read (O1). Up to `head` every
    /// event is durable, so the page starts at `next` and has no holes.
    fn fill(&mut self, head: Seq) -> Result<()> {
        let limit = (head - self.next + 1).min(Seq::from(PAGE)) as u32;
        let events = self.store.read(&self.conversation, self.next, limit)?;
        if events.len() != limit as usize {
            return Err(Error::Corrupt(format!(
                "events {}..={} were published but are not all in the log",
                self.next,
                self.next + Seq::from(limit) - 1
            )));
        }
        for (i, event) in events.iter().enumerate() {
            if event.seq != self.next + i as Seq {
                return Err(Error::Corrupt(format!(
                    "read from {} returned seq {} at position {i}",
                    self.next, event.seq
                )));
            }
        }
        self.batch = events.into();
        Ok(())
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut inbox = lock(&self.inbox);
        inbox.gone = true;
        inbox.queue.clear();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
