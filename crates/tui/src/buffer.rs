//! Between ratatui and the rest of the crate: our looks and rows as
//! ratatui's, and its buffer as the bytes that draw it. Nothing here
//! touches the terminal.

use std::fmt::Write;

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style as Look};
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use crate::draw::{self, Colors, Row, Style};

/// `style` as ratatui has it. Its colour is in full: [`render`] gives the
/// nearest that the terminal has.
pub fn look(style: Style) -> Look {
    let look = Look::new();
    match (style, style.rgb()) {
        (_, Some((r, g, b))) => look.fg(Color::Rgb(r, g, b)),
        (Style::Bold, _) => look.add_modifier(Modifier::BOLD),
        (Style::Italic, _) => look.add_modifier(Modifier::ITALIC),
        (Style::Strike, _) => look.add_modifier(Modifier::CROSSED_OUT),
        (Style::Link, _) => look.add_modifier(Modifier::UNDERLINED),
        _ => look,
    }
}

/// `row` as spans, one for the cells side by side that look the same. The
/// cursor is reversed.
pub fn spans(row: &Row) -> Vec<Span<'static>> {
    let looks = |cell: &draw::Cell| match cell.cursor {
        true => look(cell.style).add_modifier(Modifier::REVERSED),
        false => look(cell.style),
    };
    let same = row.chunk_by(|a, b| looks(a) == looks(b));
    same.map(|cells| {
        let text: String = cells.iter().map(|c| c.text.as_str()).collect();
        Span::styled(text, looks(&cells[0]))
    })
    .collect()
}

/// The bytes that draw each row of `buffer`, its look reset at its end.
pub(crate) fn render(buffer: &Buffer, colors: Colors) -> Vec<String> {
    let row = |cells: Vec<(&str, Look)>| {
        let mut out = String::new();
        let mut on = String::new();
        for (text, look) in cells {
            let codes = sgr(look, colors);
            if codes != on {
                if !on.is_empty() {
                    out.push_str("\x1b[0m");
                }
                if !codes.is_empty() {
                    let _ = write!(out, "\x1b[{codes}m");
                }
                on = codes;
            }
            out.push_str(text);
        }
        if !on.is_empty() {
            out.push_str("\x1b[0m");
        }
        out
    };
    rows(buffer).into_iter().map(row).collect()
}

/// The cells of each row, as text and look, without the plain spaces at
/// its end. A cell that a wide one before it covers is not there.
fn rows(buffer: &Buffer) -> Vec<Vec<(&str, Look)>> {
    let area = buffer.area;
    let row = |y| {
        let mut cells = Vec::new();
        let mut x = area.left();
        while x < area.right() {
            let cell = &buffer[(x, y)];
            let look = Look::new()
                .fg(cell.fg)
                .bg(cell.bg)
                .add_modifier(cell.modifier);
            cells.push((cell.symbol(), look));
            x = x.saturating_add(cell.symbol().width().max(1) as u16);
        }
        let plain = Look::new().fg(Color::Reset).bg(Color::Reset);
        while cells.last().is_some_and(|c| *c == (" ", plain)) {
            cells.pop();
        }
        cells
    };
    (area.top()..area.bottom()).map(row).collect()
}

/// The SGR parameters that give `look`, or nothing. Of the colours, only
/// those in full are known.
fn sgr(look: Look, colors: Colors) -> String {
    let mut codes = Vec::new();
    for (modifier, code) in [
        (Modifier::BOLD, "1"),
        (Modifier::ITALIC, "3"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::REVERSED, "7"),
        (Modifier::CROSSED_OUT, "9"),
    ] {
        if look.add_modifier.contains(modifier) {
            codes.push(code.to_string());
        }
    }
    for (color, ground) in [(look.fg, 38), (look.bg, 48)] {
        if let Some(Color::Rgb(r, g, b)) = color {
            match colors {
                Colors::None => {}
                Colors::Indexed => codes.push(format!("{ground};5;{}", draw::indexed(r, g, b))),
                Colors::True => codes.push(format!("{ground};2;{r};{g};{b}")),
            }
        }
    }
    codes.join(";")
}

/// `buffer` as text, for snapshot tests: its rows, each with `┊` at its
/// end. With `looks`, then what of each row is not plain: `3 you+b|text`.
#[doc(hidden)]
pub fn snapshot(buffer: &Buffer, looks: bool) -> String {
    let rows = rows(buffer);
    let mut out = String::new();
    for row in &rows {
        let text: String = row.iter().map(|c| c.0).collect();
        let pad = usize::from(buffer.area.width).saturating_sub(text.width());
        let _ = writeln!(out, "{text}{}┊", " ".repeat(pad));
    }
    if !looks {
        return out;
    }
    let named = [
        (Style::Dim, "dim"),
        (Style::Border, "border"),
        (Style::You, "you"),
        (Style::Ask, "ask"),
        (Style::Error, "error"),
        (Style::Code, "code"),
        (Style::Math, "math"),
    ];
    let tag = |l: Look| {
        let color = match l.fg {
            Some(Color::Rgb(r, g, b)) => {
                let name = named.iter().find(|(s, _)| s.rgb() == Some((r, g, b)));
                name.map_or(format!("#{r:02x}{g:02x}{b:02x}"), |(_, n)| n.to_string())
            }
            _ => String::new(),
        };
        let mut tags = vec![
            color,
            sgr(Look::new().add_modifier(l.add_modifier), Colors::None),
        ];
        tags.retain(|t| !t.is_empty());
        tags.join("+")
    };
    for (y, row) in rows.iter().enumerate() {
        for run in row.chunk_by(|a, b| tag(a.1) == tag(b.1)) {
            let text: String = run.iter().map(|c| c.0).collect();
            let tag = tag(run[0].1);
            if !tag.is_empty() && !text.trim().is_empty() {
                let _ = writeln!(out, "{y} {tag}|{text}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    /// Two rows: looks side by side with a wide character, and nothing.
    fn buffer() -> Buffer {
        let mut b = Buffer::empty(Rect::new(0, 0, 12, 2));
        b.set_string(0, 0, "a", look(Style::You).add_modifier(Modifier::BOLD));
        b.set_string(1, 0, "日b", look(Style::Italic));
        b.set_string(5, 0, "c", Look::new().bg(Color::Rgb(0, 0, 0)));
        b
    }

    #[test]
    fn a_buffer_is_drawn_in_the_colours_the_terminal_has() {
        let drawn = |colors| render(&buffer(), colors);
        let rest = "\x1b[3m日b\x1b[0m ";
        assert_eq!(
            drawn(Colors::True),
            [
                format!("\x1b[1;38;2;198;120;221ma\x1b[0m{rest}\x1b[48;2;0;0;0mc\x1b[0m"),
                String::new()
            ]
        );
        assert_eq!(
            drawn(Colors::Indexed)[0],
            format!("\x1b[1;38;5;176ma\x1b[0m{rest}\x1b[48;5;16mc\x1b[0m")
        );
        assert_eq!(drawn(Colors::None)[0], format!("\x1b[1ma\x1b[0m{rest}c"));
    }

    #[test]
    fn a_control_character_never_reaches_the_terminal() {
        let mut b = Buffer::empty(Rect::new(0, 0, 12, 1));
        b.set_string(0, 0, "a\x1b[2J\x07b", Look::new());
        let drawn = &render(&b, Colors::True)[0];
        assert!(!drawn.chars().any(char::is_control), "{drawn:?}");
    }

    #[test]
    fn a_row_as_spans_keeps_its_text_and_looks() {
        let cells = |style, text| draw::text_cells(text, style);
        let row = [cells(Style::Code, "ab"), cells(Style::Plain, "c")].concat();
        assert_eq!(
            spans(&row),
            [Span::styled("ab", look(Style::Code)), Span::raw("c")]
        );
    }
}
