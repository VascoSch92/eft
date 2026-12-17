use std::collections::HashMap;
use std::sync::Arc as StoreArc;
use std::task::{Context, Poll, Waker};

use types::{Body, By, ConversationId, ConversationState, ENVELOPE_VERSION, Event, Seq};

use super::{Log, Mutex, Subscription, SubscriptionItem, lock};
use crate::{Error, EventDraft, Fence, LogStore, Result};

/// A log in memory. The lease is always `Fence(1)`; any other fence is stale.
///
/// An event with step [`TORN`] fails the way a failed fsync does in
/// `JsonlStore`: readers can see it for a moment, then it is taken back.
#[derive(Default)]
struct MemStore {
    logs: Mutex<HashMap<ConversationId, Vec<Event>>>,
}

impl LogStore for MemStore {
    fn acquire(&self, _: &ConversationId) -> Result<Fence> {
        Ok(Fence(1))
    }

    fn release(&self, _: &ConversationId, _: Fence) -> Result<()> {
        Ok(())
    }

    fn append(&self, conversation: &ConversationId, ev: EventDraft, fence: Fence) -> Result<Event> {
        if fence != Fence(1) {
            return Err(Error::StaleFence);
        }
        let mut logs = lock(&self.logs);
        let log = logs.entry(conversation.clone()).or_default();
        let event = Event {
            v: ENVELOPE_VERSION,
            seq: log.len() as Seq + 1,
            ts: ev.ts,
            conversation: conversation.clone(),
            call: ev.call,
            cand: ev.cand,
            by: ev.by,
            body: ev.body,
            prev: None,
        };
        log.push(event.clone());
        if event.body == Body::ConversationState(ConversationState::Running { step: TORN }) {
            drop(logs);
            let mut logs = lock(&self.logs);
            logs.get_mut(conversation).and_then(Vec::pop);
            return Err(Error::Io(std::io::Error::other("fsync failed")));
        }
        Ok(event)
    }

    fn read(&self, conversation: &ConversationId, start: Seq, limit: u32) -> Result<Vec<Event>> {
        let logs = lock(&self.logs);
        let log = logs
            .get(conversation)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let start = (start.max(1) - 1) as usize;
        Ok(log
            .iter()
            .skip(start)
            .take(limit as usize)
            .cloned()
            .collect())
    }

    fn head(&self, conversation: &ConversationId) -> Result<Seq> {
        Ok(lock(&self.logs)
            .get(conversation)
            .map_or(0, |l| l.len() as Seq))
    }
}

const TORN: u32 = u32::MAX;

fn conv() -> ConversationId {
    ConversationId("c1".into())
}

fn draft(step: u32) -> EventDraft {
    EventDraft {
        ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
        call: None,
        cand: None,
        by: By::Kernel,
        body: Body::ConversationState(ConversationState::Running { step }),
    }
}

/// A log over a store that already holds `stored` events.
fn log_with(stored: u32, buffer: usize) -> (Log, StoreArc<MemStore>) {
    let store = StoreArc::new(MemStore::default());
    for step in 0..stored {
        store.append(&conv(), draft(step), Fence(1)).unwrap();
    }
    let log = Log::new(StoreArc::clone(&store) as StoreArc<dyn LogStore + Send + Sync>)
        .with_buffer(buffer);
    (log, store)
}

fn poll(sub: &mut Subscription) -> Poll<Option<Result<SubscriptionItem>>> {
    sub.poll_next(&mut Context::from_waker(Waker::noop()))
}

#[cfg(not(loom))]
mod props {
    use proptest::prelude::*;

    use super::*;

    #[derive(Clone, Debug)]
    enum Op {
        Append,
        /// An append the store refuses: nothing may be published.
        FailedAppend,
        /// Subscribe from `head + 1 + offset`, at least 1: negative replays
        /// stored events, 0 is live only, positive starts ahead of the head.
        Subscribe {
            offset: i8,
        },
        Poll {
            reader: usize,
            times: u8,
        },
        /// Drop the subscription and subscribe again from where it stopped.
        Reconnect {
            reader: usize,
        },
        Drop {
            reader: usize,
        },
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            4 => Just(Op::Append),
            1 => Just(Op::FailedAppend),
            2 => (-12i8..4).prop_map(|offset| Op::Subscribe { offset }),
            4 => (0usize..4, 1u8..8).prop_map(|(reader, times)| Op::Poll { reader, times }),
            1 => (0usize..4).prop_map(|reader| Op::Reconnect { reader }),
            1 => (0usize..4).prop_map(|reader| Op::Drop { reader }),
        ]
    }

    struct Reader {
        sub: Subscription,
        /// The seq this reader must get next.
        next: Seq,
    }

    /// Poll up to `times` times and check what comes out: each event is the
    /// stored one with the next seq, a lag marker names the next seq, and the
    /// subscription waits only once it has delivered everything published.
    fn drive(r: &mut Reader, store: &MemStore, times: usize, log_alive: bool) {
        let head = store.head(&conv()).unwrap();
        for _ in 0..times {
            match poll(&mut r.sub) {
                Poll::Ready(Some(Ok(SubscriptionItem::Event(e)))) => {
                    assert_eq!(e.seq, r.next, "gap or duplicate");
                    assert_eq!(e, store.read(&conv(), e.seq, 1).unwrap()[0]);
                    r.next += 1;
                }
                Poll::Ready(Some(Ok(SubscriptionItem::Lagged { resume_from }))) => {
                    assert_eq!(resume_from, r.next);
                }
                Poll::Ready(Some(Err(e))) => panic!("subscription failed: {e}"),
                Poll::Ready(None) => {
                    assert!(!log_alive, "ended while the log is alive");
                    assert!(r.next > head, "ended before delivering {}", r.next);
                    return;
                }
                Poll::Pending => {
                    assert!(log_alive, "waiting after the log is gone");
                    assert!(r.next > head, "waiting with {} published", r.next);
                    return;
                }
            }
        }
    }

    proptest! {
        #[test]
        fn readers_get_every_event_once_in_order(
            stored in 0u32..20,
            buffer in 1usize..5,
            ops in proptest::collection::vec(op(), 0..80),
        ) {
            let (log, store) = log_with(stored, buffer);
            let mut readers: Vec<Reader> = Vec::new();
            let mut step = 0;
            for op in ops {
                let head = store.head(&conv()).unwrap();
                match op {
                    Op::Append => {
                        step += 1;
                        let event = log.append(&conv(), draft(step), Fence(1)).unwrap();
                        prop_assert_eq!(event.seq, head + 1);
                        // Every live subscription is in the topic; dropped ones are gone.
                        let topic = log.topic(&conv());
                        prop_assert_eq!(lock(&topic).inboxes.len(), readers.len());
                    }
                    Op::FailedAppend => {
                        prop_assert!(log.append(&conv(), draft(0), Fence(2)).is_err());
                    }
                    Op::Subscribe { offset } => {
                        let from = (head + 1).saturating_add_signed(i64::from(offset)).max(1);
                        let sub = log.subscribe(&conv(), from).unwrap();
                        readers.push(Reader { sub, next: from });
                    }
                    Op::Poll { reader, times } => {
                        if let Some(r) = readers.get_mut(reader) {
                            drive(r, &store, usize::from(times), true);
                        }
                    }
                    Op::Reconnect { reader } => {
                        if let Some(r) = readers.get_mut(reader) {
                            let from = r.sub.resume_from();
                            prop_assert_eq!(from, r.next);
                            r.sub = log.subscribe(&conv(), from).unwrap();
                        }
                    }
                    Op::Drop { reader } => {
                        if reader < readers.len() {
                            readers.remove(reader);
                        }
                    }
                }
                // However far behind a reader is, it holds at most `buffer` live events.
                for r in &readers {
                    prop_assert!(lock(&r.sub.inbox).queue.len() <= buffer);
                }
            }
            // Every reader catches up, then ends once the log is gone.
            for r in &mut readers {
                drive(r, &store, usize::MAX, true);
            }
            drop(log);
            for r in &mut readers {
                drive(r, &store, 1, false);
            }
        }
    }

    #[test]
    fn a_reader_ahead_of_the_head_does_not_lag_on_events_it_skips() {
        let (log, _) = log_with(2, 1);
        let mut ahead = log.subscribe(&conv(), 5).unwrap();
        assert!(poll(&mut ahead).is_pending());
        for step in 0..3 {
            log.append(&conv(), draft(step), Fence(1)).unwrap();
        }
        match poll(&mut ahead) {
            Poll::Ready(Some(Ok(SubscriptionItem::Event(e)))) => assert_eq!(e.seq, 5),
            other => panic!("expected event 5, got {other:?}"),
        }
    }

    #[test]
    fn the_log_forgets_a_conversation_nothing_holds() {
        let (log, _) = log_with(1, 4);
        let other = ConversationId("c2".into());
        let third = ConversationId("c3".into());
        let sub = log.subscribe(&conv(), 1).unwrap();
        log.append(&other, draft(0), Fence(1)).unwrap();
        let mut held: Vec<_> = lock(&log.topics).keys().cloned().collect();
        held.sort_by(|a, b| a.0.cmp(&b.0));
        // The subscription holds its topic; the append no longer holds its own.
        assert_eq!(held, [conv(), other]);
        drop(sub);
        log.append(&third, draft(0), Fence(1)).unwrap();
        assert_eq!(lock(&log.topics).keys().collect::<Vec<_>>(), [&third]);
    }

    #[test]
    fn a_reader_that_never_reads_never_holds_more_than_the_buffer() {
        let (log, store) = log_with(0, 4);
        let mut stalled = log.subscribe(&conv(), 1).unwrap();
        // It reads once, catches up, and then stops reading.
        assert!(poll(&mut stalled).is_pending());
        for step in 0..1000 {
            log.append(&conv(), draft(step), Fence(1)).unwrap();
            assert!(lock(&stalled.inbox).queue.len() <= 4);
        }
        let mut r = Reader {
            sub: stalled,
            next: 1,
        };
        assert!(matches!(
            poll(&mut r.sub),
            Poll::Ready(Some(Ok(SubscriptionItem::Lagged { resume_from: 1 })))
        ));
        drive(&mut r, &store, usize::MAX, true);
        assert_eq!(r.next, 1001);
    }
}

#[cfg(loom)]
mod models {
    use loom::future::block_on;
    use loom::thread;

    use super::super::Arc;
    use super::*;

    /// The next `n` events, checking that each lag marker names the next seq.
    fn take(sub: &mut Subscription, n: usize) -> Vec<Seq> {
        let mut seqs = Vec::new();
        while seqs.len() < n {
            match block_on(sub.next()) {
                Some(Ok(SubscriptionItem::Event(e))) => seqs.push(e.seq),
                Some(Ok(SubscriptionItem::Lagged { resume_from })) => {
                    assert_eq!(resume_from, sub.resume_from());
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        seqs
    }

    fn appender(log: &Arc<Log>, n: u32) -> thread::JoinHandle<()> {
        let log = Arc::clone(log);
        thread::spawn(move || {
            for step in 0..n {
                log.append(&conv(), draft(step), Fence(1)).unwrap();
            }
        })
    }

    #[test]
    fn subscribing_while_appending_misses_nothing() {
        loom::model(|| {
            let (log, _) = log_with(1, 8);
            let log = Arc::new(log);
            let writer = appender(&log, 2);
            let mut sub = log.subscribe(&conv(), 1).unwrap();
            assert_eq!(take(&mut sub, 3), [1, 2, 3]);
            writer.join().unwrap();
        });
    }

    #[test]
    fn a_slow_reader_lags_and_still_gets_every_event() {
        loom::model(|| {
            let (log, _) = log_with(0, 1);
            let log = Arc::new(log);
            let mut sub = log.subscribe(&conv(), 1).unwrap();
            let writer = appender(&log, 3);
            assert_eq!(take(&mut sub, 3), [1, 2, 3]);
            writer.join().unwrap();
        });
    }

    #[test]
    fn a_stalled_reader_never_blocks_append() {
        loom::model(|| {
            let (log, _) = log_with(0, 1);
            let log = Arc::new(log);
            let reader = {
                let log = Arc::clone(&log);
                thread::spawn(move || {
                    let mut sub = log.subscribe(&conv(), 1).unwrap();
                    let seen = match poll(&mut sub) {
                        Poll::Ready(Some(Ok(SubscriptionItem::Event(e)))) => vec![e.seq],
                        _ => Vec::new(),
                    };
                    (sub, seen)
                })
            };
            // Appends finish while the reader is stopped at any point.
            for step in 0..3 {
                log.append(&conv(), draft(step), Fence(1)).unwrap();
            }
            let (mut sub, mut seen) = reader.join().unwrap();
            seen.extend(take(&mut sub, 3 - seen.len()));
            assert_eq!(seen, [1, 2, 3]);
        });
    }

    #[test]
    fn a_failed_append_is_never_delivered() {
        loom::model(|| {
            let (log, _) = log_with(1, 8);
            let log = Arc::new(log);
            let writer = {
                let log = Arc::clone(&log);
                thread::spawn(move || {
                    assert!(log.append(&conv(), draft(TORN), Fence(1)).is_err());
                    log.append(&conv(), draft(7), Fence(1)).unwrap();
                })
            };
            let mut sub = log.subscribe(&conv(), 1).unwrap();
            let mut bodies = Vec::new();
            while bodies.len() < 2 {
                if let Some(Ok(SubscriptionItem::Event(e))) = block_on(sub.next()) {
                    bodies.push((e.seq, e.body));
                }
            }
            let running = |step| Body::ConversationState(ConversationState::Running { step });
            assert_eq!(bodies, [(1, running(0)), (2, running(7))]);
            writer.join().unwrap();
        });
    }

    #[test]
    fn a_reader_ahead_of_the_head_wakes_for_its_event() {
        loom::model(|| {
            let (log, _) = log_with(1, 8);
            let log = Arc::new(log);
            let mut sub = log.subscribe(&conv(), 3).unwrap();
            let writer = appender(&log, 2);
            assert_eq!(take(&mut sub, 1), [3]);
            writer.join().unwrap();
        });
    }

    #[test]
    fn another_conversation_never_drops_a_topic_in_use() {
        loom::model(|| {
            let (log, _) = log_with(1, 8);
            let log = Arc::new(log);
            // Adding a topic for `c2` drops the topics nothing holds.
            let other = {
                let log = Arc::clone(&log);
                thread::spawn(move || {
                    let c2 = ConversationId("c2".into());
                    log.append(&c2, draft(0), Fence(1)).unwrap();
                })
            };
            let mut sub = log.subscribe(&conv(), 1).unwrap();
            assert_eq!(take(&mut sub, 1), [1]);
            log.append(&conv(), draft(1), Fence(1)).unwrap();
            assert_eq!(take(&mut sub, 1), [2]);
            other.join().unwrap();
        });
    }

    #[test]
    fn reconnecting_misses_nothing() {
        loom::model(|| {
            let (log, _) = log_with(0, 8);
            let log = Arc::new(log);
            let writer = appender(&log, 2);
            let mut sub = log.subscribe(&conv(), 1).unwrap();
            assert_eq!(take(&mut sub, 1), [1]);
            let from = sub.resume_from();
            drop(sub);
            let mut sub = log.subscribe(&conv(), from).unwrap();
            assert_eq!(take(&mut sub, 1), [2]);
            writer.join().unwrap();
        });
    }
}
