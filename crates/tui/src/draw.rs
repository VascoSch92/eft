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
    /// What you sent.
    You,
    /// An ask.
    Ask,
    /// An error or a warning.
    Error,
    /// Bold, in the terminal's own colour.
    Bold,
    /// Italic, in the terminal's own colour.
    Italic,
    /// Struck through, in the terminal's own colour.
    Strike,
    /// Underlined, in the terminal's own colour: a link's text.
    Link,
    /// Code.
    Code,
    /// Math.
    Math,
    /// A colour of its own, as the title's.
    Rgb(u8, u8, u8),
}

impl Style {
    pub(crate) fn rgb(self) -> Option<(u8, u8, u8)> {
        match self {
            Style::Plain | Style::Bold | Style::Italic | Style::Strike | Style::Link => None,
            Style::Code => Some((86, 182, 194)),
            Style::Math => Some((152, 195, 121)),
            Style::Dim => Some((138, 138, 138)),
            Style::Border => Some((98, 98, 98)),
            Style::You => Some((198, 120, 221)),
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

    /// The SGR parameters that give `style`, or nothing. Bold, italic,
    /// struck and underlined are not colours, so they are given whatever
    /// the colours are.
    fn sgr(self, style: Style) -> Option<String> {
        match style {
            Style::Bold => return Some("1".into()),
            Style::Italic => return Some("3".into()),
            Style::Strike => return Some("9".into()),
            Style::Link => return Some("4".into()),
            _ => {}
        }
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

/// `text` with a gradient in the pinks of the axolotl of `eft` alone: its
/// gills, its eyelids, its skin.
pub fn gradient(text: &str) -> Vec<(Style, String)> {
    const STOPS: [(f32, f32, f32); 3] = [(214., 84., 128.), (226., 136., 164.), (250., 178., 200.)];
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
    /// It is in what the mouse selected.
    pub selected: bool,
}

pub type Row = Vec<Cell>;

/// What [`cells`] makes: a cell, or a line break.
enum Item {
    Cell(Cell),
    Break,
}

/// `c` escaped, if it could take over the terminal: a control character, or
/// one that changes the direction of text.
pub fn escaped(c: char) -> Option<String> {
    match c {
        c if c.is_control() => Some(format!("\\x{:02x}", c as u32)),
        '\u{061c}'
        | '\u{200e}'
        | '\u{200f}'
        | '\u{202a}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}' => Some(format!("\\u{{{:04x}}}", c as u32)),
        _ => None,
    }
}

/// How a cluster is shown: escaped, and a tab as four spaces. Nothing in it
/// can move the cursor or change how text looks.
pub fn shown(cluster: &str) -> String {
    let mut out = String::new();
    for c in cluster.chars() {
        match escaped(c) {
            _ if c == '\t' => out.push_str("    "),
            Some(escaped) => out.push_str(&escaped),
            None => out.push(c),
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

/// `spans` on one row, cut with `…` where the screen ends.
pub fn one_row(spans: &Spans, width: usize) -> Row {
    let mut row: Row = line(spans).collect();
    let mut used: usize = row.iter().map(|c| c.width).sum();
    if used <= width {
        return row;
    }
    while used + 1 > width {
        let Some(c) = row.pop() else {
            return row;
        };
        used -= c.width;
    }
    row.push(cell("…", Style::Dim));
    row
}

/// The cells of `text`, a cluster each, escaped: as a row holds text, so
/// that each column is a cell of its own.
pub(crate) fn text_cells(text: &str, style: Style) -> Vec<Cell> {
    line(&[(style, text.to_string())]).collect()
}

pub(crate) fn cell(text: &str, style: Style) -> Cell {
    Cell {
        text: text.to_string(),
        width: text.width(),
        style,
        cursor: false,
        selected: false,
    }
}

/// `cells` in rows at most `width` wide, broken anywhere, so that nothing
/// is left out. Rows after the first start with `indent` spaces.
pub(crate) fn wrap_cells(cells: Vec<Cell>, width: usize, indent: usize) -> Vec<Row> {
    wrap(cells.into_iter().map(Item::Cell).collect(), width, indent)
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

/// What the live part of the screen shows: an empty row, what goes on, the
/// box, the status line, and the menu of commands while there is one.
pub struct View<'a> {
    pub prompt: &'a str,
    pub prompt_style: Style,
    pub input: &'a Input,
    /// What goes on, just above the box; it has no row when empty.
    pub doing: &'a str,
    pub status: &'a str,
}

/// The rows of `view` on a screen `width` wide and `height` high. When they
/// don't fit, the bottom ones are kept, and always the cursor's.
pub fn frame(view: &View, width: usize, height: usize) -> Vec<Row> {
    let width = width.max(1);
    // What is printed does not touch the box.
    let mut rows = vec![Row::new()];
    if !view.doing.is_empty() {
        // In line with what is printed.
        let doing = format!(" {}", view.doing);
        rows.push(one_row(&vec![(Style::Dim, doing)], width));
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
    let room = height.saturating_sub(rows.len());
    rows.extend(menu(view.input, width, room));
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
pub fn text_rows(view: &View, width: usize) -> Vec<Row> {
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

/// The menu of commands, if there is one, in at most `room` rows: always
/// the chosen one, and under them the keys, if there is room.
fn menu(input: &Input, width: usize, room: usize) -> Vec<Row> {
    let (items, chosen) = input.menu();
    if items.is_empty() || room == 0 {
        return Vec::new();
    }
    // As wide as the widest command of its level, so nothing moves while
    // you type.
    let wide = input.level().map(|(name, _)| name.width()).max();
    let wide = wide.unwrap_or(0);
    let row = |text: &str, style| -> Row {
        let mut used = 0;
        line(&[(style, text.to_string())])
            .take_while(|c| {
                used += c.width;
                used <= width
            })
            .collect()
    };
    let mut rows: Vec<Row> = items
        .iter()
        .enumerate()
        .skip((chosen + 1).saturating_sub(room))
        .take(room)
        .map(|(k, (name, what))| {
            let style = if k == chosen { Style::Bold } else { Style::Dim };
            let gap = " ".repeat(wide.saturating_sub(name.width()));
            row(&format!(" {name}{gap}  ·  {what}"), style)
        })
        .collect();
    if rows.len() < room {
        let keys = " ↑↓ to select  ·  tab to complete  ·  enter to run";
        rows.push(row(keys, Style::Dim));
    }
    rows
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
        if c.cursor || c.selected {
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

/// `rows` as text with their look, for snapshot tests. Cells that look the
/// same are in `[tag|…]`, as `[b|bold]`, `[c|code]` or `[d,sel|dim and
/// selected]`, and plain ones as they are. The cursor is `█` on a space,
/// or its cell in `[…]`. Each row ends with `┊`, as far after column
/// `width` as the longest tags of the rows push it, so that it lines up
/// and padding shows; a row too wide says by how much.
#[doc(hidden)]
pub fn snapshot(rows: &[Row], width: usize) -> String {
    let tag = |c: &Cell| {
        let style = match c.style {
            Style::Plain => None,
            Style::Dim => Some("d".to_string()),
            Style::Bold => Some("b".into()),
            Style::Italic => Some("i".into()),
            Style::Strike => Some("s".into()),
            Style::Link => Some("l".into()),
            Style::Code => Some("c".into()),
            Style::Math => Some("m".into()),
            Style::Border => Some("border".into()),
            Style::You => Some("you".into()),
            Style::Ask => Some("ask".into()),
            Style::Error => Some("error".into()),
            Style::Rgb(r, g, b) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
        };
        let parts: Vec<String> = style
            .into_iter()
            .chain(c.selected.then(|| "sel".into()))
            .collect();
        parts.join(",")
    };
    // Each row's text and tags, and how wide its cells are.
    let mut lines = Vec::new();
    for row in rows {
        let mut out = String::new();
        let mut k = 0;
        while k < row.len() {
            let c = &row[k];
            if c.cursor {
                match c.text.as_str() {
                    " " => out.push('█'),
                    text => {
                        let _ = write!(out, "[{text}]");
                    }
                }
                k += 1;
                continue;
            }
            let look = tag(c);
            let end = (k..row.len())
                .find(|&j| row[j].cursor || tag(&row[j]) != look)
                .unwrap_or(row.len());
            let text: String = row[k..end].iter().map(|c| c.text.as_str()).collect();
            match look.as_str() {
                "" => out.push_str(&text),
                look => {
                    let _ = write!(out, "[{look}|{text}]");
                }
            }
            k = end;
        }
        let used: usize = row.iter().map(|c| c.width).sum();
        lines.push((out, used));
    }
    // Tags and the cursor's brackets take columns the cells don't.
    let edge = lines
        .iter()
        .map(|(text, used)| width + text.width().saturating_sub(*used))
        .max()
        .unwrap_or(width);
    let mut out = String::new();
    for (text, used) in lines {
        out.push_str(&text);
        out.push_str(&" ".repeat(edge.saturating_sub(text.width())));
        out.push('┊');
        if used > width {
            let _ = write!(out, " {} too wide", used - width);
        }
        out.push('\n');
    }
    out
}

/// The cells of a line printed above the box: `spans`, escaped. A
/// newline in them is escaped too.
fn line(spans: &[(Style, String)]) -> impl Iterator<Item = Cell> {
    spans
        .iter()
        .flat_map(|(style, text)| cells(text, *style, false))
        .filter_map(|item| match item {
            Item::Cell(c) => Some(c),
            Item::Break => None,
        })
}

fn space(c: &Cell) -> bool {
    c.text.chars().all(|ch| ch == ' ')
}

/// How wide the spaces are that `spans` start with.
fn indentation(spans: &[(Style, String)]) -> usize {
    line(spans).take_while(space).map(|c| c.width).sum()
}

/// The rows a line printed above the box takes on a screen `width` wide,
/// when its first row starts `first` columns in and the rows after it
/// `rest`. The rows don't hold those columns: [`indented`] adds them.
/// With them, how wide the spaces at the line's end are that had no room.
///
/// The line is broken between words, and the spaces it is broken at are
/// left out. A word too long for a row starts a row and is cut. So the
/// rows before the last don't change when the line gets longer.
pub(crate) fn flow(
    spans: &[(Style, String)],
    width: usize,
    first: usize,
    rest: usize,
) -> (Vec<Row>, usize) {
    let room = |indent: usize| width.saturating_sub(indent).max(1);
    let wide = |cells: &[Cell]| cells.iter().map(|c| c.width).sum::<usize>();
    let mut rows = vec![Row::new()];
    // How wide the last row is, and how much room it has.
    let (mut used, mut room_now) = (0, room(first));
    let mut gap: Vec<Cell> = Vec::new();
    let mut cells = line(spans).peekable();
    while let Some(c) = cells.next() {
        if space(&c) {
            gap.push(c);
            continue;
        }
        let mut word = vec![c];
        while let Some(c) = cells.next_if(|c| !space(c)) {
            word.push(c);
        }
        // The spaces a line starts with are its indentation: they stay.
        let started = used > 0 || rows.len() > 1;
        if started && used + wide(&gap) + wide(&word) > room_now {
            rows.push(Row::new());
            (used, room_now) = (0, room(rest));
            gap.clear();
        }
        for mut c in gap.drain(..).chain(word) {
            if used + c.width > room_now && used > 0 {
                rows.push(Row::new());
                (used, room_now) = (0, room(rest));
            }
            if c.width > room_now {
                c.text = "?".into();
                c.width = 1;
            }
            used += c.width;
            if let Some(row) = rows.last_mut() {
                row.push(c);
            }
        }
    }
    let mut left = 0;
    for c in gap {
        if left == 0 && used + c.width <= room_now {
            used += c.width;
            if let Some(row) = rows.last_mut() {
                row.push(c);
            }
        } else {
            left += c.width;
        }
    }
    (rows, left)
}

/// `row`, `by` columns in. An empty row stays empty.
fn indented(mut row: Row, by: usize) -> Row {
    if by > 0 && !row.is_empty() {
        row.splice(0..0, text_cells(&" ".repeat(by), Style::Plain));
    }
    row
}

/// `rows`, a name and what it means each, in two columns and a frame with
/// `title` in it, no wider than they need. What does not fit its column is
/// broken between words. On a screen too narrow for columns there is no
/// frame, and each is a line.
pub fn table(title: &str, rows: &[(&str, &str)], width: usize) -> Vec<Row> {
    let wide = |text: &str| line(&[(Style::Plain, text.into())]).map(|c| c.width).sum();
    let margin = margin(width);
    let left: usize = rows.iter().map(|(name, _)| wide(name)).max().unwrap_or(0);
    let right: usize = rows.iter().map(|(_, what)| wide(what)).max().unwrap_or(0);
    // The frame, its spaces, and two between the columns.
    let room = width.saturating_sub(margin + left + 6);
    if room < right.min(20) || room == 0 {
        let one = |(name, what): &(&str, &str)| {
            let mut line = Line::default();
            let mut rows = line.push(Style::Code, name, width);
            rows.extend(line.push(Style::Plain, &format!("  {what}"), width));
            rows.extend(line.end(width));
            rows
        };
        return rows.iter().flat_map(one).collect();
    }
    let right = right.min(room).max(wide(title).saturating_sub(left));
    let inner = left + 2 + right;
    let pad = |n: usize| text_cells(&" ".repeat(n), Style::Plain);
    let mut top = text_cells("╭ ", Style::Border);
    top.extend(line(&[(Style::Bold, title.into())]));
    let rest = (inner + 2).saturating_sub(wide(title) + 2);
    top.extend(text_cells(
        &format!(" {}╮", "─".repeat(rest)),
        Style::Border,
    ));
    let mut out = vec![top];
    for (name, what) in rows {
        let (whats, _) = flow(&[(Style::Plain, what.to_string())], right, 0, 0);
        for (k, what) in whats.into_iter().enumerate() {
            let name = if k == 0 { name } else { "" };
            let used: usize = what.iter().map(|c| c.width).sum();
            let mut row = text_cells("│ ", Style::Border);
            row.extend(line(&[(Style::Code, name.to_string())]));
            row.extend(pad(left - wide(name) + 2));
            row.extend(what);
            row.extend(pad(right.saturating_sub(used)));
            row.extend(text_cells(" │", Style::Border));
            out.push(row);
        }
    }
    let bottom = format!("╰{}╯", "─".repeat(inner + 2));
    out.push(text_cells(&bottom, Style::Border));
    out.into_iter().map(|row| indented(row, margin)).collect()
}

/// Text in styles, as a cell of a [`Grid`] holds.
pub type Spans = Vec<(Style, String)>;

/// How a column of a [`Grid`] lines up its cells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
}

/// A table, as Markdown writes one: a header, and rows of as many cells.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grid {
    pub header: Vec<Spans>,
    pub align: Vec<Align>,
    pub rows: Vec<Vec<Spans>>,
}

/// The narrowest a column is made to fit the screen, if it is wider.
const NARROW: usize = 8;

/// The rows of `grid` on a screen `width` wide: in a frame, the header
/// bold and ruled off, each column as wide as its widest cell, the widest
/// made narrower to fit, and cells too long broken between words. When
/// even that does not fit, each row is a list of its cells, by name.
pub fn grid(grid: &Grid, width: usize) -> Vec<Row> {
    let wide = |spans: &Spans| line(spans).map(|c| c.width).sum::<usize>();
    let all = || std::iter::once(&grid.header).chain(&grid.rows);
    let cols = grid.header.len();
    let mut widths: Vec<usize> = (0..cols)
        .map(|k| {
            all()
                .filter_map(|row| row.get(k))
                .map(wide)
                .max()
                .unwrap_or(0)
                .max(1)
        })
        .collect();
    // A margin on each side, a bar before each column and after the
    // last, and a space on each side of a cell.
    let room = width.saturating_sub(2 * margin(width) + 1 + 3 * cols);
    let least: usize = widths.iter().map(|w| *w.min(&NARROW)).sum();
    if cols == 0 || least > room {
        return listed(grid, width);
    }
    while widths.iter().sum::<usize>() > room {
        let widest = (0..cols).max_by_key(|&k| widths[k]).unwrap_or(0);
        widths[widest] -= 1;
    }
    let rule = |left: &str, mid: &str, right: &str| {
        let parts: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        text_cells(&format!("{left}{}{right}", parts.join(mid)), Style::Border)
    };
    // A row of cells, as many rows as its longest cell takes.
    let cells = |row: &[Spans], bold: bool| -> Vec<Row> {
        let flowed: Vec<Vec<Row>> = (0..cols)
            .map(|k| {
                let mut spans = row.get(k).cloned().unwrap_or_default();
                if bold {
                    for (style, _) in &mut spans {
                        if *style == Style::Plain {
                            *style = Style::Bold;
                        }
                    }
                }
                flow(&spans, widths[k], 0, 0).0
            })
            .collect();
        let tall = flowed.iter().map(Vec::len).max().unwrap_or(1).max(1);
        let pad = |n: usize| text_cells(&" ".repeat(n), Style::Plain);
        (0..tall)
            .map(|r| {
                let mut out = vec![cell("│", Style::Border)];
                for (k, rows) in flowed.iter().enumerate() {
                    let text = rows.get(r).cloned().unwrap_or_default();
                    let left = widths[k].saturating_sub(text.iter().map(|c| c.width).sum());
                    let before = match grid.align.get(k).copied().unwrap_or_default() {
                        Align::Left => 0,
                        Align::Center => left / 2,
                        Align::Right => left,
                    };
                    out.extend(pad(1 + before));
                    out.extend(text);
                    out.extend(pad(left - before + 1));
                    out.push(cell("│", Style::Border));
                }
                out
            })
            .collect()
    };
    let body: Vec<Vec<Row>> = grid.rows.iter().map(|row| cells(row, false)).collect();
    // Rows of more than one row each are ruled off from each other.
    let ruled = body.iter().any(|rows| rows.len() > 1);
    let mut out = vec![rule("╭", "┬", "╮")];
    out.extend(cells(&grid.header, true));
    out.push(rule("├", "┼", "┤"));
    for (k, rows) in body.into_iter().enumerate() {
        if ruled && k > 0 {
            out.push(rule("├", "┼", "┤"));
        }
        out.extend(rows);
    }
    out.push(rule("╰", "┴", "╯"));
    out.into_iter()
        .map(|row| indented(row, margin(width)))
        .collect()
}

/// The rows of `grid` with no frame, for a screen too narrow for its
/// columns: each row a line for each cell, after its column's name, and
/// an empty row between them. With no rows, the names on a line.
fn listed(grid: &Grid, width: usize) -> Vec<Row> {
    let mut out = Vec::new();
    if grid.rows.is_empty() {
        let mut line = Line::default();
        for (k, name) in grid.header.iter().enumerate() {
            if k > 0 {
                out.extend(line.push(Style::Bold, " · ", width));
            }
            for (_, text) in name {
                out.extend(line.push(Style::Bold, text, width));
            }
        }
        out.extend(line.end(width));
        return out;
    }
    for (k, row) in grid.rows.iter().enumerate() {
        if k > 0 {
            out.push(Row::new());
        }
        for (name, spans) in grid.header.iter().zip(row) {
            let mut line = Line::default();
            for (_, text) in name {
                out.extend(line.push(Style::Bold, text, width));
            }
            out.extend(line.push(Style::Bold, ": ", width));
            line.lead();
            for (style, text) in spans {
                out.extend(line.push(*style, text, width));
            }
            out.extend(line.end(width));
        }
    }
    out
}

/// How far in what is printed above the box starts.
const MARGIN: usize = 1;

/// A line printed above the box that has not ended yet, as rows.
///
/// It starts [`MARGIN`] in. When it is too long for a row it is broken
/// between words, and its other rows start under its first word: as far
/// in as the line's own indentation, or as [`Line::lead`] said. The bars
/// of a lead, as a quote's `│`, go on in those rows.
#[derive(Default)]
pub struct Line {
    /// What of the line is in no row above yet: its last row.
    tail: Vec<(Style, String)>,
    /// How far in from the margin its rows after the first start, once
    /// `lead` or the first break said so.
    hang: Option<usize>,
    /// What its rows after the first start with, after the margin, once
    /// `lead` said so: the lead, with spaces for all but its bars.
    under: Row,
    /// The tail is not the line's first row.
    broken: bool,
}

impl Line {
    /// Whether nothing of the line waits for the rest.
    pub fn is_empty(&self) -> bool {
        self.tail.is_empty()
    }

    /// Adds `text`, which has no newline, and returns the rows that are
    /// full now: they don't change any more.
    pub fn push(&mut self, style: Style, text: &str, width: usize) -> Vec<Row> {
        if !text.is_empty() {
            self.tail.push((style, text.to_string()));
        }
        let (first, rest) = self.indents(width);
        let (mut rows, left) = flow(&self.tail, width, first, rest);
        let Some(last) = rows.pop().filter(|_| !rows.is_empty()) else {
            return Vec::new();
        };
        self.tail = last.into_iter().map(|c| (c.style, c.text)).collect();
        if left > 0 {
            // The next word still starts a row of its own.
            self.tail.push((Style::Plain, " ".repeat(left)));
        }
        let rows = self.set_in(rows, first, rest, width);
        self.hang = Some(rest.saturating_sub(margin(width)));
        self.broken = true;
        rows
    }

    /// What the line holds so far is its start: its other rows start
    /// under what comes next.
    pub fn lead(&mut self) {
        if !self.broken {
            self.hang = Some(line(&self.tail).map(|c| c.width).sum());
            let bar = |c: Cell| {
                if c.text == "│" {
                    c
                } else {
                    cell(&" ".repeat(c.width), Style::Plain)
                }
            };
            self.under = line(&self.tail).map(bar).collect();
        }
    }

    /// The rows the line has now.
    pub fn rows(&self, width: usize) -> Vec<Row> {
        let (first, rest) = self.indents(width);
        self.set_in(flow(&self.tail, width, first, rest).0, first, rest, width)
    }

    /// How many columns the line's last row has left, short of a margin
    /// on the right as wide as the one on the left.
    pub fn room(&self, width: usize) -> usize {
        let (first, _) = self.indents(width);
        let used: usize = line(&self.tail).map(|c| c.width).sum();
        width.saturating_sub(first + used + margin(width))
    }

    /// Ends the line: its rows, after which it is empty.
    pub fn end(&mut self, width: usize) -> Vec<Row> {
        let rows = self.rows(width);
        *self = Line::default();
        rows
    }

    /// How far in the tail's first row starts, and its rows after that.
    fn indents(&self, width: usize) -> (usize, usize) {
        let margin = margin(width);
        let hang = self.hang.unwrap_or_else(|| indentation(&self.tail));
        // Not so far in that half the screen is lost.
        let rest = if (margin + hang) * 2 > width {
            margin
        } else {
            margin + hang
        };
        (if self.broken { rest } else { margin }, rest)
    }

    /// `rows`, of the tail, set in: the line's first row `first` columns
    /// in, and its other rows `rest`, under the bars of its lead if it has
    /// any and they have room.
    fn set_in(&self, rows: Vec<Row>, first: usize, rest: usize, width: usize) -> Vec<Row> {
        let bars = rest > margin(width) && self.under.iter().any(|c| c.text == "│");
        rows.into_iter()
            .enumerate()
            .map(|(k, row)| {
                let under = k > 0 || self.broken;
                if under && bars && !row.is_empty() {
                    let mut out = indented(self.under.clone(), margin(width));
                    out.extend(row);
                    return out;
                }
                indented(row, if k == 0 { first } else { rest })
            })
            .collect()
    }
}

/// The margin on a screen `width` wide: none on one too narrow for it.
pub(crate) fn margin(width: usize) -> usize {
    if width < 8 { 0 } else { MARGIN }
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
            prompt: "❯ ",
            prompt_style: Style::Plain,
            input,
            doing: "",
            status,
        }
    }

    #[test]
    fn a_snapshot_shows_the_look_the_cursor_and_a_row_too_wide() {
        let mut row = text_cells("ab", Style::Bold);
        row.push(Cell {
            cursor: true,
            ..cell("c", Style::Plain)
        });
        let rows = [row, text_cells("toolong", Style::Plain)];
        assert_eq!(snapshot(&rows, 4), "[b|ab][c] ┊\ntoolong   ┊ 3 too wide\n");
    }

    #[test]
    fn the_empty_box() {
        let i = Input::default();
        let rows = frame(&view(&i, "~/app · conv_1 · idle"), 20, 10);
        assert_eq!(
            texts(&rows),
            [
                "",
                "╭──────────────────╮",
                "│ ❯ █              │",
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
    fn what_goes_on_is_just_above_the_box_and_goes_first_without_room() {
        let i = Input::default();
        let v = View {
            doing: "⠹ 12s",
            ..view(&i, "idle")
        };
        let whole = [
            "",
            " ⠹ 12s",
            "╭──────────╮",
            "│ ❯ █      │",
            "╰──────────╯",
            "idle",
        ];
        assert_eq!(texts(&frame(&v, 12, 10)), whole);
        assert_eq!(texts(&frame(&v, 12, 4)), whole[2..]);
        assert_eq!(texts(&frame(&v, 5, 10))[1], " ⠹ 1…");
    }

    #[test]
    fn a_long_line_wraps_under_the_text_and_the_box_grows() {
        let i = input("one two three four", 0);
        let rows = frame(&view(&i, ""), 14, 10);
        assert_eq!(
            texts(&rows),
            [
                "",
                "╭────────────╮",
                "│ ❯ one two  │",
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
            texts(&frame(&view(&i, ""), 12, 10))[2..5],
            ["│ ❯ ab█    │", "│   cd     │", "╰──────────╯"]
        );
    }

    #[test]
    fn wide_characters_and_marks_keep_the_columns_right() {
        // A wide character that does not fit goes to the next row whole.
        let i = input("中文中文e\u{301}", 1);
        let rows = frame(&view(&i, ""), 12, 10);
        assert_eq!(
            texts(&rows)[2..5],
            ["│ ❯ 中文中 │", "│   文[e\u{301}]    │", "╰──────────╯"]
        );
        for row in &rows {
            let width: usize = row.iter().map(|c| c.width).sum();
            assert!(width == 12 || row.is_empty(), "{row:?}");
        }
        // An emoji with a variation selector, and two joined: one cell each.
        for (text, width) in [("❤\u{fe0f}", 2), ("👨\u{200d}👩", 2), ("中", 2)] {
            let i = input(text, 1);
            let rows = frame(&view(&i, ""), 12, 10);
            let cell = rows[2].iter().find(|c| c.cursor).unwrap();
            assert_eq!((cell.text.as_str(), cell.width), (text, width));
        }
    }

    #[test]
    fn what_could_take_over_the_terminal_is_shown_escaped() {
        let mut i = Input::default();
        i.key(Key::Paste("a\tb".into()));
        let v = View {
            prompt: "\x07? ",
            ..view(&i, "s\x1b]0;t\x07")
        };
        assert_eq!(
            texts(&frame(&v, 40, 10)),
            [
                "",
                "╭──────────────────────────────────────╮",
                "│ \\x07? a    b█                        │",
                "╰──────────────────────────────────────╯",
                "s\\x1b]0;t\\x07",
            ]
        );
        let mut line = Line::default();
        line.push(Style::Plain, "\x1b[31mred\n", 40);
        assert_eq!(texts(&line.end(40)), [" \\x1b[31mred\\x0a"]);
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

    const MENU: &[crate::input::Command] =
        &[("/help", "Keys"), ("/no", "None"), ("/quit", "Leave")];

    #[test]
    fn the_menu_is_under_the_status_line_with_the_chosen_command_bold() {
        let mut i = input("/", 0);
        i.set_commands(MENU);
        i.key(Key::Down);
        let rows = frame(&view(&i, "idle"), 60, 20);
        assert_eq!(
            texts(&rows)[4..],
            [
                "idle",
                " /help  ·  Keys",
                " /no    ·  None",
                " /quit  ·  Leave",
                " ↑↓ to select  ·  tab to complete  ·  enter to run",
            ]
        );
        let style = |k: usize| rows[k][0].style;
        assert_eq!(
            [5, 6, 7, 8].map(style),
            [Style::Dim, Style::Bold, Style::Dim, Style::Dim]
        );
        // One command left keeps its columns; none, and no menu.
        for (text, under) in [
            ("/n", vec![" /no    ·  None"]),
            ("/x", vec![]),
            ("a/", vec![]),
        ] {
            i.set(text);
            let rows = texts(&frame(&view(&i, "idle"), 60, 20));
            assert_eq!(rows[5..].iter().take(1).collect::<Vec<_>>(), under);
        }
    }

    #[test]
    fn the_menu_takes_only_the_room_there_is_and_keeps_the_chosen_command() {
        let mut i = input("/", 0);
        i.set_commands(MENU);
        i.key(Key::Up);
        // The box as it is, then the last command alone.
        assert_eq!(
            texts(&frame(&view(&i, "s"), 12, 6)),
            [
                "",
                "╭──────────╮",
                "│ ❯ /█     │",
                "╰──────────╯",
                "s",
                " /quit  ·  L"
            ]
        );
        for width in 0..20 {
            for height in 0..12 {
                let rows = frame(&view(&i, "status"), width, height);
                assert!(rows.len() <= height.max(1), "{width}x{height}");
                assert!(rows.iter().any(|r| r.iter().any(|c| c.cursor)));
                for row in &rows {
                    let used: usize = row.iter().map(|c| c.width).sum();
                    assert!(used <= width.max(1), "{width}x{height}: {row:?}");
                }
            }
        }
    }

    const KEYS: &[(&str, &str)] = &[
        ("Enter", "Send the message"),
        ("中", "Two columns wide, and more words"),
    ];

    #[test]
    fn a_table_lines_up_its_columns_in_a_frame() {
        assert_eq!(
            texts(&table("help", KEYS, 80)),
            [
                " ╭ help ───────────────────────────────────╮",
                " │ Enter  Send the message                 │",
                " │ 中     Two columns wide, and more words │",
                " ╰─────────────────────────────────────────╯",
            ]
        );
        // With less room the second column is broken between words.
        assert_eq!(
            texts(&table("help", KEYS, 34)),
            [
                " ╭ help ─────────────────────────╮",
                " │ Enter  Send the message       │",
                " │ 中     Two columns wide, and  │",
                " │        more words             │",
                " ╰───────────────────────────────╯",
            ]
        );
        // With too little, there are no columns.
        assert_eq!(
            texts(&table("help", KEYS, 24)),
            [
                " Enter  Send the message",
                " 中  Two columns wide,",
                " and more words",
            ]
        );
    }

    #[test]
    fn a_table_is_never_wider_than_the_screen() {
        for width in 0..60 {
            let rows = table("help", KEYS, width);
            let wide = |r: &Row| r.iter().map(|c| c.width).sum::<usize>();
            for row in &rows {
                assert!(wide(row) <= width.max(1), "{width}: {row:?}");
            }
            if texts(&rows)[0].contains('╭') {
                assert!(rows.iter().all(|r| wide(r) == wide(&rows[0])), "{width}");
            }
        }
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
    fn the_title_goes_from_deep_to_light_pink() {
        let title = gradient("eft");
        assert_eq!(
            title,
            [
                (Style::Rgb(214, 84, 128), "e".into()),
                (Style::Rgb(226, 136, 164), "f".into()),
                (Style::Rgb(250, 178, 200), "t".into()),
            ]
        );
        let idx: Vec<u8> = title
            .iter()
            .filter_map(|(s, _)| s.rgb())
            .map(|(r, g, b)| indexed(r, g, b))
            .collect();
        assert_eq!(idx, [168, 175, 218]);
        assert_eq!(indexed(138, 138, 138), 245);
    }

    /// What printing `pieces` one after the other leaves on a screen
    /// `width` wide: the rows that went up, then those of the tail.
    fn printed(pieces: &[&str], width: usize, lead: Option<usize>) -> Vec<String> {
        let mut line = Line::default();
        let mut rows = Vec::new();
        for (k, piece) in pieces.iter().enumerate() {
            rows.extend(line.push(Style::Plain, piece, width));
            if lead == Some(k) {
                line.lead();
            }
        }
        rows.extend(line.end(width));
        rows.iter().map(plain).collect()
    }

    #[test]
    fn a_line_starts_a_column_in_and_is_broken_between_words() {
        assert_eq!(printed(&["one two"], 20, None), [" one two"]);
        assert_eq!(
            printed(&["one two three fourfivesixseven"], 10, None),
            [" one two", " three", " fourfives", " ixseven"]
        );
        // An empty line has no margin to show.
        assert_eq!(printed(&[""], 20, None), [""]);
        // Too narrow for a margin.
        assert_eq!(printed(&["one two"], 5, None), ["one", "two"]);
    }

    #[test]
    fn the_rows_after_the_first_start_under_the_lines_first_word() {
        // As far in as the line itself is.
        assert_eq!(
            printed(&["  one two three four"], 12, None),
            ["   one two", "   three", "   four"]
        );
        // Or as far as its lead goes.
        assert_eq!(
            printed(&["  • ", "one two three four"], 14, Some(0)),
            ["   • one two", "     three", "     four"]
        );
        // But not so far that half the screen is lost.
        assert_eq!(
            printed(&["        one two three"], 14, None),
            ["         one", " two three"]
        );
        // The bars of a lead go on in them, as a quote's.
        assert_eq!(
            printed(&["│ ", "  • ", "one two three four"], 14, Some(1)),
            [" │   • one two", " │     three", " │     four"]
        );
        // But not when they are too far in to.
        assert_eq!(
            printed(&["│     ", "one two three"], 12, Some(0)),
            [" │     one", " two three"]
        );
    }

    #[test]
    fn a_grid_fits_its_columns_to_the_screen() {
        let text = |t: &str| vec![(Style::Plain, t.to_string())];
        let g = Grid {
            header: vec![text("Name"), text("N"), text("What")],
            align: vec![Align::Left, Align::Right, Align::Center],
            rows: vec![
                vec![vec![(Style::Code, "a.rs".into())], text("10"), text("one")],
                vec![text("b"), text("2"), text("two words here")],
            ],
        };
        // As wide as the widest cells, when there is room.
        assert_eq!(
            texts(&grid(&g, 40)),
            [
                " ╭──────┬────┬────────────────╮",
                " │ Name │  N │      What      │",
                " ├──────┼────┼────────────────┤",
                " │ a.rs │ 10 │      one       │",
                " │ b    │  2 │ two words here │",
                " ╰──────┴────┴────────────────╯",
            ]
        );
        let rows = grid(&g, 40);
        let style = |row: usize, col: usize| rows[row][col].style;
        assert_eq!((style(1, 3), style(3, 3)), (Style::Bold, Style::Code));
        // A cell is a column, so a selection holds the columns dragged over.
        assert!(grid(&g, 28).iter().flatten().all(|c| c.width == 1));
        // The widest made narrower, its cells broken, and the rows ruled
        // off from each other.
        assert_eq!(
            texts(&grid(&g, 28)),
            [
                " ╭──────┬────┬────────────╮",
                " │ Name │  N │    What    │",
                " ├──────┼────┼────────────┤",
                " │ a.rs │ 10 │    one     │",
                " ├──────┼────┼────────────┤",
                " │ b    │  2 │ two words  │",
                " │      │    │    here    │",
                " ╰──────┴────┴────────────╯",
            ]
        );
        // With no room for the columns, a row is a list of its cells.
        assert_eq!(
            texts(&grid(&g, 20)),
            [
                " Name: a.rs",
                " N: 10",
                " What: one",
                "",
                " Name: b",
                " N: 2",
                " What: two words",
                "       here",
            ]
        );
    }

    #[test]
    fn a_grid_with_no_rows_shows_its_header_however_narrow() {
        let text = |t: &str| vec![(Style::Plain, t.to_string())];
        let g = Grid {
            header: vec![text("File"), text("Size")],
            align: vec![Align::Left, Align::Left],
            rows: vec![],
        };
        assert_eq!(texts(&grid(&g, 40))[1], " │ File │ Size │");
        assert_eq!(texts(&grid(&g, 12)), [" File · Size"]);
    }

    #[test]
    fn what_could_take_over_the_terminal_in_a_grid_is_shown_escaped() {
        let g = Grid {
            header: vec![vec![(Style::Plain, "\x1b[2Jh".into())]],
            align: vec![Align::Left],
            rows: vec![vec![vec![(Style::Plain, "\u{202e}x".into())]]],
        };
        let shown = texts(&grid(&g, 30)).join("\n");
        assert!(
            shown.contains("\\x1b[2Jh") && shown.contains("\\u{202e}x"),
            "{shown}"
        );
    }

    #[test]
    fn a_rule_reaches_the_right_margin() {
        let ruled = |before: &str, width: usize| {
            let mut line = Line::default();
            line.push(Style::Plain, before, width);
            let room = line.room(width);
            line.push(Style::Plain, &"─".repeat(room), width);
            line.end(width).iter().map(plain).collect::<Vec<_>>()
        };
        assert_eq!(ruled("", 12), [" ──────────"]);
        assert_eq!(ruled("│ ", 12), [" │ ────────"]);
    }

    #[test]
    fn a_line_that_comes_in_pieces_gives_the_rows_it_gives_whole() {
        let text = "  The quick  brown fox jumps over averyveryverylongword and  on. ";
        for width in [8, 9, 12, 17, 30, 80] {
            let whole = printed(&[text], width, None);
            // Cut anywhere, in two and in three.
            for a in 0..=text.len() {
                for b in a..=text.len() {
                    let pieces = [&text[..a], &text[a..b], &text[b..]];
                    assert_eq!(printed(&pieces, width, None), whole, "{width} {pieces:?}");
                }
            }
            // And one character at a time.
            let each: Vec<&str> = text.split_inclusive(|_| true).collect();
            assert_eq!(printed(&each, width, None), whole, "{width}");
        }
    }
}
