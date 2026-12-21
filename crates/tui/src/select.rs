//! What the mouse selected of the conversation: shown reversed, and its
//! text, which the terminal is told to put on the clipboard.

use crate::draw::Row;

/// Where the mouse went down, and where it is now: a row of the
/// conversation and a column, from 0. Both cells are in it, but not the
/// `margin` columns every row starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub from: (usize, usize),
    pub to: (usize, usize),
    pub margin: usize,
}

impl Selection {
    /// Whether the mouse moved since it went down.
    pub fn moved(&self) -> bool {
        self.from != self.to
    }

    /// The columns of row `y` it holds, from the first to the one after
    /// the last; none if it does not reach the row.
    fn cols(&self, y: usize) -> Option<(usize, usize)> {
        let (start, end) = if self.from <= self.to {
            (self.from, self.to)
        } else {
            (self.to, self.from)
        };
        if y < start.0 || y > end.0 {
            return None;
        }
        let from = if y == start.0 { start.1 } else { 0 }.max(self.margin);
        let to = if y == end.0 { end.1 + 1 } else { usize::MAX };
        Some((from, to))
    }

    /// The cells of `row`, row `y` of the conversation, that it holds: a
    /// wide one if it holds any of its columns.
    fn held<'a>(
        &self,
        y: usize,
        row: &'a mut Row,
    ) -> impl Iterator<Item = &'a mut crate::draw::Cell> {
        let (from, to) = self.cols(y).unwrap_or((0, 0));
        let mut x = 0;
        row.iter_mut().filter(move |c| {
            let held = x + c.width > from && x < to;
            x += c.width;
            held
        })
    }

    /// Marks the cells of `row`, row `y` of the conversation, it holds.
    pub fn mark(&self, y: usize, row: &mut Row) {
        for c in self.held(y, row) {
            c.selected = true;
        }
    }

    /// The text it holds of `rows`, the conversation's: a line for each
    /// row, without the spaces at its end. What is escaped on the screen
    /// is escaped in it too.
    pub fn text<'a>(&self, rows: impl IntoIterator<Item = &'a Row>) -> String {
        let (first, last) = (self.from.0.min(self.to.0), self.from.0.max(self.to.0));
        let mut lines = Vec::new();
        for (y, row) in rows.into_iter().enumerate().take(last + 1).skip(first) {
            let mut row = row.clone();
            let line: String = self.held(y, &mut row).map(|c| c.text.as_str()).collect();
            lines.push(line.trim_end().to_string());
        }
        lines.join("\n")
    }
}

/// What tells the terminal to put `text` on the clipboard: OSC 52, which
/// most terminals take, some only once allowed to.
pub(crate) fn clipboard(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes()))
}

/// `bytes` in base64, with padding.
fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (k, &b)| n | (u32::from(b) << (16 - 8 * k)));
        for k in 0..4 {
            match k <= chunk.len() {
                true => out.push(char::from(DIGITS[(n >> (18 - 6 * k) & 63) as usize])),
                false => out.push('='),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw::{Style, cell, plain};

    fn row(text: &str) -> Row {
        text.chars()
            .map(|c| cell(&c.to_string(), Style::Plain))
            .collect()
    }

    #[test]
    fn it_holds_from_where_the_mouse_went_down_to_where_it_is() {
        let rows = [row(" one two"), row("   • three"), row(" four five")];
        let s = |from, to| Selection {
            from,
            to,
            margin: 1,
        };
        assert_eq!(s((0, 5), (0, 7)).text(&rows), "two");
        // Over rows, whichever way it went, without the margin and the
        // spaces at their ends.
        assert_eq!(s((2, 5), (0, 5)).text(&rows), "two\n  • three\nfour");
        assert_eq!(s((1, 0), (1, 40)).text(&rows), "  • three");
        let mut marked = rows[0].clone();
        s((0, 5), (0, 7)).mark(0, &mut marked);
        let shown: String = marked
            .iter()
            .map(|c| if c.selected { '#' } else { '.' })
            .collect();
        assert_eq!(shown, ".....###");
        assert_eq!(plain(&marked), " one two");
    }

    #[test]
    fn a_wide_cell_is_held_whole() {
        let rows = [vec![
            cell("a", Style::Plain),
            cell("世", Style::Plain),
            cell("b", Style::Plain),
        ]];
        let s = Selection {
            from: (0, 2),
            to: (0, 3),
            margin: 0,
        };
        assert_eq!(s.text(&rows), "世b");
    }

    #[test]
    fn the_clipboard_gets_the_text_in_base64() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("héllo\n".as_bytes()), "aMOpbGxvCg==");
        assert_eq!(clipboard("hi"), "\x1b]52;c;aGk=\x07");
    }
}
