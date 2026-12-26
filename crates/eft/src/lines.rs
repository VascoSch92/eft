//! `eft run` as lines, as the terminal shows them: the model's text is on
//! stdout, the rest on stderr, and what you type is echoed by the terminal.

use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

use crate::markdown::{Markdown, Piece};
use crate::view::{Kind, PROMPT, Show, View};

/// Stderr is at the start of a line.
static FRESH: AtomicBool = AtomicBool::new(true);
/// Stdout gets the events, as JSON, and not the model's text.
static JSON: AtomicBool = AtomicBool::new(false);
/// Stdout gets nothing yet: the turn of `-p` has not started.
static WAITING: AtomicBool = AtomicBool::new(false);
/// Stdout was closed, as by `| head`.
static CLOSED: AtomicBool = AtomicBool::new(false);

pub struct Lines {
    /// Stdin is a terminal.
    tty: bool,
    /// What was read from stdin and not used yet.
    typed: Vec<u8>,
}

impl Lines {
    pub fn new(tty: bool) -> Lines {
        Lines {
            tty,
            typed: Vec::new(),
        }
    }
}

impl Show for Lines {
    fn put(&mut self, _kind: Kind, piece: Piece) {
        if let Piece::Text(_, text) | Piece::Lead(_, text) = piece {
            say(&text);
        }
    }

    fn fresh(&self) -> bool {
        fresh()
    }

    /// What went to a file or a pipe can't be taken back, or be marked as no
    /// part of the answer.
    fn live(&self) -> bool {
        io::stdout().is_terminal()
    }

    /// As the model wrote it.
    fn written(&mut self, _markdown: &mut Markdown, text: &str) {
        answer(text);
    }

    fn written_all(&mut self, _markdown: &mut Markdown) {
        answer("\n");
    }

    fn printed(&mut self, text: &str) {
        say(text);
    }
}

impl View for Lines {
    fn waits(&mut self) {
        if self.tty {
            say(PROMPT);
        }
    }

    fn reply(&mut self, text: &str) {
        self.end_line(Kind::Plain);
        answer(&format!("{text}\n"));
    }

    fn before_ask(&mut self) {
        // SAFETY: tcflush takes no pointers.
        unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
        self.typed.clear();
    }

    fn prompt(&mut self, text: &str) {
        say(text);
    }

    fn no_answer(&mut self, text: &str) {
        say(&format!("\n{text}\n"));
    }

    fn read(&mut self) -> io::Result<Vec<tui::Event>> {
        let mut buf = [0u8; 4096];
        // SAFETY: reads into a valid buffer.
        let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
        match n {
            0 => return Ok(vec![tui::Event::Leave]),
            n if n > 0 => self.typed.extend_from_slice(&buf[..n as usize]),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
        Ok(Vec::new())
    }

    fn line(&mut self, end: bool) -> Option<String> {
        let end = match self.typed.iter().position(|&b| b == b'\n') {
            Some(k) => k + 1,
            None if end && !self.typed.is_empty() => self.typed.len(),
            None => return None,
        };
        let line: Vec<u8> = self.typed.drain(..end).collect();
        FRESH.store(true, SeqCst);
        Some(
            String::from_utf8_lossy(&line)
                .trim_end_matches(['\n', '\r'])
                .to_string(),
        )
    }
}

/// Whether stderr is at the start of a line.
pub fn fresh() -> bool {
    FRESH.load(SeqCst)
}

/// Stdout is for the turn of `-p`, which has not started: it gets nothing
/// until [`started`]. With `json` it gets the turn's events.
pub fn only_prompt(json: bool) {
    JSON.store(json, SeqCst);
    WAITING.store(true, SeqCst);
}

/// The turn of `-p` has started, if there is one.
pub fn started() {
    WAITING.store(false, SeqCst);
}

/// Writes `e` to stdout, if that gets the events.
pub fn event(e: &types::Event) -> Result<(), String> {
    if JSON.load(SeqCst) {
        let line = serde_json::to_string(e).map_err(|e| e.to_string())?;
        put(&format!("{line}\n"));
    }
    Ok(())
}

/// Writes the model's text to stdout, the only thing eft writes there
/// when it does not draw the box, unless `--json` asked for the events.
fn answer(text: &str) {
    if !JSON.load(SeqCst) && put(text) {
        // On a terminal, what stderr says next goes on the same line.
        FRESH.store(text.ends_with('\n'), SeqCst);
    }
}

/// Writes to stdout, and returns whether it did. Once stdout is closed,
/// nothing more is written: the turn goes on, and eft exits as it would
/// have.
fn put(text: &str) -> bool {
    if WAITING.load(SeqCst) || CLOSED.load(SeqCst) {
        return false;
    }
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
            CLOSED.store(true, SeqCst);
            false
        }
        Err(_) => std::process::exit(1),
    }
}

/// Writes to stderr. A failed write is not worth stopping for.
pub fn say(text: &str) {
    if text.is_empty() {
        return;
    }
    let _ = io::stderr().write_all(text.as_bytes());
    FRESH.store(text.ends_with('\n'), SeqCst);
}

/// Writes to stderr without its lock, which the main thread may hold.
pub fn raw_say(text: &str) {
    let mut bytes = text.as_bytes();
    while !bytes.is_empty() {
        // SAFETY: writes from a valid buffer.
        let n = unsafe { libc::write(libc::STDERR_FILENO, bytes.as_ptr().cast(), bytes.len()) };
        if n <= 0 {
            return;
        }
        bytes = &bytes[n as usize..];
    }
    FRESH.store(true, SeqCst);
}
