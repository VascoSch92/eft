//! The model's text as the box shows it: a little Markdown, read as it
//! comes.
//!
//! What is read: headings, list items, code blocks between fences of
//! backticks, and in a line `**bold**`, `*italic*` and `` `code` ``. The
//! rest is shown as it is written.
//!
//! Nothing is shown before it is known what it is. So a mark that could
//! open bold, italic or code is held back with what follows it until its
//! other end comes, or until the line ends without one: then it was no
//! mark, and it is shown as written. What comes before it is not held.

use tui::Style;

/// A piece of text to show.
#[derive(Debug, PartialEq, Eq)]
pub struct Piece {
    pub style: Style,
    pub text: String,
    /// It is the start of a line: the other rows of the line start under
    /// what comes after it.
    pub lead: bool,
}

/// What a line is.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Line {
    /// Not known yet: nothing of it is shown.
    #[default]
    Unknown,
    Text,
    Heading,
    /// In a code block.
    Code,
    /// A fence of a code block: not shown, nor is its end.
    Fence,
}

/// Whether a mark that opens has its other end.
enum Close {
    /// That far on.
    At(usize),
    Never,
    /// More of the line has to come to tell.
    Wait,
}

/// Reads Markdown in pieces, cut anywhere.
#[derive(Default)]
pub struct Markdown {
    /// What of the line being read is not shown yet.
    line: String,
    kind: Line,
    /// The backticks of the fence that opened the code block being read.
    fence: Option<usize>,
    /// The character shown last on the line.
    prev: Option<char>,
}

impl Markdown {
    /// Reads `text`, and returns what can be shown now.
    pub fn push(&mut self, text: &str) -> Vec<Piece> {
        let mut out = Vec::new();
        for part in text.split_inclusive('\n') {
            let (part, ended) = match part.strip_suffix('\n') {
                Some(part) => (part, true),
                None => (part, false),
            };
            self.line.push_str(part);
            self.read(ended, &mut out);
            if ended {
                if self.kind != Line::Fence {
                    out.push(piece(Style::Plain, "\n", false));
                }
                (self.kind, self.prev) = (Line::Unknown, None);
            }
        }
        out
    }

    /// The text has ended: what was held back, as it is written.
    pub fn end(&mut self) -> Vec<Piece> {
        let mut out = Vec::new();
        self.read(true, &mut out);
        *self = Markdown::default();
        out
    }

    /// Shows what it can of the line. `ended`: no more of it comes.
    fn read(&mut self, ended: bool, out: &mut Vec<Piece>) {
        if self.kind == Line::Unknown && !self.begin(ended, out) {
            return;
        }
        match self.kind {
            Line::Fence => self.line.clear(),
            Line::Code => {
                let text = std::mem::take(&mut self.line);
                self.show(Style::Code, &text, out);
            }
            _ => self.inline(ended, out),
        }
    }

    /// Tells what the line is from its start, and shows the start of a
    /// list item or of a line of code. False when more has to come to
    /// tell.
    fn begin(&mut self, ended: bool, out: &mut Vec<Piece>) -> bool {
        let text = self.line.trim_start_matches(' ');
        let indent = " ".repeat(self.line.len() - text.len());
        let run = |of: fn(char) -> bool| text.len() - text.trim_start_matches(of).len();
        let ticks = run(|c| c == '`');
        if let Some(fence) = self.fence {
            // As many backticks as opened the block, and nothing after
            // them but spaces, close it.
            if ticks == text.trim_end_matches(' ').len() {
                if !ended {
                    return false;
                }
                if ticks >= fence {
                    (self.fence, self.kind) = (None, Line::Fence);
                    return true;
                }
            }
            if !text.is_empty() {
                out.push(piece(Style::Code, &format!("  {indent}"), true));
                self.line = text.to_string();
            }
            self.kind = Line::Code;
            return true;
        }
        // The mark the line may start with, and what follows it.
        let hashes = run(|c| c == '#');
        let digits = run(|c| c.is_ascii_digit());
        let mark = if ticks > 0 {
            ticks
        } else if hashes > 0 {
            hashes
        } else if digits > 0 {
            digits + usize::from(text[digits..].starts_with(['.', ')']))
        } else {
            usize::from(text.starts_with(['-', '*', '+']))
        };
        let (mark, after) = text.split_at(mark);
        // Nothing yet, or a mark with nothing after it yet. And a fence
        // is told by its whole line.
        if !ended && (after.is_empty() || ticks >= 3) {
            return false;
        }
        self.kind = Line::Text;
        // A fence opens a code block, unless backticks come after it:
        // then it is code in a line.
        if ticks >= 3 && !after.contains('`') {
            (self.fence, self.kind) = (Some(ticks), Line::Fence);
            return true;
        }
        let Some(rest) = after.strip_prefix(' ') else {
            return true;
        };
        if hashes > 0 {
            if hashes <= 6 {
                self.kind = Line::Heading;
                self.line = rest.trim_start().to_string();
            }
            return true;
        }
        // A list item: a bullet for its mark, or its number.
        let mark = match mark {
            "-" | "*" | "+" => "•",
            number if digits > 0 && digits < 10 && number.len() > digits => number,
            _ => return true,
        };
        out.push(piece(Style::Plain, &format!("{indent}  {mark} "), true));
        self.line = rest.to_string();
        true
    }

    /// Shows the line's text up to a mark whose other end has not come.
    fn inline(&mut self, ended: bool, out: &mut Vec<Piece>) {
        let base = match self.kind {
            Line::Heading => Style::Bold,
            _ => Style::Plain,
        };
        let line = std::mem::take(&mut self.line);
        let mut rest = line.as_str();
        loop {
            let at = rest.find(['*', '`']).unwrap_or(rest.len());
            self.show(base, &rest[..at], out);
            rest = &rest[at..];
            let Some(mark) = rest.chars().next() else {
                return;
            };
            let run = rest.len() - rest.trim_start_matches(mark).len();
            let (marks, after) = rest.split_at(run);
            // The run may get longer, and what follows says what it is.
            if after.is_empty() && !ended {
                break;
            }
            let style = match (mark, run) {
                ('`', _) => Some(Style::Code),
                (_, 1) if self.opens(after) => Some(Style::Italic),
                (_, 2) if self.opens(after) => Some(Style::Bold),
                _ => None,
            };
            let close = match style {
                Some(_) => closes(after, mark, run, ended),
                None => Close::Never,
            };
            match (style, close) {
                (_, Close::Wait) => break,
                (Some(style), Close::At(n)) => {
                    match style {
                        Style::Code => self.show(style, &after[..n], out),
                        _ => self.within(style, &after[..n], out),
                    }
                    rest = &after[n + run..];
                }
                // It was no mark.
                _ => {
                    self.show(base, marks, out);
                    rest = after;
                }
            }
        }
        self.line = rest.to_string();
    }

    /// Whether asterisks before `after` can open bold or italic: they
    /// start a word. So `2*3`, `a * b` and `x**2` stay as written.
    fn opens(&self, after: &str) -> bool {
        !self.prev.is_some_and(char::is_alphanumeric)
            && after.starts_with(|c: char| !c.is_whitespace())
    }

    /// Shows `text`, which is bold or italic, and the code in it as code.
    fn within(&mut self, style: Style, text: &str, out: &mut Vec<Piece>) {
        let mut rest = text;
        while let Some(at) = rest.find('`') {
            let run = rest[at..].len() - rest[at..].trim_start_matches('`').len();
            let after = &rest[at + run..];
            match closes(after, '`', run, true) {
                Close::At(n) => {
                    self.show(style, &rest[..at], out);
                    self.show(Style::Code, &after[..n], out);
                    rest = &after[n + run..];
                }
                _ => {
                    self.show(style, &rest[..at + run], out);
                    rest = after;
                }
            }
        }
        self.show(style, rest, out);
    }

    fn show(&mut self, style: Style, text: &str, out: &mut Vec<Piece>) {
        if let Some(last) = text.chars().last() {
            self.prev = Some(last);
            out.push(piece(style, text, false));
        }
    }
}

fn piece(style: Style, text: &str, lead: bool) -> Piece {
    Piece {
        style,
        text: text.to_string(),
        lead,
    }
}

/// Where in `after` the other end is of a run of `run` marks: a run as
/// long. Asterisks close only at the end of a word.
fn closes(after: &str, mark: char, run: usize, ended: bool) -> Close {
    let mut from = 0;
    while let Some(at) = after[from..].find(mark).map(|k| k + from) {
        let end = at + after[at..].len() - after[at..].trim_start_matches(mark).len();
        // The run may get longer, and what follows says what it is.
        if end == after.len() && !ended {
            return Close::Wait;
        }
        let word_ends = after[..at].ends_with(|c: char| !c.is_whitespace())
            && !after[end..].starts_with(char::is_alphanumeric);
        if end - at == run && (mark == '`' || word_ends) {
            return Close::At(at);
        }
        from = end;
    }
    if ended { Close::Never } else { Close::Wait }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is shown of `pieces`, read one after the other. Plain text
    /// as it is, and the rest as `[b|bold]`, `[i|italic]`, `[c|code]`; a
    /// lead has a `^`, as in `[^|  • ]`.
    fn shown(pieces: &[&str]) -> String {
        let mut md = Markdown::default();
        let mut all: Vec<Piece> = pieces.iter().flat_map(|p| md.push(p)).collect();
        all.extend(md.end());
        // Pieces that look the same are one: where the text was cut must
        // not show.
        let mut joined: Vec<Piece> = Vec::new();
        for p in all {
            match joined.last_mut() {
                Some(last) if last.style == p.style && !last.lead && !p.lead => {
                    last.text.push_str(&p.text);
                }
                _ => joined.push(p),
            }
        }
        let look = |p: &Piece| match (p.style, p.lead) {
            (Style::Plain, false) => p.text.clone(),
            (Style::Plain, true) => format!("[^|{}]", p.text),
            (Style::Bold, false) => format!("[b|{}]", p.text),
            (Style::Italic, false) => format!("[i|{}]", p.text),
            (Style::Code, false) => format!("[c|{}]", p.text),
            (Style::Code, true) => format!("[c^|{}]", p.text),
            other => format!("[{other:?}]"),
        };
        joined.iter().map(look).collect()
    }

    #[test]
    fn headings_lists_and_code_blocks_are_shown_without_their_marks() {
        assert_eq!(shown(&["# Status\n"]), "[b|Status]\n");
        assert_eq!(shown(&["### Deep  one"]), "[b|Deep  one]");
        assert_eq!(
            shown(&["- one\n* two\n  + three\n"]),
            "[^|  • ]one\n[^|  • ]two\n[^|    • ]three\n"
        );
        assert_eq!(
            shown(&["1. one\n12) two\n"]),
            "[^|  1. ]one\n[^|  12) ]two\n"
        );
        assert_eq!(
            shown(&["so:\n```rust\nfn a() {\n    **b**\n}\n\n```\ndone"]),
            "so:\n[c^|  ][c|fn a() {]\n[c^|      ][c|**b**]\n[c^|  ][c|}]\n\ndone"
        );
        // Spaces may follow the fence that closes, and three backticks
        // with more after them are code in a line.
        assert_eq!(shown(&["```\na\n```  \nb"]), "[c^|  ][c|a]\nb");
        assert_eq!(
            shown(&["```npm install``` runs it\nnext"]),
            "[c|npm install] runs it\nnext"
        );
        // A longer fence holds a shorter one, and an open block runs on.
        assert_eq!(
            shown(&["````\n```\n````\n```\nx"]),
            "[c^|  ][c|```]\n[c^|  ][c|x]"
        );
    }

    #[test]
    fn bold_italic_and_code_are_shown_without_their_marks() {
        assert_eq!(
            shown(&["**Now:** all *is* `well`, **very `well`**."]),
            "[b|Now:] all [i|is] [c|well], [b|very ][c|well]."
        );
        assert_eq!(shown(&["- **a** b\n"]), "[^|  • ][b|a] b\n");
        assert_eq!(shown(&["# A `b` *c*\n"]), "[b|A ][c|b][b| ][i|c]\n");
        assert_eq!(shown(&["``a ` b`` c"]), "[c|a ` b] c");
    }

    #[test]
    fn what_only_looks_like_a_mark_is_shown_as_written() {
        for text in [
            "2 * 3 * 4",
            "x**2 + y**2",
            "a*b*c",
            "x*y* z",
            "a * b* c",
            "*a*b",
            "*.rs and *.toml",
            "**kwargs",
            "**/*.ts",
            "a ` b",
            "*** stars ***",
            "*not closed",
            "#hash",
            "####### seven",
            "-dash",
            "---",
            "3.14 is pi",
            "1.",
            "1234567890. ten digits",
            "`` two",
            "snake_case and __init__",
            "",
            "\n\n",
        ] {
            assert_eq!(shown(&[text]), text);
        }
        // After a mark that was none, the line is still read.
        assert_eq!(shown(&["*.rs is `code`"]), "*.rs is [c|code]");
        // A mark does not reach into the next line.
        assert_eq!(shown(&["**a\nb**\n"]), "**a\nb**\n");
    }

    #[test]
    fn text_is_shown_the_same_however_it_is_cut() {
        let text = "# A `b`\n\nSee **this *or* `that`**, 2 * 3, *.rs.\n*a*b, *c** and `d``e` f\n\n- one\n  1. two `x`\n\n```sh\nls *\n  ``\n``` \n```x``` y\n*end*";
        let whole = shown(&[text]);
        for a in 0..=text.len() {
            for b in a..=text.len() {
                let pieces = [&text[..a], &text[a..b], &text[b..]];
                assert_eq!(shown(&pieces), whole, "{pieces:?}");
            }
        }
        let each: Vec<&str> = text.split_inclusive(|_| true).collect();
        assert_eq!(shown(&each), whole);
    }

    #[test]
    fn text_is_shown_as_it_comes_up_to_a_mark_that_is_still_open() {
        let mut md = Markdown::default();
        let texts = |pieces: Vec<Piece>| pieces.into_iter().map(|p| p.text).collect::<String>();
        assert_eq!(texts(md.push("So it ")), "So it ");
        assert_eq!(texts(md.push("is **do")), "is ");
        assert_eq!(texts(md.push("ne** and")), "done and");
        assert_eq!(texts(md.push(" *.rs goes")), " ");
        assert_eq!(texts(md.push(" on\n")), "*.rs goes on\n");
        // The start of a line waits until it is known what the line is.
        assert_eq!(texts(md.push("-")), "");
        assert_eq!(texts(md.push(" a")), "  • a");
    }
}
