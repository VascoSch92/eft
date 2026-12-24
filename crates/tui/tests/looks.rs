//! How the box, tables and lines look, as snapshots: their text and style
//! at many widths. `cargo insta review` shows what changed.

use tui::draw::{self, Cell, Line, View, frame, snapshot};
use tui::input::Input;
use tui::keys::Key;
use tui::{Align, Colors, Grid, Style};

/// The widths the box is tried at: around its cutoffs, 5 columns for the
/// frame and 8 for the margin, and some ordinary ones.
const WIDTHS: [usize; 7] = [1, 4, 5, 8, 20, 40, 80];

/// `rows_at` at each width, under a line that says which.
fn at_widths(widths: &[usize], rows_at: impl Fn(usize) -> Vec<draw::Row>) -> String {
    widths
        .iter()
        .map(|&w| format!("width {w}:\n{}", snapshot(&rows_at(w), w)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The box with `text` typed and the cursor `left` clusters from its end.
fn typed(text: &str, left: usize) -> Input {
    let mut i = Input::default();
    i.set(text);
    for _ in 0..left {
        i.key(Key::Left);
    }
    i
}

fn boxed(input: &Input, status: &str, height: usize) -> String {
    boxed_with(input, "❯ ", Style::Plain, status, height)
}

fn boxed_with(input: &Input, prompt: &str, style: Style, status: &str, height: usize) -> String {
    let view = View {
        prompt,
        prompt_style: style,
        input,
        doing: "",
        status,
    };
    at_widths(&WIDTHS, |w| frame(&view, w, height))
}

#[test]
fn box_empty() {
    let i = Input::default();
    insta::assert_snapshot!(boxed(&i, "~/app · conv_1 · idle", 10));
}

#[test]
fn box_with_a_line_that_wraps() {
    let i = typed("Read a.txt and then tell me what it says, in one line", 0);
    insta::assert_snapshot!(boxed(&i, "idle", 10));
}

#[test]
fn box_with_lines_and_the_cursor_on_a_newline() {
    let i = typed("first line\nsecond\n\nfourth", 15);
    insta::assert_snapshot!(boxed(&i, "idle", 10));
}

#[test]
fn box_at_an_ask() {
    let i = typed("al", 0);
    let prompt = "allow, deny or edit? ";
    insta::assert_snapshot!(boxed_with(&i, prompt, Style::Ask, "asking", 10));
}

#[test]
fn box_with_the_menu_open_and_little_room() {
    static COMMANDS: [tui::Command; 6] = [
        ("/help", "Show the keys"),
        ("/history", "Show what was sent"),
        ("/model", "Say which model answers"),
        ("/new", "Start another conversation"),
        ("/quit", "Leave"),
        ("/status", "Say what eft is doing"),
    ];
    let mut i = Input::default();
    i.set_commands(&COMMANDS);
    i.set("/");
    for _ in 0..4 {
        i.key(Key::Down);
    }
    insta::assert_snapshot!(boxed(&i, "idle", 8));
}

#[test]
fn box_with_a_status_line_too_long() {
    let i = Input::default();
    let status = "~/projects/a/long/path · conv_01JE7Q9 · ⠋ 1m05s · working · 2 messages wait";
    insta::assert_snapshot!(boxed(&i, status, 10));
}

#[test]
fn box_on_a_screen_so_short_only_the_cursor_row_is_left() {
    let i = typed("one\ntwo\nthree", 9);
    insta::assert_snapshot!(boxed(&i, "idle", 1));
}

#[test]
fn table_with_its_frame_and_without() {
    let rows = [
        ("Enter", "Send"),
        ("Ctrl-J", "A new line"),
        (
            "Ctrl-O",
            "Open or close the last tool calls, or all of them",
        ),
        ("Esc", "Stop the turn"),
    ];
    insta::assert_snapshot!(at_widths(&[12, 30, 60], |w| draw::table("keys", &rows, w)));
}

#[test]
fn grid_lined_up_wrapped_and_listed() {
    let cell = |style: Style, text: &str| vec![(style, text.to_string())];
    let plain = |text: &str| cell(Style::Plain, text);
    let grid = Grid {
        header: vec![plain("Name"), plain("Kind"), plain("Size")],
        align: vec![Align::Left, Align::Center, Align::Right],
        rows: vec![
            vec![cell(Style::Code, "a.txt"), plain("file"), plain("12")],
            vec![
                vec![
                    (Style::Plain, "a folder with a ".into()),
                    (Style::Bold, "long".into()),
                    (Style::Plain, " name".into()),
                ],
                plain("dir"),
                plain("4096"),
            ],
        ],
    };
    insta::assert_snapshot!(at_widths(&[12, 30, 60], |w| draw::grid(&grid, w)));
}

/// A line of `(style, text)`, each followed by a lead if it says so.
fn line(pieces: &[(Style, &str, bool)], width: usize) -> Vec<draw::Row> {
    let mut line = Line::default();
    let mut rows = Vec::new();
    for &(style, text, lead) in pieces {
        rows.extend(line.push(style, text, width));
        if lead {
            line.lead();
        }
    }
    rows.extend(line.end(width));
    rows
}

#[test]
fn lines_with_leads_where_they_fit_and_where_they_do_not() {
    let words = "a line long enough that it has to be broken between its words";
    let pieces: [&[(Style, &str, bool)]; 4] = [
        &[(Style::Plain, words, false)],
        &[
            (Style::Plain, "    indented: ", false),
            (Style::Plain, words, false),
        ],
        &[(Style::Dim, "│ ", true), (Style::Italic, words, false)],
        &[
            (Style::Dim, "│ ", true),
            (Style::Plain, "  • ", true),
            (Style::Plain, words, false),
        ],
    ];
    let all: Vec<String> = pieces
        .iter()
        .map(|p| at_widths(&[6, 12, 40], |w| line(p, w)))
        .collect();
    insta::assert_snapshot!(all.join("\n---\n\n"));
}

#[test]
fn every_style_in_each_set_of_colours() {
    let cell = |text: &str, style: Style| Cell {
        text: text.into(),
        width: text.len(),
        style,
        cursor: false,
        selected: false,
    };
    let mut row: draw::Row = [
        ("plain", Style::Plain),
        ("dim", Style::Dim),
        ("border", Style::Border),
        ("you", Style::You),
        ("ask", Style::Ask),
        ("error", Style::Error),
        ("bold", Style::Bold),
        ("italic", Style::Italic),
        ("strike", Style::Strike),
        ("link", Style::Link),
        ("code", Style::Code),
        ("math", Style::Math),
        ("rgb", Style::Rgb(1, 2, 3)),
    ]
    .iter()
    .flat_map(|&(text, style)| [cell(text, style), cell(" ", Style::Plain)])
    .collect();
    row.push(Cell {
        selected: true,
        ..cell("picked", Style::Code)
    });
    row.push(Cell {
        cursor: true,
        ..cell(" ", Style::Plain)
    });
    let width = row.iter().map(|c| c.width).sum();
    let mut out = format!("cells:\n{}", snapshot(&[row.clone()], width));
    for colors in [Colors::None, Colors::Indexed, Colors::True] {
        let bytes = draw::render(&row, colors).replace('\x1b', "\\e");
        out.push_str(&format!("\n{colors:?}:\n{bytes}\n"));
    }
    insta::assert_snapshot!(out);
}
