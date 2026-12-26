//! The conversation as it was printed above the box, kept so the whole of
//! it can be drawn again: at any width, and with folds in it, each a line
//! that opens on the rows under it.

use crate::draw::{self, Colors, Style};

/// What was printed above the box, a piece each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Logged {
    /// Text with no newline.
    Text(Style, String),
    /// The end of a line.
    End,
    /// What the line holds so far is its start: see [`draw::Line::lead`].
    Lead,
    /// A rule from what the line holds so far to the right margin, which
    /// depends on the width.
    Rule(Style),
    /// A line in the title's colours.
    Title(String),
    /// A frame with rows of a name and what it means.
    Table(String, Vec<(String, String)>),
    /// A table, laid out with the room there is.
    Grid(draw::Grid),
    /// The line of a fold, by its place in the folds: it ends the line
    /// before it, and the end of a line just after it is its own.
    Fold(usize),
}

/// A line that opens on rows of two columns: a name and what it means.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fold {
    pub head: String,
    pub rows: Vec<(String, String)>,
}

/// How far in the rows of an open fold start.
const INDENT: usize = 4;

/// The log, the folds it has lines for, and which of them are open.
pub(crate) struct Transcript {
    log: Vec<Logged>,
    /// Where in the log the line not ended yet starts.
    line: usize,
    folds: Vec<Fold>,
    open: Vec<bool>,
    pub colors: Colors,
    /// The first place in the log that changed since it was last laid
    /// out, or a fold's line there.
    stale: usize,
}

/// Rows laid out, and where they can be laid out on from: places in the
/// log between lines, each with how many rows come before it.
#[derive(Default)]
pub(crate) struct Layout {
    pub rows: Vec<Row>,
    marks: Vec<(usize, usize)>,
    width: usize,
}

/// A row of the conversation: the fold it is of if any, whether it is the
/// fold's line, and its cells.
#[derive(PartialEq)]
pub(crate) struct Row {
    pub fold: Option<usize>,
    pub head: bool,
    pub cells: draw::Row,
}

impl Transcript {
    pub const fn new() -> Transcript {
        Transcript {
            log: Vec::new(),
            line: 0,
            folds: Vec::new(),
            open: Vec::new(),
            colors: Colors::None,
            stale: 0,
        }
    }

    /// No conversation yet, in `colors`.
    pub fn with(colors: Colors) -> Transcript {
        Transcript {
            colors,
            ..Transcript::new()
        }
    }

    /// The log changed from `at` on.
    fn changed(&mut self, at: usize) {
        self.stale = self.stale.min(at);
    }

    /// Logs `text`, with what came just before if it looks the same.
    pub fn text(&mut self, style: Style, text: &str) {
        if text.is_empty() {
            return;
        }
        self.changed(self.line);
        let in_line = self.log.len() > self.line;
        match self.log.last_mut() {
            Some(Logged::Text(last, t)) if *last == style && in_line => t.push_str(text),
            _ => self.log.push(Logged::Text(style, text.to_string())),
        }
    }

    /// Logs what ends a line.
    pub fn end(&mut self, logged: Logged) {
        self.changed(self.line);
        self.log.push(logged);
        self.line = self.log.len();
    }

    /// Whether nothing waits for the rest of its line.
    pub fn at_line_start(&self) -> bool {
        self.log.len() == self.line
    }

    /// Forgets the line not ended yet.
    pub fn drop_line(&mut self) {
        self.changed(self.line);
        self.log.truncate(self.line);
    }

    /// What the line holds so far is its start.
    pub fn lead(&mut self) {
        self.changed(self.line);
        self.log.push(Logged::Lead);
    }

    /// Logs a rule, to the right margin whatever the width.
    pub fn rule(&mut self, style: Style) {
        self.changed(self.line);
        self.log.push(Logged::Rule(style));
    }

    /// Where fold `k`'s line is in the log changed.
    fn fold_changed(&mut self, k: usize) {
        let at = self.log.iter().rposition(|l| *l == Logged::Fold(k));
        if let Some(at) = at {
            self.changed(at);
        }
    }

    /// The line not ended yet is fold `k`'s.
    pub fn fold_line(&mut self, k: usize) {
        self.drop_line();
        self.log.push(Logged::Fold(k));
    }

    /// Sets what fold `k` shows.
    pub fn set_fold(&mut self, k: usize, fold: Fold) {
        if self.folds.len() <= k {
            self.folds.resize(k + 1, Fold::default());
            self.open.resize(k + 1, false);
        }
        self.folds[k] = fold;
        self.fold_changed(k);
    }

    pub fn is_open(&self, k: usize) -> bool {
        self.open.get(k).copied().unwrap_or(false)
    }

    /// Opens fold `k`, or closes it.
    pub fn toggle(&mut self, k: usize) {
        if let Some(o) = self.open.get_mut(k) {
            *o = !*o;
            self.fold_changed(k);
        }
    }

    /// The last fold the log has a line for.
    pub fn last_fold(&self) -> Option<usize> {
        self.log.iter().rev().find_map(|l| match l {
            Logged::Fold(k) => Some(*k),
            _ => None,
        })
    }

    /// The text of each row on `width` columns: for tests.
    #[cfg(test)]
    pub fn texts(&self, width: usize) -> Vec<String> {
        self.rows(width)
            .iter()
            .map(|r| draw::plain(&r.cells))
            .collect()
    }

    /// Every row of the conversation on `width` columns: the log, drawn
    /// again as it was printed, each fold's line where it was.
    pub fn rows(&self, width: usize) -> Vec<Row> {
        let mut layout = Layout::default();
        self.lay_out_from(&mut layout, 0, width);
        layout.rows
    }

    /// Lays the conversation out in `layout` on `width` columns: only from
    /// the last line before what changed since, at the same width.
    /// Returns the first row that is not what it was.
    pub fn lay_out(&mut self, layout: &mut Layout, width: usize) -> usize {
        let width = width.max(1);
        let from = match layout.width == width {
            true => std::mem::replace(&mut self.stale, usize::MAX),
            false => {
                self.stale = usize::MAX;
                0
            }
        };
        if from == usize::MAX {
            return layout.rows.len();
        }
        self.lay_out_from(layout, from, width)
    }

    /// Lays out the log from the last place between lines at or before
    /// `from`, keeping the rows before it, and returns how many of the rows
    /// are still what they were.
    fn lay_out_from(&self, layout: &mut Layout, from: usize, width: usize) -> usize {
        let width = width.max(1);
        if layout.width != width {
            *layout = Layout {
                width,
                ..Layout::default()
            };
        }
        let keep = layout.marks.partition_point(|&(at, _)| at <= from);
        layout.marks.truncate(keep);
        let (start, rows) = layout.marks.last().copied().unwrap_or((0, 0));
        let before = layout.rows.split_off(rows);
        let out = &mut layout.rows;
        let text = |rows: Vec<draw::Row>| {
            rows.into_iter().map(|cells| Row {
                fold: None,
                head: false,
                cells,
            })
        };
        let mut line = draw::Line::default();
        // The line just before is a fold's: the end of a line is its own.
        let mut folded = false;
        for (at, logged) in self.log.iter().enumerate().skip(start) {
            match logged {
                Logged::Text(style, t) => {
                    folded = false;
                    out.extend(text(line.push(*style, t, width)));
                }
                Logged::End if std::mem::take(&mut folded) && line.is_empty() => {}
                Logged::End => out.extend(text(line.end(width))),
                Logged::Lead => line.lead(),
                Logged::Rule(style) => {
                    folded = false;
                    let rule = "─".repeat(line.room(width));
                    out.extend(text(line.push(*style, &rule, width)));
                }
                Logged::Title(t) => {
                    for (style, c) in draw::gradient(t) {
                        out.extend(text(line.push(style, &c, width)));
                    }
                    out.extend(text(line.end(width)));
                }
                Logged::Table(title, rows) => {
                    out.extend(text(end(&mut line, width)));
                    let rows: Vec<(&str, &str)> =
                        rows.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
                    out.extend(text(draw::table(title, &rows, width)));
                }
                Logged::Grid(grid) => {
                    out.extend(text(end(&mut line, width)));
                    out.extend(text(draw::grid(grid, width)));
                }
                Logged::Fold(k) => {
                    out.extend(text(end(&mut line, width)));
                    self.fold_rows(*k, width, out);
                    folded = true;
                }
            }
            // Between lines: it can be laid out on from here. Not after a
            // lead, which says how the line goes on.
            if line.is_empty() && !folded && *logged != Logged::Lead {
                layout.marks.push((at + 1, out.len()));
            }
        }
        if !line.is_empty() {
            out.extend(text(line.rows(width)));
        }
        let pairs = before.iter().zip(&out[rows..]);
        rows + pairs.take_while(|(old, new)| old == new).count()
    }

    /// The rows of fold `k`: its line, and if it is open, its rows.
    fn fold_rows(&self, k: usize, width: usize, out: &mut Vec<Row>) {
        let Some(fold) = self.folds.get(k) else {
            return;
        };
        let row = |head: bool, spans: Vec<(Style, String)>| Row {
            fold: Some(k),
            head,
            cells: spans
                .into_iter()
                .filter(|(_, t)| !t.is_empty())
                .flat_map(|(style, t)| draw::text_cells(&t, style))
                .collect(),
        };
        let open = self.is_open(k);
        let mark = if open { " ▾ " } else { " ▸ " };
        let head = one_row(&fold.head, width.saturating_sub(3));
        out.push(row(
            true,
            vec![(Style::Dim, mark.to_string()), (Style::Dim, head)],
        ));
        if !open {
            return;
        }
        let wide = |t: &str| draw::shown(t).chars().count();
        let names = fold.rows.iter().map(|(name, _)| wide(name)).max();
        let names = names.unwrap_or(0).min(width / 3);
        let room = width.saturating_sub(INDENT + names + 2).max(10);
        for (name, what) in &fold.rows {
            if name.is_empty() && what.is_empty() {
                out.push(row(false, Vec::new()));
                continue;
            }
            for (n, text) in wrapped(what, room).into_iter().enumerate() {
                let name = if n == 0 {
                    one_row(name, names)
                } else {
                    String::new()
                };
                let pad = names.saturating_sub(wide(&name)) + 2;
                out.push(row(
                    false,
                    vec![
                        (Style::Plain, " ".repeat(INDENT)),
                        (Style::Code, name),
                        (Style::Plain, " ".repeat(pad)),
                        (Style::Plain, text),
                    ],
                ));
            }
        }
    }
}

/// What prints above the box: [`crate::Tui`], or [`Printed`], which keeps
/// it for a test.
pub trait Print {
    /// Prints `text` above the box, a column in. A line not ended yet
    /// waits for the rest. One too long for the screen is broken between
    /// words, and its other rows start under its first word.
    fn print(&mut self, style: Style, text: &str);

    /// Prints `text`, which has no newline, as the start of a line: the
    /// other rows of the line start under what comes after it.
    fn lead(&mut self, style: Style, text: &str);

    /// Prints a rule in `style`, from what the line holds so far to the
    /// right margin. What follows it goes on the same line.
    fn rule(&mut self, style: Style);

    /// Prints `grid`, a table, on lines of its own, as wide as there is
    /// room for. A line not ended yet ends first.
    fn grid(&mut self, grid: draw::Grid);

    /// Prints `rows`, a name and what it means each, in a frame with a
    /// title. A line not ended yet ends first.
    fn table(&mut self, title: &str, rows: &[(&str, &str)]);

    /// Puts fold `k`'s line in place of the line not ended yet: `fold`'s
    /// line, which opens on its rows.
    fn fold_line(&mut self, k: usize, fold: Fold);

    /// Whether nothing waits above the box for the rest of its line.
    fn at_line_start(&self) -> bool;
}

impl Print for Transcript {
    fn print(&mut self, style: Style, text: &str) {
        let mut parts = text.split('\n').peekable();
        while let Some(part) = parts.next() {
            self.text(style, part);
            if parts.peek().is_some() {
                self.end(Logged::End);
            }
        }
    }

    fn lead(&mut self, style: Style, text: &str) {
        self.print(style, text);
        Transcript::lead(self);
    }

    fn rule(&mut self, style: Style) {
        Transcript::rule(self, style);
    }

    fn grid(&mut self, grid: draw::Grid) {
        self.end(Logged::Grid(grid));
    }

    fn table(&mut self, title: &str, rows: &[(&str, &str)]) {
        let owned = rows.iter().map(|(a, b)| (a.to_string(), b.to_string()));
        self.end(Logged::Table(title.to_string(), owned.collect()));
    }

    fn fold_line(&mut self, k: usize, fold: Fold) {
        Transcript::fold_line(self, k);
        self.set_fold(k, fold);
    }

    fn at_line_start(&self) -> bool {
        Transcript::at_line_start(self)
    }
}

/// What is printed above the box, kept as the box keeps it, with no
/// terminal: for a [`crate::Panel`] to show, and for tests.
#[derive(Default)]
pub struct Printed(Transcript);

impl Default for Transcript {
    fn default() -> Transcript {
        Transcript::new()
    }
}

impl Printed {
    /// Its rows on a screen `width` wide, its folds closed.
    pub fn rows(&self, width: usize) -> Vec<draw::Row> {
        self.0.rows(width).into_iter().map(|r| r.cells).collect()
    }
}

impl Print for Printed {
    fn print(&mut self, style: Style, text: &str) {
        self.0.print(style, text);
    }

    fn lead(&mut self, style: Style, text: &str) {
        Print::lead(&mut self.0, style, text);
    }

    fn rule(&mut self, style: Style) {
        Print::rule(&mut self.0, style);
    }

    fn grid(&mut self, grid: draw::Grid) {
        self.0.grid(grid);
    }

    fn table(&mut self, title: &str, rows: &[(&str, &str)]) {
        self.0.table(title, rows);
    }

    fn fold_line(&mut self, k: usize, fold: Fold) {
        Print::fold_line(&mut self.0, k, fold);
    }

    fn at_line_start(&self) -> bool {
        Print::at_line_start(&self.0)
    }
}

/// `text` escaped, in rows at most `width` wide, broken between words.
/// Empty text is one empty row.
fn wrapped(text: &str, width: usize) -> Vec<String> {
    let (rows, _) = draw::flow(&[(Style::Plain, text.to_string())], width.max(1), 0, 0);
    let rows: Vec<String> = rows.iter().map(draw::plain).collect();
    if rows.is_empty() {
        vec![String::new()]
    } else {
        rows
    }
}

/// Ends `line` if anything of it is there; it is empty after, even if it
/// only said how it goes on.
fn end(line: &mut draw::Line, width: usize) -> Vec<draw::Row> {
    let line = std::mem::take(line);
    if line.is_empty() {
        Vec::new()
    } else {
        line.rows(width)
    }
}

/// The first row of `text` on `width` columns, with `…` if there is more.
fn one_row(text: &str, width: usize) -> String {
    let rows = wrapped(text, width);
    match rows.len() {
        1 => rows.into_iter().next().unwrap_or_default(),
        _ => {
            let (rows, _) = draw::flow(
                &[(Style::Plain, text.to_string())],
                width.saturating_sub(1).max(1),
                0,
                0,
            );
            let first = rows.first().map(draw::plain).unwrap_or_default();
            format!("{}…", first.trim_end())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fold(head: &str, rows: &[(&str, &str)]) -> Fold {
        Fold {
            head: head.into(),
            rows: rows
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        }
    }

    #[test]
    fn the_log_is_drawn_again_with_its_folds_in_it() {
        use Logged::*;
        let mut t = Transcript::new();
        t.end(Title("eft".into()));
        t.text(Style::Dim, "model: x");
        t.end(End);
        t.end(End);
        t.text(Style::You, "❯ ");
        t.log.push(Lead);
        t.text(Style::You, "Read a.txt and then tell me what it says.");
        t.end(End);
        t.end(End);
        t.text(Style::Dim, "- 1 tool call");
        t.fold_line(0);
        t.set_fold(
            0,
            fold("1 tool call · fs read a.txt", &[("fs read", "a.txt")]),
        );
        // The end of the fold's line, then an empty line.
        t.end(End);
        t.end(End);
        t.text(Style::Plain, "It says hello.");
        t.end(End);
        t.end(Table("help".into(), vec![("Esc".into(), "Close".into())]));
        t.text(Style::Plain, "not ended");
        let texts = t.texts(30);
        assert_eq!(
            texts,
            [
                " eft",
                " model: x",
                "",
                " ❯ Read a.txt and then tell me",
                "   what it says.",
                "",
                " ▸ 1 tool call · fs read a.txt",
                "",
                " It says hello.",
                " ╭ help ──────╮",
                " │ Esc  Close │",
                " ╰────────────╯",
                " not ended",
            ],
            "{texts:#?}"
        );
        assert_eq!(t.last_fold(), Some(0));
        t.toggle(0);
        let texts = t.texts(30);
        assert_eq!(
            texts[6..9],
            [" ▾ 1 tool call · fs read a.txt", "    fs read  a.txt", ""]
        );
        let rows = t.rows(30);
        assert!(rows[6].head && rows[6].fold == Some(0));
        assert!(!rows[7].head && rows[7].fold == Some(0));
        assert!(rows[8].fold.is_none());
    }

    #[test]
    fn a_conversation_at_three_widths_with_its_folds_closed_and_open() {
        use Logged::*;
        let mut t = Transcript::new();
        t.end(Title("eft".into()));
        t.text(Style::Dim, "model: anthropic/claude · /help for help");
        t.end(End);
        t.end(End);
        t.text(Style::You, "❯ ");
        t.lead();
        t.text(Style::You, "Read a.txt and then tell me what it says.");
        t.end(End);
        t.end(End);
        t.text(Style::Dim, "I should read the file first, then answer.");
        t.end(End);
        t.end(End);
        t.text(Style::Dim, "- 2 tool calls");
        t.fold_line(0);
        t.set_fold(
            0,
            fold(
                "2 tool calls · fs read a.txt, shell wc -l a.txt",
                &[
                    ("fs read", "a.txt"),
                    ("", "done"),
                    ("", ""),
                    ("shell", "wc -l a.txt (in ~/app)"),
                    ("", "done · exit code 0"),
                    ("", "3 a.txt"),
                ],
            ),
        );
        t.end(End);
        t.end(End);
        t.text(Style::Bold, "Status");
        t.end(End);
        t.end(End);
        t.text(Style::Plain, "It says ");
        t.text(Style::Code, "hello");
        t.text(Style::Plain, ", on three lines. In short:");
        t.end(End);
        t.text(Style::Plain, "  • ");
        t.lead();
        t.text(Style::Plain, "the first says who it is for, at some length");
        t.end(End);
        t.text(Style::Dim, "│ ");
        t.lead();
        t.text(Style::Italic, "a quote, long enough to be broken in two");
        t.end(End);
        t.text(Style::Dim, "Worked for 25s · done 9:00 AM");
        t.end(End);
        t.end(End);
        t.text(Style::Error, "error: the model said no more: rate limited");
        t.end(End);
        let at = |t: &Transcript| {
            [30, 60, 100]
                .map(|w| {
                    let rows: Vec<draw::Row> = t.rows(w).into_iter().map(|r| r.cells).collect();
                    format!("width {w}:\n{}", draw::snapshot(&rows, w))
                })
                .join("\n")
        };
        let closed = at(&t);
        t.toggle(0);
        let open = at(&t);
        insta::assert_snapshot!(format!(
            "folds closed:\n\n{closed}\n\nfolds open:\n\n{open}"
        ));
    }

    #[test]
    fn an_open_fold_shows_its_rows_lined_up_and_wrapped() {
        let mut t = Transcript::new();
        t.fold_line(0);
        t.set_fold(
            0,
            fold(
                "2 tool calls · fs read a.txt, shell ls",
                &[
                    ("fs read", "a.txt"),
                    ("", "done"),
                    ("", ""),
                    ("shell", "ls and then a long tail of words that wraps"),
                    ("", "done · exit code 0"),
                ],
            ),
        );
        t.toggle(0);
        let texts = t.texts(40);
        assert_eq!(
            texts,
            [
                " ▾ 2 tool calls · fs read a.txt, shell…",
                "    fs read  a.txt",
                "             done",
                "",
                "    shell    ls and then a long tail of",
                "             words that wraps",
                "             done · exit code 0",
            ]
        );
        assert!(texts.iter().all(|r| r.chars().count() <= 40), "{texts:?}");
    }

    #[test]
    fn what_could_take_over_the_terminal_is_escaped() {
        let mut t = Transcript::new();
        t.text(Style::Plain, "\x1b[2J hi");
        t.end(Logged::End);
        t.fold_line(0);
        t.set_fold(0, fold("\x1b]0;x\x07 head", &[("shell", "\u{202e}txt")]));
        t.toggle(0);
        let texts = t.texts(40);
        assert_eq!(texts[0], r" \x1b[2J hi");
        assert_eq!(texts[1], r" ▾ \x1b]0;x\x07 head");
        assert_eq!(texts[2], r"    shell  \u{202e}txt");
        // No room at all does not panic.
        for w in [0, 1, 3, 10] {
            t.rows(w);
        }
    }

    #[test]
    fn laid_out_bit_by_bit_it_is_as_laid_out_whole() {
        // A small generator of numbers, the same each run.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let words = [
            "one",
            "two three",
            "a longer piece of text that wraps",
            "❯ ",
            "│ ",
            "  x",
        ];
        let styles = [Style::Plain, Style::Dim, Style::You];
        let mut t = Transcript::new();
        let mut layout = Layout::default();
        let mut folds = 0;
        for step in 0..800 {
            match next(10) {
                0..=3 => {
                    let w = words[next(words.len() as u64) as usize];
                    t.text(styles[next(3) as usize], w);
                }
                4 | 5 => t.end(Logged::End),
                6 => t.lead(),
                7 => {
                    t.fold_line(folds);
                    let rows =
                        (0..next(4)).map(|k| (format!("n{k}"), "what ".repeat(k as usize + 1)));
                    t.set_fold(
                        folds,
                        Fold {
                            head: format!("{folds} calls"),
                            rows: rows.collect(),
                        },
                    );
                    folds += 1;
                }
                8 if folds > 0 => {
                    let k = next(folds as u64) as usize;
                    t.toggle(k);
                    if next(2) == 0 {
                        t.set_fold(
                            k,
                            Fold {
                                head: format!("{k} calls, again"),
                                rows: vec![("x".into(), "y".into())],
                            },
                        );
                    }
                }
                8 => t.drop_line(),
                _ => match next(5) {
                    0 => t.end(Logged::Table("t".into(), vec![("a".into(), "b".into())])),
                    1 => t.end(Logged::Title("eft".into())),
                    2 => t.rule(Style::Dim),
                    3 if next(2) == 0 => {
                        let cell = |t: &str| vec![(Style::Plain, t.to_string())];
                        t.end(Logged::Grid(draw::Grid {
                            header: vec![cell("a"), cell("b c")],
                            align: vec![draw::Align::Left, draw::Align::Right],
                            rows: vec![vec![cell("one two three four"), cell("x")]],
                        }))
                    }
                    _ => t.drop_line(),
                },
            }
            let width = if step % 200 < 100 { 30 } else { 47 };
            t.lay_out(&mut layout, width);
            let bit: Vec<String> = layout.rows.iter().map(|r| draw::plain(&r.cells)).collect();
            assert_eq!(bit, t.texts(width), "step {step}");
        }
        assert!(layout.rows.len() > 100);
    }

    #[test]
    fn a_rule_reaches_the_right_margin_at_any_width() {
        let mut t = Transcript::new();
        let mut layout = Layout::default();
        t.text(Style::Dim, "│ ");
        t.lead();
        t.rule(Style::Dim);
        t.end(Logged::End);
        for width in [12, 20] {
            t.lay_out(&mut layout, width);
            let rows: Vec<String> = layout.rows.iter().map(|r| draw::plain(&r.cells)).collect();
            assert_eq!(rows, [format!(" │ {}", "─".repeat(width - 4))]);
        }
    }

    #[test]
    fn laying_out_says_the_first_row_that_changed() {
        let mut t = Transcript::new();
        let mut layout = Layout::default();
        t.text(Style::Plain, "one");
        t.end(Logged::End);
        t.text(Style::Plain, "two");
        assert_eq!(t.lay_out(&mut layout, 20), 0);
        // Nothing changed: no row did.
        assert_eq!(t.lay_out(&mut layout, 20), 2);
        // More of the last line: only its rows.
        t.text(Style::Plain, " three");
        assert_eq!(t.lay_out(&mut layout, 20), 1);
        // An open fold opens on something else: its line is what it was.
        t.end(Logged::End);
        t.fold_line(0);
        let fold = |what: &str| Fold {
            head: "1 tool call".into(),
            rows: vec![("shell".into(), what.into())],
        };
        t.set_fold(0, fold("one"));
        t.toggle(0);
        assert_eq!(t.lay_out(&mut layout, 20), 2);
        t.set_fold(0, fold("two"));
        assert_eq!(t.lay_out(&mut layout, 20), 3);
        // Another width: all of them.
        assert_eq!(t.lay_out(&mut layout, 30), 0);
    }

    #[test]
    fn a_table_ends_a_line_that_only_said_how_it_goes_on() {
        let mut t = Transcript::new();
        let mut layout = Layout::default();
        t.lead();
        t.end(Logged::Table("t".into(), vec![("a".into(), "b".into())]));
        t.lay_out(&mut layout, 20);
        t.text(Style::Plain, "  x a longer piece of text that wraps");
        t.lay_out(&mut layout, 20);
        let bit: Vec<String> = layout.rows.iter().map(|r| draw::plain(&r.cells)).collect();
        assert_eq!(bit, t.texts(20));
    }

    #[test]
    fn a_fold_without_its_content_yet_is_not_shown() {
        let mut t = Transcript::new();
        t.fold_line(3);
        assert!(t.texts(20).is_empty());
        t.toggle(3);
        assert!(!t.is_open(3));
    }
}
