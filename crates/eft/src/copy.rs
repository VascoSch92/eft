//! What a drag selects of the lines `eft control` shows: which columns of
//! each are text, and that text, without the frames around it.

use tui::Selection;
use tui::ratatui::buffer::Buffer;
use tui::ratatui::layout::Rect;
use tui::ratatui::style::{Modifier, Style as Look};
use tui::ratatui::text::Line;
use unicode_width::UnicodeWidthChar;

/// The columns of `line` that hold text, from the first to the one after
/// the last: not a box's sides, nor what comes before and after a title.
fn text_cols(line: &Line) -> (usize, usize) {
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let width = line.width();
    match text.trim_start().chars().next() {
        // In a box, each row starts a column in.
        Some('│' | '┃') => (2, width.saturating_sub(1)),
        Some('╭' | '╰' | '┏' | '┗' | '─' | '▌' | '▸' | '▾') => {
            // Each of these is a column wide.
            let after = text.trim_start_matches(|c| " ╭╰┏┗─━▌▸▾".contains(c));
            let start = text.chars().count() - after.chars().count();
            let end = after.trim_end_matches(|c| " ╮╯┓┛─━".contains(c));
            let cut = after.chars().count() - end.chars().count();
            (start, width - cut)
        }
        _ => (1, width),
    }
}

/// The columns of `line`, row `y`, that `selection` holds.
fn held(selection: &Selection, y: usize, line: &Line) -> Option<(usize, usize)> {
    let (from, to) = selection.cols(y)?;
    let (start, end) = text_cols(line);
    let (from, to) = (from.max(start), to.min(end));
    (from < to).then_some((from, to))
}

/// Shows in `area` what `selection` holds of `lines`, of which it shows
/// those from `top`.
pub fn mark(selection: &Selection, lines: &[Line], top: usize, area: Rect, buffer: &mut Buffer) {
    for (k, y) in (area.top()..area.bottom()).enumerate() {
        let Some(line) = lines.get(top + k) else {
            return;
        };
        if let Some((from, to)) = held(selection, top + k, line) {
            let side = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
            let x = area.x.saturating_add(side(from));
            let held = Rect::new(x, y, side(to - from), 1).intersection(area);
            buffer.set_style(held, Look::new().add_modifier(Modifier::REVERSED));
        }
    }
}

/// The text `selection` holds of `lines`: a line for each, without the
/// spaces at its end.
pub fn text(selection: &Selection, lines: &[Line]) -> String {
    let mut out = Vec::new();
    for (y, line) in lines.iter().enumerate() {
        if selection.cols(y).is_none() {
            continue;
        }
        let (from, to) = held(selection, y, line).unwrap_or((0, 0));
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

    fn all(lines: &[&str]) -> String {
        let lines: Vec<Line> = lines.iter().map(|l| Line::raw(l.to_string())).collect();
        text(&select((0, 0), (lines.len() - 1, 999)), &lines)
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
        let copied = all(&[
            " ~/app · version 1",
            "",
            " ── Turn 1 · 4s ─────",
            "▌▸ User  Fix it.",
            "╭─ ▾ Answer ───────╮",
            "│ Done:            │",
            "│   • one │ two    │",
            "╰──────────────────╯",
        ]);
        assert_eq!(
            copied,
            "~/app · version 1\n\nTurn 1 · 4s\nUser  Fix it.\nAnswer\nDone:\n  • one │ two\n"
        );
    }

    #[test]
    fn a_part_of_a_row_is_copied_with_its_wide_and_joined_characters() {
        let lines = [Line::raw("│ a世e\u{301}b c │")];
        assert_eq!(text(&select((0, 3), (0, 5)), &lines), "世e\u{301}");
        // Half of a wide one is all of it, whichever way the mouse went.
        assert_eq!(text(&select((0, 5), (0, 4)), &lines), "世e\u{301}");
    }
}
