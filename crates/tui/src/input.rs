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
}

/// The text in the box and the cursor, a byte index into it. The cursor is
/// always between two clusters: a character and the marks that join it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Input {
    text: String,
    cursor: usize,
    /// The messages Up brings back, the oldest first.
    sent: Vec<String>,
    /// Which of them is in the box, and what was in it before.
    back: Option<(usize, String)>,
    /// Only what is typed goes in the box.
    typed_only: bool,
}

impl Input {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Takes the text out, and leaves the box empty.
    pub fn take(&mut self) -> String {
        self.cursor = 0;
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
        self.back = None;
    }

    /// Adds `text` to the messages Up brings back.
    pub fn remember(&mut self, text: &str) {
        self.sent.push(text.into());
    }

    /// Whether only what is typed goes in the box: a paste is dropped, and
    /// Up and Down bring nothing back. For an answer that must be typed.
    pub fn only_typed(&mut self, on: bool) {
        self.typed_only = on;
    }

    pub fn key(&mut self, key: Key) -> Option<Done> {
        match key {
            Key::Char(c) if !c.is_control() => self.insert(&c.to_string()),
            Key::Char(_) => {}
            Key::Paste(_) if self.typed_only => return Some(Done::PasteDropped),
            Key::Paste(text) => self.insert(&text),
            Key::Enter => return Some(Done::Line(self.take())),
            Key::Newline => self.insert("\n"),
            Key::Backspace => self.delete(self.before(self.cursor), self.cursor),
            Key::Delete => self.delete(self.cursor, self.after(self.cursor)),
            Key::Left => self.cursor = self.before(self.cursor),
            Key::Right => self.cursor = self.after(self.cursor),
            Key::Up | Key::Down if self.typed_only => {}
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
    }

    fn delete(&mut self, from: usize, to: usize) {
        self.text.replace_range(from..to, "");
        self.cursor = from;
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

    /// The text with `|` at the cursor.
    fn shown(input: &Input) -> String {
        let mut s = input.text().to_string();
        s.insert(input.cursor(), '|');
        s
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
        i.remember("one");
        i.remember("two\nlines");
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
        i.remember("one");
        i.remember("two");
        typed(&mut i, "draft");
        i.key(Key::Up);
        i.key(Key::Up);
        typed(&mut i, "!");
        assert_eq!(i.key(Key::Enter), Some(Done::Line("one!".into())));
        // Sending starts over: Down has nothing to go forward to, and Up
        // starts from the last again.
        i.key(Key::Down);
        assert_eq!(shown(&i), "|");
        i.remember("one!");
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
        i.remember("allow");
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
}
