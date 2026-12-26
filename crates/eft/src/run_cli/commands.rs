//! The commands you type in the box, and what `/help` shows.

use std::sync::LazyLock;

use super::Chat;
use crate::view::Kind;

/// A command you can type in the box.
pub(super) struct Slash {
    /// Its name and what it does, as the menu says it when you type `/`.
    menu: tui::Command,
    /// The same, as `/help` says it.
    help: (&'static str, &'static str),
    /// What the menu offers after it.
    choices: &'static [tui::Command],
    /// It takes something after its name.
    takes: bool,
    /// Runs it, with what came after its name.
    pub(super) run: fn(&mut Chat, &str),
}

/// The commands, in the order `/help` has them. The menu has them by name.
const COMMANDS: [Slash; 5] = [
    Slash {
        menu: ("/help", "Show the keys"),
        help: ("/help", "Show this"),
        choices: &[],
        takes: false,
        run: |chat, _| chat.view.table("help", &help(chat.eft.is_some())),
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
        takes: true,
        run: Chat::permissions,
    },
    Slash {
        menu: ("/rename", "Name this conversation"),
        help: ("/rename", "Name this conversation: /rename The date parser"),
        choices: &[],
        takes: true,
        run: Chat::rename,
    },
    Slash {
        menu: ("/clear", "Start a new conversation in this workspace"),
        help: ("/clear", "Start a new conversation in this workspace"),
        choices: &[],
        takes: false,
        run: |chat, _| {
            if let Err(e) = chat.clear() {
                chat.view.say_line(Kind::Error, &format!("/clear: {e}"));
            }
        },
    },
    Slash {
        menu: ("/exit", "Leave"),
        help: ("/exit, Ctrl-D", "Leave (Ctrl-D only when the box is empty)"),
        choices: &[],
        takes: false,
        run: |chat, _| (chat.eof, chat.exit) = (true, true),
    },
];

/// What the box's menu offers when you type `/`: each command, by name,
/// with its choices after it.
pub(super) static MENU: LazyLock<Vec<tui::Command>> = LazyLock::new(|| {
    let mut commands: Vec<&Slash> = COMMANDS.iter().collect();
    commands.sort_by_key(|c| c.menu.0);
    commands
        .into_iter()
        .flat_map(|c| std::iter::once(c.menu).chain(c.choices.iter().copied()))
        .collect()
});

/// The command `line` is, and what comes after its name.
pub(super) fn command(line: &str) -> Option<(&'static Slash, &str)> {
    COMMANDS.iter().find_map(|c| {
        let rest = line.strip_prefix(c.menu.0)?;
        let takes = c.takes && rest.starts_with(char::is_whitespace);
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

/// What `/help` shows first on the screen of `eft` alone.
const BACK: (&str, &str) = (
    "Left, on an empty box",
    "Go back, as Ctrl-D does: a turn goes on; /exit leaves eft",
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
const MORE: [(&str, &str); 8] = [
    ("Ctrl-C", "Stop a turn; a second one leaves at once"),
    ("A click", "Opens or closes the tool calls on a line"),
    ("A drag", "Selects text and copies it"),
    ("Ctrl-O", "Opens or closes the last tool calls"),
    ("Wheel, PgUp, PgDn", "Scroll the conversation"),
    (
        "During a turn",
        "What you send waits, and is sent when the turn ends",
    ),
    (
        "When it asks",
        "Up, Down and Enter choose; y is yes, n and Esc no",
    ),
    ("A paste", "Is one message, and never answers an ask"),
];
