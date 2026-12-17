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
}

/// The text in the box and the cursor, a byte index into it. The cursor is
/// always between two clusters: a character and the marks that join it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Input {
    text: String,
    cursor: usize,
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
    }

    pub fn key(&mut self, key: Key) -> Option<Done> {
        match key {
            Key::Char(c) if !c.is_control() => self.insert(&c.to_string()),
            Key::Char(_) => {}
            Key::Paste(text) => self.insert(&text),
            Key::Enter => return Some(Done::Line(self.take())),
            Key::Backspace => self.delete(self.before(self.cursor), self.cursor),
            Key::Delete => self.delete(self.cursor, self.after(self.cursor)),
            Key::Left => self.cursor = self.before(self.cursor),
            Key::Right => self.cursor = self.after(self.cursor),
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
