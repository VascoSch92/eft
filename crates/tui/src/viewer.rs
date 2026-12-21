//! The full-screen viewer: what was printed above the box, as it was, but
//! with folds in it, each a line that opens on the rows under it, in a
//! list that scrolls. What it holds is fixed when it opens. It is drawn
//! with ratatui; the keys and the mouse come from our own decoder.
//! Nothing here touches the terminal: [`crate::Tui::view`] does.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style as Look};
use ratatui::text::{Line as Text, Span};
use ratatui::widgets::{Block, Paragraph};

use crate::draw::{self, Colors, Style};
use crate::keys::{Key, MouseDid};

/// A line that opens on rows of two columns: a name and what it means.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fold {
    pub head: String,
    pub rows: Vec<(String, String)>,
}

/// What was printed above the box, a piece each, as the viewer draws it
/// again at its own width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Logged {
    /// Text with no newline.
    Text(Style, String),
    /// The end of a line.
    End,
    /// What the line holds so far is its start: see [`draw::Line::lead`].
    Lead,
    /// A line in the title's colours.
    Title(String),
    /// A frame with rows of a name and what it means.
    Table(String, Vec<(String, String)>),
    /// The line of a fold, by its place in the folds: it ends the line
    /// before it, and the end of a line just after it is its own.
    Fold(usize),
}

/// What the viewer does after a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    Stay,
    Close,
}

/// The line under the list: what the keys do.
pub const KEYS: &str = " ↑↓ tool calls · enter or click opens · wheel scrolls · esc closes";

/// How many rows the wheel scrolls.
const WHEEL: usize = 3;

/// How far in the rows of an open fold start.
const INDENT: usize = 4;

pub struct Viewer {
    title: String,
    log: Vec<Logged>,
    folds: Vec<Fold>,
    open: Vec<bool>,
    /// The fold the keys act on.
    chosen: usize,
    /// The first row shown.
    top: usize,
    /// The width and the height of the list, as last drawn.
    size: (usize, usize),
    /// The chosen fold's line must be shown at the next drawing.
    follow: bool,
}

/// A row of the list: the fold it is of if any, whether it is the fold's
/// line, and what it shows.
struct Row {
    fold: Option<usize>,
    head: bool,
    spans: Vec<(Style, String)>,
}

impl Viewer {
    /// The viewer on `log`, at its end, with every fold closed and the
    /// last one chosen. A fold that `log` has no line for is not shown.
    pub fn new(title: &str, log: Vec<Logged>, folds: Vec<Fold>) -> Viewer {
        Viewer {
            title: title.to_string(),
            log,
            open: vec![false; folds.len()],
            chosen: folds.len().saturating_sub(1),
            folds,
            top: usize::MAX,
            size: (80, 20),
            follow: false,
        }
    }

    /// Whether fold `k` is open.
    pub fn is_open(&self, k: usize) -> bool {
        self.open.get(k).copied().unwrap_or(false)
    }

    pub fn chosen(&self) -> usize {
        self.chosen
    }

    /// The list as text, a row each, from the first: for tests.
    pub fn texts(&self, width: usize) -> Vec<String> {
        let row = |r: &Row| r.spans.iter().map(|(_, t)| t.as_str()).collect();
        self.rows(width).iter().map(row).collect()
    }

    /// Does what `key` says. A click is at the screen's `row` and `col`, as
    /// [`Viewer::render`] last drew it.
    pub fn key(&mut self, key: &Key) -> Then {
        let last = self.folds.len().saturating_sub(1);
        let (_, height) = self.size;
        match key {
            Key::Char('q') | Key::CtrlO | Key::CtrlD => return Then::Close,
            Key::Up | Key::Char('k') => self.choose(self.chosen.saturating_sub(1)),
            Key::Down | Key::Char('j') => self.choose((self.chosen + 1).min(last)),
            Key::Home => self.choose(0),
            Key::End => self.choose(last),
            Key::Enter | Key::Char(' ') => self.toggle(self.chosen),
            Key::Right | Key::Char('l') => self.set_open(self.chosen, true),
            Key::Left | Key::Char('h') => self.set_open(self.chosen, false),
            Key::PageUp => self.scroll(-(height.max(1) as isize)),
            Key::PageDown => self.scroll(height.max(1) as isize),
            Key::Mouse(m) => match m.what {
                MouseDid::WheelUp => self.scroll(-(WHEEL as isize)),
                MouseDid::WheelDown => self.scroll(WHEEL as isize),
                MouseDid::Click => self.click(usize::from(m.row), usize::from(m.col)),
            },
            _ => {}
        }
        Then::Stay
    }

    /// Draws the list in a frame with the title, and the keys under it.
    pub fn render(&mut self, frame: &mut Frame, colors: Colors) {
        let [list, keys] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());
        let title = format!(" {} ", draw::shown(&self.title));
        let block = Block::bordered()
            .border_style(look(colors, Style::Border))
            .title(Span::styled(title, look(colors, Style::Bold)));
        let inner = block.inner(list);
        self.size = (usize::from(inner.width), usize::from(inner.height));
        let rows = self.rows(self.size.0);
        // At first, the end: the last of the conversation.
        self.top = self.top.min(rows.len().saturating_sub(self.size.1));
        if std::mem::take(&mut self.follow) {
            self.show_chosen(&rows);
        }
        let chosen = look(colors, Style::Plain).add_modifier(Modifier::REVERSED);
        let lines: Vec<Text> = rows
            .iter()
            .skip(self.top)
            .take(self.size.1)
            .map(|row| {
                let spans = row
                    .spans
                    .iter()
                    .map(|(style, text)| Span::styled(text.clone(), look(colors, *style)));
                let line = Text::from(spans.collect::<Vec<_>>());
                if row.head && row.fold == Some(self.chosen) {
                    line.style(chosen)
                } else {
                    line
                }
            })
            .collect();
        frame.render_widget(Paragraph::new(lines).block(block), list);
        let keys_line = Span::styled(KEYS, look(colors, Style::Dim));
        frame.render_widget(Paragraph::new(Text::from(keys_line)), keys);
    }

    fn choose(&mut self, k: usize) {
        self.chosen = k;
        self.follow = true;
    }

    fn toggle(&mut self, k: usize) {
        self.set_open(k, !self.is_open(k));
    }

    fn set_open(&mut self, k: usize, open: bool) {
        if let Some(o) = self.open.get_mut(k) {
            *o = open;
            self.follow = true;
        }
    }

    fn scroll(&mut self, by: isize) {
        let rows = self.rows(self.size.0).len();
        let most = rows.saturating_sub(self.size.1);
        self.top = self.top.min(most).saturating_add_signed(by).min(most);
    }

    /// A click on the screen's `row` and `col`: the frame takes the first
    /// row and column. It chooses the fold it is on, and on its line opens
    /// or closes it.
    fn click(&mut self, row: usize, col: usize) {
        let (width, height) = self.size;
        if row == 0 || row > height || col == 0 || col > width {
            return;
        }
        let rows = self.rows(width);
        let top = self.top.min(rows.len().saturating_sub(height));
        if let Some(Row {
            fold: Some(k),
            head,
            ..
        }) = rows.get(top + row - 1)
        {
            self.chosen = *k;
            if *head {
                self.toggle(*k);
            }
        }
    }

    /// Scrolls so that the chosen fold's line is shown, and as much of its
    /// rows as fit.
    fn show_chosen(&mut self, rows: &[Row]) {
        let height = self.size.1.max(1);
        let chosen = Some(self.chosen);
        let Some(head) = rows.iter().position(|r| r.head && r.fold == chosen) else {
            return;
        };
        let end = rows.iter().rposition(|r| r.fold == chosen).unwrap_or(head);
        if end >= self.top + height {
            self.top = end + 1 - height;
        }
        if head < self.top {
            self.top = head;
        }
    }

    /// Every row of the list on `width` columns: the log, drawn again.
    fn rows(&self, width: usize) -> Vec<Row> {
        let width = width.max(1);
        let text = |rows: Vec<draw::Row>| rows.into_iter().map(|row| Row::text(&row));
        let mut out = Vec::new();
        let mut line = draw::Line::default();
        // The line just before is a fold's: the end of a line is its own.
        let mut folded = false;
        for logged in &self.log {
            match logged {
                Logged::Text(style, t) => {
                    folded = false;
                    out.extend(text(line.push(*style, t, width)));
                }
                Logged::End if std::mem::take(&mut folded) && line.is_empty() => {}
                Logged::End => out.extend(text(line.end(width))),
                Logged::Lead => line.lead(),
                Logged::Title(t) => {
                    for (style, c) in draw::gradient(t) {
                        out.extend(text(line.push(style, &c, width)));
                    }
                    out.extend(text(line.end(width)));
                }
                Logged::Table(title, rows) => {
                    if !line.is_empty() {
                        out.extend(text(line.end(width)));
                    }
                    let rows: Vec<(&str, &str)> =
                        rows.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
                    out.extend(text(draw::table(title, &rows, width)));
                }
                Logged::Fold(k) => {
                    if !line.is_empty() {
                        out.extend(text(line.end(width)));
                    }
                    self.fold_rows(*k, width, &mut out);
                    folded = true;
                }
            }
        }
        if !line.is_empty() {
            out.extend(text(line.rows(width)));
        }
        out
    }

    /// The rows of fold `k`: its line, and if it is open, its rows.
    fn fold_rows(&self, k: usize, width: usize, out: &mut Vec<Row>) {
        let Some(fold) = self.folds.get(k) else {
            return;
        };
        let open = self.is_open(k);
        let mark = if open { " ▾ " } else { " ▸ " };
        let head = one_row(&fold.head, width.saturating_sub(3));
        let spans = vec![(Style::Dim, mark.to_string()), (Style::Bold, head)];
        out.push(Row::of(k, true, spans));
        if !open {
            return;
        }
        let wide = |t: &str| draw::shown(t).chars().count();
        let names = fold.rows.iter().map(|(name, _)| wide(name)).max();
        let names = names.unwrap_or(0).min(width / 3);
        let room = width.saturating_sub(INDENT + names + 2).max(10);
        for (name, what) in &fold.rows {
            if name.is_empty() && what.is_empty() {
                out.push(Row::of(k, false, Vec::new()));
                continue;
            }
            for (n, text) in wrapped(what, room).into_iter().enumerate() {
                let name = if n == 0 {
                    one_row(name, names)
                } else {
                    String::new()
                };
                let pad = names.saturating_sub(wide(&name)) + 2;
                let spans = vec![
                    (Style::Plain, " ".repeat(INDENT)),
                    (Style::Code, name),
                    (Style::Plain, " ".repeat(pad)),
                    (Style::Plain, text),
                ];
                out.push(Row::of(k, false, spans));
            }
        }
        out.push(Row::of(k, false, Vec::new()));
    }
}

impl Row {
    fn of(fold: usize, head: bool, spans: Vec<(Style, String)>) -> Row {
        Row {
            fold: Some(fold),
            head,
            spans,
        }
    }

    /// A row of text, of no fold.
    fn text(row: &draw::Row) -> Row {
        let mut spans: Vec<(Style, String)> = Vec::new();
        for cell in row {
            match spans.last_mut() {
                Some((style, text)) if *style == cell.style => text.push_str(&cell.text),
                _ => spans.push((cell.style, cell.text.clone())),
            }
        }
        Row {
            fold: None,
            head: false,
            spans,
        }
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

/// How `style` looks with the colours the terminal has.
fn look(colors: Colors, style: Style) -> Look {
    let mut out = Look::default();
    match style {
        Style::Bold => out = out.add_modifier(Modifier::BOLD),
        Style::Italic => out = out.add_modifier(Modifier::ITALIC),
        _ => {}
    }
    if let Some((r, g, b)) = style.rgb() {
        out = match colors {
            Colors::None => out,
            Colors::Indexed => out.fg(Color::Indexed(draw::indexed(r, g, b))),
            Colors::True => out.fg(Color::Rgb(r, g, b)),
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::Mouse;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn folds() -> Vec<Fold> {
        let fold = |head: &str, rows: &[(&str, &str)]| Fold {
            head: head.into(),
            rows: rows
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        };
        vec![
            fold(
                "2 tool calls · fs read a.txt, shell ls",
                &[
                    ("fs read", "a.txt"),
                    ("", "done"),
                    ("", "hello"),
                    ("", ""),
                    ("shell", "ls"),
                    ("", "done · exit code 0"),
                ],
            ),
            fold("1 tool call · fs list .", &[("fs list", "."), ("", "done")]),
        ]
    }

    /// The viewer on `folds` alone, a line each.
    fn only(folds: Vec<Fold>) -> Viewer {
        let log = (0..folds.len()).map(Logged::Fold).collect();
        Viewer::new("tool calls", log, folds)
    }

    /// The screen, a row each, as `viewer` draws it on `width` by `height`.
    fn screen(viewer: &mut Viewer, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| viewer.render(f, Colors::None)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                let row: String = (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect();
                row.trim_end().to_string()
            })
            .collect()
    }

    fn click(row: u16, col: u16) -> Key {
        Key::Mouse(Mouse {
            what: MouseDid::Click,
            col,
            row,
        })
    }

    #[test]
    fn the_log_is_drawn_again_with_its_folds_in_it() {
        use Logged::*;
        let text = |style, t: &str| Text(style, t.to_string());
        let log = vec![
            Title("eft".into()),
            text(Style::Dim, "model: x"),
            End,
            End,
            text(Style::You, "❯ "),
            Lead,
            text(Style::You, "Read a.txt and then tell me what it says."),
            End,
            End,
            Fold(0),
            // The end of the fold's line, then an empty line.
            End,
            End,
            text(Style::Plain, "It says hello."),
            End,
            Table("help".into(), vec![("Esc".into(), "Close".into())]),
            text(Style::Plain, "not ended"),
        ];
        let folds = vec![super::Fold {
            head: "1 tool call · fs read a.txt".into(),
            rows: vec![("fs read".into(), "a.txt".into())],
        }];
        let mut v = Viewer::new("conversation", log, folds);
        let texts = v.texts(30);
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
        // A click on the fold's line opens it, under the frame's first row.
        screen(&mut v, 32, 20);
        v.key(&click(7, 4));
        assert!(v.is_open(0));
        assert_eq!(v.texts(30)[7], "    fs read  a.txt");
        // A click on text does nothing.
        v.key(&click(1, 4));
        assert!(v.is_open(0));
    }

    #[test]
    fn it_opens_with_every_fold_closed_and_the_last_chosen() {
        let mut v = only(folds());
        assert_eq!(
            screen(&mut v, 50, 6),
            [
                "┌ tool calls ────────────────────────────────────┐",
                "│ ▸ 2 tool calls · fs read a.txt, shell ls       │",
                "│ ▸ 1 tool call · fs list .                      │",
                "│                                                │",
                "└────────────────────────────────────────────────┘",
                " ↑↓ tool calls · enter or click opens · wheel scro",
            ]
        );
        assert_eq!(v.chosen(), 1);
    }

    #[test]
    fn enter_opens_the_chosen_fold_on_its_rows() {
        let mut v = only(folds());
        v.key(&Key::Up);
        v.key(&Key::Enter);
        assert!(v.is_open(0) && !v.is_open(1));
        assert_eq!(
            v.texts(40),
            [
                " ▾ 2 tool calls · fs read a.txt, shell…",
                "    fs read  a.txt",
                "             done",
                "             hello",
                "",
                "    shell    ls",
                "             done · exit code 0",
                "",
                " ▸ 1 tool call · fs list .",
            ]
        );
        v.key(&Key::Left);
        assert!(!v.is_open(0));
        assert_eq!(v.key(&Key::Char('q')), Then::Close);
        assert_eq!(v.key(&Key::CtrlO), Then::Close);
    }

    #[test]
    fn a_click_on_a_fold_line_opens_it_and_another_closes_it() {
        let mut v = only(folds());
        screen(&mut v, 50, 20);
        // The frame takes row 0: the first fold's line is row 1.
        v.key(&click(1, 3));
        assert!(v.is_open(0));
        assert_eq!(v.chosen(), 0);
        let shown = screen(&mut v, 50, 20);
        assert!(shown[1].starts_with("│ ▾ 2 tool calls"), "{shown:?}");
        // A click on one of its rows chooses it and changes nothing else.
        v.key(&click(3, 10));
        assert!(v.is_open(0));
        // The second fold's line is under the first's rows.
        let second = shown
            .iter()
            .position(|r| r.starts_with("│ ▸ 1 tool call"))
            .unwrap();
        v.key(&click(second as u16, 5));
        assert!(v.is_open(1) && v.chosen() == 1);
        v.key(&click(1, 3));
        assert!(!v.is_open(0));
        // The frame and outside it do nothing.
        for (row, col) in [(0, 3), (1, 0), (19, 3), (1, 49), (40, 40)] {
            v.key(&click(row, col));
        }
        assert!(!v.is_open(0) && v.is_open(1));
    }

    #[test]
    fn the_wheel_scrolls_and_the_chosen_fold_stays_in_sight() {
        let many: Vec<Fold> = (0..30)
            .map(|k| Fold {
                head: format!("call {k}"),
                rows: vec![("x".into(), "y".into())],
            })
            .collect();
        let mut v = only(many);
        // The last is chosen, so the list starts at its end.
        let shown = screen(&mut v, 30, 8);
        assert_eq!(shown[5], "│ ▸ call 29                  │");
        v.key(&Key::Mouse(Mouse {
            what: MouseDid::WheelUp,
            col: 3,
            row: 3,
        }));
        assert_eq!(screen(&mut v, 30, 8)[5], "│ ▸ call 26                  │");
        v.key(&Key::Home);
        assert_eq!(screen(&mut v, 30, 8)[1], "│ ▸ call 0                   │");
        v.key(&Key::PageDown);
        assert_eq!(screen(&mut v, 30, 8)[1], "│ ▸ call 5                   │");
        // Opening the chosen one shows its rows too.
        v.key(&Key::End);
        v.key(&Key::Enter);
        let shown = screen(&mut v, 30, 8);
        assert_eq!(
            shown[3..6],
            [
                "│ ▾ call 29                  │",
                "│    x  y                    │",
                "│                            │",
            ]
        );
    }

    #[test]
    fn what_could_take_over_the_terminal_is_escaped_and_long_text_wraps() {
        let fold = Fold {
            head: "\x1b[2J head".into(),
            rows: vec![("shell".into(), format!("\x07{}", "word ".repeat(12)))],
        };
        let mut v = Viewer::new("t\x1b]0;x", vec![Logged::Fold(0)], vec![fold]);
        v.key(&Key::Enter);
        let texts = v.texts(40);
        assert_eq!(texts[0], " ▾ \\x1b[2J head");
        assert!(
            texts[1].starts_with("    shell  \\x07word word"),
            "{texts:?}"
        );
        assert!(texts[2].starts_with("           word"), "{texts:?}");
        assert!(texts.iter().all(|r| r.chars().count() <= 40), "{texts:?}");
        let shown = screen(&mut v, 40, 8);
        assert!(shown[0].contains("t\\x1b]0;x"), "{shown:?}");
        // No room at all does not panic.
        for (w, h) in [(0, 0), (1, 1), (3, 2), (10, 3)] {
            screen(&mut v, w, h);
        }
    }
}
