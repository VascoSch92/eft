//! The model's text as the box shows it: a little Markdown, read as it
//! comes.
//!
//! What is read: headings, list items and their boxes, quotes, rules, code
//! blocks between fences of backticks, tables, math between `$$` or `\[`
//! and `\]` on lines of their own, and in a line `**bold**`, `*italic*`,
//! the same with `_`, `~~struck~~`, `` `code` ``, `[links](url)` and math
//! between `$`, `$$`, or `\(` and `\)`. Math is shown as Unicode
//! ([`latex`]). The rest is shown as it is written.
//!
//! Nothing is shown before it is known what it is. So a mark that could
//! open bold, italic, code, a link or math is held back with what follows
//! it until its other end comes, or until the line ends without one: then
//! it was no mark, and it is shown as written. What comes before it is not
//! held. A table is held whole, since how wide its columns are is not
//! known before its last row, and so is math on lines of its own, as its
//! rows are lined up.

use crate::latex;
use tui::{Align, Grid, Spans, Style};

/// A piece of what to show.
#[derive(Debug, PartialEq, Eq)]
pub enum Piece {
    Text(Style, String),
    /// Text that starts a line: the other rows of the line start under
    /// what comes after it.
    Lead(Style, String),
    /// A rule across the screen.
    Rule(Style),
    /// A table, on lines of its own.
    Table(Grid),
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
    /// The lines of what may be a table, held until a line comes that is
    /// not one, or of math, held until its end.
    held: Vec<String>,
    /// The marks that start and end the math held.
    display: Option<(&'static str, &'static str)>,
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
            if self.hold(ended, &mut out) {
                continue;
            }
            self.read(ended, &mut out);
            if ended {
                self.next_line(&mut out);
            }
        }
        out
    }

    /// The text has ended: what was held back, as it is written, or the
    /// table it was.
    pub fn end(&mut self) -> Vec<Piece> {
        let mut out = Vec::new();
        // A line that is held now is the last, and has no end of its own.
        let held = self.hold(true, &mut out);
        if !held {
            self.read(true, &mut out);
        }
        self.unhold(!held, &mut out);
        *self = Markdown::default();
        out
    }

    /// The line has ended: the next starts.
    fn next_line(&mut self, out: &mut Vec<Piece>) {
        if self.kind != Line::Fence {
            out.push(piece(Style::Plain, "\n", false));
        }
        (self.kind, self.prev) = (Line::Unknown, None);
    }

    /// Holds the line if it starts with a `|`, as a table's lines do, out
    /// of a code block. Once a line comes that does not, shows what was
    /// held. True when the line is held, or it can't be told yet.
    ///
    /// Holds too math from a line that starts with `$$` or `\[`, until the
    /// line with its end, and shows it then: on a line of its own, and what
    /// came after its end on the next.
    fn hold(&mut self, ended: bool, out: &mut Vec<Piece>) -> bool {
        if self.fence.is_some() || self.kind != Line::Unknown {
            return false;
        }
        if let Some((open, close)) = self.display {
            if !ended {
                return true;
            }
            let line = std::mem::take(&mut self.line);
            let Some(at) = line.find(close) else {
                self.held.push(line);
                return true;
            };
            self.display = None;
            let mut src = std::mem::take(&mut self.held);
            src.push(line[..at].to_string());
            let first = src[0].trim_start_matches(' ');
            src[0] = first[open.len()..].to_string();
            return self.show_display(&src.join("\n"), &line[at + close.len()..], out);
        }
        let text = self.line.trim_start_matches(' ');
        if text.starts_with('|') {
            if ended {
                self.held.push(std::mem::take(&mut self.line));
            }
            return true;
        }
        if !self.held.is_empty() {
            if text.is_empty() && !ended {
                return true;
            }
            self.unhold(true, out);
        }
        let text = self.line.trim_start_matches(' ');
        let Some((open, close)) = DISPLAY.into_iter().find(|(open, _)| text.starts_with(open))
        else {
            // A `$` or a `\` may still become one.
            return !ended
                && !text.is_empty()
                && DISPLAY.iter().any(|(open, _)| open.starts_with(text));
        };
        if !ended {
            return true;
        }
        let start = self.line.len() - text.len() + open.len();
        let after = &self.line[start..];
        match after.find(close) {
            // Math that ends on its line is on a line of its own only if
            // nothing comes after it.
            Some(at) if after[at + close.len()..].trim().is_empty() => {
                let src = after[..at].to_string();
                self.show_display(&src, "", out)
            }
            Some(_) => false,
            None => {
                self.held.push(std::mem::take(&mut self.line));
                self.display = Some((open, close));
                true
            }
        }
    }

    /// Shows math on lines of its own, as Unicode or as it is written,
    /// and then what came `after` its end on a line of its own. False: the
    /// line is to be read on.
    fn show_display(&mut self, src: &str, after: &str, out: &mut Vec<Piece>) -> bool {
        let written = || {
            src.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        };
        let lines: Vec<String> = latex::display(src).unwrap_or_else(written);
        for (k, line) in lines.iter().enumerate() {
            if k > 0 {
                out.push(piece(Style::Plain, "\n", false));
            }
            out.push(piece(Style::Plain, "    ", true));
            out.push(piece(Style::Math, line, false));
        }
        let after = after.trim_start();
        if after.is_empty() {
            // The line has ended: its end is shown as any line's.
            (self.kind, self.line) = (Line::Text, String::new());
        } else {
            out.push(piece(Style::Plain, "\n", false));
            self.line = after.to_string();
        }
        false
    }

    /// Shows the lines held: as the table they are, or else as text, the
    /// last with its end if `ended`. Math held has not ended: it is text.
    fn unhold(&mut self, ended: bool, out: &mut Vec<Piece>) {
        let held = std::mem::take(&mut self.held);
        if self.display.take().is_none()
            && let Some(grid) = grid(&held)
        {
            return out.push(Piece::Table(grid));
        }
        let line = std::mem::take(&mut self.line);
        let last = held.len();
        for (k, text) in held.into_iter().enumerate() {
            self.line = text;
            self.read(true, out);
            if ended || k + 1 < last {
                self.next_line(out);
            }
        }
        self.line = line;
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
        // A quote: a bar, and the rest is read as a line of its own. A `>`
        // with a word right after it, as in `>5 ms`, is no quote.
        if let Some(rest) = text.strip_prefix('>') {
            // What comes after it tells what the rest of the line is.
            if !ended && rest.trim_start_matches([' ', '>']).is_empty() {
                return false;
            }
            if rest.is_empty() || rest.starts_with([' ', '>']) {
                let rest = rest.strip_prefix(' ').unwrap_or(rest).to_string();
                out.push(piece(Style::Dim, &format!("{indent}│ "), true));
                self.line = rest;
                return self.begin(ended, out);
            }
        }
        // A rule: three or more of one of `-`, `*` and `_`, and nothing
        // else on the line.
        let bare = text.trim_end_matches(' ');
        if let Some(c) = bare.chars().next().filter(|c| matches!(c, '-' | '*' | '_'))
            && bare.chars().all(|x| x == c)
        {
            if !ended {
                return false;
            }
            if bare.len() >= 3 {
                self.kind = Line::Text;
                self.line.clear();
                out.push(Piece::Rule(Style::Dim));
                return true;
            }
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
        // A bullet, and what may still become its box.
        let bullet = matches!(mark, "-" | "*" | "+");
        if !ended
            && bullet
            && let Some(rest) = after.strip_prefix(' ')
            && BOXES
                .iter()
                .any(|(b, _)| b.len() > rest.len() && b.starts_with(rest))
        {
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
        // A list item: a bullet for its mark, or its box, or its number.
        let task = BOXES.iter().find(|(b, _)| rest.starts_with(b));
        let (mark, rest) = match (mark, task) {
            (_, Some((b, shown))) if bullet => (*shown, &rest[b.len()..]),
            _ if bullet => ("•", rest),
            (number, _) if digits > 0 && digits < 10 && number.len() > digits => (number, rest),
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
            let at = rest.find(MARKS).unwrap_or(rest.len());
            self.show(base, &rest[..at], out);
            rest = &rest[at..];
            let Some(mark) = rest.chars().next() else {
                return;
            };
            if matches!(mark, '$' | '\\') {
                match math(rest, self.prev, ended) {
                    Math::Wait => break,
                    Math::At(src, len) => {
                        self.show_math(src, out);
                        rest = &rest[len..];
                    }
                    Math::Not(text, len) => {
                        self.show(base, text, out);
                        rest = &rest[len..];
                    }
                }
                continue;
            }
            if mark == '[' {
                match link(rest, ended) {
                    Link::Wait => break,
                    Link::At(text, url, len) => {
                        self.show_link(text, url, out);
                        rest = &rest[len..];
                    }
                    Link::Never => {
                        self.show(base, "[", out);
                        rest = &rest[1..];
                    }
                }
                continue;
            }
            let run = rest.len() - rest.trim_start_matches(mark).len();
            let (marks, after) = rest.split_at(run);
            // The run may get longer, and what follows says what it is.
            if after.is_empty() && !ended {
                break;
            }
            let style = match (mark, run) {
                ('`', _) => Some(Style::Code),
                ('~', 2) if self.opens(after) => Some(Style::Strike),
                ('~', _) => None,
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
                // Two underscores around a name, as `__init__`, are part
                // of it.
                (Some(style), Close::At(n)) if !(mark == '_' && run == 2 && name(&after[..n])) => {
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

    /// Whether marks before `after` can open bold, italic or struck text:
    /// they start a word. So `2*3`, `a * b`, `x**2` and `snake_case` stay
    /// as written.
    fn opens(&self, after: &str) -> bool {
        !self.prev.is_some_and(char::is_alphanumeric)
            && after.starts_with(|c: char| !c.is_whitespace())
    }

    /// Shows `text`, which is bold, italic, struck or a link's, and the
    /// code in it as code. A link in it is shown as a link, unless it is
    /// a link's.
    fn within(&mut self, style: Style, text: &str, out: &mut Vec<Piece>) {
        let mut rest = text;
        while let Some(at) = rest.find(['`', '[', '$', '\\']) {
            self.show(style, &rest[..at], out);
            rest = &rest[at..];
            if rest.starts_with(['$', '\\']) {
                match math(rest, self.prev, true) {
                    Math::At(src, len) => {
                        self.show_math(src, out);
                        rest = &rest[len..];
                    }
                    Math::Not(text, len) => {
                        self.show(style, text, out);
                        rest = &rest[len..];
                    }
                    // Not when the text has ended.
                    Math::Wait => {
                        self.show(style, &rest[..1], out);
                        rest = &rest[1..];
                    }
                }
                continue;
            }
            if rest.starts_with('[') {
                match link(rest, true) {
                    Link::At(text, url, len) if style != Style::Link => {
                        self.show_link(text, url, out);
                        rest = &rest[len..];
                    }
                    _ => {
                        self.show(style, "[", out);
                        rest = &rest[1..];
                    }
                }
                continue;
            }
            let run = rest.len() - rest.trim_start_matches('`').len();
            let (marks, after) = rest.split_at(run);
            match closes(after, '`', run, true) {
                Close::At(n) => {
                    self.show(Style::Code, &after[..n], out);
                    rest = &after[n + run..];
                }
                _ => {
                    self.show(style, marks, out);
                    rest = after;
                }
            }
        }
        self.show(style, rest, out);
    }

    /// Shows a link's text, then where it goes, dim, so the terminal can
    /// open it. Once when they are the same.
    fn show_link(&mut self, text: &str, url: &str, out: &mut Vec<Piece>) {
        if text.is_empty() || text == url {
            return self.show(Style::Link, url, out);
        }
        if url.is_empty() {
            return self.within(Style::Link, text, out);
        }
        self.within(Style::Link, text, out);
        self.show(Style::Dim, &format!(" ({url})"), out);
    }

    /// Shows math in a line, as Unicode or as it is written.
    fn show_math(&mut self, src: &str, out: &mut Vec<Piece>) {
        let text = latex::inline(src).unwrap_or_else(|| src.trim().to_string());
        self.show(Style::Math, &text, out);
    }

    fn show(&mut self, style: Style, text: &str, out: &mut Vec<Piece>) {
        if let Some(last) = text.chars().last() {
            self.prev = Some(last);
            out.push(piece(style, text, false));
        }
    }
}

/// What a mark in a line starts with.
const MARKS: [char; 7] = ['*', '_', '~', '`', '[', '$', '\\'];

/// The marks math on lines of its own starts and ends with.
const DISPLAY: [(&str, &str); 2] = [("$$", "$$"), ("\\[", "\\]")];

/// The boxes a list item may start with, and how each is shown.
const BOXES: [(&str, &str); 3] = [("[ ] ", "☐"), ("[x] ", "☒"), ("[X] ", "☒")];

fn piece(style: Style, text: &str, lead: bool) -> Piece {
    match lead {
        true => Piece::Lead(style, text.to_string()),
        false => Piece::Text(style, text.to_string()),
    }
}

/// The table `lines` are, if they are one: a header, a line that says
/// how each column is aligned, as `|:--|:-:|--:|`, and rows. The cells
/// are read as a line is.
fn grid(lines: &[String]) -> Option<Grid> {
    let [header, align, rows @ ..] = lines else {
        return None;
    };
    let align = aligns(align)?;
    let header = cells(header);
    if header.len() != align.len() {
        return None;
    }
    let cols = align.len();
    let rows = rows.iter().map(|row| {
        let mut row = cells(row);
        row.resize(cols, String::new());
        row.iter().map(|cell| spans(cell)).collect()
    });
    Some(Grid {
        header: header.iter().map(|cell| spans(cell)).collect(),
        align,
        rows: rows.collect(),
    })
}

/// The cells of a line of a table, as `| a | b |` writes them, without
/// the spaces around them. A `\|` is a bar in a cell.
fn cells(line: &str) -> Vec<String> {
    let line = line.trim();
    let line = line.strip_prefix('|').unwrap_or(line);
    let line = match line.strip_suffix('|') {
        Some(inner) if !inner.ends_with('\\') => inner,
        _ => line,
    };
    let mut out = vec![String::new()];
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        let cell = out.last_mut().expect("there is a cell");
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cell.push('|');
                chars.next();
            }
            '|' => out.push(String::new()),
            c => cell.push(c),
        }
    }
    out.iter().map(|cell| cell.trim().to_string()).collect()
}

/// How each column is aligned, if `line` says it: dashes, with a colon
/// on the side the column is aligned to, or both for the middle.
fn aligns(line: &str) -> Option<Vec<Align>> {
    let align = |cell: &String| {
        let dashes = cell.trim_start_matches(':').trim_end_matches(':');
        if dashes.is_empty() || !dashes.chars().all(|c| c == '-') {
            return None;
        }
        Some(match (cell.starts_with(':'), cell.ends_with(':')) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        })
    };
    cells(line).iter().map(align).collect()
}

/// `text`, read as a line is: bold, italic, code and links in it.
fn spans(text: &str) -> Spans {
    let mut md = Markdown {
        line: text.to_string(),
        kind: Line::Text,
        ..Markdown::default()
    };
    let mut out = Vec::new();
    md.inline(true, &mut out);
    let text = |p| match p {
        Piece::Text(style, text) => Some((style, text)),
        _ => None,
    };
    out.into_iter().filter_map(text).collect()
}

/// Whether `text` is one name, as of a variable.
fn name(text: &str) -> bool {
    text.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// Whether a `[` opens a link.
enum Link<'a> {
    /// Its text, where it goes, and how long it is with its marks.
    At(&'a str, &'a str, usize),
    Never,
    /// More of the line has to come to tell.
    Wait,
}

/// Whether `text`, which starts with `[`, starts with `[text](url)`. A url
/// has no spaces.
fn link(text: &str, ended: bool) -> Link<'_> {
    let wait = if ended { Link::Never } else { Link::Wait };
    let Some(end) = text.find(']') else {
        return wait;
    };
    let after = &text[end + 1..];
    if after.is_empty() {
        return wait;
    }
    let Some(url) = after.strip_prefix('(') else {
        return Link::Never;
    };
    let close = url.find(')');
    let url = &url[..close.unwrap_or(url.len())];
    if url.contains(char::is_whitespace) {
        return Link::Never;
    }
    match close {
        Some(close) => Link::At(&text[1..end], url, end + close + 3),
        None => wait,
    }
}

/// Whether a `$` or a `\` opens math in a line.
enum Math<'a> {
    /// The math, and how long it is with its marks.
    At(&'a str, usize),
    /// It does not: what to show of the first so many bytes.
    Not(&'a str, usize),
    /// More of the line has to come to tell.
    Wait,
}

/// Whether `text`, which starts with `$` or `\`, starts with math: `$…$`,
/// `$$…$$`, `\(…\)` or `\[…\]`. A `\$` is a dollar. As pandoc has it, a
/// `$` opens before what is not a space, and closes after what is not a
/// space and before what is not a digit; nor, here, after or before a
/// letter or a digit, and the next `$` must close it. So `$5 and $10`,
/// `$5 to $10 … $x$` and `$HOME/$USER` are as written.
fn math(text: &str, prev: Option<char>, ended: bool) -> Math<'_> {
    let wait = |n: usize| match ended {
        true => Math::Not(&text[..n], n),
        false => Math::Wait,
    };
    if let Some(after) = text.strip_prefix('\\') {
        let close = match after.chars().next() {
            None => return wait(1),
            Some('$') => return Math::Not("$", 2),
            Some('(') => "\\)",
            Some('[') => "\\]",
            Some(_) => return Math::Not("\\", 1),
        };
        return match after[1..].find(close) {
            Some(at) => Math::At(&after[1..1 + at], at + 4),
            None => wait(1),
        };
    }
    let run = text.len() - text.trim_start_matches('$').len();
    let after = &text[run..];
    // The run may get longer, and what follows says what it is.
    if after.is_empty() {
        return wait(run);
    }
    let opens = !prev.is_some_and(char::is_alphanumeric) && !after.starts_with(char::is_whitespace);
    match run {
        2 => match after.find("$$") {
            Some(at) => Math::At(&after[..at], at + 4),
            None => wait(2),
        },
        1 if opens => {
            let mut from = 0;
            // The first `$` not escaped ends it, or it was none.
            while let Some(at) = after[from..].find('$').map(|k| k + from) {
                if after[..at].ends_with('\\') {
                    from = at + 1;
                    continue;
                }
                let next = &after[at + 1..];
                if next.is_empty() && !ended {
                    return Math::Wait;
                }
                let closes = !after[..at].ends_with(char::is_whitespace)
                    && !next.starts_with(char::is_alphanumeric);
                return match closes {
                    true => Math::At(&after[..at], at + 2),
                    false => Math::Not("$", 1),
                };
            }
            wait(1)
        }
        _ => Math::Not(&text[..run], run),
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
    /// as it is, and the rest as `[b|bold]`, `[i|italic]`, `[c|code]`,
    /// `[s|struck]`, `[l|link]`, `[d|dim]`, `[m|math]`; a lead has a `^`, as in
    /// `[^|  • ]`, a rule is `[rule]`, and a table is `[table|...]`, its
    /// rows after its header and alignment, as `a | b / <> / c | d`.
    fn shown(pieces: &[&str]) -> String {
        let mut md = Markdown::default();
        let mut all: Vec<Piece> = pieces.iter().flat_map(|p| md.push(p)).collect();
        all.extend(md.end());
        // Pieces that look the same are one: where the text was cut must
        // not show.
        let mut joined: Vec<Piece> = Vec::new();
        for p in all {
            match (joined.last_mut(), p) {
                (Some(Piece::Text(last, text)), Piece::Text(style, more)) if *last == style => {
                    text.push_str(&more);
                }
                (_, p) => joined.push(p),
            }
        }
        joined.iter().map(look).collect()
    }

    fn look(p: &Piece) -> String {
        let short = |style: &Style| match style {
            Style::Bold => "b".to_string(),
            Style::Italic => "i".into(),
            Style::Code => "c".into(),
            Style::Strike => "s".into(),
            Style::Link => "l".into(),
            Style::Dim => "d".into(),
            Style::Math => "m".into(),
            other => format!("{other:?}"),
        };
        let spans = |spans: &Spans| -> String {
            let text = |(style, text): &(Style, String)| match style {
                Style::Plain => text.clone(),
                _ => format!("[{}|{text}]", short(style)),
            };
            spans.iter().map(text).collect()
        };
        let row = |row: &Vec<Spans>| row.iter().map(spans).collect::<Vec<_>>().join(" | ");
        match p {
            Piece::Text(Style::Plain, text) => text.clone(),
            Piece::Text(style, text) => format!("[{}|{text}]", short(style)),
            Piece::Lead(Style::Plain, text) => format!("[^|{text}]"),
            Piece::Lead(style, text) => format!("[{}^|{text}]", short(style)),
            Piece::Rule(_) => "[rule]".into(),
            Piece::Table(grid) => {
                let align = |a: &Align| match a {
                    Align::Left => '<',
                    Align::Center => '^',
                    Align::Right => '>',
                };
                let mut rows = vec![row(&grid.header), grid.align.iter().map(align).collect()];
                rows.extend(grid.rows.iter().map(row));
                format!("[table|{}]", rows.join(" / "))
            }
        }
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
    fn underscores_strikes_and_links_are_shown_without_their_marks() {
        assert_eq!(
            shown(&["_one_ and __two words__, ~~gone~~"]),
            "[i|one] and [b|two words], [s|gone]"
        );
        assert_eq!(
            shown(&["See [the PR](https://x.y/1), [`a.rs`](a.rs) and [u](u)."]),
            "See [l|the PR][d| (https://x.y/1)], [c|a.rs][d| (a.rs)] and [l|u]."
        );
        assert_eq!(
            shown(&["**read [this](t)** first, [](e) [n]()"]),
            "[b|read ][l|this][d| (t)] first, [l|e] [l|n]"
        );
    }

    #[test]
    fn quotes_rules_and_boxes_are_shown_without_their_marks() {
        assert_eq!(
            shown(&["> a **b**\n>\n> > c\n>   - d\n"]),
            "[d^|│ ]a [b|b]\n[d^|│ ]\n[d^|│ ][d^|│ ]c\n[d^|│ ][^|    • ]d\n"
        );
        assert_eq!(
            shown(&["a\n---\n***\n___  \nb"]),
            "a\n[rule]\n[rule]\n[rule]\nb"
        );
        assert_eq!(
            shown(&["- [ ] to do\n- [x] done\n* [X] too\n1. [ ] numbered\n"]),
            "[^|  ☐ ]to do\n[^|  ☒ ]done\n[^|  ☒ ]too\n[^|  1. ][ ] numbered\n"
        );
        // A box needs a space after it, and only a bullet has one.
        assert_eq!(shown(&["- [ ]\n- [y] z"]), "[^|  • ][ ]\n[^|  • ][y] z");
    }

    #[test]
    fn a_table_is_shown_as_one_with_its_cells_read() {
        assert_eq!(
            shown(&[
                "Found:\n\n| File | **Size** |\n|:-|:-:|\n| `a.rs` | 10 \\| 12 |\n| b |\n\nDone."
            ]),
            "Found:\n\n[table|File | [b|Size] / <^ / [c|a.rs] | 10 | 12 / b | ]\nDone."
        );
        // The bars at the ends may be left out but the first, the colons
        // say how a column is aligned, and the table may end the text.
        assert_eq!(
            shown(&["| a | b | c\n| --- | ---: | :---: |\n| 1 | 2 | 3 |"]),
            "[table|a | b | c / <>^ / 1 | 2 | 3]"
        );
    }

    #[test]
    fn what_only_looks_like_a_table_is_shown_as_written() {
        // No line of dashes after the first, or not as many cells.
        assert_eq!(shown(&["| a |\nb"]), "| a |\nb");
        assert_eq!(shown(&["| a | b |\n| x | y |\n"]), "| a | b |\n| x | y |\n");
        assert_eq!(shown(&["| a | b |\n|---|\n"]), "| a | b |\n|---|\n");
        assert_eq!(shown(&["|a **b**"]), "|a [b|b]");
        // In a code block, it is code.
        assert_eq!(
            shown(&["```\n| a |\n|---|\n```\n"]),
            "[c^|  ][c|| a |]\n[c^|  ][c||---|]\n"
        );
    }

    #[test]
    fn a_quote_cut_after_its_mark_is_read_the_same() {
        let text = "> | a |\n|-|\n";
        assert_eq!(shown(&["> ", &text[2..]]), shown(&[text]));
        assert_eq!(shown(&["> >  ", &text[2..]]), shown(&["> >  | a |\n|-|\n"]));
    }

    #[test]
    fn math_in_a_line_is_shown_as_unicode() {
        assert_eq!(
            shown(&[r"Area $\pi r^2$, and \(x_i\) or $$E = mc^2$$ too."]),
            "Area [m|π r²], and [m|xᵢ] or [m|E = mc²] too."
        );
        // A `$` that is no math does not reach to the next that could be.
        assert_eq!(
            shown(&[r"From $5 to $10: $\frac{1}{2}$, \$x\$ and $\$1$"]),
            "From $5 to $10: [m|1/2], $x$ and [m|$1]"
        );
        assert_eq!(
            shown(&[r"$5 to $10, `$HOME` and $x$"]),
            "$5 to $10, [c|$HOME] and [m|x]"
        );
        assert_eq!(
            shown(&[r"**$x^2$ grows**, `$x$` is code, \$5 a dollar"]),
            "[m|x²][b| grows], [c|$x$] is code, $5 a dollar"
        );
        // What can't be read is shown as written, in math's colour.
        assert_eq!(
            shown(&[r"# $\begin{pmatrix} 1 \end{pmatrix}$"]),
            r"[m|\begin{pmatrix} 1 \end{pmatrix}]"
        );
    }

    #[test]
    fn math_on_lines_of_its_own_is_shown_on_lines_of_its_own() {
        assert_eq!(
            shown(&["So:\n$$\n\\frac{a}{b}\n$$\nDone."]),
            "So:\n[^|    ][m|a/b]\nDone."
        );
        assert_eq!(shown(&["  $$ x^2 $$  \n"]), "[^|    ][m|x²]\n");
        assert_eq!(
            shown(&["\\[\n\\begin{aligned} a &= b \\\\ cc &= d \\end{aligned}\n\\]\n"]),
            "[^|    ][m| a = b]\n[^|    ][m|cc = d]\n"
        );
        // What comes after its end is on a line of its own.
        assert_eq!(shown(&["$$\nx\n$$ and so\n"]), "[^|    ][m|x]\nand so\n");
        // A matrix is shown as written.
        assert_eq!(
            shown(&["$$\n\\begin{bmatrix}\n  1 & 0\n\\end{bmatrix}\n$$"]),
            "[^|    ][m|\\begin{bmatrix}]\n[^|    ][m|1 & 0]\n[^|    ][m|\\end{bmatrix}]"
        );
        // With no end, it was no math.
        assert_eq!(shown(&["$$\nx **y**\n"]), "$$\nx [b|y]\n");
    }

    #[test]
    fn a_table_is_held_until_a_line_comes_that_is_not_of_it() {
        let mut md = Markdown::default();
        let looks = |pieces: Vec<Piece>| pieces.iter().map(look).collect::<String>();
        assert_eq!(looks(md.push("So:\n| a |\n|--")), "So:\n");
        assert_eq!(looks(md.push("-|\n| b |\n")), "");
        assert_eq!(looks(md.push("\n")), "[table|a / < / b]\n");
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
            "--",
            ">5 ms",
            "=> x",
            "snake_case, __init__.py and __main__",
            "a_b_c and _x",
            "~5 ms, ~/a, ~~ b ~~ and ~~~",
            "a[0] and [b] (c) and [d](e f) and [g](h",
            "3.14 is pi",
            "1.",
            "1234567890. ten digits",
            "`` two",
            "snake_case and __init__",
            "$5 and $10, $5-$10",
            "$HOME/$USER and $PATH:$HOME",
            "a$b$ and $ x$ and $x $",
            "$x",
            "$$",
            "$$$ x $$$",
            "C:\\Users\\me and a\\",
            "\\(x",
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
        let text = "# A `b`\n\nSee **this *or* `that`**, 2 * 3, *.rs.\n*a*b, *c** and `d``e` f\n\n- one\n  1. two `x`\n\n```sh\nls *\n  ``\n``` \n```x``` y\n> q _r_ [s](t)\n> > u\n---\n- [x] v ~~w~~\n__init__ a[0] [b](c d)\n| h | `i` |\n|:-|-:|\n| *j* | k \\| l |\n|m\n$a_1$ and \\(b^2\\), $5 and \\$6\n$$\n\\frac{1}{2}\n$$ c\n\\[ x \\]\n$$\nno end";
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
        let text = |p: Piece| match p {
            Piece::Text(_, text) | Piece::Lead(_, text) => text,
            _ => String::new(),
        };
        let texts = |pieces: Vec<Piece>| pieces.into_iter().map(text).collect::<String>();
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
