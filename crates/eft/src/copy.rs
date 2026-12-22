//! What a drag selects of the lines `eft control` shows: which columns of
//! each are text, and that text, without the frames around it.

use tui::Selection;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::Rect;
use tui::ratatui::style::{Modifier, Style as Look};
use tui::ratatui::text::Line;
use unicode_width::UnicodeWidthChar;

/// The columns of `line` that hold text, from the first to the one after
/// the last. If it is `framed`, as a conversation is: not a box's sides, nor
/// what comes before and after a title.
fn text_cols(line: &Line, framed: bool) -> (usize, usize) {
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let width = line.width();
    if !framed {
        return (1, width);
    }
    match text.trim_start().chars().next() {
        // In a box, each row starts a column in.
        Some('│' | '┃') => (2, width.saturating_sub(1)),
        Some(first @ ('╭' | '╰' | '┏' | '┗' | '─' | '▌' | '▸' | '▾')) => {
            // Each of these is a column wide.
            let after = text.trim_start_matches(|c| " ╭╰┏┗─━▌▸▾".contains(c));
            let start = text.chars().count() - after.chars().count();
            if "▌▸▾".contains(first) {
                return (start, width);
            }
            let end = after.trim_end_matches(|c| " ╮╯┓┛─━".contains(c));
            (start, width - (after.chars().count() - end.chars().count()))
        }
        _ => (1, width),
    }
}

/// The columns of `line`, row `y`, that `selection` holds.
fn held(selection: &Selection, y: usize, line: &Line, framed: bool) -> Option<(usize, usize)> {
    let (from, to) = selection.cols(y)?;
    let (start, end) = text_cols(line, framed);
    let (from, to) = (from.max(start), to.min(end));
    (from < to).then_some((from, to))
}

/// Shows in `area` what `selection` holds of `lines`, of which it shows
/// those from `top`.
pub fn mark(
    selection: &Selection,
    (lines, framed): (&[Line], bool),
    top: usize,
    area: Rect,
    buffer: &mut Buffer,
) {
    for (k, y) in (area.top()..area.bottom()).enumerate() {
        let Some(line) = lines.get(top + k) else {
            return;
        };
        if let Some((from, to)) = held(selection, top + k, line, framed) {
            let side = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
            let x = area.x.saturating_add(side(from));
            let held = Rect::new(x, y, side(to - from), 1).intersection(area);
            buffer.set_style(held, Look::new().add_modifier(Modifier::REVERSED));
        }
    }
}

/// The text `selection` holds of `lines`: a line for each, without the
/// spaces at its end.
pub fn text(selection: &Selection, lines: &[Line], framed: bool) -> String {
    let mut out = Vec::new();
    for (y, line) in lines.iter().enumerate() {
        if selection.cols(y).is_none() {
            continue;
        }
        let (from, to) = held(selection, y, line, framed).unwrap_or((0, 0));
        let mut x = 0;
        let mut kept = false;
        let chars = line.spans.iter().flat_map(|s| s.content.chars());
        let text: String = chars
            .filter(|c| {
                // What has no width is of the character before it.
                let width = c.width().unwrap_or(0);
                if width > 0 {
                    kept = x + width > from && x < to;
                    x += width;
                }
                kept
            })
            .collect();
        out.push(text.trim_end_matches(' ').to_string());
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(lines: &[&str], framed: bool) -> String {
        let lines: Vec<Line> = lines.iter().map(|l| Line::raw(l.to_string())).collect();
        text(&select((0, 0), (lines.len() - 1, 999)), &lines, framed)
    }

    fn select(from: (usize, usize), to: (usize, usize)) -> Selection {
        Selection {
            from,
            to,
            margin: 0,
        }
    }

    #[test]
    fn the_frames_are_not_in_the_text() {
        let copied = all(
            &[
                " ~/app · version 1",
                "",
                " ── Turn 1 · 4s ─────",
                "▌▸ User  Fix it.",
                "╭─ ▾ Answer ───────╮",
                "│ Done:            │",
                "│   • one │ two    │",
                "╰──────────────────╯",
            ],
            true,
        );
        assert_eq!(
            copied,
            "~/app · version 1\n\nTurn 1 · 4s\nUser  Fix it.\nAnswer\nDone:\n  • one │ two\n"
        );
    }

    #[test]
    fn what_only_looks_like_a_frame_is_in_the_text() {
        // A preview that ends with a rule, and text with no frames around it.
        assert_eq!(all(&[" ▸ User  a ──"], true), "User  a ──");
        let table = [" │ one │", " ── two ──", " ▸ three"];
        assert_eq!(all(&table, false), "│ one │\n── two ──\n▸ three");
    }

    #[test]
    fn a_part_of_a_row_is_copied_with_its_wide_and_joined_characters() {
        let lines = [Line::raw("│ a世e\u{301}b c │")];
        assert_eq!(text(&select((0, 3), (0, 5)), &lines, true), "世e\u{301}");
        // Half of a wide one is all of it, whichever way the mouse went.
        assert_eq!(text(&select((0, 5), (0, 4)), &lines, true), "世e\u{301}");
    }
}
