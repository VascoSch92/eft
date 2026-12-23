//! What you type in the box, and how keys change it.

use unicode_width::UnicodeWidthChar;

use crate::keys::Key;

/// What a key did, beyond changing the text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Done {
    /// Enter sent this text, and the box is empty again.
    Line(String),
    /// Ctrl-D on an empty box.
    Leave,
    /// A paste was dropped: only what is typed goes in the box now.
    PasteDropped,
    /// Ctrl-O, which changes nothing in the box.
    CtrlO,
    /// Left on an empty box, where there is nothing to move over.
    Back,
}

/// A command you can type, with its `/`, and what it does. One with a
/// space, as `/permissions all`, is a choice of the command before its
/// last space: the menu offers it once that command and the space are
/// typed.
pub type Command = (&'static str, &'static str);

/// The text in the box and the cursor, a byte index into it. The cursor is
/// always between two clusters: a character and the marks that join it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Input {
    text: String,
    cursor: usize,
    /// The messages Up brings back, the oldest first.
    sent: Vec<String>,
    /// Which of them is in the box, if one is.
    back: Option<Back>,
    /// Only what is typed goes in the box.
    typed_only: bool,
    /// What the box held before that, with its cursor and what Up had
    /// brought back: it comes back after.
    aside: Option<(String, usize, Option<Back>)>,
    /// What the menu offers while you type a `/`.
    pub(crate) commands: &'static [Command],
    /// Which command of the menu is chosen.
    chosen: usize,
}

/// A message Up brought back: which one, and what was in the box before.
type Back = (usize, String);

impl Input {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Offers `commands` in a menu while what is typed starts one.
    pub fn set_commands(&mut self, commands: &'static [Command]) {
        self.commands = commands;
        self.chosen = 0;
    }

    /// The menu: the commands that start with what is typed and have no
    /// space after it, and which of them is chosen. Empty when there is
    /// none, or when an answer must be typed.
    pub fn menu(&self) -> (Vec<Command>, usize) {
        if self.typed_only || !self.text.starts_with('/') {
            return (Vec::new(), 0);
        }
        let menu = self
            .commands
            .iter()
            .filter(|c| self.offers(c))
            .copied()
            .collect();
        (menu, self.chosen)
    }

    /// Whether the menu offers `command` for what is typed.
    fn offers(&self, (name, _): &Command) -> bool {
        name.strip_prefix(self.text.as_str())
            .is_some_and(|rest| !rest.contains(' '))
    }

    /// The commands of the menu's level: those with as many spaces as
    /// what is typed. The menu is as wide as the widest of them.
    pub(crate) fn level(&self) -> impl Iterator<Item = &Command> {
        let spaces = self.text.matches(' ').count();
        self.commands
            .iter()
            .filter(move |(name, _)| name.matches(' ').count() == spaces)
    }

    /// Puts the menu's chosen command in the box, if there is a menu.
    fn complete(&mut self) {
        let (menu, chosen) = self.menu();
        if let Some((name, _)) = menu.get(chosen) {
            self.set(name);
        }
    }

    /// Takes the text out, and leaves the box empty.
    pub fn take(&mut self) -> String {
        self.cursor = 0;
        self.chosen = 0;
        self.back = None;
        std::mem::take(&mut self.text)
    }

    /// Puts `text` in the box, with the cursor at its end. Control
    /// characters other than newline and tab are left out.
    pub fn set(&mut self, text: &str) {
        self.text = text
            .chars()
            .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
            .collect();
        self.cursor = self.text.len();
        self.chosen = 0;
        self.back = None;
    }

    /// Whether only what is typed goes in the box: a paste is dropped, and
    /// Up and Down bring nothing back. For an answer that must be typed.
    /// What the box holds waits meanwhile, and comes back as it was.
    pub fn only_typed(&mut self, on: bool) {
        if on {
            let held = (
                std::mem::take(&mut self.text),
                std::mem::take(&mut self.cursor),
                self.back.take(),
            );
            self.aside.get_or_insert(held);
        } else if let Some((text, cursor, back)) = self.aside.take() {
            (self.text, self.cursor, self.back) = (text, cursor, back);
        }
        self.typed_only = on;
    }

    /// How many of `keys`, which one read made, were pasted where only
    /// what is typed goes: those before a paste's end mark that no paste
    /// opened. The mark is not among them: it empties the box.
    pub fn pasted(&self, keys: &[Key]) -> usize {
        match keys.iter().rposition(|key| *key == Key::PasteEnd) {
            Some(end) if self.typed_only => end,
            _ => 0,
        }
    }

    pub fn key(&mut self, key: Key) -> Option<Done> {
        match key {
            Key::Char(c) if !c.is_control() => self.insert(&c.to_string()),
            Key::Char(_) => {}
            Key::Paste(_) if self.typed_only => return Some(Done::PasteDropped),
            Key::Paste(text) => self.insert(&text),
            // What is in the box came before the mark: it was pasted too.
            Key::PasteEnd if self.typed_only => {
                self.take();
                return Some(Done::PasteDropped);
            }
            Key::PasteEnd => {}
            Key::Tab => self.complete(),
            Key::Enter => {
                // With a menu, its chosen command is what you send.
                self.complete();
                let line = self.take();
                // Up may be the next key, so a message is remembered here:
                // not an answer, which is typed, nor a /command, nor
                // nothing.
                let said = line.trim();
                if !self.typed_only && !said.is_empty() && !said.starts_with('/') {
                    self.sent.push(line.clone());
                }
                return Some(Done::Line(line));
            }
            Key::Newline => self.insert("\n"),
            Key::Backspace => self.delete(self.before(self.cursor), self.cursor),
            Key::Delete => self.delete(self.cursor, self.after(self.cursor)),
            Key::Left if self.text.is_empty() && !self.typed_only => return Some(Done::Back),
            Key::Left => self.cursor = self.before(self.cursor),
            Key::Right => self.cursor = self.after(self.cursor),
            Key::Up | Key::Down if self.typed_only => {}
            Key::Up | Key::Down if !self.menu().0.is_empty() => {
                let last = self.menu().0.len() - 1;
                self.chosen = match key {
                    Key::Up => self.chosen.checked_sub(1).unwrap_or(last),
                    _ if self.chosen == last => 0,
                    _ => self.chosen + 1,
                };
            }
            Key::Up => {
                let at = self.back.as_ref().map_or(self.sent.len(), |(at, _)| *at);
                if at > 0 {
                    // What you were typing waits for Down to give it back.
                    let typed = match self.back.take() {
                        Some((_, typed)) => typed,
                        None => std::mem::take(&mut self.text),
                    };
                    self.recall(at - 1, typed);
                }
            }
            Key::Down => match self.back.take() {
                Some((at, typed)) if at + 1 < self.sent.len() => self.recall(at + 1, typed),
                Some((_, typed)) => self.set(&typed),
                None => {}
            },
            Key::Home => self.cursor = self.line_start(),
            Key::End => self.cursor = self.line_end(),
            Key::DeleteToStart => self.delete(self.line_start(), self.cursor),
            Key::DeleteWord => {
                let head = &self.text[..self.cursor];
                let word = head.trim_end_matches(char::is_whitespace);
                let start = word.trim_end_matches(|c: char| !c.is_whitespace()).len();
                self.delete(start, self.cursor);
            }
            Key::CtrlD if self.text.is_empty() => return Some(Done::Leave),
            Key::CtrlD => {}
            Key::CtrlO => return Some(Done::CtrlO),
            // The screen, not the box, takes them.
            Key::PageUp | Key::PageDown | Key::Escape | Key::Mouse(_) => {}
        }
        None
    }

    /// Puts the message sent as number `at` in the box, and keeps `typed`.
    fn recall(&mut self, at: usize, typed: String) {
        self.text.clone_from(&self.sent[at]);
        self.cursor = self.text.len();
        self.back = Some((at, typed));
    }

    fn insert(&mut self, text: &str) {
        let text: String = text
            .chars()
            .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
            .collect();
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        self.chosen = 0;
    }

    fn delete(&mut self, from: usize, to: usize) {
        self.text.replace_range(from..to, "");
        self.cursor = from;
        self.chosen = 0;
    }

    /// Where the cluster before `at` starts.
    fn before(&self, at: usize) -> usize {
        let mut start = 0;
        for (from, to) in clusters(&self.text) {
            if to >= at {
                return if from < at { from } else { start };
            }
            start = from;
        }
        start
    }

    /// Where the cluster at `at` ends.
    fn after(&self, at: usize) -> usize {
        clusters(&self.text)
            .map(|(_, to)| to)
            .find(|&to| to > at)
            .unwrap_or(self.text.len())
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |k| k + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |k| self.cursor + k)
    }
}

/// Whether `c` joins the character before it: a combining mark, a
/// variation selector, a zero-width joiner.
pub(crate) fn joins(c: char) -> bool {
    !c.is_control() && c.width() == Some(0)
}

/// The clusters of `text`, as byte ranges: a character, the marks after it,
/// and what a zero-width joiner joins to it. Newline and tab stand alone.
pub(crate) fn clusters(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut chars = text.char_indices().peekable();
    std::iter::from_fn(move || {
        let (start, first) = chars.next()?;
        let mut end = start + first.len_utf8();
        let mut joiner = false;
        if first != '\n' && first != '\t' {
            while let Some(&(k, c)) = chars.peek() {
                if c == '\n' || c == '\t' || !(joins(c) || joiner) {
                    break;
                }
                joiner = c == '\u{200d}';
                end = k + c.len_utf8();
                chars.next();
            }
        }
        Some((start, end))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The keys of `typed`, each character a key.
    fn typed(input: &mut Input, typed: &str) {
        for c in typed.chars() {
            input.key(Key::Char(c));
        }
    }

    /// Sends `text`: pasted, so that its new lines are not Enter.
    fn sent(input: &mut Input, text: &str) {
        input.key(Key::Paste(text.into()));
        assert_eq!(input.key(Key::Enter), Some(Done::Line(text.into())));
    }

    /// The text with `|` at the cursor.
    fn shown(input: &Input) -> String {
        let mut s = input.text().to_string();
        s.insert(input.cursor(), '|');
        s
    }

    /// An empty box that offers three commands.
    fn offering() -> Input {
        let mut i = Input::default();
        i.set_commands(&[("/help", "Keys"), ("/hop", "Hop"), ("/quit", "Leave")]);
        i
    }

    /// The names in the menu, the chosen one in brackets.
    fn menu(input: &Input) -> String {
        let (items, chosen) = input.menu();
        let name = |(k, (name, _)): (usize, &Command)| match k == chosen {
            true => format!("[{name}]"),
            false => name.to_string(),
        };
        let names: Vec<String> = items.iter().enumerate().map(name).collect();
        names.join(" ")
    }

    #[test]
    fn left_goes_back_only_from_an_empty_box() {
        let mut input = Input::default();
        assert_eq!(input.key(Key::Left), Some(Done::Back));
        typed(&mut input, "a");
        for _ in 0..3 {
            assert_eq!(input.key(Key::Left), None);
        }
        assert_eq!(shown(&input), "|a");
        // An answer has to be typed, and nothing else ends it.
        input.only_typed(true);
        assert_eq!(input.key(Key::Left), None);
    }

    #[test]
    fn a_slash_opens_the_menu_and_typing_narrows_it() {
        let mut i = offering();
        assert_eq!(menu(&i), "");
        typed(&mut i, "/");
        assert_eq!(menu(&i), "[/help] /hop /quit");
        i.key(Key::Down);
        assert_eq!(menu(&i), "/help [/hop] /quit");
        // What is typed chooses the first again.
        typed(&mut i, "h");
        assert_eq!(menu(&i), "[/help] /hop");
        i.key(Key::Up);
        assert_eq!(menu(&i), "/help [/hop]");
        i.key(Key::Down);
        assert_eq!(menu(&i), "[/help] /hop");
        i.key(Key::Backspace);
        i.key(Key::Backspace);
        assert_eq!(menu(&i), "");
        for other in ["hi /", "/x", "/help me", "/help\n"] {
            i.set(other);
            assert_eq!(menu(&i), "", "{other:?}");
        }
    }

    #[test]
    fn a_choice_of_a_command_is_offered_once_the_command_and_a_space_are_typed() {
        let mut i = Input::default();
        i.set_commands(&[
            ("/help", "Keys"),
            ("/permissions", "What runs"),
            ("/permissions ask", "Ask"),
            ("/permissions all", "All"),
        ]);
        typed(&mut i, "/");
        assert_eq!(menu(&i), "[/help] /permissions");
        typed(&mut i, "permissions");
        assert_eq!(menu(&i), "[/permissions]");
        typed(&mut i, " ");
        assert_eq!(menu(&i), "[/permissions ask] /permissions all");
        i.key(Key::Down);
        assert_eq!(
            i.key(Key::Enter),
            Some(Done::Line("/permissions all".into()))
        );
        typed(&mut i, "/permissions a");
        assert_eq!(menu(&i), "[/permissions ask] /permissions all");
        typed(&mut i, "l");
        assert_eq!(menu(&i), "[/permissions all]");
        let level: Vec<&str> = i.level().map(|(name, _)| *name).collect();
        assert_eq!(level, ["/permissions ask", "/permissions all"]);
    }

    #[test]
    fn tab_completes_and_enter_runs_the_chosen_command() {
        let mut i = offering();
        typed(&mut i, "/");
        i.key(Key::Down);
        assert_eq!(i.key(Key::Tab), None);
        assert_eq!(shown(&i), "/hop|");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("/hop".into())));
        typed(&mut i, "/q");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("/quit".into())));
        // The next menu starts at its first command.
        typed(&mut i, "/");
        assert_eq!(menu(&i), "[/help] /hop /quit");
        // With no menu, Tab does nothing and Enter sends what is typed.
        for text in ["/x", "hi"] {
            i.set(text);
            i.key(Key::Tab);
            assert_eq!(i.key(Key::Enter), Some(Done::Line(text.into())));
        }
    }

    #[test]
    fn the_menu_leaves_sent_messages_to_up_and_is_closed_at_an_ask() {
        let mut i = offering();
        sent(&mut i, "one");
        i.key(Key::Up);
        assert_eq!(shown(&i), "one|");
        i.key(Key::Down);
        typed(&mut i, "/");
        i.key(Key::Up);
        assert_eq!(shown(&i), "/|");
        assert_eq!(menu(&i), "/help /hop [/quit]");
        // An answer is what is typed, and the menu comes back after it.
        i.only_typed(true);
        typed(&mut i, "/");
        assert_eq!(menu(&i), "");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("/".into())));
        i.only_typed(false);
        assert_eq!(menu(&i), "[/help] /hop /quit");
    }

    #[test]
    fn ctrl_o_is_said_and_changes_nothing_at_an_ask_too() {
        let mut i = Input::default();
        typed(&mut i, "ab");
        assert_eq!(i.key(Key::CtrlO), Some(Done::CtrlO));
        i.only_typed(true);
        assert_eq!(i.key(Key::CtrlO), Some(Done::CtrlO));
        i.only_typed(false);
        assert_eq!(shown(&i), "ab|");
    }

    #[test]
    fn typing_moving_and_deleting() {
        let mut i = Input::default();
        typed(&mut i, "hello world");
        assert_eq!(shown(&i), "hello world|");
        i.key(Key::Left);
        i.key(Key::Left);
        i.key(Key::Backspace);
        assert_eq!(shown(&i), "hello wo|ld");
        i.key(Key::Delete);
        assert_eq!(shown(&i), "hello wo|d");
        i.key(Key::Home);
        typed(&mut i, ">");
        assert_eq!(shown(&i), ">|hello wod");
        i.key(Key::End);
        i.key(Key::Right);
        i.key(Key::Delete);
        assert_eq!(shown(&i), ">hello wod|");
        i.key(Key::DeleteWord);
        assert_eq!(shown(&i), ">hello |");
        i.key(Key::DeleteWord);
        assert_eq!(shown(&i), "|");
        i.key(Key::Left);
        i.key(Key::Backspace);
        assert_eq!(shown(&i), "|");
    }

    #[test]
    fn ctrl_u_deletes_to_the_start_of_the_line() {
        let mut i = Input::default();
        i.key(Key::Paste("one\ntwo three".into()));
        i.key(Key::Left);
        i.key(Key::DeleteToStart);
        assert_eq!(shown(&i), "one\n|e");
        i.key(Key::Home);
        assert_eq!(shown(&i), "one\n|e");
        i.key(Key::Left);
        i.key(Key::Home);
        assert_eq!(shown(&i), "|one\ne");
        i.key(Key::End);
        assert_eq!(shown(&i), "one|\ne");
    }

    #[test]
    fn enter_sends_the_text_and_empties_the_box() {
        let mut i = Input::default();
        i.key(Key::Paste("a\nb".into()));
        typed(&mut i, "c");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("a\nbc".into())));
        assert_eq!(shown(&i), "|");
        assert_eq!(i.key(Key::Enter), Some(Done::Line(String::new())));
    }

    #[test]
    fn ctrl_j_starts_a_new_line_and_sends_nothing() {
        let mut i = Input::default();
        typed(&mut i, "ac");
        i.key(Key::Left);
        assert_eq!(i.key(Key::Newline), None);
        assert_eq!(shown(&i), "a\n|c");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("a\nc".into())));
    }

    #[test]
    fn up_brings_back_what_was_sent_and_down_goes_forward() {
        let mut i = Input::default();
        // With nothing sent, there is nothing to bring back.
        typed(&mut i, "draft");
        i.key(Key::Up);
        i.key(Key::Down);
        assert_eq!(shown(&i), "draft|");
        i.key(Key::DeleteToStart);
        sent(&mut i, "one");
        sent(&mut i, "two\nlines");
        typed(&mut i, "draft");
        i.key(Key::Left);
        i.key(Key::Up);
        assert_eq!(shown(&i), "two\nlines|");
        i.key(Key::Up);
        assert_eq!(shown(&i), "one|");
        // There is none before the first.
        i.key(Key::Up);
        assert_eq!(shown(&i), "one|");
        i.key(Key::Down);
        assert_eq!(shown(&i), "two\nlines|");
        // After the last comes what you were typing.
        i.key(Key::Down);
        assert_eq!(shown(&i), "draft|");
        i.key(Key::Down);
        assert_eq!(shown(&i), "draft|");
    }

    #[test]
    fn a_message_brought_back_can_be_changed_and_sent() {
        let mut i = Input::default();
        sent(&mut i, "one");
        sent(&mut i, "two");
        typed(&mut i, "draft");
        i.key(Key::Up);
        i.key(Key::Up);
        typed(&mut i, "!");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("one!".into())));
        // Sending starts over: Down has nothing to go forward to, and Up
        // starts from the last again.
        i.key(Key::Down);
        assert_eq!(shown(&i), "|");
        i.key(Key::Up);
        assert_eq!(shown(&i), "one!|");
        // So does text put in the box, and text taken out of it.
        i.set("put");
        i.key(Key::Down);
        assert_eq!(shown(&i), "put|");
        i.key(Key::Up);
        assert_eq!(i.take(), "one!");
        i.key(Key::Down);
        assert_eq!(shown(&i), "|");
    }

    #[test]
    fn where_only_typed_text_goes_a_paste_and_up_bring_nothing() {
        let mut i = Input::default();
        sent(&mut i, "allow");
        i.only_typed(true);
        typed(&mut i, "al");
        assert_eq!(i.key(Key::Paste("low".into())), Some(Done::PasteDropped));
        assert_eq!(shown(&i), "al|");
        i.key(Key::Up);
        i.key(Key::Down);
        assert_eq!(shown(&i), "al|");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("al".into())));
        i.key(Key::Up);
        assert_eq!(shown(&i), "|");
        // What is typed goes in, a new line too.
        typed(&mut i, "allow");
        i.key(Key::Newline);
        assert_eq!(i.key(Key::Enter), Some(Done::Line("allow\n".into())));
        i.only_typed(false);
        assert_eq!(i.key(Key::Paste("low".into())), None);
        i.key(Key::Up);
        assert_eq!(shown(&i), "allow|");
    }

    #[test]
    fn ctrl_d_leaves_only_from_an_empty_box() {
        let mut i = Input::default();
        typed(&mut i, "x");
        assert_eq!(i.key(Key::CtrlD), None);
        assert_eq!(shown(&i), "x|");
        i.key(Key::Backspace);
        assert_eq!(i.key(Key::CtrlD), Some(Done::Leave));
    }

    #[test]
    fn the_cursor_steps_over_marks_and_wide_characters_whole() {
        let mut i = Input::default();
        // e and a combining acute, a CJK character, a family emoji.
        typed(&mut i, "e\u{301}中👨\u{200d}👩x");
        i.key(Key::Left);
        assert_eq!(shown(&i), "e\u{301}中👨\u{200d}👩|x");
        i.key(Key::Left);
        assert_eq!(shown(&i), "e\u{301}中|👨\u{200d}👩x");
        i.key(Key::Left);
        i.key(Key::Left);
        assert_eq!(shown(&i), "|e\u{301}中👨\u{200d}👩x");
        i.key(Key::Right);
        assert_eq!(shown(&i), "e\u{301}|中👨\u{200d}👩x");
        i.key(Key::Delete);
        i.key(Key::Delete);
        assert_eq!(shown(&i), "e\u{301}|x");
        i.key(Key::Backspace);
        assert_eq!(shown(&i), "|x");
    }

    #[test]
    fn control_characters_are_not_typed() {
        let mut i = Input::default();
        i.key(Key::Char('\x1b'));
        i.key(Key::Paste("a\x1b[2J\tb\u{9b}".into()));
        i.set(&format!("{}\x07!", i.text()));
        assert_eq!(shown(&i), "a[2J\tb!|");
    }

    #[test]
    fn up_right_after_enter_brings_back_what_enter_sent() {
        let mut i = Input::default();
        sent(&mut i, "first");
        typed(&mut i, "second");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("second".into())));
        i.key(Key::Up);
        assert_eq!(shown(&i), "second|");
        i.key(Key::Down);
        // A command is not a message, nor is an empty line.
        for line in ["/help", "  /quit", " \n"] {
            sent(&mut i, line);
            i.key(Key::Up);
            assert_eq!(shown(&i), "second|", "after {line:?}");
            i.key(Key::Down);
        }
        // Nor is an answer, which only typed text makes.
        i.only_typed(true);
        typed(&mut i, "allow");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("allow".into())));
        i.only_typed(false);
        i.key(Key::Up);
        assert_eq!(shown(&i), "second|");
        i.key(Key::Up);
        assert_eq!(shown(&i), "first|");
    }

    #[test]
    fn what_the_box_holds_waits_where_only_typed_text_goes_and_comes_back() {
        let mut i = Input::default();
        sent(&mut i, "one");
        typed(&mut i, "my long draft");
        i.key(Key::Up);
        i.key(Key::Left);
        assert_eq!(shown(&i), "on|e");
        i.only_typed(true);
        assert_eq!(shown(&i), "|");
        typed(&mut i, "de");
        // Asked again before an answer: what was typed for one is dropped,
        // and what waits still does.
        i.only_typed(true);
        assert_eq!(shown(&i), "|");
        typed(&mut i, "deny");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("deny".into())));
        i.only_typed(false);
        // As it was: the message Up brought back, the cursor, and what you
        // were typing, which Down gives back.
        assert_eq!(shown(&i), "on|e");
        i.key(Key::Down);
        assert_eq!(shown(&i), "my long draft|");
        // With nothing waiting, what is in the box stays.
        i.only_typed(false);
        assert_eq!(shown(&i), "my long draft|");
    }

    #[test]
    fn an_end_mark_with_no_paste_open_empties_the_box_where_only_typed_text_goes() {
        let mut i = Input::default();
        let rest = [
            Key::Char('a'),
            Key::Enter,
            Key::PasteEnd,
            Key::Char('b'),
            Key::PasteEnd,
            Key::Char('c'),
        ];
        // Elsewhere the mark does nothing, and what came before it stays.
        assert_eq!(i.pasted(&rest), 0);
        typed(&mut i, "draft");
        assert_eq!(i.key(Key::PasteEnd), None);
        assert_eq!(shown(&i), "draft|");
        i.only_typed(true);
        // What one read holds before the last mark was pasted.
        assert_eq!(i.pasted(&rest), 4);
        assert_eq!(i.pasted(&rest[..2]), 0);
        // So was what the box holds when the mark comes.
        typed(&mut i, "allow");
        assert_eq!(i.key(Key::PasteEnd), Some(Done::PasteDropped));
        assert_eq!(shown(&i), "|");
        assert_eq!(i.key(Key::Enter), Some(Done::Line(String::new())));
        i.only_typed(false);
        assert_eq!(shown(&i), "draft|");
    }
}
