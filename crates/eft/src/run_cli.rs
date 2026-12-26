//! `eft run`: chat with the agent in the terminal.
//!
//! It is shown in one of two ways. In a terminal, the conversation is
//! printed above an input box, drawn by the `tui` crate, with a status line
//! under it. Otherwise, and with `--plain`, it is lines: the model's text
//! is the output, on stdout, and everything else goes to stderr: what the
//! agent does, its asks, the prompts and the errors. The conversation is
//! the same either way; only [`View`] differs.
//!
//! Above the box, an empty line sets apart what you sent, what the model
//! thought, what it said and what the agent did, and the model's text is
//! shown as the Markdown it is ([`crate::markdown`]). With lines it is left
//! as the model wrote it.
//!
//! Text from the model, tools and files is escaped before it is shown, so
//! it can't move the cursor, hide text or draw an ask of its own.
//!
//! With lines, eft never changes the terminal's mode: it reads whole lines,
//! as the terminal gives them. The box changes it, and gives it back
//! however eft ends.
//!
//! Only a call that is asking takes an answer (V1): nothing typed or pasted
//! before an ask is shown answers it. In the box you choose the answer, and
//! what you were typing when the ask came is none. Nor is a paste: the box
//! drops it, with what came in the same read after it. It knows a paste by
//! the marks the terminal puts around it. A terminal that lets a paste hold
//! an end mark of its own sends the rest as typing: the box drops that too
//! when it comes with the paste or with the terminal's own end mark, and
//! can't tell it from typing when it comes in a later read without that
//! mark. With lines, a paste comes as the lines you type do, and can't be
//! told apart.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

use clap::Args;
use event_log::{Subscription, SubscriptionItem};
use gateway::Secrets;
use harness::{Conversation, ConversationSpec, FileSecrets, Harness, UserAnswer};
use serde_json::Value;
use tui::signal::{drain, pipe, ring};
use tui::{Colors, Tui};
use types::{
    Allow, BlobRef, Body, CallId, CallState, Commit, ConversationId, ConversationState, EndReason,
    Event, Seq, Timestamp,
};
use versions::Versions;

use crate::ask::{describe, named, question};
use crate::call::{self, Call, Calls, Gave, call_rows, read_gave, summary};
use crate::ctrl_c;
use crate::exit_codes;
use crate::lines::{self, Lines, say};
use crate::names;
use crate::stream::{Stream, end_stream, print_stream};
use crate::text::{self, clean, cut, home_short, took};
use crate::view::{Boxed, Kind, View};

mod commands;

use commands::{MENU, command};

/// How a chat on the screen of `eft` alone ends when you sent `/exit`: that
/// leaves too. Any other end goes back to it.
pub(crate) const LEAVE_ALL: u8 = 10;

/// Shown after the text of a reply that broke off, if it was shown: what
/// comes next is a new reply, and does not go on with it.
const STARTS_ANEW: &str = "[the reply broke off here, and starts anew]";

/// How often a running command's output is shown, in milliseconds.
const REFRESH_MS: i32 = 50;

/// The mark above the box while a turn runs: one after the other,
/// each for `MARK_MS`, so you see that eft is not stuck.
const MARKS: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const MARK_MS: i32 = 100;

/// How often a turn that logs nothing is asked whether it stopped on an
/// error, in milliseconds.
const ALIVE_MS: i32 = 250;

/// How much of the conversation's name the status line shows, at most.
const NAME_CHARS: usize = 40;

const CHOOSE: &str = "allow, deny or edit? ";
const EDIT: &str = "new arguments, as JSON on one line (empty to go back): ";
/// What the box says when it drops a paste at an ask.
const NO_PASTE: &str = "a paste never answers an ask, so it was dropped";

#[derive(Args)]
#[command(after_help = concat!(
    "Examples:\n",
    "  eft run\n",
    "  eft run 'Why does the build fail?'\n",
    "  eft run --workspace ~/code/app\n",
    "  eft run --resume conv_01JE7Q\n",
    "  eft run -p 'What does this repo do?'\n",
    "  eft run --allow edits\n\n",
    "In a terminal, you type in a box under the conversation; /help lists\n",
    "the keys. With --plain, or without a terminal, it reads whole lines:\n",
    "the model's text goes to stdout, and the rest goes to stderr. A file\n",
    "or a pipe gets each reply once it is whole.\n",
    "Ctrl-D leaves. Ctrl-C stops a turn, and a second one exits at once.\n\n",
    "With -p, it sends one message and exits when the turn ends: with 0 if\n",
    "the turn completed, 1 if it failed or its budget was spent, and 3 if\n",
    "you stopped it. Stdin is read only for your answer to an ask, in a\n",
    "terminal: without one, an ask expires and the call is refused.\n\n",
    "--allow answers yes in advance to the asks it covers, for the rest of\n",
    "the conversation: edits covers reading and writing files inside the\n",
    "workspace, except those that often hold secrets, as .env; all covers\n",
    "every call. A policy's deny stays a deny. A resumed conversation keeps\n",
    "what it allowed, unless you say again. Without --allow, a new one starts\n",
    "with the permissions in the settings of eft.\n\n",
    exit_codes!()
))]
pub struct RunArgs {
    /// Send this first, and go on from there.
    #[arg(value_name = "MESSAGE", value_parser = not_empty, conflicts_with = "prompt")]
    message: Option<String>,
    /// The directory the conversation works in [default: the current directory].
    #[arg(long, value_name = "DIR")]
    workspace: Option<PathBuf>,
    /// Go on with a conversation, in the workspace it started in.
    #[arg(long, value_name = "ID", conflicts_with = "workspace")]
    resume: Option<String>,
    /// Run this version of the agent: a commit of its source, by any name
    /// git has for it [default: the latest, taken anew before each turn].
    #[arg(long, value_name = "COMMIT")]
    version: Option<String>,
    /// Read whole lines, as the terminal gives them, without the box.
    #[arg(long)]
    plain: bool,
    /// Send this one message, show its turn as --plain does, and exit.
    #[arg(short, long, value_name = "PROMPT", value_parser = not_empty)]
    prompt: Option<String>,
    /// With -p, print each event of the turn as it is logged, one JSON
    /// object per line, in place of the model's text.
    #[arg(long, requires = "prompt")]
    json: bool,
    /// What the agent may do without asking you: ask (nothing), edits or all.
    #[arg(long, value_name = "WHAT", value_parser = allowed)]
    allow: Option<Allow>,
    /// On the screen of `eft` alone, which has it back after, and the other
    /// end of this socket.
    #[arg(long, hide = true, value_name = "FD")]
    within: Option<RawFd>,
}

pub(crate) fn allowed(what: &str) -> Result<Allow, String> {
    [Allow::Ask, Allow::Edits, Allow::All]
        .into_iter()
        .find(|a| a.name() == what)
        .ok_or_else(|| "it is ask, edits or all".into())
}

fn not_empty(prompt: &str) -> Result<String, String> {
    if prompt.trim().is_empty() {
        return Err("the prompt is empty".into());
    }
    Ok(prompt.into())
}

pub fn run(args: RunArgs) -> ExitCode {
    if let Err(e) = ctrl_c::catch() {
        say(&format!("eft: Ctrl-C can't be caught: {e}\n"));
        return ExitCode::FAILURE;
    }
    let result = chat(args);
    if !lines::fresh() {
        say("\n");
    }
    if let Err(e) = &result {
        say(&format!("eft: {}\n", clean(e)));
    }
    say(&ctrl_c::hint());
    result.unwrap_or(ExitCode::FAILURE)
}

fn chat(args: RunArgs) -> Result<ExitCode, String> {
    let source = harness::default_source().ok_or("HOME is not set")?;
    if !source.exists() {
        return Err(format!(
            "there is no agent at {}; run `eft init` to make one",
            source.display()
        ));
    }
    let path = harness::default_secrets().ok_or("HOME is not set")?;
    let secrets = Arc::new(FileSecrets::open(&path).map_err(|e| e.to_string())?);
    let version = args.version.map(Commit);
    let harness =
        Harness::load(&source, version.as_ref(), secrets.clone()).map_err(|e| e.to_string())?;
    keyed(&harness, &secrets)?;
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
    ctrl_c::go_on(conv.id());
    ctrl_c::stops(conv.clone());

    let mut chat = Chat::new(harness, conv)?;
    chat.log.allow = args.allow;
    chat.eft = args.within.map(socket).transpose()?;
    let past;
    (chat.workspace, past) = chat.catch_up()?;
    // A version you named is run as it is, whatever is not committed.
    let warning = (version.is_none() && uncommitted(&source)).then(|| {
        format!(
            "warning: {} has changes that are not committed; they are not used until you commit them\n",
            source.display()
        )
    });
    if !args.plain && args.prompt.is_none() && chat.tty && (chat.eft.is_some() || boxable()) {
        chat.open_box(past, warning)?;
    } else {
        say(&format!(
            "conversation  {id} ({how})\nworkspace     {}\nmodel         {}\n",
            clean(&chat.workspace),
            clean(&chat.harness.model().name)
        ));
        if let Some(warning) = warning {
            say(&warning);
        }
        if args.prompt.is_none() {
            say("Ctrl-D leaves. Ctrl-C stops a turn.\n");
        }
    }
    if let Some(prompt) = &args.prompt {
        // A turn that a crash left open runs first, and is not the prompt's.
        lines::only_prompt(args.json);
        return Ok(match chat.turn(prompt)? {
            EndReason::Completed => ExitCode::SUCCESS,
            EndReason::StoppedByYou => ExitCode::from(ctrl_c::STOPPED as u8),
            EndReason::BudgetExhausted | EndReason::Failed => ExitCode::FAILURE,
        });
    }
    // A version you named is the one that runs, whatever comes.
    let latest = version.is_none().then_some((&*source, &secrets));
    chat.messages(args.message, latest)
}

/// Fails if the key of the model of `harness` is not among `secrets`.
fn keyed(harness: &Harness, secrets: &FileSecrets) -> Result<(), String> {
    match &harness.model().key {
        Some(key) if secrets.resolve(&key.secret).is_none() => {
            let name = &key.secret;
            Err(format!(
                "the model's key, the secret `{name}`, is not set; run `eft secret set {name}`"
            ))
        }
        _ => Ok(()),
    }
}

/// The socket to the `eft` that started this one, which it left open as `fd`.
fn socket(fd: RawFd) -> Result<UnixStream, String> {
    // The commands that the agent runs don't get it.
    // SAFETY: fcntl fails if `fd` is not open.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        let e = io::Error::last_os_error();
        return Err(format!("--within is for eft itself: {e}"));
    }
    // SAFETY: it is open, and nothing else here has it.
    Ok(unsafe { UnixStream::from_raw_fd(fd) })
}

/// Whether stdout is a terminal that can draw the box.
fn boxable() -> bool {
    // SAFETY: isatty only reads its argument.
    let tty = unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1;
    let term = std::env::var_os("TERM");
    tty && term.is_some_and(|t| !t.is_empty() && t != "dumb")
}

/// An ask that waits for your answer.
struct Ask {
    call: CallId,
    /// With lines: you typed edit, and the new arguments come next.
    editing: bool,
    /// What a yes to more than this call allows.
    more: Allow,
    deadline: Option<Timestamp>,
}

/// What the chat knows of its conversation, from its log and from you.
/// `/clear` starts it anew.
struct Log {
    /// Every event of the conversation, from the first.
    events: Subscription,
    /// The last event that was read.
    seen: Seq,
    calls: Calls,
    /// The tool calls since eft run started, or since the last /clear, in
    /// the groups that a line counts, the first first.
    groups: Vec<Vec<CallId>>,
    /// What each of those calls gave, once it did: it is read only once.
    gave: HashMap<CallId, Gave>,
    streams: HashMap<CallId, Stream>,
    /// What --allow or /permissions said between two turns, until the next
    /// message: sent with it, as sending takes the lease, and with it a
    /// turn left open by a crash runs, which is shown only then.
    allow: Option<Allow>,
    /// What the conversation allows without asking, as its log says. `None`
    /// before its first message: then it is what the settings say.
    allowed: Option<Allow>,
    /// Why the last call failed, for a turn that fails without saying why.
    failure: Option<String>,
    /// Whether the model call that just ended showed its reasoning, and
    /// its text, while the reply came.
    streamed: (bool, bool),
    /// What the conversation does.
    state: ConversationState,
}

impl Log {
    /// Nothing of `events`, which start at the first, is read yet.
    fn new(events: Subscription) -> Log {
        Log {
            events,
            seen: 0,
            calls: Calls::new(),
            groups: Vec::new(),
            gave: HashMap::new(),
            streams: HashMap::new(),
            allow: None,
            allowed: None,
            failure: None,
            streamed: (false, false),
            state: ConversationState::Idle,
        }
    }

    /// Whether a turn runs and does not wait for you.
    fn working(&self) -> bool {
        matches!(self.state, ConversationState::Running { .. })
    }
}

struct Chat {
    conv: Arc<Conversation>,
    /// The version of the agent that runs its turns.
    harness: Harness,
    /// A version that did not load or start: said once, and not tried
    /// again.
    refused: Option<Commit>,
    /// Whether the agent's source could not be read: said once.
    lost: bool,
    log: Log,
    /// Wakes `wait` when `events` has more.
    waker: Waker,
    woken: RawFd,
    /// The write end of the pipe that `woken` reads, for Ctrl-C once the box
    /// is drawn.
    wake: RawFd,
    /// Stdin is a terminal, so an ask can be answered.
    tty: bool,
    /// Stdin has ended.
    eof: bool,
    /// On the screen of `eft` alone: the socket to it. See
    /// `control_cli::running` for what they say.
    eft: Option<UnixStream>,
    /// `/exit` was sent.
    exit: bool,
    /// Left was pressed: back to `eft` alone, which this ends for once
    /// nothing runs or waits.
    back: bool,
    /// `eft` alone has the screen, and the turn goes on.
    away: bool,
    asking: Option<Ask>,
    /// What you allowed at an ask of this turn. The calls that came with it
    /// may still ask, as it lands with the next step.
    ahead: Allow,
    view: Box<dyn View>,
    // What only the box uses.
    /// Messages you sent during a turn, to send after it.
    queued: VecDeque<String>,
    /// The workspace and the conversation, for the status line.
    place: String,
    /// The workspace, for the header and /clear.
    workspace: String,
    /// When the last turn started.
    since: Instant,
}

impl Chat {
    fn new(harness: Harness, conv: Arc<Conversation>) -> Result<Chat, String> {
        let (woken, wake) = pipe().map_err(|e| format!("a pipe: {e}"))?;
        // Subscribed before the first send, so no event is missed.
        let events = conv.subscribe(1).map_err(|e| e.to_string())?;
        // SAFETY: isatty only reads its argument.
        let tty = unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;
        Ok(Chat {
            conv,
            harness,
            refused: None,
            lost: false,
            log: Log::new(events),
            waker: Waker::from(Arc::new(Wakeup(wake))),
            woken,
            wake,
            tty,
            eof: false,
            eft: None,
            exit: false,
            back: false,
            away: false,
            asking: None,
            ahead: Allow::Ask,
            view: Box::new(Lines::new(tty)),
            queued: VecDeque::new(),
            place: String::new(),
            workspace: String::new(),
            since: Instant::now(),
        })
    }

    /// Draws the box, with the turns of `past` above it, then `warning`.
    fn open_box(&mut self, past: Vec<Event>, warning: Option<String>) -> Result<(), String> {
        let start = match self.eft {
            Some(_) => Tui::start_within,
            None => Tui::start,
        };
        let tui = start(Colors::from_env()).map_err(|e| format!("the terminal: {e}"))?;
        ctrl_c::wakes(self.wake);
        let mut view = Boxed::new(tui);
        view.tui.set_commands(&MENU);
        self.view = Box::new(view);
        self.header();
        self.show_past(past);
        if let Some(warning) = warning {
            self.view.say_line(Kind::Error, warning.trim_end());
        }
        self.status();
        Ok(())
    }

    /// Runs a turn for `first` and for each message after it, until you
    /// leave. Each runs on the version that `latest`, the agent's source,
    /// has then, if it is given.
    fn messages(
        &mut self,
        mut first: Option<String>,
        latest: Option<(&Path, &Arc<FileSecrets>)>,
    ) -> Result<ExitCode, String> {
        loop {
            if first.is_none() {
                self.view.waits();
            }
            let line = match first.take() {
                Some(message) => {
                    // The box is seen before a new version loads.
                    self.view.draw();
                    message
                }
                None => match self.read_line()? {
                    Some(line) => line,
                    None if self.eft.is_some() && self.exit => {
                        return Ok(ExitCode::from(LEAVE_ALL));
                    }
                    None => return Ok(ExitCode::SUCCESS),
                },
            };
            if !line.trim().is_empty() {
                if let Some((source, secrets)) = latest {
                    self.renew(source, secrets)?;
                }
                self.turn(&line)?;
            }
        }
    }

    /// Reads what the log has already: the workspace, and every event.
    fn catch_up(&mut self) -> Result<(String, Vec<Event>), String> {
        let (mut workspace, mut past) = (String::new(), Vec::new());
        while let Some(e) = self.poll_event()? {
            if let Body::ConversationStarted(s) = &e.body {
                workspace.clone_from(&s.workspace);
            }
            past.push(e);
        }
        Ok((workspace, past))
    }

    /// Shows the turns of `past`, events from before eft run started, as
    /// they were shown then. What was asked is not: it was answered, and a
    /// call says how it ended where its line opens.
    fn show_past(&mut self, past: Vec<Event>) {
        // When the turn that is read started.
        let mut since = None;
        for e in past {
            let (at, call) = (e.ts, e.call.clone());
            match &e.body {
                Body::InputUser(m) | Body::InputSteer(m) => {
                    since.get_or_insert(at);
                    let text = clean(&self.text(&m.message));
                    self.view.sent(&text);
                }
                Body::ConversationState(ConversationState::Ended { reason }) => {
                    if let Some(since) = since.take() {
                        let took = at.as_ms().saturating_sub(since.as_ms());
                        let text = worked(*reason, Duration::from_millis(took), at.as_ms());
                        self.view.worked(&text);
                    }
                }
                Body::ConversationState(_) => {}
                Body::CallDeclared(_) | Body::CallState(_) | Body::CallResult(_) => {
                    let conv = &self.conv;
                    call::take(&mut self.log.calls, &e, |_, args| {
                        text::blob(conv.blob(args))
                    });
                    if let Body::CallState(s) = &e.body
                        && matches!(s.state, CallState::Refused | CallState::Failed)
                    {
                        self.log.failure.clone_from(&s.reason);
                    }
                }
                _ => self.show(e),
            }
            // It is over: no other event of it comes, but of a turn that a
            // crash left open.
            if let Some(call) = call.and_then(|id| self.log.calls.get_mut(&id)) {
                call.running = false;
            }
        }
        self.log.failure = None;
        self.log
            .calls
            .retain(|_, c| c.tool != agent_loop::MODEL_TOOL);
        // What each line opens on, now that all of it is known.
        for k in 0..self.log.groups.len() {
            let fold = self.fold(k);
            self.view.set_fold(k, fold);
        }
    }

    /// The next event if there is one now.
    fn poll_event(&mut self) -> Result<Option<Event>, String> {
        let mut cx = Context::from_waker(&self.waker);
        loop {
            return match self.log.events.poll_next(&mut cx) {
                Poll::Pending => Ok(None),
                Poll::Ready(Some(Ok(SubscriptionItem::Event(e)))) => {
                    self.log.seen = e.seq;
                    match &e.body {
                        Body::InputAllow(a) => self.log.allowed = Some(a.allow),
                        Body::InputUser(_) => {
                            self.log.allowed.get_or_insert_default();
                        }
                        _ => {}
                    }
                    Ok(Some(e))
                }
                // It goes on from storage.
                Poll::Ready(Some(Ok(SubscriptionItem::Lagged { .. }))) => continue,
                Poll::Ready(Some(Err(e))) => Err(e.to_string()),
                Poll::Ready(None) => Err("the log was closed".into()),
            };
        }
    }

    /// Takes the agent's version as it is now, if that is another than the
    /// one that runs: a candidate landed, or you rolled back. This is
    /// between two turns, so each turn runs on one version (V7). With a
    /// version that does not load or start, the one that ran goes on.
    fn renew(&mut self, source: &Path, secrets: &Arc<FileSecrets>) -> Result<(), String> {
        let short = |c: &Commit| c.0.get(..12).unwrap_or(&c.0).to_string();
        let ran = self.harness.version().clone();
        let now = match Versions::open(source).and_then(|v| v.head()) {
            Ok(now) => now,
            Err(e) => {
                if !std::mem::replace(&mut self.lost, true) {
                    let text =
                        format!("the agent's source: {e}; version {} goes on\n", short(&ran));
                    self.view.say(Kind::Error, &text);
                }
                return Ok(());
            }
        };
        self.lost = false;
        if now == ran || Some(&now) == self.refused.as_ref() {
            return Ok(());
        }
        let id = self.conv.id().clone();
        let said = |e: harness::Error| e.to_string();
        let load = || -> Result<(Harness, Conversation, Subscription), String> {
            let harness = Harness::load(source, Some(&now), secrets.clone()).map_err(said)?;
            keyed(&harness, secrets)?;
            let conv = harness.resume(&id).map_err(said)?;
            // It reads on where the old one stopped.
            let events = conv.subscribe(self.log.seen + 1).map_err(said)?;
            Ok((harness, conv, events))
        };
        let (harness, conv, events) = match load() {
            Ok(loaded) => loaded,
            Err(e) => {
                self.refuse(now, "load", &e);
                return Ok(());
            }
        };
        // The old one gives the conversation up, and the new one takes
        // it. A version that loads may still not start, as with two
        // plugins that have a tool of one name: then the old one takes
        // the conversation again.
        self.log.events = events;
        self.hand(conv);
        if let Err(e) = self.conv.start() {
            let old = self.harness.resume(&id).map_err(said)?;
            let events = old.subscribe(self.log.seen + 1).map_err(said)?;
            self.log.events = events;
            self.hand(old);
            self.refuse(now, "start", &e.to_string());
            return Ok(());
        }
        let text = format!("the agent is now version {}\n", short(&now));
        self.view.say(Kind::Header, &text);
        (self.harness, self.refused) = (harness, None);
        Ok(())
    }

    /// Says once that the version `new` does not `load` or `start`, and
    /// why. It is not tried again.
    fn refuse(&mut self, new: Commit, what: &str, why: &str) {
        let short = |c: &Commit| c.0.get(..12).unwrap_or(&c.0).to_string();
        let text = format!(
            "version {} of the agent does not {what}, so version {} goes on: {}\n",
            short(&new),
            short(self.harness.version()),
            clean(why)
        );
        self.view.say(Kind::Error, &text);
        self.refused = Some(new);
    }

    /// Makes `conv` the conversation's handle, once its events are those
    /// the log reads. The handle before it is dropped: its worker ends, and
    /// gives up the lease.
    fn hand(&mut self, conv: Conversation) {
        let conv = Arc::new(conv);
        ctrl_c::stops(conv.clone());
        let mut old = std::mem::replace(&mut self.conv, conv);
        loop {
            // Ctrl-C's thread may hold it for a moment.
            match Arc::try_unwrap(old) {
                Ok(conv) => break drop(conv),
                Err(held) => old = held,
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Sends `text` and shows the turn it opens, until it ends. Returns
    /// why it ended.
    fn turn(&mut self, text: &str) -> Result<EndReason, String> {
        self.view.sent(&clean(text));
        self.view.draw();
        ctrl_c::turn_starts();
        self.since = Instant::now();
        let first = self.log.allowed.is_none();
        let starts = Some(self.harness.allow()).filter(|&a| first && a != Allow::Ask);
        if let Some(allow) = self.log.allow.take().or(starts) {
            self.conv.allow(allow).map_err(|e| e.to_string())?;
        }
        self.conv.send(text).map_err(|e| e.to_string())?;
        // A turn left open by a crash may run first; ours starts with our
        // message. Its state is logged just after its end.
        let mut ours = false;
        loop {
            let mut drawn = Instant::now();
            while let Some(e) = self.poll_event()? {
                // Many events at once are seen as they are read.
                if drawn.elapsed() >= Duration::from_millis(REFRESH_MS as u64) {
                    self.view.draw();
                    drawn = Instant::now();
                }
                if matches!(e.body, Body::InputUser(_)) {
                    ours = true;
                    lines::started();
                }
                let ended = match e.body {
                    Body::ConversationState(ConversationState::Ended { reason }) => Some(reason),
                    _ => None,
                };
                lines::event(&e)?;
                // How long it took, before the status says it is over.
                if ours && let Some(reason) = ended {
                    let text = worked(reason, self.since.elapsed(), now_ms());
                    self.view.worked(&text);
                }
                let call = e.call.clone();
                self.show(e);
                // What the call's line opens on.
                if let Some(id) = call {
                    self.sync(&id);
                }
                if ours && let Some(reason) = ended {
                    self.end_turn();
                    return Ok(reason);
                }
            }
            // A turn that can't go on logs no end: its error is all there is.
            if let Some(e) = self.conv.failure() {
                ctrl_c::turn_ended();
                return Err(e.to_string());
            }
            self.print_streams();
            if self.log.working() {
                self.status();
            }
            if self.asking.is_some()
                && let Some(line) = self.take_line()
            {
                self.answer(&line);
                continue;
            }
            self.wait()?;
        }
    }

    /// A turn is over: nothing runs or waits any more.
    fn end_turn(&mut self) {
        ctrl_c::turn_ended();
        // The tool calls open after the turn too.
        self.log
            .calls
            .retain(|_, c| c.tool != agent_loop::MODEL_TOOL);
        let mut stopped = Vec::new();
        for (id, call) in self.log.calls.iter_mut() {
            if std::mem::take(&mut call.running) {
                stopped.push(id.clone());
            }
        }
        self.log.streams.clear();
        for id in &stopped {
            self.sync(id);
        }
        self.ahead = Allow::Ask;
        self.end_ask();
        self.status();
    }

    /// Waits for an event, for what you type while an ask waits, or for the
    /// next refresh of a running command's output. In the box, you may type
    /// at any time, and a resize or a return from Ctrl-Z draws it again.
    fn wait(&mut self) -> Result<(), String> {
        self.time_left();
        self.view.draw();
        let answers = self.asking.is_some() && self.tty;
        let typing = !self.eof && !self.away && (self.view.always_reads() || answers);
        let pollfd = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // A negative fd is not polled.
        let stdin = if typing { libc::STDIN_FILENO } else { -1 };
        let signals = self.view.signal_fd().unwrap_or(-1);
        let eft = self.eft.as_ref().map_or(-1, AsRawFd::as_raw_fd);
        let mut fds = [self.woken, stdin, signals, eft].map(pollfd);
        let timeout = if self.away {
            // Nothing is seen of what moves.
            ALIVE_MS
        } else if self.log.calls.values().any(|c| c.running) {
            REFRESH_MS
        } else if self.log.working() && self.view.always_reads() {
            MARK_MS
        } else if ctrl_c::in_turn() {
            ALIVE_MS
        } else {
            -1
        };
        // SAFETY: four valid pollfds.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 4, timeout) };
        if ready < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                return Ok(());
            }
            return Err(format!("poll: {e}"));
        }
        drain(self.woken);
        if ctrl_c::stopping() {
            let text = "stopping... (Ctrl-C again leaves at once)";
            self.view.say_line(Kind::Doing, text);
        }
        if fds[2].revents != 0 {
            self.view.signaled();
        }
        if fds[3].revents != 0 {
            self.told()?;
        }
        if typing && fds[1].revents != 0 {
            self.fill()?;
            if self.eof && self.asking.is_some() {
                self.view.no_answer("no more input: the ask will expire");
            }
        }
        Ok(())
    }

    /// Goes back to `eft` alone: at once, and a turn that runs goes on
    /// without the screen.
    fn go_back(&mut self) {
        let Some(eft) = &mut self.eft else {
            return;
        };
        self.back = true;
        if ctrl_c::in_turn() {
            self.view.give_back();
            self.away = true;
            // If it is gone, the socket says so next.
            let _ = eft.write_all(format!("{}\n", self.conv.id().0).as_bytes());
        }
    }

    /// `eft` alone gives the screen again, or it ended: then a turn that
    /// goes on without the screen stops, as nobody would know of it.
    fn told(&mut self) -> Result<(), String> {
        let Some(eft) = &mut self.eft else {
            return Ok(());
        };
        if !matches!(eft.read(&mut [0]), Ok(1)) {
            self.eft = None;
            if self.away {
                self.eof = true;
                self.queued.clear();
                self.conv.stop().map_err(|e| e.to_string())?;
            }
            return Ok(());
        }
        (self.away, self.back) = (false, false);
        self.view.take_again();
        let _ = eft.write_all(b"\n");
        // You may have named it there.
        self.name_place();
        self.status();
        Ok(())
    }

    /// A line you typed, or `None` at the end of input.
    fn read_line(&mut self) -> Result<Option<String>, String> {
        // How the last turn ended is seen before the next one starts.
        self.view.draw();
        loop {
            let queued = self.queued.pop_front();
            if let Some(line) = queued.or_else(|| self.view.line(self.eof)) {
                return Ok(Some(line));
            }
            if self.eof || self.back {
                return Ok(None);
            }
            if self.view.always_reads() {
                self.wait()?;
            } else {
                self.fill()?;
            }
        }
    }

    /// The next line you typed at an ask.
    fn take_line(&mut self) -> Option<String> {
        self.view.line(self.eof)
    }

    /// Reads what stdin has, waiting for it.
    fn fill(&mut self) -> Result<(), String> {
        for event in self.view.read().map_err(|e| format!("stdin: {e}"))? {
            match event {
                tui::Event::Line(line) => self.entered(line),
                tui::Event::Leave if self.eft.is_none() => self.eof = true,
                tui::Event::Leave | tui::Event::Back => {
                    self.go_back();
                    if self.away {
                        // What came with it is not for here.
                        break;
                    }
                }
                tui::Event::Chose(k) => self.chose(k),
                tui::Event::PasteDropped => self.view.say_line(Kind::Ask, NO_PASTE),
            }
        }
        self.status();
        // What you sent waits, and a new version of the agent may load first.
        self.view.draw();
        Ok(())
    }

    /// Shows anew what the line of `id`'s group opens on.
    fn sync(&mut self, id: &CallId) {
        // Most often one of the last.
        let Some(k) = self.log.groups.iter().rposition(|g| g.contains(id)) else {
            return;
        };
        let fold = self.fold(k);
        self.view.set_fold(k, fold);
    }

    /// The line of group `k`, and its calls in full, which it opens on.
    fn fold(&mut self, k: usize) -> tui::Fold {
        let group = self
            .log
            .groups
            .get(k)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let calls: Vec<(&CallId, &Call)> = group
            .iter()
            .filter_map(|id| Some((id, self.log.calls.get(id)?)))
            .collect();
        let conv = &self.conv;
        read_gave(&mut self.log.gave, &calls, |o| text::blob(conv.blob(o)));
        let n = calls.len();
        let head = format!("{n} tool call{}", if n == 1 { "" } else { "s" });
        let mut rows = Vec::new();
        for (id, call) in calls {
            if !rows.is_empty() {
                rows.push(Default::default());
            }
            rows.extend(call_rows(call, self.log.gave.get(id)));
            // What it printed so far, while it runs.
            if let Some(s) = self.log.streams.get(id) {
                rows.extend(s.tail.rows());
            }
        }
        tui::Fold { head, rows }
    }

    /// Takes a line you sent in the box: a command, or a message to send.
    fn entered(&mut self, line: String) {
        // With more to say, you stay.
        self.back = false;
        let typed = line.trim();
        if let Some((command, what)) = command(typed) {
            (command.run)(self, what);
            return;
        }
        if typed.starts_with('/') {
            let name = clean(typed.split_whitespace().next().unwrap_or(typed));
            let text = format!("{name} is not a command, so it was not sent; /help lists them");
            self.view.say_line(Kind::Error, &text);
            return;
        }
        if !typed.is_empty() {
            self.queued.push_back(line);
        }
    }

    /// Says in the box, at the top of a conversation, what it runs on, and
    /// takes its place for the status line.
    fn header(&mut self) {
        self.view.title("eft");
        let model = clean(&self.harness.model().name);
        let back = match self.eft {
            Some(_) => " · ← goes back",
            None => "",
        };
        let about = format!("model: {model} · /help for help{back}\n");
        self.view.say(Kind::Header, &about);
        self.name_place();
    }

    /// Takes the name of the conversation for the status line.
    fn name_place(&mut self) {
        // One that can't be read is said when you give one.
        let name = names::read(self.harness.store()).unwrap_or_default();
        self.set_place(name.get(&self.conv.id().0).map(String::as_str));
    }

    /// The start of the status line: the workspace, and the conversation by
    /// its `name`, or by its id without one.
    fn set_place(&mut self, name: Option<&str>) {
        let workspace = clean(&home_short(&self.workspace));
        let name = match name {
            Some(name) => cut(&clean(name), NAME_CHARS),
            None => self.conv.id().0.clone(),
        };
        self.place = format!("{workspace} · {name}");
    }

    /// `/rename name`: names the conversation, at once, also while a turn
    /// runs. With no name, the box waits for one.
    fn rename(&mut self, name: &str) {
        if name.is_empty() {
            self.view.offer("/rename ");
            return;
        }
        let id = self.conv.id().0.clone();
        let store = self.harness.store();
        match names::set(store, &id, name) {
            Ok(name) => {
                self.set_place(Some(&name));
                let text = format!("renamed to {}", clean(&name));
                self.view.say_line(Kind::Header, &text);
                self.status();
            }
            Err(e) => self.view.say_line(
                Kind::Error,
                &format!("/rename: the names can't be written: {e}"),
            ),
        }
    }

    /// `/clear`: a new conversation in the same workspace, on a clear
    /// screen, between turns. What runs without asking is as the settings say.
    /// The last conversation can be resumed, and eft says how.
    fn clear(&mut self) -> Result<(), String> {
        if ctrl_c::in_turn() {
            return Err("a turn runs; Ctrl-C stops it, and /clear works after".into());
        }
        self.view.draw();
        let said = |e: harness::Error| e.to_string();
        let conv = self
            .harness
            .start(ConversationSpec::new(&self.workspace))
            .map_err(said)?;
        let events = conv.subscribe(1).map_err(said)?;
        let old = self.conv.id().0.clone();
        self.log = Log::new(events);
        self.hand(conv);
        // Only now: until the last one is given up, that is the one to go on
        // with.
        ctrl_c::go_on(self.conv.id());
        self.view.clear();
        self.header();
        let text = format!("a new conversation; the last one goes on with eft run --resume {old}");
        self.view.say_line(Kind::Header, &text);
        self.status();
        Ok(())
    }

    /// What runs without asking now.
    fn allows(&self) -> Allow {
        self.log.allowed.unwrap_or(self.harness.allow())
    }

    /// `/permissions what`: sets what runs without asking. With no `what`
    /// it says what that is, and opens the menu of the choices. During a
    /// turn it is sent now, and lands at the next step; between turns,
    /// with the next message.
    fn permissions(&mut self, what: &str) {
        let means = |a: Allow| match a {
            Allow::Ask => "every call that asks waits for your answer",
            Allow::Edits => {
                "reading and writing files in the workspace runs without asking, except files that often hold secrets"
            }
            Allow::All => "every call runs without asking; a policy's deny still refuses",
        };
        if what.is_empty() {
            let now = self.allows();
            let mut text = format!("permissions: {}, {}", now.name(), means(now));
            if let Some(next) = self.log.allow.filter(|&a| a != now) {
                text.push_str(&format!("; {} from your next message", next.name()));
            }
            self.view.offer("/permissions ");
            self.view.say_line(Kind::Header, &text);
            return;
        }
        let Ok(allow) = allowed(what) else {
            let text = format!("/permissions takes ask, edits or all, not {}", clean(what));
            self.view.say_line(Kind::Error, &text);
            return;
        };
        let when = if ctrl_c::in_turn() {
            self.log.allow = None;
            self.ahead = Allow::Ask;
            if let Err(e) = self.conv.allow(allow) {
                self.view
                    .say_line(Kind::Error, &format!("/permissions: {e}"));
                return;
            }
            "from the next step"
        } else {
            self.log.allow = Some(allow);
            "from your next message"
        };
        let text = format!("permissions: {}, {when}: {}", allow.name(), means(allow));
        self.view.say_line(Kind::Header, &text);
        self.status();
    }

    /// Shows under the box what the conversation does, and what waits, and
    /// above it how long the turn runs.
    fn status(&mut self) {
        let mut counter = String::new();
        if self.log.working() {
            let ms = self.since.elapsed().as_millis();
            let mark = MARKS[(ms / MARK_MS as u128) as usize % MARKS.len()];
            let secs = ms / 1000;
            counter = match secs / 60 {
                0 => format!("{mark} {secs}s"),
                mins => format!("{mark} {mins}m{:02}s", secs % 60),
            };
        }
        self.view.counter(&counter);
        let mut status = self.place.clone();
        match self.log.state {
            ConversationState::Running { step } => {
                status.push_str(&format!(" · running, step {step} · Ctrl-C stops"))
            }
            ConversationState::AwaitingAnswer => status.push_str(" · waiting for your answer"),
            _ => status.push_str(" · idle"),
        }
        let allow = self.log.allow.unwrap_or(self.allows());
        if allow != Allow::Ask {
            status.push_str(&format!(" · permissions: {}", allow.name()));
        }
        match self.queued.len() {
            0 => {}
            1 => status.push_str(" · 1 message waits"),
            n => status.push_str(&format!(" · {n} messages wait")),
        }
        if self.eof && ctrl_c::in_turn() {
            status.push_str(" · eft leaves after this turn");
        }
        self.view.status(&status);
    }

    /// The ask is over: the box asks for messages again, with what you
    /// were typing when it came.
    fn end_ask(&mut self) {
        self.asking = None;
        self.view.after_ask();
    }

    fn show(&mut self, e: Event) {
        let conv = &self.conv;
        call::take(&mut self.log.calls, &e, |_, args| {
            text::blob(conv.blob(args))
        });
        let Some(id) = e.call else {
            match e.body {
                Body::ModelResponse(r) => {
                    let (thought, said) = std::mem::take(&mut self.log.streamed);
                    if !thought {
                        self.thinking(&r, said);
                    }
                    if !said {
                        self.model_text(&r.response);
                    }
                }
                Body::ModelRetry(r) => {
                    let (_, said) = std::mem::take(&mut self.log.streamed);
                    if said {
                        self.view.reply(STARTS_ANEW);
                    }
                    let why = match r.status {
                        _ if r.tokens.is_some() => "the reply broke off".to_string(),
                        Some(429) => "rate limited".to_string(),
                        Some(status) => format!("the model's server failed with status {status}"),
                        None => "the connection to the model failed".to_string(),
                    };
                    let wait = took(Duration::from_secs(r.wait_ms.div_ceil(1000)));
                    let text = format!("{why}, trying again in {wait}");
                    self.view.say_line(Kind::Doing, &text);
                }
                Body::TurnEnded(t) => {
                    let failure = self.log.failure.take();
                    let s = &mut self.view;
                    match t.reason {
                        EndReason::Completed => {}
                        EndReason::StoppedByYou => s.say_line(Kind::Doing, "stopped"),
                        EndReason::BudgetExhausted => {
                            s.say_line(Kind::Doing, "the turn ended: its budget is spent")
                        }
                        EndReason::Failed => {
                            let why = t
                                .error
                                .or(failure)
                                .unwrap_or_else(|| "no reason given".into());
                            let text = format!("the turn failed: {}", clean(&why));
                            s.say_line(Kind::Error, &text);
                        }
                    }
                }
                Body::ConversationState(state) => {
                    self.log.state = state;
                    self.status();
                }
                _ => {}
            }
            return;
        };
        match e.body {
            Body::CallProposed(p) => {
                let shown = p.tool != agent_loop::MODEL_TOOL;
                if shown {
                    if self.view.folds() {
                        // One line counts the calls that come together;
                        // A click on it opens them.
                        if !self.view.counting() {
                            self.log.groups.push(Vec::new());
                        }
                        let k = self.log.groups.len() - 1;
                        self.log.groups[k].push(id);
                        let fold = self.fold(k);
                        self.view.count_calls(k, fold);
                    } else {
                        let call = &self.log.calls[&id];
                        let text = summary(&call.tool, &call.args);
                        self.view.item(Kind::Doing, "- ", &text);
                    }
                }
            }
            Body::CallDeclared(_) => {
                // It may run already: its stream has what it put out so far.
                if !self.log.streams.contains_key(&id) {
                    let rx = self.conv.stream(&id);
                    self.log.streams.insert(id, Stream::new(rx));
                }
            }
            Body::CallState(s) => match s.state {
                CallState::Asking => self.ask(id, s.deadline),
                state if state.is_final() => self.finished(&id, state, s.reason),
                _ => {}
            },
            Body::CallResult(r) => {
                self.finished(&id, r.state, None);
                // A command that failed says how; in the box, its line does.
                if !self.view.folds()
                    && let Some(call) = self.log.calls.get(&id)
                    && call.tool == "shell"
                    && let Some(code) = call.gave(&self.text(&r.output)).1
                    && code != 0
                {
                    let text = format!("  exit code {code}");
                    self.view.say_line(Kind::Doing, &text);
                }
            }
            _ => {}
        }
    }

    /// A call reached its final state.
    fn finished(&mut self, id: &CallId, state: CallState, reason: Option<String>) {
        if let Some(s) = self.log.streams.remove(id) {
            self.log.streamed = end_stream(&mut *self.view, s);
        }
        if self.asking.as_ref().is_some_and(|a| a.call == *id) {
            self.end_ask();
            self.view.end_line(Kind::Doing);
        }
        let call = self.log.calls.get(id);
        let asked = call.is_some_and(|c| c.asked);
        let model = call.is_none_or(|c| c.tool == agent_loop::MODEL_TOOL);
        let word = match state {
            CallState::Refused => "refused",
            CallState::Failed => "failed",
            CallState::Cancelled => "cancelled",
            _ => return,
        };
        if state != CallState::Cancelled {
            self.log.failure.clone_from(&reason);
        }
        // In the box, its group's line opens on it, but the end of a call you
        // were asked about is shown.
        if !model && (asked || !self.view.folds()) {
            let why = reason
                .map(|r| format!(": {}", clean(&r)))
                .unwrap_or_default();
            // The question is gone from the box, so this says of what.
            let what = match self.view.folds() {
                true => call.map(|c| format!(" · {}", named(c))),
                false => None,
            };
            let text = format!("  {word}{why}{}", what.unwrap_or_default());
            self.view.say_line(Kind::Doing, &text);
        }
    }

    /// Says that the model reasoned, and shows what it thought if the
    /// provider gave it. `after` its text, if that was shown as it came.
    fn thinking(&mut self, r: &types::ModelResponse, after: bool) {
        let mut text = match (r.tokens.reasoning, &r.reasoning) {
            (0, None) => return,
            (0, _) => "thinking".to_string(),
            (n, _) if after => format!("thought for {n} tokens"),
            (n, _) => format!("thinking, {n} tokens"),
        };
        if let Some(blob) = &r.reasoning {
            for line in clean(&self.text(blob)).trim().lines() {
                text.push_str("\n  ");
                text.push_str(line);
            }
        }
        self.view.say_line(Kind::Thought, &text);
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
        self.view.reply(&clean(text));
    }

    /// Shows an ask, and waits for your answer if there is a terminal.
    fn ask(&mut self, id: CallId, deadline: Option<Timestamp>) {
        let claims = self.log.calls.get(&id).and_then(|c| c.claims.as_ref());
        let covers =
            |allow| claims.is_some_and(|claims| kernel::covers(allow, claims, &self.workspace));
        if covers(self.ahead) {
            self.reply(&id, UserAnswer::Allow);
            return;
        }
        let more = match covers(Allow::Edits) {
            true => Allow::Edits,
            false => Allow::All,
        };
        let ask = Ask {
            call: id.clone(),
            editing: false,
            more,
            deadline,
        };
        if self.view.always_reads() && self.tty && !self.eof {
            // The call is known: it was proposed before it asked.
            let call = self.log.calls.entry(id).or_default();
            self.view.choose(question(call, &self.workspace, more));
            self.asking = Some(ask);
            self.view.draw();
            return;
        }
        if self.tty {
            // Nothing typed before the ask was shown may answer it.
            self.view.before_ask();
        }
        let mut text = match self.log.calls.get(&id) {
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
            self.asking = Some(ask);
        }
        self.view.end_line(Kind::Ask);
        self.view.say(Kind::Ask, &text);
        if self.asking.is_some() {
            self.view.prompt(CHOOSE);
        }
        // Seen as soon as what is typed may answer it.
        self.view.draw();
    }

    /// Takes the choice you made in the box: yes, yes to this and more from
    /// now on, or no.
    fn chose(&mut self, k: usize) {
        let Some(ask) = self.asking.take() else {
            return;
        };
        self.end_ask();
        let answer = match k {
            0 | 1 => UserAnswer::Allow,
            _ => UserAnswer::Deny,
        };
        self.reply(&ask.call, answer);
        if k == 1 {
            self.log.allow = None;
            match self.conv.allow(ask.more) {
                Ok(()) => self.ahead = ask.more,
                Err(e) => self.view.say(Kind::Error, &format!("eft: {e}\n")),
            }
        }
    }

    /// Says how long you have left to answer, once that is not long.
    fn time_left(&mut self) {
        let Some(deadline) = self.asking.as_ref().and_then(|a| a.deadline) else {
            return;
        };
        let left = deadline.as_ms().saturating_sub(now_ms()) / 1000;
        if left < 60 {
            self.view.time_left(&format!("{left} s left"));
        }
    }

    /// Takes a line you typed at an ask. Only an explicit allow allows.
    fn answer(&mut self, line: &str) {
        let Some(ask) = &mut self.asking else {
            return;
        };
        let view = &mut self.view;
        let line = line.trim();
        let reply = if ask.editing {
            if line.is_empty() {
                ask.editing = false;
                view.prompt(CHOOSE);
                return;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(args) => UserAnswer::Edit(args.to_string()),
                Err(e) => {
                    view.say(Kind::Ask, &format!("not JSON: {e}\n"));
                    view.prompt(EDIT);
                    return;
                }
            }
        } else {
            match line {
                "allow" => UserAnswer::Allow,
                "deny" => UserAnswer::Deny,
                "edit" => {
                    ask.editing = true;
                    let args = self
                        .log
                        .calls
                        .get(&ask.call)
                        .map_or("", |c| c.args.as_str());
                    // On one line, to copy and change.
                    let args = serde_json::from_str::<Value>(args)
                        .map_or_else(|_| args.to_string(), |v| v.to_string());
                    let text = format!("the arguments now:\n    {}\n", clean(&args));
                    view.say(Kind::Ask, &text);
                    view.prompt(EDIT);
                    return;
                }
                _ => {
                    view.prompt(CHOOSE);
                    return;
                }
            }
        };
        let call = ask.call.clone();
        self.end_ask();
        self.reply(&call, reply);
    }

    /// Sends your answer to `call`.
    fn reply(&mut self, call: &CallId, answer: UserAnswer) {
        // It is seen before it is sent, which may take a while.
        self.view.draw();
        match self.conv.answer(call, answer) {
            Ok(()) => {}
            Err(harness::Error::NotAsking(_)) => self.view.say(Kind::Ask, "the ask is over\n"),
            Err(e) => self.view.say(Kind::Error, &format!("eft: {e}\n")),
        }
    }

    fn print_streams(&mut self) {
        let mut changed = Vec::new();
        for (id, s) in self.log.streams.iter_mut() {
            if print_stream(&mut *self.view, s) {
                changed.push(id.clone());
            }
        }
        for id in &changed {
            self.sync(id);
        }
    }

    /// A blob's text, or what stands in for it.
    fn text(&self, blob: &BlobRef) -> String {
        text::blob(self.conv.blob(blob))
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

/// That a turn ended: after how long, how, and when.
fn worked(reason: EndReason, lasted: Duration, at_ms: u64) -> String {
    let word = match reason {
        EndReason::Completed => "done",
        _ => "ended",
    };
    let when = clock(at_ms, now_ms());
    format!("Worked for {} · {word} {when}", took(lasted))
}

/// When `ms` was, where you are, as `9:05 AM`, with the day before it if
/// that is another than the day of `now`.
fn clock(ms: u64, now: u64) -> String {
    let local = |ms: u64| {
        let time = (ms / 1000) as libc::time_t;
        // SAFETY: a zeroed tm is valid, and localtime_r writes into it.
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            (!libc::localtime_r(&time, &mut tm).is_null()).then_some(tm)
        }
    };
    let (Some(at), Some(now)) = (local(ms), local(now)) else {
        return String::new();
    };
    let half = if at.tm_hour < 12 { "AM" } else { "PM" };
    let hour = match at.tm_hour % 12 {
        0 => 12,
        h => h,
    };
    let time = format!("{hour}:{:02} {half}", at.tm_min);
    if (at.tm_year, at.tm_yday) == (now.tm_year, now.tm_yday) {
        return time;
    }
    let (year, month) = (at.tm_year + 1900, at.tm_mon + 1);
    format!("{year}-{month:02}-{:02} {time}", at.tm_mday)
}

fn now_ms() -> u64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// Wakes [`Chat::wait`] by writing to its pipe.
struct Wakeup(RawFd);

impl Wake for Wakeup {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        ring(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_is_hours_and_minutes_with_am_or_pm() {
        let now = now_ms();
        let c = clock(now, now);
        let (time, half) = c.split_once(' ').unwrap();
        assert!(half == "AM" || half == "PM", "{c}");
        let (h, m) = time.split_once(':').unwrap();
        assert!((1..=12).contains(&h.parse::<u32>().unwrap()), "{c}");
        assert!(m.len() == 2 && m.parse::<u32>().unwrap() < 60, "{c}");
        // Another day has its date before it.
        let old = clock(now - 48 * 60 * 60 * 1000, now);
        let (date, time) = old.split_once(' ').unwrap();
        assert!(date.len() == 10 && date.starts_with("20"), "{old}");
        assert!(time.contains(':') && time.ends_with('M'), "{old}");
    }
}
