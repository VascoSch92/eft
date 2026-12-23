//! `eft run`: chat with the agent in the terminal.
//!
//! It is shown in one of two ways. In a terminal, the conversation is
//! printed above an input box, drawn by the `tui` crate, with a status line
//! under it. Otherwise, and with `--plain`, it is lines: the model's text
//! is the output, on stdout, and everything else goes to stderr: what the
//! agent does, its asks, the prompts and the errors. The conversation is
//! the same either way; only [`Screen`] differs.
//!
//! Above the box, an empty line sets apart what you sent, what the model
//! thought, what it said and what the agent did, and the model's text is
//! shown as the Markdown it is ([`Markdown`]). With lines it is left as the
//! model wrote it.
//!
//! Text from the model, tools and files is escaped before it is shown, so
//! it can't move the cursor, hide text or draw an ask of its own.
//!
//! With lines, eft never changes the terminal's mode: it reads whole lines,
//! as the terminal gives them. The box changes it, and gives it back
//! however eft ends.
//!
//! Only a call that is asking takes an answer (V1): nothing typed or pasted
//! before an ask is shown answers it. And an ask takes only what you type:
//! the box drops a paste at an ask, with what came in the same read after
//! it. It knows a paste by the marks the terminal puts around it. A
//! terminal that lets a paste hold an end mark of its own sends the rest as
//! typing: the box drops that too when it comes with the paste or with the
//! terminal's own end mark, and can't tell it from typing when it comes in
//! a later read without that mark. With lines, a paste comes as the lines
//! you type do, and can't be told apart.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::SeqCst};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

use clap::Args;
use eft::{Chunk, Conversation, ConversationSpec, FileSecrets, Harness, UserAnswer};
use event_log::{Content, Subscription, SubscriptionItem};
use gateway::{Pipe, Secrets};
use serde_json::Value;
use tui::{Colors, Print, Style, Tui};
use types::{
    Allow, BlobRef, Body, CallId, CallState, Claims, Commit, ConversationId, ConversationState,
    EndReason, Event, Risk, Seq, Timestamp,
};
use versions::Versions;

use crate::exit_codes;
use crate::markdown::{Markdown, Piece};

/// The exit code when you leave with Ctrl-C.
const STOPPED: i32 = 3;

/// How a chat on the screen of `eft control` ends when you sent `/exit`:
/// eft control leaves too. Any other end goes back to it.
pub(crate) const LEAVE_ALL: u8 = 10;

/// How often a running command's output is shown, in milliseconds.
const REFRESH_MS: i32 = 50;

/// The mark in the status line while a turn runs: one after the other,
/// each for `MARK_MS`, so you see that eft is not stuck.
const MARKS: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const MARK_MS: i32 = 100;

/// How often a turn that logs nothing is asked whether it stopped on an
/// error, in milliseconds.
const ALIVE_MS: i32 = 250;

/// What an ask shows of a file's new content, at most.
const SHOWN_LINES: usize = 40;
const SHOWN_CHARS: usize = 4000;

/// What a line about a call shows of a command or arguments, at most.
const SUMMARY_CHARS: usize = 100;

/// What the line of a call's group opens on of its output, at most.
const OUTPUT_LINES: usize = 20;

const PROMPT: &str = "❯ ";
const CHOOSE: &str = "allow, deny or edit? ";
const EDIT: &str = "new arguments, as JSON on one line (empty to go back): ";
/// What the box says when it drops a paste at an ask.
const NO_PASTE: &str = "a paste never answers an ask, so it was dropped: type your answer";

/// A command you can type in the box.
struct Slash {
    /// Its name and what it does, as the menu says it when you type `/`.
    menu: tui::Command,
    /// The same, as `/help` says it.
    help: (&'static str, &'static str),
    /// What the menu offers after it. A command with none takes nothing.
    choices: &'static [tui::Command],
    /// Runs it, with what came after its name.
    run: fn(&mut Chat, &str),
}

/// The commands, in the order `/help` has them. The menu has them by name.
const COMMANDS: [Slash; 4] = [
    Slash {
        menu: ("/help", "Show the keys"),
        help: ("/help", "Show this"),
        choices: &[],
        run: |chat, _| chat.screen.table("help", &help(chat.within)),
    },
    Slash {
        menu: ("/permissions", "What runs without asking you"),
        help: (
            "/permissions",
            "What runs without asking: ask, edits or all",
        ),
        choices: &[
            (
                "/permissions ask",
                "Ask before each call that a policy asks about",
            ),
            (
                "/permissions edits",
                "Read and write files in the workspace without asking",
            ),
            (
                "/permissions all",
                "Run every call without asking; a deny still refuses",
            ),
        ],
        run: Chat::permissions,
    },
    Slash {
        menu: ("/clear", "Start a new conversation in this workspace"),
        help: ("/clear", "Start a new conversation in this workspace"),
        choices: &[],
        run: |chat, _| {
            if let Err(e) = chat.clear() {
                chat.screen.say_line(Kind::Error, &format!("/clear: {e}"));
            }
        },
    },
    Slash {
        menu: ("/exit", "Leave"),
        help: ("/exit, Ctrl-D", "Leave (Ctrl-D only when the box is empty)"),
        choices: &[],
        run: |chat, _| (chat.eof, chat.exit) = (true, true),
    },
];

/// What the box's menu offers when you type `/`: each command, by name,
/// with its choices after it.
static MENU: LazyLock<Vec<tui::Command>> = LazyLock::new(|| {
    let mut commands: Vec<&Slash> = COMMANDS.iter().collect();
    commands.sort_by_key(|c| c.menu.0);
    commands
        .into_iter()
        .flat_map(|c| std::iter::once(c.menu).chain(c.choices.iter().copied()))
        .collect()
});

/// The command `line` is, and what comes after its name.
fn command(line: &str) -> Option<(&'static Slash, &str)> {
    COMMANDS.iter().find_map(|c| {
        let rest = line.strip_prefix(c.menu.0)?;
        let takes = !c.choices.is_empty() && rest.starts_with(char::is_whitespace);
        (rest.is_empty() || takes).then_some((c, rest.trim()))
    })
}

/// What `/help` shows, in the box: a key or a word, and what it does.
fn help(within: bool) -> Vec<(&'static str, &'static str)> {
    let back = within.then_some(BACK);
    let commands = COMMANDS.iter().map(|c| c.help);
    back.into_iter()
        .chain(KEYS)
        .chain(commands)
        .chain(MORE)
        .collect()
}

/// What `/help` shows first on the screen of `eft control`.
const BACK: (&str, &str) = (
    "Left, on an empty box",
    "Go back to eft control, as Ctrl-D does; /exit leaves it too",
);

/// What `/help` shows before the commands.
const KEYS: [(&str, &str); 8] = [
    ("Enter", "Send the message"),
    (
        "Ctrl-J, Alt-Enter",
        "Start a new line (Alt-Enter where Alt sends Escape)",
    ),
    ("Up, Down", "Go through the messages you sent"),
    ("Left, Right", "Move by a character"),
    (
        "Home, End",
        "Go to the start or end of the line (Ctrl-A, Ctrl-E)",
    ),
    ("Backspace, Delete", "Delete a character"),
    (
        "Ctrl-U, Ctrl-W",
        "Delete to the start of the line, or a word",
    ),
    ("/", "List the commands: Up, Down, Tab and Enter pick one"),
];

/// What `/help` shows after them.
const MORE: [(&str, &str); 9] = [
    ("Ctrl-C", "Stop a turn; a second one leaves at once"),
    ("A click", "Opens or closes the tool calls on a line"),
    ("A drag", "Selects text and copies it"),
    ("Ctrl-O", "Opens or closes the last tool calls"),
    ("Wheel, PgUp, PgDn", "Scroll the conversation"),
    (
        "During a turn",
        "What you send waits, and is sent when the turn ends",
    ),
    ("At an ask", "Type allow, deny or edit"),
    ("edit", "Takes the new arguments, as JSON"),
    ("A paste", "Is one message, and never answers an ask"),
];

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
    "the model's text goes to stdout, and the rest goes to stderr.\n",
    "Ctrl-D leaves. Ctrl-C stops a turn, and a second one exits at once.\n\n",
    "With -p, it sends one message and exits when the turn ends: with 0 if\n",
    "the turn completed, 1 if it failed or its budget was spent, and 3 if\n",
    "you stopped it. Stdin is read only for your answer to an ask, in a\n",
    "terminal: without one, an ask expires and the call is refused.\n\n",
    "--allow answers yes in advance to the asks it covers, for the rest of\n",
    "the conversation: edits covers reading and writing files inside the\n",
    "workspace, except those that often hold secrets, as .env; all covers\n",
    "every call. A policy's deny stays a deny. A resumed conversation keeps\n",
    "what it allowed, unless you say again.\n\n",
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
    /// On the screen of `eft control`, which has it back after.
    #[arg(long, hide = true)]
    within: bool,
}

fn allowed(what: &str) -> Result<Allow, String> {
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
    if let Err(e) = on_ctrl_c() {
        say(&format!("eft: Ctrl-C can't be caught: {e}\n"));
        return ExitCode::FAILURE;
    }
    let result = chat(args);
    if !FRESH.load(SeqCst) {
        say("\n");
    }
    if let Err(e) = &result {
        say(&format!("eft: {}\n", clean(e)));
    }
    let hint = hint().clone();
    if !hint.is_empty() {
        say(&hint);
    }
    result.unwrap_or(ExitCode::FAILURE)
}

fn chat(args: RunArgs) -> Result<ExitCode, String> {
    let source = eft::default_source().ok_or("HOME is not set")?;
    if !source.exists() {
        return Err(format!(
            "there is no agent at {}; run `eft init` to make one",
            source.display()
        ));
    }
    let path = eft::default_secrets().ok_or("HOME is not set")?;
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
    go_on(conv.id());
    *stopped() = Some(conv.clone());

    let mut chat = Chat::new(harness, conv)?;
    chat.log.allow = args.allow;
    chat.within = args.within;
    chat.workspace = chat.catch_up()?;
    // A version you named is run as it is, whatever is not committed.
    let warning = (version.is_none() && uncommitted(&source)).then(|| {
        format!(
            "warning: {} has changes that are not committed; they are not used until you commit them\n",
            source.display()
        )
    });
    if !args.plain && args.prompt.is_none() && chat.tty && (args.within || boxable()) {
        let start = match args.within {
            true => Tui::start_within,
            false => Tui::start,
        };
        let tui = start(Colors::from_env()).map_err(|e| format!("the terminal: {e}"))?;
        BOXED.store(true, SeqCst);
        chat.screen = Screen::Boxed(Box::new(tui), None, false);
        if let Screen::Boxed(tui, ..) = &mut chat.screen {
            tui.set_commands(&MENU);
        }
        chat.header();
        if let Some(warning) = warning {
            chat.screen.say(Kind::Error, &warning);
        }
        chat.status();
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
        JSON.store(args.json, SeqCst);
        // A turn that a crash left open runs first, and is not the prompt's.
        WAITING.store(true, SeqCst);
        return Ok(match chat.turn(prompt)? {
            EndReason::Completed => ExitCode::SUCCESS,
            EndReason::StoppedByYou => ExitCode::from(STOPPED as u8),
            EndReason::BudgetExhausted | EndReason::Failed => ExitCode::FAILURE,
        });
    }
    let mut first = args.message;
    loop {
        if first.is_none() && chat.tty && matches!(chat.screen, Screen::Lines) {
            say(PROMPT);
        }
        let line = match first.take() {
            Some(message) => message,
            None => match chat.read_line()? {
                Some(line) => line,
                None if chat.within && chat.exit => return Ok(ExitCode::from(LEAVE_ALL)),
                None => return Ok(ExitCode::SUCCESS),
            },
        };
        if !line.trim().is_empty() {
            // A version you named is the one that runs, whatever comes.
            if version.is_none() {
                chat.renew(&source, &secrets)?;
            }
            chat.turn(&line)?;
        }
    }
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

/// Whether stdout is a terminal that can draw the box.
fn boxable() -> bool {
    // SAFETY: isatty only reads its argument.
    let tty = unsafe { libc::isatty(libc::STDOUT_FILENO) } == 1;
    let term = std::env::var_os("TERM");
    tty && term.is_some_and(|t| !t.is_empty() && t != "dumb")
}

/// `path` with `~` for the home directory.
pub(crate) fn home_short(path: &str) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home
        .as_deref()
        .and_then(|h| Path::new(path).strip_prefix(h).ok())
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.to_string(),
    }
}

/// How the chat is shown.
enum Screen<T = Tui> {
    /// Lines, as the terminal shows them: the model's text on stdout, the
    /// rest on stderr, and what you type echoed by the terminal.
    Lines,
    /// The box, under the conversation, the kind of what the last line
    /// above it started with, and whether that line counts the tool calls
    /// that run now: it changes while they come.
    Boxed(Box<T>, Option<Kind>, bool),
}

/// What a piece of text is: in the box, each looks its own way, and an
/// empty line sets apart what is of another kind.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// What eft says of itself: the header and the help.
    Header,
    /// The model's text.
    Plain,
    /// What you sent.
    You,
    /// What the model thought.
    Thought,
    /// What the agent does.
    Doing,
    Ask,
    Error,
}

impl Kind {
    /// How text of this kind looks.
    fn style(self) -> Style {
        match self {
            Kind::Plain => Style::Plain,
            Kind::You => Style::You,
            Kind::Header | Kind::Thought | Kind::Doing => Style::Dim,
            Kind::Ask => Style::Ask,
            Kind::Error => Style::Error,
        }
    }
}

impl<T: Print> Screen<T> {
    /// Shows `text`: on stderr, or above the box.
    fn say(&mut self, kind: Kind, text: &str) {
        self.put(kind, Piece::Text(kind.style(), text.to_string()));
    }

    /// Shows `text` as the start of a line. In the box, the other rows of
    /// the line start under what comes after it.
    fn lead(&mut self, kind: Kind, text: &str) {
        self.put(kind, Piece::Lead(kind.style(), text.to_string()));
    }

    /// Shows the model's text above the box, as the Markdown it is.
    fn show(&mut self, pieces: Vec<Piece>) {
        for piece in pieces {
            self.put(Kind::Plain, piece);
        }
    }

    fn put(&mut self, kind: Kind, piece: Piece) {
        let text = match &piece {
            Piece::Text(_, text) | Piece::Lead(_, text) => Some(text.as_str()),
            Piece::Rule(_) | Piece::Table(_) => None,
        };
        if text == Some("") {
            return;
        }
        let (tui, last, counting) = match self {
            Screen::Lines => return say(text.unwrap_or_default()),
            Screen::Boxed(tui, last, counting) => (tui, last, counting),
        };
        // What comes after the count of the tool calls ends it.
        if std::mem::take(counting) {
            tui.print(Style::Plain, "\n");
        }
        // A line starts: a rule and a table each start one, and text does
        // if it is more than a line's end.
        if tui.at_line_start() && text.is_none_or(|t| !t.trim_matches('\n').is_empty()) {
            set_apart(&mut **tui, last, kind);
        }
        match piece {
            Piece::Text(style, text) => tui.print(style, &text),
            Piece::Lead(style, text) => tui.lead(style, &text),
            Piece::Rule(style) => tui.rule(style),
            Piece::Table(grid) => tui.grid(grid),
        }
    }

    /// Shows `rows` in a frame with `title` above the box, set apart from
    /// what is around it.
    fn table(&mut self, title: &str, rows: &[(&str, &str)]) {
        if !self.fresh() {
            self.say(Kind::Header, "\n");
        }
        if let Screen::Boxed(tui, last, counting) = self {
            if std::mem::take(counting) {
                tui.print(Style::Plain, "\n");
            }
            tui.print(Style::Plain, "\n");
            tui.table(title, rows);
            *last = Some(Kind::Header);
        }
    }

    /// Shows `fold`, the line of `group`, which counts its tool calls:
    /// a line that changes with each one, and ends when anything else
    /// comes. A click on it opens the group's calls.
    fn count_calls(&mut self, group: usize, fold: tui::Fold) {
        let Screen::Boxed(tui, last, counting) = self else {
            return;
        };
        if !std::mem::replace(counting, true) {
            if !tui.at_line_start() {
                tui.print(Style::Plain, "\n");
            }
            set_apart(&mut **tui, last, Kind::Doing);
        }
        tui.fold_line(group, fold);
    }

    /// Whether the line of the tool calls still counts them.
    fn counting(&self) -> bool {
        matches!(self, Screen::Boxed(_, _, true))
    }

    /// Shows `text` on a line of its own.
    fn say_line(&mut self, kind: Kind, text: &str) {
        self.item(kind, "", text);
    }

    /// Shows `mark` and `text` on a line of their own, the text's other
    /// rows under its first.
    fn item(&mut self, kind: Kind, mark: &str, text: &str) {
        if !self.fresh() {
            self.say(kind, "\n");
        }
        self.lead(kind, mark);
        self.say(kind, text);
        self.say(kind, "\n");
    }

    /// Whether what is shown is at the start of a line.
    fn fresh(&self) -> bool {
        match self {
            Screen::Lines => FRESH.load(SeqCst),
            Screen::Boxed(tui, _, counting) => *counting || tui.at_line_start(),
        }
    }
}

impl Screen {
    /// Asks for an answer: after what is shown, or at the start of the box.
    fn prompt(&mut self, text: &str) {
        match self {
            Screen::Lines => say(text),
            Screen::Boxed(tui, ..) => tui.set_prompt(text, Style::Ask),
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
    /// You were asked about it.
    asked: bool,
    /// Its final state, why, and what it gave.
    state: Option<CallState>,
    reason: Option<String>,
    output: Option<BlobRef>,
}

/// What a call puts out while it runs: a command's output, or the reply
/// a model writes.
struct Stream {
    rx: Receiver<Chunk>,
    /// The end of a character of a command's output that was cut in two.
    cut: Vec<u8>,
    /// The part of the model's reply the last piece was of: its reasoning
    /// or its text.
    part: Option<Pipe>,
    /// Something of that part is shown.
    shown: bool,
    /// The whitespace that part has at its end so far. It is shown once
    /// more of the part comes, so a part ends as a whole reply does.
    held: String,
    /// Some reasoning was shown, and some text.
    thought: bool,
    said: bool,
    /// Reads the text as the Markdown it is, for the box.
    markdown: Markdown,
}

/// An ask that waits for your answer.
struct Ask {
    call: CallId,
    /// You chose edit, and the new arguments come next.
    editing: bool,
}

/// What the chat knows of its conversation, from its log and from you.
/// `/clear` starts it anew.
struct Log {
    /// Every event of the conversation, from the first.
    events: Subscription,
    /// The last event that was read.
    seen: Seq,
    calls: HashMap<CallId, Call>,
    /// The tool calls since eft run started, or since the last /clear, in
    /// the groups that a line counts, the first first, and the group of
    /// each.
    groups: Vec<Vec<CallId>>,
    group_of: HashMap<CallId, usize>,
    streams: HashMap<CallId, Stream>,
    /// What --allow or /permissions said between two turns, until the next
    /// message: sent with it, as sending takes the lease, and with it a
    /// turn left open by a crash runs, which is shown only then.
    allow: Option<Allow>,
    /// What the conversation allows without asking, as its log says.
    allowed: Allow,
    /// Why the last call failed, for a turn that fails without saying why.
    failure: Option<String>,
    /// Whether the model call that just ended showed its reasoning, and
    /// its text, while the reply came.
    streamed: (bool, bool),
    /// Lines you sent in the box while an ask waited.
    answers: VecDeque<String>,
}

impl Log {
    /// Nothing of `events`, which start at the first, is read yet.
    fn new(events: Subscription) -> Log {
        Log {
            events,
            seen: 0,
            calls: HashMap::new(),
            groups: Vec::new(),
            group_of: HashMap::new(),
            streams: HashMap::new(),
            allow: None,
            allowed: Allow::Ask,
            failure: None,
            streamed: (false, false),
            answers: VecDeque::new(),
        }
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
    /// Stdin is a terminal, so an ask can be answered.
    tty: bool,
    /// What was read from stdin and not used yet.
    typed: Vec<u8>,
    /// Stdin has ended.
    eof: bool,
    /// On the screen of `eft control`, and `/exit` was sent.
    within: bool,
    exit: bool,
    /// Left was pressed: back to `eft control` once nothing runs or waits.
    back: bool,
    asking: Option<Ask>,
    screen: Screen,
    // What only the box uses.
    /// Messages you sent during a turn, to send after it.
    queued: VecDeque<String>,
    /// The workspace and the conversation, for the status line.
    place: String,
    /// The workspace, for the header and /clear.
    workspace: String,
    /// What the conversation does, for the status line.
    state: String,
    /// A turn runs and does not wait for you.
    working: bool,
    /// When the last turn started.
    since: Instant,
}

impl Chat {
    fn new(harness: Harness, conv: Arc<Conversation>) -> Result<Chat, String> {
        let (woken, wake) = pipe().map_err(|e| format!("a pipe: {e}"))?;
        WAKE.store(wake, SeqCst);
        // Subscribed before the first send, so no event is missed.
        let events = conv.subscribe(1).map_err(|e| e.to_string())?;
        Ok(Chat {
            conv,
            harness,
            refused: None,
            lost: false,
            log: Log::new(events),
            waker: Waker::from(Arc::new(Wakeup(wake))),
            woken,
            // SAFETY: isatty only reads its argument.
            tty: unsafe { libc::isatty(libc::STDIN_FILENO) } == 1,
            typed: Vec::new(),
            eof: false,
            within: false,
            exit: false,
            back: false,
            asking: None,
            screen: Screen::Lines,
            queued: VecDeque::new(),
            place: String::new(),
            workspace: String::new(),
            state: "idle".into(),
            working: false,
            since: Instant::now(),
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
            return match self.log.events.poll_next(&mut cx) {
                Poll::Pending => Ok(None),
                Poll::Ready(Some(Ok(SubscriptionItem::Event(e)))) => {
                    self.log.seen = e.seq;
                    if let Body::InputAllow(a) = &e.body {
                        self.log.allowed = a.allow;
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
                    self.screen.say(Kind::Error, &text);
                }
                return Ok(());
            }
        };
        self.lost = false;
        if now == ran || Some(&now) == self.refused.as_ref() {
            return Ok(());
        }
        let id = self.conv.id().clone();
        let said = |e: eft::Error| e.to_string();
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
        self.screen.say(Kind::Header, &text);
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
        self.screen.say(Kind::Error, &text);
        self.refused = Some(new);
    }

    /// Makes `conv` the conversation's handle, once its events are those
    /// the log reads. The handle before it is dropped: its worker ends, and
    /// gives up the lease.
    fn hand(&mut self, conv: Conversation) {
        let conv = Arc::new(conv);
        *stopped() = Some(conv.clone());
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
        if let Screen::Boxed(..) = self.screen {
            // What you sent, above the box, as a terminal would echo it.
            let shown = clean(text).replace('\n', "\n  ");
            self.screen.item(Kind::You, PROMPT, &shown);
        }
        INTERRUPTS.store(0, SeqCst);
        TURN.store(true, SeqCst);
        self.since = Instant::now();
        if let Some(allow) = self.log.allow.take() {
            self.conv.allow(allow).map_err(|e| e.to_string())?;
        }
        self.conv.send(text).map_err(|e| e.to_string())?;
        // A turn left open by a crash may run first; ours starts with our
        // message. Its state is logged just after its end.
        let mut ours = false;
        loop {
            while let Some(e) = self.poll_event()? {
                if matches!(e.body, Body::InputUser(_)) {
                    ours = true;
                    WAITING.store(false, SeqCst);
                }
                let ended = match e.body {
                    Body::ConversationState(ConversationState::Ended { reason }) => Some(reason),
                    _ => None,
                };
                if JSON.load(SeqCst) {
                    let line = serde_json::to_string(&e).map_err(|e| e.to_string())?;
                    put(&format!("{line}\n"));
                }
                // How long it took, before the status says it is over.
                if ours
                    && let Some(reason) = ended
                    && let Screen::Boxed(..) = self.screen
                {
                    let word = match reason {
                        EndReason::Completed => "done",
                        _ => "ended",
                    };
                    let took = took(self.since.elapsed());
                    let text = format!("Worked for {took} · {word} {}", clock());
                    self.screen.say_line(Kind::Doing, &text);
                }
                let call = e.call.clone();
                self.show(e);
                // What the call's line opens on.
                if let Some(id) = call {
                    self.sync(&id);
                }
                if ours && let Some(reason) = ended {
                    TURN.store(false, SeqCst);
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
                    for id in &stopped {
                        self.sync(id);
                    }
                    self.log.streams.clear();
                    self.end_ask();
                    self.state = "idle".into();
                    self.status();
                    return Ok(reason);
                }
            }
            // A turn that can't go on logs no end: its error is all there is.
            if let Some(e) = self.conv.failure() {
                TURN.store(false, SeqCst);
                return Err(e.to_string());
            }
            self.print_streams();
            if self.working {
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

    /// Waits for an event, for what you type while an ask waits, or for the
    /// next refresh of a running command's output. In the box, you may type
    /// at any time, and a resize or a return from Ctrl-Z draws it again.
    fn wait(&mut self) -> Result<(), String> {
        let (typing, signals) = match &self.screen {
            Screen::Lines => (self.asking.is_some() && self.tty && !self.eof, -1),
            Screen::Boxed(tui, ..) => (!self.eof, tui.signal_fd()),
        };
        let pollfd = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // A negative fd is not polled.
        let stdin = if typing { libc::STDIN_FILENO } else { -1 };
        let mut fds = [pollfd(self.woken), pollfd(stdin), pollfd(signals)];
        let timeout = if self.log.calls.values().any(|c| c.running) {
            REFRESH_MS
        } else if self.working && matches!(self.screen, Screen::Boxed(..)) {
            MARK_MS
        } else if TURN.load(SeqCst) {
            ALIVE_MS
        } else {
            -1
        };
        // SAFETY: three valid pollfds.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 3, timeout) };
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
        if STOPPING.swap(false, SeqCst) {
            let text = "stopping... (Ctrl-C again leaves at once)";
            self.screen.say_line(Kind::Doing, text);
        }
        if let Screen::Boxed(tui, ..) = &mut self.screen
            && fds[2].revents != 0
        {
            tui.signaled();
        }
        if typing && fds[1].revents != 0 {
            self.fill()?;
            if self.eof && self.asking.is_some() {
                match &mut self.screen {
                    Screen::Lines => say("\nno more input: the ask will expire\n"),
                    s => s.say_line(Kind::Ask, "no more input: the ask will expire"),
                }
            }
        }
        Ok(())
    }

    /// A line you typed, or `None` at the end of input.
    fn read_line(&mut self) -> Result<Option<String>, String> {
        if let Screen::Boxed(..) = self.screen {
            loop {
                if let Some(line) = self.queued.pop_front() {
                    return Ok(Some(line));
                }
                if self.eof || self.back {
                    return Ok(None);
                }
                self.wait()?;
            }
        }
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
        if let Screen::Boxed(..) = self.screen {
            return self.log.answers.pop_front();
        }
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
        if let Screen::Boxed(tui, ..) = &mut self.screen {
            for event in tui.read().map_err(|e| format!("stdin: {e}"))? {
                match event {
                    tui::Event::Line(line) => self.entered(line),
                    tui::Event::Leave => self.eof = true,
                    // Pressed again while a turn runs, it stays. The input
                    // stays open: the turn may ask you something.
                    tui::Event::Back => self.back = self.within && !self.back,
                    tui::Event::Resize => {}
                    tui::Event::PasteDropped => self.screen.say_line(Kind::Ask, NO_PASTE),
                }
            }
            self.status();
            return Ok(());
        }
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

    /// Shows anew what the line of `id`'s group opens on.
    fn sync(&mut self, id: &CallId) {
        let Some(&k) = self.log.group_of.get(id) else {
            return;
        };
        let fold = self.fold(k);
        if let Screen::Boxed(tui, ..) = &mut self.screen {
            tui.set_fold(k, fold);
        }
    }

    /// The line of group `k`, and its calls in full, which it opens on.
    fn fold(&self, k: usize) -> tui::Fold {
        let group = self
            .log
            .groups
            .get(k)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let calls: Vec<&Call> = group
            .iter()
            .filter_map(|id| self.log.calls.get(id))
            .collect();
        let n = calls.len();
        let head = format!("{n} tool call{}", if n == 1 { "" } else { "s" });
        let mut rows = Vec::new();
        for call in calls {
            if !rows.is_empty() {
                rows.push(Default::default());
            }
            let output = call.output.as_ref().map(|o| self.text(o));
            rows.extend(call_rows(call, output));
        }
        tui::Fold { head, rows }
    }

    /// Takes a line you sent in the box: a command, an answer, or a
    /// message to send.
    fn entered(&mut self, line: String) {
        // With more to say, you stay.
        self.back &= self.asking.is_some();
        let typed = line.trim();
        if let Some((command, what)) = command(typed) {
            (command.run)(self, what);
            return;
        }
        if typed.starts_with('/') {
            let name = clean(typed.split_whitespace().next().unwrap_or(typed));
            let text = format!("{name} is not a command, so it was not sent; /help lists them");
            self.screen.say_line(Kind::Error, &text);
            return;
        }
        if self.asking.is_some() {
            self.log.answers.push_back(line);
        } else if !typed.is_empty() {
            self.queued.push_back(line);
        }
    }

    /// Says in the box, at the top of a conversation, what it runs on, and
    /// takes its place for the status line.
    fn header(&mut self) {
        if let Screen::Boxed(tui, ..) = &mut self.screen {
            tui.title("eft");
        }
        let model = clean(&self.harness.model().name);
        let back = if self.within { " · ← goes back" } else { "" };
        let about = format!("model: {model} · /help for help{back}\n");
        self.screen.say(Kind::Header, &about);
        let workspace = clean(&home_short(&self.workspace));
        self.place = format!("{workspace} · {}", self.conv.id().0);
    }

    /// `/clear`: a new conversation in the same workspace, on a clear
    /// screen, between turns. What runs without asking goes on as it was.
    /// The last conversation can be resumed, and eft says how.
    fn clear(&mut self) -> Result<(), String> {
        if TURN.load(SeqCst) {
            return Err("a turn runs; Ctrl-C stops it, and /clear works after".into());
        }
        let said = |e: eft::Error| e.to_string();
        let conv = self
            .harness
            .start(ConversationSpec::new(&self.workspace))
            .map_err(said)?;
        let events = conv.subscribe(1).map_err(said)?;
        let old = self.conv.id().0.clone();
        // What runs without asking goes on, with the next message.
        let allowed = self.log.allow.unwrap_or(self.log.allowed);
        self.log = Log {
            allow: (allowed != Allow::Ask).then_some(allowed),
            ..Log::new(events)
        };
        self.hand(conv);
        go_on(self.conv.id());
        if let Screen::Boxed(tui, last, counting) = &mut self.screen {
            tui.clear();
            (*last, *counting) = (None, false);
        }
        self.header();
        let text = format!("a new conversation; the last one goes on with eft run --resume {old}");
        self.screen.say_line(Kind::Header, &text);
        self.status();
        Ok(())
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
            let now = self.log.allowed;
            let mut text = format!("permissions: {}, {}", now.name(), means(now));
            if let Some(next) = self.log.allow.filter(|&a| a != now) {
                text.push_str(&format!("; {} from your next message", next.name()));
            }
            if self.asking.is_some() {
                // The box takes your answer: no menu, but what to type.
                text.push_str("; /permissions ask, edits or all changes it");
            } else if let Screen::Boxed(tui, ..) = &mut self.screen {
                tui.set_text("/permissions ");
            }
            self.screen.say_line(Kind::Header, &text);
            return;
        }
        let Ok(allow) = allowed(what) else {
            let text = format!("/permissions takes ask, edits or all, not {}", clean(what));
            self.screen.say_line(Kind::Error, &text);
            return;
        };
        let when = if TURN.load(SeqCst) {
            self.log.allow = None;
            if let Err(e) = self.conv.allow(allow) {
                self.screen
                    .say_line(Kind::Error, &format!("/permissions: {e}"));
                return;
            }
            "from the next step"
        } else {
            self.log.allow = Some(allow);
            "from your next message"
        };
        let text = format!("permissions: {}, {when}: {}", allow.name(), means(allow));
        self.screen.say_line(Kind::Header, &text);
        self.status();
    }

    /// Shows in the status line what the conversation does, and what waits.
    fn status(&mut self) {
        let Screen::Boxed(tui, ..) = &mut self.screen else {
            return;
        };
        let mut status = self.place.clone();
        if self.working {
            let ms = self.since.elapsed().as_millis();
            let mark = MARKS[(ms / MARK_MS as u128) as usize % MARKS.len()];
            let secs = ms / 1000;
            match secs / 60 {
                0 => status.push_str(&format!(" · {mark} {secs}s")),
                mins => status.push_str(&format!(" · {mark} {mins}m{:02}s", secs % 60)),
            }
        }
        status.push_str(&format!(" · {}", self.state));
        let allow = self.log.allow.unwrap_or(self.log.allowed);
        if allow != Allow::Ask {
            status.push_str(&format!(" · permissions: {}", allow.name()));
        }
        match self.queued.len() {
            0 => {}
            1 => status.push_str(" · 1 message waits"),
            n => status.push_str(&format!(" · {n} messages wait")),
        }
        if self.back && TURN.load(SeqCst) {
            status.push_str(" · goes back after this turn, ← stays");
        }
        if self.eof && TURN.load(SeqCst) {
            status.push_str(" · eft leaves after this turn");
        }
        tui.set_status(&status);
    }

    /// The ask is over: the box asks for messages again, with what you
    /// were typing when it came.
    fn end_ask(&mut self) {
        self.asking = None;
        self.log.answers.clear();
        if let Screen::Boxed(tui, ..) = &mut self.screen {
            tui.only_typed(false);
            tui.set_prompt(PROMPT, Style::Plain);
        }
    }

    fn show(&mut self, e: Event) {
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
                Body::TurnEnded(t) => {
                    let failure = self.log.failure.take();
                    let s = &mut self.screen;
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
                    self.working = matches!(state, ConversationState::Running { .. });
                    self.state = match state {
                        ConversationState::Running { step } => {
                            format!("running, step {step} · Ctrl-C stops")
                        }
                        ConversationState::AwaitingAnswer => "waiting for your answer".into(),
                        _ => "idle".into(),
                    };
                    self.status();
                }
                _ => {}
            }
            return;
        };
        match e.body {
            Body::CallProposed(p) => {
                let args = self.text(&p.args);
                let shown = p.tool != agent_loop::MODEL_TOOL;
                let text = summary(&p.tool, &args);
                let call = Call {
                    tool: p.tool,
                    args,
                    claims: None,
                    running: false,
                    asked: false,
                    state: None,
                    reason: None,
                    output: None,
                };
                self.log.calls.insert(id.clone(), call);
                if shown {
                    if let Screen::Boxed(..) = self.screen {
                        // One line counts the calls that come together;
                        // A click on it opens them.
                        if !self.screen.counting() {
                            self.log.groups.push(Vec::new());
                        }
                        let k = self.log.groups.len() - 1;
                        self.log.group_of.insert(id.clone(), k);
                        self.log.groups[k].push(id);
                        let fold = self.fold(k);
                        self.screen.count_calls(k, fold);
                    } else {
                        self.screen.item(Kind::Doing, "- ", &text);
                    }
                }
            }
            Body::CallDeclared(d) => {
                let args = self.text(&d.args);
                if let Some(call) = self.log.calls.get_mut(&id) {
                    call.args = args;
                    call.claims = Some(d.claims);
                }
                // It may run already: its stream has what it put out so far.
                if !self.log.streams.contains_key(&id) {
                    let rx = self.conv.stream(&id);
                    self.log.streams.insert(
                        id,
                        Stream {
                            rx,
                            cut: Vec::new(),
                            part: None,
                            shown: false,
                            held: String::new(),
                            thought: false,
                            said: false,
                            markdown: Markdown::default(),
                        },
                    );
                }
            }
            Body::CallState(s) => match s.state {
                CallState::Asking => self.ask(id, s.deadline),
                CallState::Enforcing => {
                    if let Some(call) = self.log.calls.get_mut(&id) {
                        call.running = true;
                    }
                }
                state if state.is_final() => self.finished(&id, state, s.reason),
                _ => {}
            },
            Body::CallResult(r) => {
                self.finished(&id, r.state, None);
                if let Some(call) = self.log.calls.get_mut(&id) {
                    call.output = Some(r.output.clone());
                }
                // A command that failed says how; in the box, its line does.
                let lines = matches!(self.screen, Screen::Lines);
                if lines && self.log.calls.get(&id).is_some_and(|c| c.tool == "shell") {
                    let out: Option<Value> = serde_json::from_str(&self.text(&r.output)).ok();
                    let code = out.as_ref().and_then(|v| v["exit_code"].as_i64());
                    if let Some(code) = code.filter(|&c| c != 0) {
                        let text = format!("  exit code {code}");
                        self.screen.say_line(Kind::Doing, &text);
                    }
                }
            }
            _ => {}
        }
    }

    /// A call reached its final state.
    fn finished(&mut self, id: &CallId, state: CallState, reason: Option<String>) {
        if let Some(mut s) = self.log.streams.remove(id) {
            print_stream(&mut self.screen, &mut s);
            if let Screen::Lines = self.screen {
                let rest = clean(&String::from_utf8_lossy(&s.cut));
                self.screen.say(Kind::Doing, &rest);
            }
            end_part(&mut self.screen, &mut s);
            self.log.streamed = (s.thought, s.said);
        }
        if self.asking.as_ref().is_some_and(|a| a.call == *id) {
            self.end_ask();
            if !self.screen.fresh() {
                self.screen.say(Kind::Doing, "\n");
            }
        }
        let mut asked = false;
        let model = match self.log.calls.get_mut(id) {
            Some(call) => {
                asked = call.asked;
                call.running = false;
                call.state = Some(state);
                if reason.is_some() {
                    call.reason.clone_from(&reason);
                }
                call.tool == agent_loop::MODEL_TOOL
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
            self.log.failure.clone_from(&reason);
        }
        // In the box, its group's line opens on it, but the end of a call you were
        // asked about is shown with the ask.
        if !model && (asked || matches!(self.screen, Screen::Lines)) {
            let why = reason
                .map(|r| format!(": {}", clean(&r)))
                .unwrap_or_default();
            self.screen.say_line(Kind::Doing, &format!("  {word}{why}"));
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
        self.screen.say_line(Kind::Thought, &text);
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
        if let Screen::Boxed(..) = self.screen {
            if !self.screen.fresh() {
                self.screen.say(Kind::Plain, "\n");
            }
            let mut markdown = Markdown::default();
            let mut pieces = markdown.push(&clean(text));
            pieces.extend(markdown.end());
            self.screen.show(pieces);
            if !self.screen.fresh() {
                self.screen.say(Kind::Plain, "\n");
            }
            return;
        }
        if !FRESH.load(SeqCst) {
            say("\n");
        }
        answer(&format!("{}\n", clean(text)));
    }

    /// Shows an ask, and waits for your answer if there is a terminal.
    fn ask(&mut self, id: CallId, deadline: Option<Timestamp>) {
        if self.tty {
            // Nothing typed before the ask was shown may answer it.
            match &mut self.screen {
                Screen::Lines => {
                    // SAFETY: tcflush takes no pointers.
                    unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
                    self.typed.clear();
                }
                // What is in the box waits for the ask to be over. Until
                // then the box takes only what you type: not a paste, nor
                // a message you sent before.
                Screen::Boxed(tui, ..) => {
                    tui.flush_input();
                    self.log.answers.clear();
                    tui.only_typed(true);
                }
            }
        }
        let mut text = match self.log.calls.get_mut(&id) {
            Some(call) => {
                call.asked = true;
                describe(call)
            }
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
            self.asking = Some(Ask {
                call: id,
                editing: false,
            });
        }
        if !self.screen.fresh() {
            self.screen.say(Kind::Ask, "\n");
        }
        self.screen.say(Kind::Ask, &text);
        if self.asking.is_some() {
            self.screen.prompt(CHOOSE);
        }
    }

    /// Takes a line you typed at an ask. Only an explicit allow allows.
    fn answer(&mut self, line: &str) {
        let Some(ask) = &mut self.asking else {
            return;
        };
        let screen = &mut self.screen;
        if let Screen::Boxed(..) = screen {
            // The question and your answer, above the box.
            screen.say(Kind::Ask, if ask.editing { EDIT } else { CHOOSE });
            screen.say(Kind::You, &format!("{}\n", clean(line)));
        }
        let line = line.trim();
        let reply = if ask.editing {
            if line.is_empty() {
                ask.editing = false;
                screen.prompt(CHOOSE);
                return;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(args) => UserAnswer::Edit(args.to_string()),
                Err(e) => {
                    screen.say(Kind::Ask, &format!("not JSON: {e}\n"));
                    screen.prompt(EDIT);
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
                    screen.say(Kind::Ask, &text);
                    screen.prompt(EDIT);
                    return;
                }
                _ => {
                    screen.prompt(CHOOSE);
                    return;
                }
            }
        };
        let call = ask.call.clone();
        self.end_ask();
        match self.conv.answer(&call, reply) {
            Ok(()) => {}
            Err(eft::Error::NotAsking(_)) => self.screen.say(Kind::Ask, "the ask is over\n"),
            Err(e) => self.screen.say(Kind::Error, &format!("eft: {e}\n")),
        }
    }

    fn print_streams(&mut self) {
        for s in self.log.streams.values_mut() {
            print_stream(&mut self.screen, s);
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

/// Shows what came since last time: what a command printed, stdout and
/// stderr alike, or what a model wrote.
fn print_stream(screen: &mut Screen<impl Print>, s: &mut Stream) {
    let mut text = String::new();
    while let Ok(chunk) = s.rx.try_recv() {
        match chunk.pipe {
            Pipe::Stdout | Pipe::Stderr => text.push_str(&decode(&mut s.cut, &chunk.bytes)),
            part => print_piece(screen, s, part, &String::from_utf8_lossy(&chunk.bytes)),
        }
    }
    // In the box, its group's line opens on it.
    if let Screen::Lines = screen {
        screen.say(Kind::Doing, &clean(&text));
    }
}

/// Shows a piece of the reply a model writes, as the whole reply is shown
/// once it is there: its reasoning under `thinking`, then its text.
fn print_piece(screen: &mut Screen<impl Print>, s: &mut Stream, part: Pipe, piece: &str) {
    if s.part != Some(part) {
        end_part(screen, s);
        (s.part, s.shown) = (Some(part), false);
        s.held.clear();
    }
    let reasoning = part == Pipe::Reasoning;
    let piece = [&s.held, piece].concat();
    let mut text = piece.trim_end();
    s.held = piece[text.len()..].into();
    if !s.shown {
        if reasoning {
            text = text.trim_start();
        }
        if text.is_empty() {
            // Reasoning starts at its first word; text keeps what it starts with.
            if !reasoning {
                s.held = piece;
            }
            return;
        }
        if reasoning {
            screen.say_line(Kind::Thought, "thinking");
            screen.say(Kind::Thought, "  ");
        } else if !screen.fresh() {
            screen.say(Kind::Doing, "\n");
        }
        s.shown = true;
    }
    let text = clean(text);
    if reasoning {
        s.thought = true;
        screen.say(Kind::Thought, &text.replace('\n', "\n  "));
    } else {
        s.said = true;
        match *screen {
            Screen::Boxed(..) => screen.show(s.markdown.push(&text)),
            Screen::Lines => answer(&text),
        }
    }
}

/// Ends the line of the part of the model's reply that was shown last.
fn end_part(screen: &mut Screen<impl Print>, s: &mut Stream) {
    if !s.shown {
        return;
    }
    if s.part == Some(Pipe::Text) && matches!(*screen, Screen::Lines) {
        return answer("\n");
    }
    // What the Markdown held back, since no more of the text comes.
    screen.show(s.markdown.end());
    if !screen.fresh() {
        screen.say(Kind::Doing, "\n");
    }
}

/// What `call` did, how it ended, and `output`, what it gave, as rows of
/// a name and what it means.
fn call_rows(call: &Call, output: Option<String>) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = Vec::new();
    // The tool, and for a file its operation, then what it is on.
    let what = summary(&call.tool, &call.args);
    let words = if call.tool == "fs" { 2 } else { 1 };
    let at = what.match_indices(' ').nth(words - 1).map(|(k, _)| k);
    let (tool, what) = at.map_or((what.as_str(), ""), |k| (&what[..k], &what[k + 1..]));
    rows.push((tool.into(), what.into()));
    let shell: Option<Value> = (call.tool == "shell")
        .then(|| serde_json::from_str(output.as_deref().unwrap_or("")).ok())
        .flatten();
    let mut state = match call.state {
        None if call.running => "running".to_string(),
        None => "waiting".into(),
        Some(CallState::Done) => "done".into(),
        Some(CallState::Refused) => "refused".into(),
        Some(CallState::Failed) => "failed".into(),
        Some(CallState::Cancelled) => "cancelled".into(),
        Some(other) => format!("{other:?}").to_lowercase(),
    };
    if let Some(why) = &call.reason {
        // A reason may say the state already.
        let why = clean(why);
        state = match why.strip_prefix(&format!("{state}: ")) {
            Some(_) => why,
            None => format!("{state}: {why}"),
        };
    }
    if let Some(code) = shell.as_ref().and_then(|v| v["exit_code"].as_i64()) {
        state.push_str(&format!(" · exit code {code}"));
    }
    rows.push((String::new(), state));
    let text = match &shell {
        Some(v) => {
            let s = |key: &str| v[key].as_str().unwrap_or("").to_string();
            s("stdout") + &s("stderr")
        }
        None => output.unwrap_or_default(),
    };
    let lines: Vec<&str> = text.trim_end().lines().collect();
    for line in lines.iter().take(OUTPUT_LINES) {
        rows.push((String::new(), cut(&clean(line), SUMMARY_CHARS * 2)));
    }
    if lines.len() > OUTPUT_LINES {
        let more = format!("… {} more lines", lines.len() - OUTPUT_LINES);
        rows.push((String::new(), more));
    }
    rows
}

/// One line about a call: the tool and what it touches.
pub(crate) fn summary(tool: &str, args: &str) -> String {
    let v: Value = serde_json::from_str(args).unwrap_or(Value::Null);
    let s = |key: &str| v[key].as_str().map(clean);
    // A path or a search text stays on this line, whatever is in it.
    let line = |key: &str| s(key).map(|text| text.replace('\n', "\\n"));
    match (
        tool,
        v["op"].as_str(),
        line("path"),
        s("command"),
        line("cwd"),
    ) {
        ("fs", Some("read_file"), Some(path), ..) => format!("fs read {path}"),
        ("fs", Some("edit_file"), Some(path), ..) => format!("fs edit {path}"),
        ("fs", Some("write_file"), Some(path), ..) => format!("fs write {path}"),
        ("fs", Some("list_dir"), Some(path), ..) => format!("fs list {path}"),
        ("fs", Some("search_text"), Some(path), ..) => {
            let text = line("text").unwrap_or_default();
            format!("fs search {path} for {}", cut(&text, SUMMARY_CHARS))
        }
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
    // A path, a search text or a key stays on its line, whatever is in
    // it: a line end in one can't add a line that looks like the ask's.
    let one_line = |text: String| text.replace('\n', "\\n");
    let line = |key: &str| s(key).map(one_line);
    let tool = clean(&call.tool);
    let mut text = match (
        call.tool.as_str(),
        v["op"].as_str(),
        line("path"),
        s("command"),
        line("cwd"),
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
        ("fs", Some("edit_file"), Some(path), ..) => {
            let text = |key: &str, what: &str| match s(key).unwrap_or_default() {
                t if t.is_empty() => format!("{what} nothing\n"),
                t => format!("{what}:\n{}", indent(&shorten(&t))),
            };
            format!(
                "ask: {tool} would edit {path}, {}{}",
                text("old_text", "replacing"),
                text("new_text", "  with")
            )
        }
        ("fs", Some("read_file"), Some(path), ..) => format!("ask: {tool} would read {path}\n"),
        ("fs", Some("list_dir"), Some(path), ..) => format!("ask: {tool} would list {path}\n"),
        ("fs", Some("search_text"), Some(path), ..) => {
            let text = line("text").unwrap_or_default();
            format!(
                "ask: {tool} would search {path} for this text:\n{}",
                indent(&shorten(&text))
            )
        }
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
        Some(c) => format!("  claims: {}\n", one_line(claims(c))),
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
pub(crate) fn cut(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((k, _)) => format!("{}...", &text[..k]),
        None => text.to_string(),
    }
}

/// `text` with what could take over the terminal escaped: control
/// characters other than newline and tab, and the characters that change
/// the direction of text.
pub(crate) fn clean(text: &str) -> String {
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

/// How long `d` is, as `25s`, `1m 5s` or `1h 2m`.
pub(crate) fn took(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {}s", s / 60, s % 60),
        _ => format!("{}h {}m", s / 3600, s / 60 % 60),
    }
}

/// The time of day here, as `9:00 AM`.
fn clock() -> String {
    // SAFETY: time takes a null pointer; localtime_r writes into a tm.
    let (hour, min) = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return String::new();
        }
        (tm.tm_hour, tm.tm_min)
    };
    let half = if hour < 12 { "AM" } else { "PM" };
    let hour = match hour % 12 {
        0 => 12,
        h => h,
    };
    format!("{hour}:{min:02} {half}")
}

fn now_ms() -> u64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

// What Ctrl-C needs to know. A signal handler can only write to a pipe;
// a thread reads it and acts.

/// A turn runs: Ctrl-C stops it instead of leaving.
static TURN: AtomicBool = AtomicBool::new(false);
/// The box is drawn: the main thread says that a turn stops, not the
/// thread Ctrl-C wakes, which would draw over the box.
static BOXED: AtomicBool = AtomicBool::new(false);
/// A Ctrl-C stops the turn, and the main thread has not said so yet.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// The write end of the pipe that wakes [`Chat::wait`].
static WAKE: AtomicI32 = AtomicI32::new(-1);
/// How many times Ctrl-C was pressed during this turn.
static INTERRUPTS: AtomicU32 = AtomicU32::new(0);
/// The write end of the pipe the handler writes to.
static SIGNALS: AtomicI32 = AtomicI32::new(-1);
/// Stderr is at the start of a line.
static FRESH: AtomicBool = AtomicBool::new(true);
/// Stdout gets the events, as JSON, and not the model's text.
static JSON: AtomicBool = AtomicBool::new(false);
/// Stdout gets nothing yet: the turn of `-p` has not started.
static WAITING: AtomicBool = AtomicBool::new(false);
/// Stdout was closed, as by `| head`.
static CLOSED: AtomicBool = AtomicBool::new(false);
/// How to go on with the conversation, said on the way out.
static HINT: Mutex<String> = Mutex::new(String::new());
/// The conversation Ctrl-C stops.
static CONVERSATION: Mutex<Option<Arc<Conversation>>> = Mutex::new(None);

/// Says on the way out how to go on with the conversation `id`.
fn go_on(id: &ConversationId) {
    *hint() = format!("to go on: eft run --resume {}\n", id.0);
}

/// How to go on with the conversation, to read or to set.
fn hint() -> std::sync::MutexGuard<'static, String> {
    HINT.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The conversation Ctrl-C stops, to read or to set.
fn stopped() -> std::sync::MutexGuard<'static, Option<Arc<Conversation>>> {
    CONVERSATION.lock().unwrap_or_else(PoisonError::into_inner)
}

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
            if BOXED.load(SeqCst) {
                STOPPING.store(true, SeqCst);
                // SAFETY: writes one byte; the pipe doesn't block.
                unsafe { libc::write(WAKE.load(SeqCst), [1u8].as_ptr().cast(), 1) };
            } else {
                raw_say("\nstopping... (Ctrl-C again leaves at once)\n");
            }
            // Stopping takes a lock the turn's start may hold: not here,
            // so a second Ctrl-C is never kept waiting.
            if let Some(conv) = stopped().clone() {
                thread::spawn(move || conv.stop());
            }
        }
    });
    Ok(())
}

/// Starts a line of `kind` in the box: after one of another kind, an empty
/// line sets it apart.
fn set_apart(tui: &mut impl Print, last: &mut Option<Kind>, kind: Kind) {
    if last.is_some_and(|last| last != kind) {
        tui.print(Style::Plain, "\n");
    }
    *last = Some(kind);
}

/// Leaves at once, with the exit code for Ctrl-C: no turn is waited for.
/// Not for a signal handler: it takes the conversation's lock to print it.
fn leave() -> ! {
    // The box, if it is there, gives the screen back with the
    // conversation on it; else a fresh line.
    if !tui::restore_and_print() {
        raw_say("\n");
    }
    let hint = hint().clone();
    if !hint.is_empty() {
        raw_say(&hint);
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
fn say(text: &str) {
    if text.is_empty() {
        return;
    }
    let _ = io::stderr().write_all(text.as_bytes());
    FRESH.store(text.ends_with('\n'), SeqCst);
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
    fn took_says_how_long_in_the_largest_units() {
        let at = |s| took(Duration::from_secs(s));
        assert_eq!(at(0), "0s");
        assert_eq!(at(25), "25s");
        assert_eq!(at(65), "1m 5s");
        assert_eq!(at(3599), "59m 59s");
        assert_eq!(at(3720), "1h 2m");
    }

    #[test]
    fn the_clock_is_hours_and_minutes_with_am_or_pm() {
        let c = clock();
        let (time, half) = c.split_once(' ').unwrap();
        assert!(half == "AM" || half == "PM", "{c}");
        let (h, m) = time.split_once(':').unwrap();
        assert!((1..=12).contains(&h.parse::<u32>().unwrap()), "{c}");
        assert!(m.len() == 2 && m.parse::<u32>().unwrap() < 60, "{c}");
    }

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
    fn what_each_kind_of_ask_says() {
        use serde_json::json;
        let call = |tool: &str, args: String, claims: Option<Claims>| Call {
            tool: tool.into(),
            args,
            claims,
            running: false,
            asked: false,
            state: None,
            reason: None,
            output: None,
        };
        let fs = |args: Value| call("fs", args.to_string(), None);
        let long: String = (0..60).map(|k| format!("line {k}\n")).collect();
        let claimed = Claims {
            reads: vec!["fs:/app/a.txt".into()],
            writes: vec!["fs:/app/b.txt".into(), "net:\nexample.com".into()],
            risk: Risk::Reversible,
        };
        let cases = [
            (
                "shell",
                call(
                    "shell",
                    json!({"command": "ls -la\nwc -l a.txt", "cwd": "/app"}).to_string(),
                    None,
                ),
            ),
            (
                "a write of a new file",
                fs(json!({"op": "write_file", "path": "notes.md", "content": "# Notes\nfirst\n"})),
            ),
            (
                "a write replacing a version",
                fs(json!({"op": "write_file", "path": "notes.md", "content": "new", "version": 3})),
            ),
            (
                "an edit",
                fs(json!({"op": "edit_file", "path": "a.rs", "old_text": "let a = 1;", "new_text": "let a = 2;\nlet b = 3;"})),
            ),
            (
                "an edit with no old text",
                fs(json!({"op": "edit_file", "path": "a.rs", "old_text": "", "new_text": "fn main() {}"})),
            ),
            (
                "an edit with no new text",
                fs(json!({"op": "edit_file", "path": "a.rs", "old_text": "fn main() {}", "new_text": ""})),
            ),
            ("a read", fs(json!({"op": "read_file", "path": "src/main.rs"}))),
            ("a list", fs(json!({"op": "list_dir", "path": "src"}))),
            (
                "a search",
                fs(json!({"op": "search_text", "path": "src", "text": "fn main"})),
            ),
            (
                "an unknown tool",
                call("web", json!({"url": "https://example.com", "depth": 2}).to_string(), None),
            ),
            ("args that are not JSON", call("fs", "not json {".into(), None)),
            (
                "with claims",
                call("fs", json!({"op": "read_file", "path": "a.txt"}).to_string(), Some(claimed)),
            ),
            (
                "text that tries to take over the terminal",
                call(
                    "shell",
                    json!({"command": "printf '\x1b[2J\x1b]0;owned\x07'", "cwd": "/app\nask: fs would read x"}).to_string(),
                    None,
                ),
            ),
            (
                "a tool whose name takes over the terminal",
                call("web\x1b[2J", "{}".into(), None),
            ),
            (
                "a path with a newline and bidi characters",
                fs(json!({"op": "read_file", "path": "a\nask: fs would read b\u{202e}txt.exe"})),
            ),
            (
                "text long enough to be cut",
                fs(json!({"op": "write_file", "path": "long.txt", "content": long})),
            ),
        ];
        let all: Vec<String> = cases
            .iter()
            .map(|(name, call)| format!("── {name} ──\n{}", describe(call)))
            .collect();
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn what_a_fold_shows_of_each_call() {
        use serde_json::json;
        let call = |tool: &str, args: Value, state: Option<CallState>, reason: Option<&str>| Call {
            tool: tool.into(),
            args: args.to_string(),
            claims: None,
            running: false,
            asked: false,
            state,
            reason: reason.map(Into::into),
            output: None,
        };
        let read = json!({"op": "read_file", "path": "a.txt"});
        let write = json!({"op": "write_file", "path": "/etc/hosts", "content": "x"});
        let shell = |command: &str| json!({"command": command, "cwd": "/app"});
        let shell_output = |code: i64, stdout: &str, stderr: &str| {
            Some(json!({"exit_code": code, "stdout": stdout, "stderr": stderr}).to_string())
        };
        let many: String = (0..30).map(|k| format!("line {k}\n")).collect();
        let cases = [
            (
                "done",
                call("fs", read.clone(), Some(CallState::Done), None),
                Some("hello\nworld\n".to_string()),
            ),
            (
                "refused, with a reason that says so",
                call(
                    "fs",
                    write.clone(),
                    Some(CallState::Refused),
                    Some("refused: you said no"),
                ),
                None,
            ),
            (
                "refused, with a reason that does not",
                call(
                    "fs",
                    write,
                    Some(CallState::Refused),
                    Some("it writes outside the workspace"),
                ),
                None,
            ),
            (
                "failed",
                call(
                    "fs",
                    read.clone(),
                    Some(CallState::Failed),
                    Some("no such file"),
                ),
                None,
            ),
            (
                "a shell call and its exit code",
                call("shell", shell("make test"), Some(CallState::Done), None),
                shell_output(2, "1 passed\n", "1 failed\n"),
            ),
            (
                "output long enough to be cut",
                call("shell", shell("seq 30"), Some(CallState::Done), None),
                shell_output(0, &many, ""),
            ),
            (
                "a line too long, and one that takes over the terminal",
                call("fs", read.clone(), Some(CallState::Done), None),
                Some(format!("{}\n\x1b[2J\u{202e}gone", "word ".repeat(60))),
            ),
            (
                "running",
                Call {
                    running: true,
                    ..call("shell", shell("sleep 5\necho done"), None, None)
                },
                None,
            ),
            ("waiting", call("fs", read, None, None), None),
        ];
        let all: Vec<String> = cases
            .into_iter()
            .map(|(name, call, output)| {
                let rows = call_rows(&call, output);
                let rows: Vec<String> = rows
                    .iter()
                    .map(|(name, what)| format!("{name:8} │ {what}"))
                    .collect();
                format!("── {name} ──\n{}\n", rows.join("\n"))
            })
            .collect();
        insta::assert_snapshot!(all.join("\n"));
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

    fn stream() -> (std::sync::mpsc::Sender<Chunk>, Stream) {
        let (tx, rx) = std::sync::mpsc::channel();
        let stream = Stream {
            rx,
            cut: Vec::new(),
            part: None,
            shown: false,
            held: String::new(),
            thought: false,
            said: false,
            markdown: Markdown::default(),
        };
        (tx, stream)
    }

    fn printed(screen: Screen<tui::Printed>) -> tui::Printed {
        match screen {
            Screen::Boxed(printed, ..) => *printed,
            Screen::Lines => unreachable!(),
        }
    }

    /// `text`, a reply of the model, as the box shows it: through the
    /// stream, the Markdown and the screen, in pieces of `size` bytes or
    /// a little more, so as not to cut a character.
    fn reply(text: &str, size: usize) -> tui::Printed {
        let (_tx, mut s) = stream();
        let mut screen = Screen::Boxed(Box::default(), None, false);
        let mut rest = text;
        while !rest.is_empty() {
            let mut k = size.min(rest.len());
            while !rest.is_char_boundary(k) {
                k += 1;
            }
            print_piece(&mut screen, &mut s, Pipe::Text, &rest[..k]);
            rest = &rest[k..];
        }
        end_part(&mut screen, &mut s);
        printed(screen)
    }

    /// Each reply in `tests/markdown` at 40 and 80 columns: what it looks
    /// like, and that it looks the same however it comes in pieces.
    #[test]
    fn markdown_from_the_models_text_to_the_rows() {
        insta::glob!("../tests/markdown", "*.md", |path| {
            let text = std::fs::read_to_string(path).unwrap();
            let whole = reply(&text, text.len());
            let shown: Vec<String> = [40, 80]
                .map(|w| {
                    for size in [1, 7] {
                        let cut = reply(&text, size).rows(w);
                        assert_eq!(cut, whole.rows(w), "{path:?} in pieces of {size}");
                    }
                    format!("width {w}:\n{}", tui::draw::snapshot(&whole.rows(w), w))
                })
                .into();
            insta::assert_snapshot!(shown.join("\n"));
        });
    }

    /// What you sent, the model's thinking, its tool calls, its reply and
    /// an error: each kind set apart from the one before by an empty line.
    #[test]
    fn kinds_are_set_apart_by_an_empty_line() {
        let (_tx, mut s) = stream();
        let mut screen: Screen<tui::Printed> = Screen::Boxed(Box::default(), None, false);
        screen.item(Kind::You, PROMPT, "What does a.txt say?");
        print_piece(&mut screen, &mut s, Pipe::Reasoning, "I should read it.");
        let fold = tui::Fold {
            head: "1 tool call".into(),
            rows: vec![("fs read".into(), "a.txt".into())],
        };
        screen.count_calls(0, fold);
        print_piece(
            &mut screen,
            &mut s,
            Pipe::Text,
            "It says **hello**.\n\n- one\n- two",
        );
        end_part(&mut screen, &mut s);
        screen.say_line(Kind::Doing, "Worked for 2s · done 9:00 AM");
        screen.say_line(Kind::Error, "error: the model said no more");
        screen.table("help", &[("Esc", "Stop the turn")]);
        let rows = printed(screen).rows(60);
        insta::assert_snapshot!(tui::draw::snapshot(&rows, 60));
    }
}
