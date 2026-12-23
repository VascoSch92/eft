//! Ctrl-C in `eft run`, and what it needs to know. A signal handler can
//! only write to a pipe; a thread reads it and acts.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use harness::Conversation;
use tui::signal::{install, pipe, ring};
use types::ConversationId;

use crate::lines::raw_say;

/// The exit code when you leave with Ctrl-C.
pub const STOPPED: i32 = 3;

/// A turn runs: Ctrl-C stops it instead of leaving.
static TURN: AtomicBool = AtomicBool::new(false);
/// A Ctrl-C stops the turn, and the main thread has not said so yet.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// The write end of the pipe that wakes the main thread, once the box is
/// drawn: it says that a turn stops, not the thread Ctrl-C wakes, which
/// would draw over the box.
static WAKE: AtomicI32 = AtomicI32::new(-1);
/// How many times Ctrl-C was pressed during this turn.
static INTERRUPTS: AtomicU32 = AtomicU32::new(0);
/// The write end of the pipe the handler writes to.
static SIGNALS: AtomicI32 = AtomicI32::new(-1);
/// The conversation Ctrl-C stops.
static CONVERSATION: Mutex<Option<Arc<Conversation>>> = Mutex::new(None);
/// How to go on with the conversation, said on the way out.
static HINT: Mutex<String> = Mutex::new(String::new());

fn conversation() -> MutexGuard<'static, Option<Arc<Conversation>>> {
    CONVERSATION.lock().unwrap_or_else(PoisonError::into_inner)
}

/// From now on Ctrl-C stops the turns of `conv`.
pub fn stops(conv: Arc<Conversation>) {
    *conversation() = Some(conv);
}

/// From now on the box is drawn: when a Ctrl-C stops a turn, `wake`, the
/// write end of a pipe, gets a byte, and [`stopping`] says so.
pub fn wakes(wake: i32) {
    WAKE.store(wake, SeqCst);
}

/// Whether a Ctrl-C stops the turn, which is to be said now.
pub fn stopping() -> bool {
    STOPPING.swap(false, SeqCst)
}

pub fn turn_starts() {
    INTERRUPTS.store(0, SeqCst);
    TURN.store(true, SeqCst);
}

pub fn turn_ended() {
    TURN.store(false, SeqCst);
}

pub fn in_turn() -> bool {
    TURN.load(SeqCst)
}

/// Says on the way out how to go on with the conversation `id`.
pub fn go_on(id: &ConversationId) {
    *HINT.lock().unwrap_or_else(PoisonError::into_inner) =
        format!("to go on: eft run --resume {}\n", id.0);
}

/// How to go on with the conversation: nothing if there is none yet.
pub fn hint() -> String {
    let hint = HINT.lock().unwrap_or_else(PoisonError::into_inner);
    hint.clone()
}

extern "C" fn on_sigint(_: libc::c_int) {
    ring(SIGNALS.load(SeqCst));
}

/// Catches Ctrl-C. The first one in a turn stops the turn; the next one,
/// or one between turns, leaves at once.
pub fn catch() -> io::Result<()> {
    let (read, write) = pipe()?;
    // The reading thread waits for a byte.
    // SAFETY: fcntl on a pipe this process owns.
    unsafe {
        let flags = libc::fcntl(read, libc::F_GETFL);
        libc::fcntl(read, libc::F_SETFL, flags & !libc::O_NONBLOCK);
    }
    SIGNALS.store(write, SeqCst);
    install(libc::SIGINT, on_sigint)?;
    thread::spawn(move || {
        let mut byte = [0u8; 1];
        loop {
            // SAFETY: reads into a valid one-byte buffer.
            let n = unsafe { libc::read(read, byte.as_mut_ptr().cast(), 1) };
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if n <= 0 || !in_turn() || INTERRUPTS.fetch_add(1, SeqCst) > 0 {
                leave();
            }
            match WAKE.load(SeqCst) {
                -1 => raw_say("\nstopping... (Ctrl-C again leaves at once)\n"),
                wake => {
                    STOPPING.store(true, SeqCst);
                    ring(wake);
                }
            }
            // Stopping takes a lock the turn's start may hold: not here,
            // so a second Ctrl-C is never kept waiting.
            if let Some(conv) = conversation().clone() {
                thread::spawn(move || conv.stop());
            }
        }
    });
    Ok(())
}

/// Leaves at once, with the exit code for Ctrl-C: no turn is waited for.
/// Not for a signal handler: it takes the conversation's lock to print it.
fn leave() -> ! {
    // The box, if it is there, gives the screen back with the
    // conversation on it; else a fresh line.
    if !tui::restore_and_print() {
        raw_say("\n");
    }
    let hint = hint();
    if !hint.is_empty() {
        raw_say(&hint);
    }
    // SAFETY: ends the process; nothing runs after it.
    unsafe { libc::_exit(STOPPED) }
}
