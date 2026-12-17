//! What the screen shows, as rows of cells, and those rows as the bytes
//! that draw them. Nothing here touches the terminal.

use std::fmt::Write;

use unicode_width::UnicodeWidthStr;

use crate::input::{Input, clusters};

/// How a piece of text looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// The terminal's own colour.
    Plain,
    /// Grey: what the agent does, and the status line.
    Dim,
    /// The box's border.
    Border,
    /// An ask.
    Ask,
    /// An error or a warning.
    Error,
    /// A colour of its own, as the title's.
    Rgb(u8, u8, u8),
}

impl Style {
    fn rgb(self) -> Option<(u8, u8, u8)> {
        match self {
            Style::Plain => None,
            Style::Dim => Some((138, 138, 138)),
            Style::Border => Some((98, 98, 98)),
            Style::Ask => Some((229, 192, 123)),
            Style::Error => Some((232, 112, 112)),
            Style::Rgb(r, g, b) => Some((r, g, b)),
        }
    }
}

/// The colours the terminal has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colors {
    /// None at all, as `NO_COLOR` asks.
    None,
    /// The 256 of xterm.
    Indexed,
    /// 24-bit colour.
    True,
}

impl Colors {
    /// What `NO_COLOR` and `COLORTERM` say.
    pub fn from_env() -> Colors {
        let no_color = std::env::var_os("NO_COLOR");
        let colorterm = std::env::var_os("COLORTERM");
        Colors::from_vars(
            no_color.as_deref().and_then(|v| v.to_str()),
            colorterm.as_deref().and_then(|v| v.to_str()),
        )
    }

    /// `NO_COLOR` counts when it is set and not empty.
    pub fn from_vars(no_color: Option<&str>, colorterm: Option<&str>) -> Colors {
        match (no_color, colorterm) {
            (Some(v), _) if !v.is_empty() => Colors::None,
            (_, Some("truecolor" | "24bit")) => Colors::True,
            _ => Colors::Indexed,
        }
    }

    /// The SGR parameters that give `style`, or nothing.
    fn sgr(self, style: Style) -> Option<String> {
        let (r, g, b) = style.rgb()?;
        match self {
            Colors::None => None,
            Colors::Indexed => Some(format!("38;5;{}", indexed(r, g, b))),
            Colors::True => Some(format!("38;2;{r};{g};{b}")),
        }
    }
}

/// The nearest of the 256 colours: the grey ramp for greys, the 6×6×6
/// cube for the rest.
pub fn indexed(r: u8, g: u8, b: u8) -> u8 {
    if r == g && g == b {
        return match r {
            0..=7 => 16,
            249..=255 => 231,
            v => 232 + (v - 8) / 10,
        };
    }
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let level = |v: u8| {
        (0..6u8)
            .min_by_key(|&k| LEVELS[usize::from(k)].abs_diff(v))
            .unwrap_or(0)
    };
    16 + 36 * level(r) + 6 * level(g) + level(b)
}

/// `text` with a gradient from light green through teal to blue.
pub fn gradient(text: &str) -> Vec<(Style, String)> {
    const STOPS: [(f32, f32, f32); 3] = [(152., 230., 140.), (64., 200., 180.), (90., 150., 245.)];
    let n = text.chars().count();
    text.chars()
        .enumerate()
        .map(|(k, c)| {
            let t = if n > 1 { k as f32 / (n - 1) as f32 } else { 0. };
            let (a, b, t) = if t <= 0.5 {
                (STOPS[0], STOPS[1], t * 2.)
            } else {
                (STOPS[1], STOPS[2], t * 2. - 1.)
            };
            let mix = |x: f32, y: f32| (x + (y - x) * t).round() as u8;
            (
                Style::Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2)),
                c.to_string(),
            )
        })
        .collect()
}

/// One cell of a row: a cluster as it is shown, and how wide it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub text: String,
    pub width: usize,
    pub style: Style,
    /// The cursor is on it.
    pub cursor: bool,
}

pub type Row = Vec<Cell>;

/// What [`cells`] makes: a cell, or a line break.
enum Item {
    Cell(Cell),
    Break,
}

/// How a cluster is shown: control characters and those that change the
/// direction of text escaped, a tab as four spaces. Nothing in it can move
/// the cursor or change how text looks.
pub fn shown(cluster: &str) -> String {
    let mut out = String::new();
    for c in cluster.chars() {
        match c {
            '\t' => out.push_str("    "),
            c if c.is_control() => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => {
                let _ = write!(out, "\\u{{{:04x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// The cells of `text`. With `breaks`, a newline breaks the row; without,
/// it is escaped like other control characters.
fn cells(text: &str, style: Style, breaks: bool) -> Vec<Item> {
    clusters(text)
        .map(|(from, to)| match &text[from..to] {
            "\n" if breaks => Item::Break,
            cluster => Item::Cell(cell(&shown(cluster), style)),
        })
        .collect()
}

fn cell(text: &str, style: Style) -> Cell {
    Cell {
        text: text.to_string(),
        width: text.width(),
        style,
        cursor: false,
    }
}

/// `items` in rows at most `width` wide. Rows after the first start with
/// `indent` spaces. A cell too wide for any row is shown as `?`.
fn wrap(items: Vec<Item>, width: usize, indent: usize) -> Vec<Row> {
    let width = width.max(1);
    let indent = if indent < width { indent } else { 0 };
    let mut rows = vec![Row::new()];
    let mut col = 0;
    let new_row = |rows: &mut Vec<Row>, col: &mut usize| {
        let mut row = Row::new();
        if indent > 0 {
            row.push(cell(&" ".repeat(indent), Style::Plain));
        }
        rows.push(row);
        *col = indent;
    };
    let first = |rows: &Vec<Row>| rows.len() == 1;
    for item in items {
        match item {
            Item::Break => new_row(&mut rows, &mut col),
            Item::Cell(mut c) => {
                let start = if first(&rows) { 0 } else { indent };
                if col + c.width > width && col > start {
                    new_row(&mut rows, &mut col);
                }
                let start = if first(&rows) { 0 } else { indent };
                if start + c.width > width {
                    c.text = "?".into();
                    c.width = 1;
                }
                col += c.width;
                if let Some(row) = rows.last_mut() {
                    row.push(c);
                }
            }
        }
    }
    rows
}

/// What the live part of the screen shows: the start of a line printed
/// above the box, the box, and the status line.
pub struct View<'a> {
    /// What was printed after the last newline.
    pub tail: &'a [(Style, String)],
    pub prompt: &'a str,
    pub prompt_style: Style,
    pub input: &'a Input,
    pub status: &'a str,
}

/// The rows of `view` on a screen `width` wide and `height` high. When they
/// don't fit, the bottom ones are kept, and always the cursor's.
pub fn frame(view: &View, width: usize, height: usize) -> Vec<Row> {
    let width = width.max(1);
    let mut rows = Vec::new();
    if !view.tail.is_empty() {
        let items = view
            .tail
            .iter()
            .flat_map(|(style, text)| cells(text, *style, false))
            .collect();
        rows.extend(wrap(items, width, 0));
    }
    let boxed = width >= 5;
    let inner = if boxed { width - 4 } else { width };
    let content = text_rows(view, inner);
    if boxed {
        let line = |left: &str, right: &str| {
            let text = format!("{left}{}{right}", "─".repeat(width - 2));
            vec![cell(&text, Style::Border)]
        };
        rows.push(line("╭", "╮"));
        for mut row in content {
            let used: usize = row.iter().map(|c| c.width).sum();
            row.insert(0, cell("│ ", Style::Border));
            row.push(cell(&" ".repeat(inner.saturating_sub(used)), Style::Plain));
            row.push(cell(" │", Style::Border));
            rows.push(row);
        }
        rows.push(line("╰", "╯"));
    } else {
        rows.extend(content);
    }
    rows.push(status(view.status, width));
    let cursor = rows
        .iter()
        .position(|r| r.iter().any(|c| c.cursor))
        .unwrap_or(0);
    let height = height.max(1);
    let mut start = rows.len().saturating_sub(height);
    if cursor < start {
        start = cursor;
    }
    rows.truncate(start + height);
    rows.drain(..start);
    rows
}

/// The prompt and the text you type, with the cursor, in rows `width`
/// wide. Rows after the first line up under the text, if the prompt is
/// short enough.
fn text_rows(view: &View, width: usize) -> Vec<Row> {
    let mut items = cells(view.prompt, view.prompt_style, false);
    let prompt: usize = items
        .iter()
        .map(|i| match i {
            Item::Cell(c) => c.width,
            Item::Break => 0,
        })
        .sum();
    let text = view.input.text();
    let at = view.input.cursor();
    let mut cursor = Cell {
        cursor: true,
        ..cell(" ", Style::Plain)
    };
    for (from, to) in clusters(text) {
        let cluster = &text[from..to];
        if from == at {
            if cluster == "\n" {
                items.push(Item::Cell(cursor.clone()));
            } else {
                cursor = Cell {
                    cursor: true,
                    ..cell(&shown(cluster), Style::Plain)
                };
                items.push(Item::Cell(cursor.clone()));
                continue;
            }
        }
        items.extend(cells(cluster, Style::Plain, true));
    }
    if at == text.len() {
        items.push(Item::Cell(cursor));
    }
    let indent = if prompt * 3 <= width { prompt } else { 0 };
    wrap(items, width, indent)
}

/// The status line: `text`, dim. When it is too wide, its start is cut:
/// its end says what happens now.
fn status(text: &str, width: usize) -> Row {
    let mut row: Row = cells(text, Style::Dim, false)
        .into_iter()
        .filter_map(|item| match item {
            Item::Cell(c) => Some(c),
            Item::Break => None,
        })
        .collect();
    let mut used: usize = row.iter().map(|c| c.width).sum();
    if used <= width {
        return row;
    }
    let mut cut = 0;
    while cut < row.len() && used + 1 > width {
        used -= row[cut].width;
        cut += 1;
    }
    row.drain(..cut);
    if used < width {
        row.insert(0, cell("…", Style::Dim));
    }
    row
}

/// The text of `row`, without its look.
pub fn plain(row: &Row) -> String {
    row.iter().map(|c| c.text.as_str()).collect()
}

/// `row` as the bytes that draw it, its look reset at its end.
pub fn render(row: &Row, colors: Colors) -> String {
    let mut out = String::new();
    let mut on = String::new();
    for c in row {
        let mut codes: Vec<String> = colors.sgr(c.style).into_iter().collect();
        if c.cursor {
            codes.push("7".into());
        }
        let look = if codes.is_empty() {
            String::new()
        } else {
            format!("\x1b[{}m", codes.join(";"))
        };
        if look != on {
            if !on.is_empty() {
                out.push_str("\x1b[0m");
            }
            out.push_str(&look);
            on = look;
        }
        out.push_str(&c.text);
    }
    if !on.is_empty() {
        out.push_str("\x1b[0m");
    }
    out
}

/// A line printed above the box: `spans`, escaped, as the bytes that draw
/// them. A newline in them is escaped too.
pub fn line(spans: &[(Style, String)], colors: Colors) -> String {
    let row: Row = spans
        .iter()
        .flat_map(|(style, text)| cells(text, *style, false))
        .filter_map(|item| match item {
            Item::Cell(c) => Some(c),
            Item::Break => None,
        })
        .collect();
    render(&row, colors)
}

/// The rows `spans` take on a screen `width` wide.
pub fn rows(spans: &[(Style, String)], width: usize) -> Vec<Row> {
    let items = spans
        .iter()
        .flat_map(|(style, text)| cells(text, *style, false))
        .collect();
    wrap(items, width, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::Key;

    fn input(text: &str, left: usize) -> Input {
        let mut i = Input::default();
        i.set(text);
        for _ in 0..left {
            i.key(Key::Left);
        }
        i
    }

    /// The rows, with the cursor as a block, or its cell in brackets.
    fn texts(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| {
                r.iter()
                    .map(|c| {
                        if c.cursor && c.text == " " {
                            "█".to_string()
                        } else if c.cursor {
                            format!("[{}]", c.text)
                        } else {
                            c.text.clone()
                        }
                    })
                    .collect()
            })
            .collect()
    }

    fn view<'a>(input: &'a Input, status: &'a str) -> View<'a> {
        View {
            tail: &[],
            prompt: "> ",
            prompt_style: Style::Plain,
            input,
            status,
        }
    }

    #[test]
    fn the_empty_box() {
        let i = Input::default();
        let rows = frame(&view(&i, "~/app · conv_1 · idle"), 20, 10);
        assert_eq!(
            texts(&rows),
            [
                "╭──────────────────╮",
                "│ > █              │",
                "╰──────────────────╯",
                "…app · conv_1 · idle",
            ]
        );
        assert!(
            rows.iter()
                .all(|r| r.iter().map(|c| c.width).sum::<usize>() <= 20)
        );
    }

    #[test]
    fn a_long_line_wraps_under_the_text_and_the_box_grows() {
        let i = input("one two three four", 0);
        let rows = frame(&view(&i, ""), 14, 10);
        assert_eq!(
            texts(&rows),
            [
                "╭────────────╮",
                "│ > one two  │",
                "│   three fo │",
                "│   ur█      │",
                "╰────────────╯",
                "",
            ]
        );
    }

    #[test]
    fn newlines_break_rows_and_the_cursor_can_sit_on_one() {
        let i = input("ab\ncd", 3);
        assert_eq!(
            texts(&frame(&view(&i, ""), 12, 10))[1..4],
            ["│ > ab█    │", "│   cd     │", "╰──────────╯"]
        );
    }

    #[test]
    fn wide_characters_and_marks_keep_the_columns_right() {
        // A wide character that does not fit goes to the next row whole.
        let i = input("中文中文e\u{301}", 1);
        let rows = frame(&view(&i, ""), 12, 10);
        assert_eq!(
            texts(&rows)[1..4],
            ["│ > 中文中 │", "│   文[e\u{301}]    │", "╰──────────╯"]
        );
        for row in &rows {
            let width: usize = row.iter().map(|c| c.width).sum();
            assert!(width == 12 || row.is_empty(), "{row:?}");
        }
        // An emoji with a variation selector, and two joined: one cell each.
        for (text, width) in [("❤\u{fe0f}", 2), ("👨\u{200d}👩", 2), ("中", 2)] {
            let i = input(text, 1);
            let rows = frame(&view(&i, ""), 12, 10);
            let cell = rows[1].iter().find(|c| c.cursor).unwrap();
            assert_eq!((cell.text.as_str(), cell.width), (text, width));
        }
    }

    #[test]
    fn what_could_take_over_the_terminal_is_shown_escaped() {
        let mut i = Input::default();
        i.key(Key::Paste("a\tb".into()));
        let tail = [(Style::Plain, "\x1b[2J\r\u{202e}x".to_string())];
        let v = View {
            tail: &tail,
            prompt: "\x07? ",
            ..view(&i, "s\x1b]0;t\x07")
        };
        assert_eq!(
            texts(&frame(&v, 40, 10)),
            [
                "\\x1b[2J\\x0d\\u{202e}x",
                "╭──────────────────────────────────────╮",
                "│ \\x07? a    b█                        │",
                "╰──────────────────────────────────────╯",
                "s\\x1b]0;t\\x07",
            ]
        );
        assert_eq!(
            line(&[(Style::Plain, "\x1b[31mred\n".into())], Colors::None),
            "\\x1b[31mred\\x0a"
        );
    }

    #[test]
    fn a_narrow_or_short_screen_does_not_panic_and_keeps_the_cursor() {
        let i = input("中文 and some more text", 0);
        for width in 0..12 {
            for height in 0..8 {
                let rows = frame(&view(&i, "status"), width, height);
                assert!(rows.len() <= height.max(1), "{width}x{height}");
                assert!(rows.iter().any(|r| r.iter().any(|c| c.cursor)));
                for row in &rows {
                    let used: usize = row.iter().map(|c| c.width).sum();
                    assert!(used <= width.max(1), "{width}x{height}: {row:?}");
                }
            }
        }
        // Too short for the whole box: the bottom, with the cursor.
        assert_eq!(
            texts(&frame(&view(&i, "s"), 12, 2)),
            ["│    text█ │", "╰──────────╯"]
        );
    }

    #[test]
    fn colours_by_what_the_terminal_has() {
        let row = vec![
            cell("a", Style::Plain),
            cell("b", Style::Dim),
            Cell {
                cursor: true,
                ..cell(" ", Style::Plain)
            },
        ];
        assert_eq!(
            render(&row, Colors::True),
            "a\x1b[38;2;138;138;138mb\x1b[0m\x1b[7m \x1b[0m"
        );
        assert_eq!(
            render(&row, Colors::Indexed),
            "a\x1b[38;5;245mb\x1b[0m\x1b[7m \x1b[0m"
        );
        assert_eq!(render(&row, Colors::None), "ab\x1b[7m \x1b[0m");
        assert_eq!(
            Colors::from_vars(Some("1"), Some("truecolor")),
            Colors::None
        );
        assert_eq!(Colors::from_vars(Some(""), Some("truecolor")), Colors::True);
        assert_eq!(Colors::from_vars(None, Some("24bit")), Colors::True);
        assert_eq!(Colors::from_vars(None, None), Colors::Indexed);
    }

    #[test]
    fn the_title_goes_from_green_through_teal_to_blue() {
        let title = gradient("eft");
        assert_eq!(
            title,
            [
                (Style::Rgb(152, 230, 140), "e".into()),
                (Style::Rgb(64, 200, 180), "f".into()),
                (Style::Rgb(90, 150, 245), "t".into()),
            ]
        );
        let idx: Vec<u8> = title
            .iter()
            .filter_map(|(s, _)| s.rgb())
            .map(|(r, g, b)| indexed(r, g, b))
            .collect();
        assert_eq!(idx, [114, 79, 69]);
        assert_eq!(indexed(138, 138, 138), 245);
    }

    #[test]
    fn a_long_tail_takes_several_rows() {
        let tail = [(Style::Dim, "abcdefghij".to_string())];
        assert_eq!(
            rows(&tail, 4).iter().map(plain).collect::<Vec<_>>(),
            ["abcd", "efgh", "ij"]
        );
    }
}
