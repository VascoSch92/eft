//! `eft run`: chat with the agent in the terminal.
//!
//! The model's text is the output, on stdout. Everything else goes to
//! stderr: what the agent does, its asks, the prompts and the errors. Text
//! from the model, tools and files is escaped before it is shown, so it
//! can't move the cursor, hide text or draw an ask of its own.
//!
//! eft never changes the terminal's mode: it reads whole lines, as the
//! terminal gives them. So there is nothing to restore when it ends.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::SeqCst};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;

use clap::Args;
use eft::{Chunk, Conversation, ConversationSpec, Harness, Reply};
use gateway::{Secret, Secrets};
use log::{Content, Item, Subscription};
use serde_json::Value;
use types::{
    BlobRef, Body, CallId, CallState, Claims, ConversationId, ConversationState, EndReason, Event,
    Risk, Timestamp,
};

use crate::exit_codes;

/// The exit code when you leave with Ctrl-C.
const STOPPED: i32 = 3;

/// How often a running command's output is shown, in milliseconds.
const REFRESH_MS: i32 = 50;

/// What an ask shows of a file's new content, at most.
const SHOWN_LINES: usize = 40;
const SHOWN_CHARS: usize = 4000;

/// What a line about a call shows of a command or arguments, at most.
const SUMMARY_CHARS: usize = 100;

const PROMPT: &str = "> ";
const CHOOSE: &str = "allow, deny or edit? ";
const EDIT: &str = "new arguments, as JSON on one line (empty to go back): ";

#[derive(Args)]
#[command(after_help = concat!(
    "Examples:\n",
    "  eft run\n",
    "  eft run --workspace ~/code/app\n",
    "  eft run --resume conv_01JE7Q\n\n",
    "The model's text goes to stdout; the rest goes to stderr.\n",
    "Ctrl-D leaves. Ctrl-C stops a turn, and a second one exits at once.\n\n",
    exit_codes!()
))]
pub struct RunArgs {
    /// The directory the conversation works in [default: the current directory].
    #[arg(long, value_name = "DIR")]
    workspace: Option<PathBuf>,
    /// Go on with a conversation, in the workspace it started in.
    #[arg(long, value_name = "ID", conflicts_with = "workspace")]
    resume: Option<String>,
}

pub fn run(args: RunArgs) -> ExitCode {
    if let Err(e) = on_ctrl_c() {
        say(&format!("eft: Ctrl-C can't be caught: {e}\n"));
        return ExitCode::FAILURE;
    }
    let result = chat(args);
    if !FRESH.load(SeqCst) {
        say("\n");
    }
    if let Err(e) = &result {
        say(&format!("eft: {e}\n"));
    }
    if let Some(hint) = HINT.get() {
        say(hint);
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn chat(args: RunArgs) -> Result<(), String> {
    let source = eft::default_source().ok_or("HOME is not set")?;
    if !source.exists() {
        return Err(format!(
            "there is no agent at {}; run `eft init` to make one",
            source.display()
        ));
    }
    let secrets = Arc::new(FileSecrets::load()?);
    let harness = Harness::load(&source, None, secrets.clone()).map_err(|e| e.to_string())?;
    let model = harness.model();
    let secret = &model.key.secret;
    if secrets.resolve(secret).is_none() {
        return Err(format!(
            "the model's key, the secret `{secret}`, is not set; run `eft secret set {secret}`"
        ));
    }
    let (conv, how) = match &args.resume {
        Some(id) => (harness.resume(&ConversationId(id.clone())), "resumed"),
        None => {
            let workspace = match args.workspace {
                Some(dir) => dir,
                None => {
                    std::env::current_dir().map_err(|e| format!("the current directory: {e}"))?
                }
            };
            (harness.start(ConversationSpec::new(workspace)), "new")
        }
    };
    let conv = Arc::new(conv.map_err(|e| e.to_string())?);
    let id = conv.id().0.clone();
    let _ = HINT.set(format!("to go on: eft run --resume {id}\n"));
    let _ = CONVERSATION.set(conv.clone());

    let mut chat = Chat::new(conv)?;
    let workspace = chat.catch_up()?;
    say(&format!(
        "conversation  {id} ({how})\nworkspace     {}\nmodel         {}\n",
        clean(&workspace),
        clean(&model.name)
    ));
    if uncommitted(&source) {
        say(&format!(
            "warning: {} has changes that are not committed; they are not used until you commit them\n",
            source.display()
        ));
    }
    say("Ctrl-D leaves. Ctrl-C stops a turn.\n");
    loop {
        if chat.tty {
            say(PROMPT);
        }
        let Some(line) = chat.read_line()? else {
            return Ok(());
        };
        if !line.trim().is_empty() {
            chat.turn(&line)?;
        }
    }
}

/// A call of the turn, as the log tells it.
struct Call {
    tool: String,
    /// Its arguments, as JSON.
    args: String,
    claims: Option<Claims>,
    /// Between Enforcing and its final state.
    running: bool,
}

/// What a running command prints, and the end of a character cut in two.
struct Stream {
    rx: Receiver<Chunk>,
    cut: Vec<u8>,
}

/// An ask that waits for your answer.
struct Ask {
    call: CallId,
    /// You chose edit, and the new arguments come next.
    editing: bool,
}

struct Chat {
    conv: Arc<Conversation>,
    /// Every event of the conversation, from the first.
    events: Subscription,
    /// Wakes `wait` when `events` has more.
    waker: Waker,
    woken: RawFd,
    /// Stdin is a terminal, so an ask can be answered.
    tty: bool,
    /// What was read from stdin and not used yet.
    typed: Vec<u8>,
    /// Stdin has ended.
    eof: bool,
    calls: HashMap<CallId, Call>,
    streams: HashMap<CallId, Stream>,
    asking: Option<Ask>,
    /// Why the last call failed, for a turn that fails without saying why.
    failure: Option<String>,
}

impl Chat {
    fn new(conv: Arc<Conversation>) -> Result<Chat, String> {
        let (woken, wake) = pipe().map_err(|e| format!("a pipe: {e}"))?;
        // Subscribed before the first send, so no event is missed.
        let events = conv.subscribe(1).map_err(|e| e.to_string())?;
        Ok(Chat {
            conv,
            events,
            waker: Waker::from(Arc::new(Wakeup(wake))),
            woken,
            // SAFETY: isatty only reads its argument.
            tty: unsafe { libc::isatty(libc::STDIN_FILENO) } == 1,
            typed: Vec::new(),
            eof: false,
            calls: HashMap::new(),
            streams: HashMap::new(),
            asking: None,
            failure: None,
        })
    }

    /// Reads the events already logged, and returns the workspace.
    fn catch_up(&mut self) -> Result<String, String> {
        let mut workspace = String::new();
        while let Some(e) = self.poll_event()? {
            if let Body::ConversationStarted(s) = e.body {
                workspace = s.workspace;
            }
        }
        Ok(workspace)
    }

    /// The next event if there is one now.
    fn poll_event(&mut self) -> Result<Option<Event>, String> {
        let mut cx = Context::from_waker(&self.waker);
        loop {
            return match self.events.poll_next(&mut cx) {
                Poll::Pending => Ok(None),
                Poll::Ready(Some(Ok(Item::Event(e)))) => Ok(Some(e)),
                // It goes on from storage.
                Poll::Ready(Some(Ok(Item::Lagged { .. }))) => continue,
                Poll::Ready(Some(Err(e))) => Err(e.to_string()),
                Poll::Ready(None) => Err("the log was closed".into()),
            };
        }
    }

    /// Sends `text` and shows the turn it opens, until it ends.
    fn turn(&mut self, text: &str) -> Result<(), String> {
        INTERRUPTS.store(0, SeqCst);
        TURN.store(true, SeqCst);
        self.conv.send(text).map_err(|e| e.to_string())?;
        // A turn left open by a crash may run first; ours starts with our
        // message. Its state is logged just after its end.
        let mut ours = false;
        loop {
            while let Some(e) = self.poll_event()? {
                ours |= matches!(e.body, Body::InputUser(_));
                let ended = matches!(
                    e.body,
                    Body::ConversationState(ConversationState::Ended { .. })
                );
                self.show(e);
                if ours && ended {
                    TURN.store(false, SeqCst);
                    self.calls.clear();
                    self.streams.clear();
                    self.asking = None;
                    return Ok(());
                }
            }
            self.print_streams();
            if self.asking.is_some()
                && let Some(line) = self.take_line()
            {
                self.answer(&line);
                continue;
            }
            self.wait()?;
        }
    }

    /// Waits for an event, for what you type while an ask waits, or for the
    /// next refresh of a running command's output.
    fn wait(&mut self) -> Result<(), String> {
        let typing = self.asking.is_some() && self.tty && !self.eof;
        let mut fds = [
            libc::pollfd {
                fd: self.woken,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let n = if typing { 2 } else { 1 };
        let timeout = if self.calls.values().any(|c| c.running) {
            REFRESH_MS
        } else {
            -1
        };
        // SAFETY: `n` valid pollfds.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), n, timeout) };
        if ready < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(());
            }
            return Err(format!("poll: {e}"));
        }
        let mut byte = [0u8; 64];
        // SAFETY: reads into a valid buffer; the pipe doesn't block.
        while unsafe { libc::read(self.woken, byte.as_mut_ptr().cast(), byte.len()) } > 0 {}
        if typing && fds[1].revents != 0 {
            self.fill()?;
            if self.eof && self.asking.is_some() {
                say("\nno more input: the ask will expire\n");
            }
        }
        Ok(())
    }

    /// A line you typed, or `None` at the end of input.
    fn read_line(&mut self) -> Result<Option<String>, String> {
        loop {
            if let Some(line) = self.take_line() {
                return Ok(Some(line));
            }
            if self.eof {
                return Ok(None);
            }
            self.fill()?;
        }
    }

    fn take_line(&mut self) -> Option<String> {
        let end = match self.typed.iter().position(|&b| b == b'\n') {
            Some(k) => k + 1,
            None if self.eof && !self.typed.is_empty() => self.typed.len(),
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

    /// Reads what stdin has, waiting for it.
    fn fill(&mut self) -> Result<(), String> {
        let mut buf = [0u8; 4096];
        // SAFETY: reads into a valid buffer.
        let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
        match n {
            0 => self.eof = true,
            n if n > 0 => self.typed.extend_from_slice(&buf[..n as usize]),
            _ => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(format!("stdin: {e}"));
                }
            }
        }
        Ok(())
    }

    fn show(&mut self, e: Event) {
        let Some(id) = e.call else {
            match e.body {
                Body::ModelResponse(r) => self.model_text(&r.response),
                Body::TurnEnded(t) => {
                    let failure = self.failure.take();
                    match t.reason {
                        EndReason::Completed => {}
                        EndReason::StoppedByYou => say_line("stopped"),
                        EndReason::BudgetExhausted => {
                            say_line("the turn ended: its budget is spent")
                        }
                        EndReason::Failed => {
                            let why = t
                                .error
                                .or(failure)
                                .unwrap_or_else(|| "no reason given".into());
                            say_line(&format!("the turn failed: {}", clean(&why)));
                        }
                    }
                }
                _ => {}
            }
            return;
        };
        match e.body {
            Body::CallProposed(p) => {
                let args = self.text(&p.args);
                if p.tool != eft_loop::MODEL_TOOL {
                    say_line(&format!("- {}", summary(&p.tool, &args)));
                }
                let call = Call {
                    tool: p.tool,
                    args,
                    claims: None,
                    running: false,
                };
                self.calls.insert(id, call);
            }
            Body::CallDeclared(d) => {
                let args = self.text(&d.args);
                if let Some(call) = self.calls.get_mut(&id) {
                    call.args = args;
                    call.claims = Some(d.claims);
                }
                // Before it can run, so its output is all seen.
                if !self.streams.contains_key(&id) {
                    let rx = self.conv.stream(&id);
                    self.streams.insert(
                        id,
                        Stream {
                            rx,
                            cut: Vec::new(),
                        },
                    );
                }
            }
            Body::CallState(s) => match s.state {
                CallState::Asking => self.ask(id, s.deadline),
                CallState::Enforcing => {
                    if let Some(call) = self.calls.get_mut(&id) {
                        call.running = true;
                    }
                }
                state if state.is_final() => self.finished(&id, state, s.reason),
                _ => {}
            },
            Body::CallResult(r) => {
                self.finished(&id, r.state, None);
                // A command that failed says how.
                let out: Option<Value> = serde_json::from_str(&self.text(&r.output)).ok();
                let code = out.as_ref().and_then(|v| v["exit_code"].as_i64());
                let shell = self.calls.get(&id).is_some_and(|c| c.tool == "shell");
                if let Some(code) = code.filter(|&c| shell && c != 0) {
                    say_line(&format!("  exit code {code}"));
                }
            }
            _ => {}
        }
    }

    /// A call reached its final state.
    fn finished(&mut self, id: &CallId, state: CallState, reason: Option<String>) {
        if let Some(mut s) = self.streams.remove(id) {
            print_stream(&mut s);
            if !s.cut.is_empty() {
                say(&clean(&String::from_utf8_lossy(&s.cut)));
            }
        }
        if self.asking.as_ref().is_some_and(|a| a.call == *id) {
            self.asking = None;
            if !FRESH.load(SeqCst) {
                say("\n");
            }
        }
        let model = match self.calls.get_mut(id) {
            Some(call) => {
                call.running = false;
                call.tool == eft_loop::MODEL_TOOL
            }
            None => true,
        };
        let word = match state {
            CallState::Refused => "refused",
            CallState::Failed => "failed",
            CallState::Cancelled => "cancelled",
            _ => return,
        };
        if state != CallState::Cancelled {
            self.failure.clone_from(&reason);
        }
        if !model {
            let why = reason
                .map(|r| format!(": {}", clean(&r)))
                .unwrap_or_default();
            say_line(&format!("  {word}{why}"));
        }
    }

    fn model_text(&mut self, response: &BlobRef) {
        let reply: Option<Value> = serde_json::from_str(&self.text(response)).ok();
        let text = reply
            .as_ref()
            .and_then(|v| v["content"].as_str())
            .unwrap_or("");
        let text = text.trim_end();
        if text.is_empty() {
            return;
        }
        if !FRESH.load(SeqCst) {
            say("\n");
        }
        let mut out = io::stdout().lock();
        let written = writeln!(out, "{}", clean(text)).and_then(|()| out.flush());
        if let Err(e) = written {
            // Stdout was closed, as by `| head`: leave quietly.
            let code = if e.kind() == io::ErrorKind::BrokenPipe {
                0
            } else {
                1
            };
            std::process::exit(code);
        }
    }

    /// Shows an ask, and waits for your answer if there is a terminal.
    fn ask(&mut self, id: CallId, deadline: Option<Timestamp>) {
        if self.tty {
            // Nothing typed before the ask was shown may answer it.
            // SAFETY: tcflush takes no pointers.
            unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
            self.typed.clear();
        }
        let mut text = match self.calls.get(&id) {
            Some(call) => describe(call),
            None => format!("ask: call {} waits for your answer\n", clean(&id.0)),
        };
        if let Some(deadline) = deadline {
            let left = deadline.as_ms().saturating_sub(now_ms()) / 1000;
            let at = deadline.as_ms() / 1000 % 86_400;
            text.push_str(&format!(
                "  expires in {} min {} s, at {:02}:{:02}:{:02} UTC\n",
                left / 60,
                left % 60,
                at / 3600,
                at / 60 % 60,
                at % 60
            ));
        }
        if !self.tty {
            text.push_str(
                "  no terminal to answer on: the ask will expire, and the call be refused\n",
            );
        } else if self.eof {
            text.push_str("  no more input: the ask will expire, and the call be refused\n");
        } else {
            text.push_str(CHOOSE);
            self.asking = Some(Ask {
                call: id,
                editing: false,
            });
        }
        if !FRESH.load(SeqCst) {
            say("\n");
        }
        say(&text);
    }

    /// Takes a line you typed at an ask. Only an explicit allow allows.
    fn answer(&mut self, line: &str) {
        let Some(ask) = &mut self.asking else {
            return;
        };
        let line = line.trim();
        let reply = if ask.editing {
            if line.is_empty() {
                ask.editing = false;
                say(CHOOSE);
                return;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(args) => Reply::Edit(args.to_string()),
                Err(e) => {
                    say(&format!("not JSON: {e}\n{EDIT}"));
                    return;
                }
            }
        } else {
            match line {
                "allow" => Reply::Allow,
                "deny" => Reply::Deny,
                "edit" => {
                    ask.editing = true;
                    let args = self.calls.get(&ask.call).map_or("", |c| c.args.as_str());
                    // On one line, to copy and change.
                    let args = serde_json::from_str::<Value>(args)
                        .map_or_else(|_| args.to_string(), |v| v.to_string());
                    say(&format!("the arguments now:\n    {}\n{EDIT}", clean(&args)));
                    return;
                }
                _ => {
                    say(CHOOSE);
                    return;
                }
            }
        };
        let call = ask.call.clone();
        self.asking = None;
        match self.conv.answer(&call, reply) {
            Ok(()) => {}
            Err(eft::Error::NotAsking(_)) => say("the ask is over\n"),
            Err(e) => say(&format!("eft: {e}\n")),
        }
    }

    fn print_streams(&mut self) {
        for s in self.streams.values_mut() {
            print_stream(s);
        }
    }

    /// A blob's text, or what stands in for it.
    fn text(&self, blob: &BlobRef) -> String {
        match self.conv.blob(blob) {
            Ok(Content::Present(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
            Ok(Content::Redacted { reason }) => format!("[redacted: {reason}]"),
            Ok(Content::Missing) => "[missing]".into(),
            Err(e) => format!("[can't be read: {e}]"),
        }
    }
}

/// Shows what the command printed since last time, stdout and stderr alike.
fn print_stream(s: &mut Stream) {
    loop {
        match s.rx.try_recv() {
            Ok(chunk) => say(&clean(&decode(&mut s.cut, &chunk.bytes))),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
        }
    }
}

/// One line about a call: the tool and what it touches.
fn summary(tool: &str, args: &str) -> String {
    let v: Value = serde_json::from_str(args).unwrap_or(Value::Null);
    let s = |key: &str| v[key].as_str().map(clean);
    match (tool, v["op"].as_str(), s("path"), s("command"), s("cwd")) {
        ("fs", Some("read_file"), Some(path), ..) => format!("fs read {path}"),
        ("fs", Some("write_file"), Some(path), ..) => format!("fs write {path}"),
        ("shell", _, _, Some(command), Some(cwd)) => {
            let first = command.lines().next().unwrap_or("");
            let more = if first.len() < command.len() {
                " ..."
            } else {
                ""
            };
            format!("shell {}{more} (in {cwd})", cut(first, SUMMARY_CHARS))
        }
        _ => format!("{} {}", clean(tool), cut(&clean(args), SUMMARY_CHARS)),
    }
}

/// What an ask shows: what would happen, in enough detail to decide.
fn describe(call: &Call) -> String {
    let v: Value = serde_json::from_str(&call.args).unwrap_or(Value::Null);
    let s = |key: &str| v[key].as_str().map(clean);
    let tool = clean(&call.tool);
    let mut text = match (
        call.tool.as_str(),
        v["op"].as_str(),
        s("path"),
        s("command"),
        s("cwd"),
    ) {
        ("shell", _, _, Some(command), Some(cwd)) => {
            format!(
                "ask: {tool} would run this command, in {cwd}:\n{}",
                indent(&command)
            )
        }
        ("fs", Some("write_file"), Some(path), ..) => {
            let content = s("content").unwrap_or_default();
            let over = match v["version"].as_u64() {
                Some(version) => format!("replacing version {version}"),
                None => "a new file".into(),
            };
            format!(
                "ask: {tool} would write {path}, {over}, {} bytes:\n{}",
                v["content"].as_str().map_or(0, str::len),
                indent(&shorten(&content))
            )
        }
        ("fs", Some("read_file"), Some(path), ..) => format!("ask: {tool} would read {path}\n"),
        _ => {
            let args = match v {
                Value::Null => call.args.clone(),
                v => serde_json::to_string_pretty(&v).unwrap_or_default(),
            };
            format!(
                "ask: {tool} would run with these arguments:\n{}",
                indent(&shorten(&clean(&args)))
            )
        }
    };
    text.push_str(&match &call.claims {
        Some(c) => format!("  claims: {}\n", claims(c)),
        None => "  claims: none declared, so it may touch anything\n".into(),
    });
    text
}

fn claims(c: &Claims) -> String {
    let list = |keys: &[String]| keys.iter().map(|k| clean(k)).collect::<Vec<_>>().join(", ");
    let mut parts = Vec::new();
    if !c.reads.is_empty() {
        parts.push(format!("reads {}", list(&c.reads)));
    }
    if !c.writes.is_empty() {
        parts.push(format!("writes {}", list(&c.writes)));
    }
    let risk = match c.risk {
        Risk::ReadOnly => "read-only",
        Risk::Reversible => "reversible",
        Risk::Destructive => "destructive",
    };
    parts.push(risk.into());
    parts.join("; ")
}

/// Each line of `text`, indented, as untrusted text is shown.
fn indent(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        out.push_str("    ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `text`, cut after a number of lines or characters, with a mark that says
/// how much was left out.
fn shorten(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut kept = String::new();
    let mut shown = 0;
    for line in &lines {
        if shown == SHOWN_LINES || kept.len() + line.len() > SHOWN_CHARS {
            break;
        }
        kept.push_str(line);
        kept.push('\n');
        shown += 1;
    }
    if shown < lines.len() {
        let left = text.len() - kept.len().min(text.len());
        kept.push_str(&format!(
            "[cut here: {} more lines, {left} more bytes, not shown]\n",
            lines.len() - shown
        ));
    }
    kept
}

/// `text` cut after `max` characters, with `...` if it was.
fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((k, _)) => format!("{}...", &text[..k]),
        None => text.to_string(),
    }
}

/// `text` with what could take over the terminal escaped: control
/// characters other than newline and tab, and the characters that change
/// the direction of text.
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => out.push_str(&format!("\\u{{{:04x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Adds `bytes` to `cut`, the end of the last piece, and returns the text
/// they make. A character cut in two at the end waits in `cut`.
fn decode(cut: &mut Vec<u8>, bytes: &[u8]) -> String {
    cut.extend_from_slice(bytes);
    let mut text = String::new();
    loop {
        match std::str::from_utf8(cut) {
            Ok(s) => {
                text.push_str(s);
                cut.clear();
                return text;
            }
            Err(e) => {
                let good = e.valid_up_to();
                text.push_str(&String::from_utf8_lossy(&cut[..good]));
                match e.error_len() {
                    None => {
                        cut.drain(..good);
                        return text;
                    }
                    Some(bad) => {
                        text.push('\u{fffd}');
                        cut.drain(..good + bad);
                    }
                }
            }
        }
    }
}

/// Whether the source has changes not committed, which are not loaded.
fn uncommitted(source: &Path) -> bool {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    let out = git
        .arg("-C")
        .arg(source)
        .args(["status", "--porcelain"])
        .output();
    out.is_ok_and(|o| o.status.success() && !o.stdout.is_empty())
}

fn now_ms() -> u64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// Stand-in for the secret store: `~/.eft/secrets.toml`, a table of names
/// and values.
struct FileSecrets(HashMap<String, String>);

impl FileSecrets {
    fn load() -> Result<FileSecrets, String> {
        let Some(home) = std::env::var_os("HOME") else {
            return Err("HOME is not set".into());
        };
        let path = PathBuf::from(home).join(".eft").join("secrets.toml");
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        toml::from_str(&text)
            .map(FileSecrets)
            .map_err(|e| format!("{}: {e}", path.display()))
    }
}

impl Secrets for FileSecrets {
    fn resolve(&self, name: &str) -> Option<Secret> {
        self.0.get(name).map(|v| Secret::new(v.clone()))
    }
}

// What Ctrl-C needs to know. A signal handler can only write to a pipe;
// a thread reads it and acts.

/// A turn runs: Ctrl-C stops it instead of leaving.
static TURN: AtomicBool = AtomicBool::new(false);
/// How many times Ctrl-C was pressed during this turn.
static INTERRUPTS: AtomicU32 = AtomicU32::new(0);
/// The write end of the pipe the handler writes to.
static SIGNALS: AtomicI32 = AtomicI32::new(-1);
/// Stderr is at the start of a line.
static FRESH: AtomicBool = AtomicBool::new(true);
/// How to go on with the conversation, said on the way out.
static HINT: OnceLock<String> = OnceLock::new();
/// The conversation Ctrl-C stops.
static CONVERSATION: OnceLock<Arc<Conversation>> = OnceLock::new();

extern "C" fn on_sigint(_: libc::c_int) {
    let fd = SIGNALS.load(SeqCst);
    // SAFETY: write is async-signal-safe, and the pipe doesn't block.
    unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
}

/// Catches Ctrl-C. The first one in a turn stops the turn; the next one,
/// or one between turns, leaves at once.
fn on_ctrl_c() -> io::Result<()> {
    let (read, write) = pipe()?;
    // The reading thread waits for a byte.
    // SAFETY: fcntl on a pipe this process owns.
    unsafe {
        let flags = libc::fcntl(read, libc::F_GETFL);
        libc::fcntl(read, libc::F_SETFL, flags & !libc::O_NONBLOCK);
    }
    SIGNALS.store(write, SeqCst);
    // SAFETY: a zeroed sigaction is valid, and the handler only writes to
    // the pipe.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_sigint as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    thread::spawn(move || {
        let mut byte = [0u8; 1];
        loop {
            // SAFETY: reads into a valid one-byte buffer.
            let n = unsafe { libc::read(read, byte.as_mut_ptr().cast(), 1) };
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if n <= 0 || !TURN.load(SeqCst) || INTERRUPTS.fetch_add(1, SeqCst) > 0 {
                leave();
            }
            raw_say("\nstopping... (Ctrl-C again leaves at once)\n");
            // Stopping takes a lock the turn's start may hold: not here,
            // so a second Ctrl-C is never kept waiting.
            if let Some(conv) = CONVERSATION.get() {
                let conv = conv.clone();
                thread::spawn(move || conv.stop());
            }
        }
    });
    Ok(())
}

/// Leaves at once, with the exit code for Ctrl-C: no turn is waited for.
fn leave() -> ! {
    raw_say("\n");
    if let Some(hint) = HINT.get() {
        raw_say(hint);
    }
    // SAFETY: ends the process; nothing runs after it.
    unsafe { libc::_exit(STOPPED) }
}

/// Writes to stderr without its lock, which the main thread may hold.
fn raw_say(text: &str) {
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

/// Writes to stderr. A failed write is not worth stopping for.
fn say(text: &str) {
    if text.is_empty() {
        return;
    }
    let _ = io::stderr().write_all(text.as_bytes());
    FRESH.store(text.ends_with('\n'), SeqCst);
}

/// Writes a line to stderr, on a line of its own.
fn say_line(text: &str) {
    if !FRESH.load(SeqCst) {
        say("\n");
    }
    say(text);
    say("\n");
}

/// Wakes [`Chat::wait`] by writing to its pipe.
struct Wakeup(RawFd);

impl Wake for Wakeup {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // SAFETY: writes one byte; the pipe doesn't block, and a full one
        // already wakes the reader.
        unsafe { libc::write(self.0, [1u8].as_ptr().cast(), 1) };
    }
}

/// A pipe whose ends don't block and are closed in the commands eft runs.
fn pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe fills two fds; fcntl only sets their flags.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    Ok((fds[0], fds[1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_escapes_what_could_take_over_the_terminal() {
        let text = "a\tb\nc\x1b[2J\r\x07\x7f\u{9b}d\u{202e}e\u{2066}f é";
        assert_eq!(
            clean(text),
            "a\tb\nc\\x1b[2J\\x0d\\x07\\x7f\\x9bd\\u{202e}e\\u{2066}f é"
        );
    }

    #[test]
    fn decode_keeps_a_character_cut_in_two_for_the_next_piece() {
        let mut cut = Vec::new();
        let e = "é".as_bytes();
        assert_eq!(decode(&mut cut, &[b'a', e[0]]), "a");
        assert_eq!(decode(&mut cut, &[e[1], b'b']), "éb");
        assert_eq!(decode(&mut cut, &[0xff, b'c']), "\u{fffd}c");
        assert!(cut.is_empty());
    }

    #[test]
    fn shorten_marks_what_it_leaves_out() {
        let long: String = (0..100).map(|k| format!("line {k}\n")).collect();
        let short = shorten(&long);
        assert_eq!(short.lines().count(), SHOWN_LINES + 1);
        assert!(
            short.ends_with("[cut here: 60 more lines, 480 more bytes, not shown]\n"),
            "{short}"
        );
        assert_eq!(shorten("a\nb\n"), "a\nb\n");
    }
}
