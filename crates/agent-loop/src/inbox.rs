//! What you send a conversation, and the queue it waits in.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Instant;

use types::{Allow, CallId};

/// Something you send a conversation.
#[derive(Clone, Debug, PartialEq)]
pub enum InboxItem {
    /// Waits for the current turn to end, then opens the next.
    Message(String),
    /// Lands at the next step boundary (L5).
    Steer(String),
    /// Taken only by the call it names, while that call is asking (V1).
    Answer(CallId, UserAnswer),
    /// What you allow from now on without asking. It lands when the next
    /// turn starts, or at the next step boundary of the one that runs.
    Allow(Allow),
    /// Kills a running command, ends a request to the model or the wait
    /// before the next one, and is taken at the next step boundary, ask, or
    /// end of a call. One sent before a turn's first message came too late
    /// for the turn before, and is dropped.
    Stop,
}

/// Your answer to an ask.
#[derive(Clone, Debug, PartialEq)]
pub enum UserAnswer {
    Allow,
    Deny,
    /// Run the call with these arguments instead. It is declared and
    /// decided again (V3).
    Edit(String),
}

/// What you sent that the loop has not taken yet. Clones share the queue,
/// so another thread can send while a turn runs.
#[derive(Clone, Default)]
pub struct Inbox(Arc<(Mutex<VecDeque<InboxItem>>, Condvar)>);

impl Inbox {
    pub fn send(&self, item: InboxItem) {
        lock(&self.0.0).push_back(item);
        self.0.1.notify_all();
    }

    /// What is still waiting, in order.
    pub fn pending(&self) -> Vec<InboxItem> {
        lock(&self.0.0).iter().cloned().collect()
    }

    /// Takes every item that `pick` matches, in order.
    pub(crate) fn take(&self, pick: impl Fn(&InboxItem) -> bool) -> Vec<InboxItem> {
        let mut q = lock(&self.0.0);
        let (taken, kept): (Vec<InboxItem>, Vec<InboxItem>) = q.drain(..).partition(|i| pick(i));
        *q = kept.into();
        taken
    }

    /// Takes every item that `pick` maps to a value, in order.
    pub(crate) fn take_map<T>(&self, pick: impl Fn(&InboxItem) -> Option<T>) -> Vec<T> {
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

    /// Takes every message, in order, and drops every stop queued before
    /// the first of them: it came after the last turn ended. In one step,
    /// so a stop and a message sent together are never split.
    pub(crate) fn take_messages(&self) -> Vec<String> {
        let mut messages = Vec::new();
        lock(&self.0.0).retain_mut(|i| match i {
            InboxItem::Message(text) => {
                messages.push(std::mem::take(text));
                false
            }
            InboxItem::Stop => !messages.is_empty(),
            _ => true,
        });
        messages
    }

    /// Whether a stop is waiting.
    pub(crate) fn stopping(&self) -> bool {
        lock(&self.0.0).contains(&InboxItem::Stop)
    }

    /// Whether a stop comes until `until`. It takes all that wait then, so
    /// that none ends the next turn.
    pub(crate) fn stopped(&self, until: Instant) -> bool {
        let stop = |i: &InboxItem| *i == InboxItem::Stop;
        let came = self.wait(stop, until).is_some();
        if came {
            self.take(stop);
        }
        came
    }

    /// Puts `items` back at the front of the queue, in order.
    pub(crate) fn put_back(&self, items: Vec<InboxItem>) {
        let mut q = lock(&self.0.0);
        for item in items.into_iter().rev() {
            q.push_front(item);
        }
    }

    /// Takes the first item that `pick` matches, waiting for one until `until`.
    pub(crate) fn wait(
        &self,
        pick: impl Fn(&InboxItem) -> bool,
        until: Instant,
    ) -> Option<InboxItem> {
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

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    #[test]
    fn a_stop_sent_before_a_message_is_never_left_for_its_turn() {
        let inbox = Inbox::default();
        let sender = inbox.clone();
        let (taken, wait) = mpsc::channel();
        let sends = thread::spawn(move || {
            // A stop and a message, then the next two once the message is taken.
            while wait.recv().is_ok() {
                sender.send(InboxItem::Stop);
                sender.send(InboxItem::Message("Go.".into()));
            }
        });
        for _ in 0..20_000 {
            taken.send(()).unwrap();
            while inbox.take_messages().is_empty() {
                thread::yield_now();
            }
            assert!(!inbox.stopping());
        }
        drop(taken);
        sends.join().unwrap();
    }

    #[test]
    fn a_stop_that_ends_a_wait_takes_the_others_with_it() {
        let inbox = Inbox::default();
        let next = InboxItem::Message("Next.".into());
        for item in [InboxItem::Stop, next.clone(), InboxItem::Stop] {
            inbox.send(item);
        }
        assert!(inbox.stopped(Instant::now()));
        assert_eq!(inbox.pending(), [next]);
        assert!(!inbox.stopped(Instant::now()));
    }
}
