//! A question in place of the box: what it is about, and the choices, one
//! of which is your answer. Nothing here touches the terminal.

use std::time::{Duration, Instant};

use crate::draw::{Cell, Row, Spans, Style, cell, one_row, text_cells, wrap_cells};
use crate::keys::Key;

/// How long no key may come before one counts again, after you typed
/// something that was no answer: the rest of what you type is not one
/// either.
const QUIET: Duration = Duration::from_millis(700);

/// How many rows of what it is about are shown until you open all of it.
const CLOSED: usize = 10;

/// What is asked.
#[derive(Clone, Debug, Default)]
pub struct Question {
    /// In the top border, or under it when it is too long for that.
    pub title: String,
    /// What it is about, line by line.
    pub about: Vec<Spans>,
    /// In the bottom border, at the left.
    pub place: String,
    /// The answers there are, and the letter that gives each. Escape gives
    /// the last one, and the first is chosen when it opens.
    pub choices: Vec<(Option<char>, String)>,
}

/// What a key did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Did {
    /// This choice is the answer.
    Chose(usize),
    /// Left, which goes back: the question goes on waiting.
    Back,
    /// Nothing, or only what is shown changed.
    Nothing,
}

/// A question that waits for its answer.
pub struct Asking {
    question: Question,
    chosen: usize,
    /// All of what it is about is shown, as far as there is room, from
    /// this row on.
    open: Option<usize>,
    /// The last key that was part of something you were typing.
    typing: Option<Instant>,
    /// What the bottom border says at the right.
    note: String,
    /// As last drawn: how many rows it is about, and how many are shown.
    rows: (usize, usize),
}

impl Asking {
    /// `typing` is when the last key came of what you were typing when it
    /// was asked, if you were.
    pub fn new(question: Question, typing: Option<Instant>) -> Asking {
        Asking {
            question,
            chosen: 0,
            open: None,
            typing,
            note: String::new(),
            rows: (0, 0),
        }
    }

    /// Sets the note in the bottom border, and returns whether it is new.
    pub fn set_note(&mut self, note: &str) -> bool {
        let new = self.note != note;
        if new {
            self.note = note.into();
        }
        new
    }

    /// Takes the keys of one read, which came at `now`. A letter with
    /// others or with Enter, or one that is no answer, is text: neither it nor what
    /// follows without a pause is an answer.
    pub fn keys(&mut self, keys: &[Key], now: Instant) -> Did {
        let text = |key: &Key| matches!(key, Key::Char(_) | Key::Newline | Key::Tab);
        let several = keys.iter().filter(|k| text(k) || **k == Key::Enter).count() > 1;
        for key in keys {
            let letter = match key {
                Key::Char(c) => self.letter(*c),
                _ => None,
            };
            let part = text(key) && (letter.is_none() || several);
            let goes_on = self
                .typing
                .is_some_and(|last| now.saturating_duration_since(last) < QUIET);
            if part || goes_on {
                self.typing = Some(now);
                continue;
            }
            self.typing = None;
            let last = self.question.choices.len().saturating_sub(1);
            match key {
                Key::Up => self.chosen = self.chosen.checked_sub(1).unwrap_or(last),
                Key::Down if self.chosen == last => self.chosen = 0,
                Key::Down => self.chosen += 1,
                Key::Enter => return Did::Chose(self.chosen),
                Key::Escape => return Did::Chose(last),
                Key::Left => return Did::Back,
                Key::Char(_) => {
                    if let Some(k) = letter {
                        return Did::Chose(k);
                    }
                }
                _ => {}
            }
        }
        Did::Nothing
    }

    /// The choice that `c` gives.
    fn letter(&self, c: char) -> Option<usize> {
        let c = c.to_ascii_lowercase();
        self.question.choices.iter().position(|o| o.0 == Some(c))
    }

    /// Opens or closes what it is about. Returns whether there was more of
    /// it than is shown.
    pub fn toggle(&mut self) -> bool {
        let more = self.open.is_some() || self.rows.1 < self.rows.0;
        if more {
            self.open = self.open.is_none().then_some(0);
        }
        more
    }

    /// Scrolls what it is about by `by` rows, or by pages of what is shown.
    /// Returns false when it is not open, so there is nothing to scroll.
    pub fn scroll(&mut self, by: isize, pages: bool) -> bool {
        let Some(from) = &mut self.open else {
            return false;
        };
        let (all, shown) = self.rows;
        let by = by * if pages { shown.max(1) as isize } else { 1 };
        *from = from
            .saturating_add_signed(by)
            .min(all.saturating_sub(shown));
        true
    }

    /// The rows it takes on a screen `width` wide and `height` high, and
    /// which of them is the first choice's. The choices are always there.
    pub fn draw(&mut self, width: usize, height: usize) -> (Vec<Row>, usize) {
        let width = width.max(1);
        let boxed = width >= 5;
        let inner = if boxed { width - 4 } else { width };
        // A title or a place longer than its border is a row of its own.
        let fits = |text: &str| boxed && wide(&text_cells(text, Style::Plain)) + 6 <= width;
        let mut about = Vec::new();
        let titled = fits(&self.question.title);
        if !titled {
            let title = text_cells(&self.question.title, Style::Ask);
            about.extend(wrap_cells(title, inner, 0));
        }
        for line in &self.question.about {
            let cells = line
                .iter()
                .flat_map(|(style, text)| text_cells(text, *style));
            about.extend(wrap_cells(cells.collect(), inner, 2));
        }
        let placed = fits(&self.question.place);
        if !placed && !self.question.place.is_empty() {
            let place = text_cells(&format!("in {}", self.question.place), Style::Dim);
            about.extend(wrap_cells(place, inner, 2));
        }

        // On a low screen the empty rows go first, then the keys: what it is
        // about always has a row, which at least says how much is not shown.
        let choices = self.question.choices.len();
        let spare = height.saturating_sub(choices + if boxed { 2 } else { 0 });
        let extra = spare.saturating_sub(about.len().min(2));
        let (keys, gap, apart) = (extra > 0, extra > 1 && !about.is_empty(), extra > 2);
        let extra = [keys, gap, apart].iter().filter(|there| **there).count();
        let room = (spare - extra).max(1);
        let most = match self.open {
            Some(_) => room,
            None => room.min(CLOSED),
        };
        let all = about.len();
        // With more than there is room for, a row says so.
        let shown = if all <= most {
            all
        } else {
            most.saturating_sub(1)
        };
        self.rows = (all, shown);
        let from = self.open.map_or(0, |from| from.min(all - shown));
        if let Some(open) = &mut self.open {
            *open = from;
        }
        let mut content: Vec<Row> = about.into_iter().skip(from).take(shown).collect();
        if shown < all {
            let text = match self.open {
                None if all - shown == 1 => "… 1 more line, ctrl-o shows all".into(),
                None => format!("… {} more lines, ctrl-o shows all", all - shown),
                Some(_) => format!(
                    "{}–{} of {all} lines, wheel scrolls",
                    from + 1,
                    from + shown
                ),
            };
            content.push(one_row(&vec![(Style::Ask, text)], inner));
        }
        if gap {
            content.push(Row::new());
        }
        let first = content.len();
        for (k, (_, text)) in self.question.choices.iter().enumerate() {
            let (mark, style) = match k == self.chosen {
                true => ("❯ ", Style::Bold),
                false => ("  ", Style::Plain),
            };
            content.push(one_row(&vec![(style, format!("{mark}{text}"))], inner));
        }

        let mut rows = Vec::new();
        if apart {
            rows.push(Row::new());
        }
        if boxed {
            let title = if titled { &*self.question.title } else { "" };
            rows.push(border("╭", "╮", (title, Style::Ask), "", width));
        }
        let first = rows.len() + first;
        for mut row in content {
            if boxed {
                let pad = inner.saturating_sub(wide(&row));
                row.insert(0, cell("│ ", Style::Border));
                row.push(cell(&" ".repeat(pad), Style::Plain));
                row.push(cell(" │", Style::Border));
            }
            rows.push(row);
        }
        if boxed {
            let place = if placed { &*self.question.place } else { "" };
            rows.push(border("╰", "╯", (place, Style::Dim), &self.note, width));
        }
        if keys {
            let keys = " ↑↓ choose  ·  enter confirm  ·  esc no";
            rows.push(one_row(&vec![(Style::Dim, keys.into())], width));
        }
        rows.truncate(height.max(1));
        (rows, first)
    }

    /// The choice on row `k` of the choices, if there is one.
    pub fn choice(&self, k: usize) -> Option<usize> {
        (k < self.question.choices.len()).then_some(k)
    }
}

fn wide(cells: &[Cell]) -> usize {
    cells.iter().map(|c| c.width).sum()
}

/// A border `width` wide with `text` in it, and `note` at its right if
/// there is room for both.
fn border(left: &str, right: &str, (text, style): (&str, Style), note: &str, width: usize) -> Row {
    let line = |n: usize| cell(&"─".repeat(n), Style::Border);
    let named = |text: &str, style| match text {
        "" => Row::new(),
        text => text_cells(&format!(" {text} "), style),
    };
    let text = named(text, style);
    let mut note = named(note, Style::Ask);
    let mut room = width.saturating_sub(2 + wide(&text));
    if wide(&note) + 1 > room {
        note.clear();
    }
    room -= wide(&note);
    let end = usize::from(!note.is_empty());
    let mut row = vec![cell(left, Style::Border)];
    row.extend(text);
    row.push(line(room - end));
    row.extend(note);
    row.push(line(end));
    row.push(cell(right, Style::Border));
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw::{plain, snapshot};

    fn question(lines: usize) -> Question {
        let line = |k: usize| vec![(Style::Plain, format!("line {k}"))];
        Question {
            title: "Run this command?".into(),
            about: (1..=lines).map(line).collect(),
            place: "~/app".into(),
            choices: vec![
                (Some('y'), "Yes".into()),
                (None, "Yes, and run everything without asking".into()),
                (Some('n'), "No".into()),
            ],
        }
    }

    fn drawn(asking: &mut Asking, width: usize, height: usize) -> String {
        snapshot(&asking.draw(width, height).0, width)
    }

    #[test]
    fn how_a_question_looks() {
        let mut all = Vec::new();
        let mut short = Asking::new(question(1), None);
        all.push(drawn(&mut short, 60, 24));
        // Another choice, and the last minute.
        short.keys(&[Key::Down], Instant::now());
        short.set_note("45 s left");
        all.push(drawn(&mut short, 60, 24));
        // Longer than is shown, then open, then scrolled to its end.
        let mut long = Asking::new(question(30), None);
        all.push(drawn(&mut long, 60, 20));
        assert!(!long.scroll(3, false) && long.toggle());
        all.push(drawn(&mut long, 60, 20));
        assert!(long.scroll(9, true));
        all.push(drawn(&mut long, 60, 20));
        assert!(long.toggle());
        // Names too long for the borders are rows of their own, and a line
        // too long goes on under itself.
        let mut q = question(0);
        q.title = "Edit src/a/long/way/down/main.rs?".into();
        q.place = "~/code/a/long/way/down/to/app".into();
        q.about = vec![vec![(
            Style::Error,
            "- let text = \"longer than a row\";".into(),
        )]];
        all.push(drawn(&mut Asking::new(q, None), 30, 24));
        // On a low screen the choices stay.
        all.push(drawn(&mut Asking::new(question(9), None), 40, 7));
        insta::assert_snapshot!(all.join("\n"));
    }

    #[test]
    fn no_screen_is_too_small_and_the_choices_are_where_it_says() {
        for lines in [0, 1, 40] {
            for width in 0..50 {
                for height in 0..30 {
                    let mut asking = Asking::new(question(lines), None);
                    let (rows, first) = asking.draw(width, height);
                    assert!(rows.len() <= height.max(1), "{width}x{height}");
                    for row in &rows {
                        assert!(wide(row) <= width.max(1), "{width}x{height}: {row:?}");
                    }
                    if height >= 6 && width >= 9 {
                        let text = plain(&rows[first]);
                        assert!(text.contains("❯ Yes"), "{width}x{height}: {text}");
                    }
                    // What is not shown is said, however low the screen.
                    if height >= 6 && width >= 24 && lines == 40 {
                        let all = rows.iter().map(plain).collect::<String>();
                        assert!(all.contains("more lines"), "{width}x{height}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_key_answers() {
        let now = Instant::now();
        let after = |keys: &[Key]| {
            let mut asking = Asking::new(question(1), None);
            keys.iter()
                .map(|key| asking.keys(std::slice::from_ref(key), now))
                .last()
        };
        for (keys, chose) in [
            (&[Key::Enter][..], 0),
            (&[Key::Char('y')], 0),
            (&[Key::Char('N')], 2),
            (&[Key::Escape], 2),
            (&[Key::Down, Key::Enter], 1),
            (&[Key::Up, Key::Enter], 2),
            (&[Key::Down, Key::Down, Key::Down, Key::Enter], 0),
        ] {
            assert_eq!(after(keys), Some(Did::Chose(chose)), "{keys:?}");
        }
        assert_eq!(after(&[Key::Left]), Some(Did::Back));
        for key in [Key::Backspace, Key::Char('x'), Key::Tab] {
            assert_eq!(
                after(std::slice::from_ref(&key)),
                Some(Did::Nothing),
                "{key:?}"
            );
        }
    }

    #[test]
    fn what_you_were_typing_is_no_answer() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        // You typed on as it was asked: a letter or Enter is no answer until
        // you paused.
        let mut asking = Asking::new(question(1), Some(start));
        for (ms, key) in [(100, Key::Char('y')), (600, Key::Enter), (1200, Key::Enter)] {
            assert_eq!(asking.keys(&[key], at(ms)), Did::Nothing, "{ms}");
        }
        assert_eq!(asking.keys(&[Key::Enter], at(2000)), Did::Chose(0));
        // So is a word: the letter in it, and the Enter after it.
        let mut asking = Asking::new(question(1), None);
        for (ms, key) in [
            (0, Key::Char('t')),
            (90, Key::Char('r')),
            (180, Key::Char('y')),
            (270, Key::Enter),
        ] {
            assert_eq!(asking.keys(&[key], at(ms)), Did::Nothing, "{ms}");
        }
        // And letters that came at once, as a paste without marks does.
        let mut asking = Asking::new(question(1), None);
        let burst = [Key::Char('y'), Key::Enter];
        assert_eq!(asking.keys(&burst, start), Did::Nothing);
        // An arrow is no text, so a letter after it counts.
        let moved = [Key::Right, Key::Char('y')];
        assert_eq!(asking.keys(&moved, at(800)), Did::Chose(0));
    }
}
