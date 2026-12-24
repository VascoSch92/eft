//! What the whole screen shows: the conversation from the top, then the
//! live part, the box and what is under it. Nothing here touches the
//! terminal.

use crate::draw;
use crate::select::Selection;
use crate::transcript::Row;

/// The screen, and where the conversation is on it.
pub(crate) struct Screen {
    /// Each row of the screen, from the top, as many as it is high.
    pub rows: Vec<draw::Row>,
    /// The first of the conversation's rows shown, and how many.
    pub shown: (usize, usize),
    /// Where it stays scrolled to: none once the end is shown, so that it
    /// follows the end as it grows.
    pub top: Option<usize>,
}

/// The screen `height` high with `conversation` above `live`. When the
/// conversation is too long for the room above the box, the box is at the
/// bottom, and the end of the conversation is shown, or from `top` if it
/// was scrolled there. What `selection` holds is reversed.
pub(crate) fn screen(
    conversation: &[Row],
    top: Option<usize>,
    selection: Option<&Selection>,
    live: Vec<draw::Row>,
    height: usize,
) -> Screen {
    let room = height.saturating_sub(live.len());
    let most = conversation.len().saturating_sub(room);
    // Scrolled back to the end: it follows the end again.
    let top = top.filter(|&t| t < most);
    let first = top.unwrap_or(most);
    let shown = (conversation.len() - first).min(room);
    let rows = conversation[first..first + shown]
        .iter()
        .zip(first..)
        .map(|(r, y)| {
            let mut cells = r.cells.clone();
            if let Some(s) = selection {
                s.mark(y, &mut cells);
            }
            cells
        })
        .chain(live)
        .chain(std::iter::repeat_with(draw::Row::new))
        .take(height)
        .collect();
    Screen {
        rows,
        shown: (first, shown),
        top,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Style;
    use crate::draw::{View, frame, snapshot};
    use crate::input::Input;
    use crate::transcript::{Fold, Logged, Transcript};

    /// The screens tried: 24×80 and 10×40, as height and width.
    const SIZES: [(usize, usize); 2] = [(24, 80), (10, 40)];

    /// `turns` times what you sent, the tool call it took, and the reply.
    fn conversation(turns: usize) -> Transcript {
        let mut t = Transcript::new();
        t.end(Logged::Title("eft".into()));
        t.text(Style::Dim, "model: anthropic/claude · /help for help");
        t.end(Logged::End);
        t.end(Logged::End);
        for k in 0..turns {
            t.text(Style::You, "❯ ");
            t.lead();
            t.text(Style::You, &format!("Question {k}: what does a.txt say?"));
            t.end(Logged::End);
            t.end(Logged::End);
            t.text(Style::Dim, "- 1 tool call");
            t.fold_line(k);
            let row = |a: &str, b: &str| (a.to_string(), b.to_string());
            t.set_fold(
                k,
                Fold {
                    head: "1 tool call · fs read a.txt".into(),
                    rows: vec![row("fs read", "a.txt"), row("", "done"), row("", "hello")],
                },
            );
            t.end(Logged::End);
            t.end(Logged::End);
            t.text(Style::Plain, &format!("Answer {k}: it says hello."));
            t.end(Logged::End);
            t.text(Style::Dim, "Worked for 2s · done 9:00 AM");
            t.end(Logged::End);
            t.end(Logged::End);
        }
        t
    }

    /// The screen of `t` at each size, with an empty box, from where `top`
    /// says for that width, and with what `selection` says selected.
    fn screens(
        t: &Transcript,
        top: impl Fn(&[Row]) -> Option<usize>,
        selection: impl Fn(&[Row]) -> Option<Selection>,
    ) -> String {
        let input = Input::default();
        let view = View {
            prompt: "❯ ",
            prompt_style: Style::Plain,
            input: &input,
            doing: "",
            status: "~/app · conv_1 · idle",
        };
        SIZES
            .iter()
            .map(|&(height, width)| {
                let rows = t.rows(width);
                let live = frame(&view, width, height);
                let selected = selection(&rows);
                let s = screen(&rows, top(&rows), selected.as_ref(), live, height);
                let (first, shown) = s.shown;
                let at = match s.top {
                    Some(_) => "scrolled",
                    None => "following the end",
                };
                format!(
                    "{height}×{width}, rows {first}..{} of {}, {at}:\n{}",
                    first + shown,
                    rows.len(),
                    snapshot(&s.rows, width)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_short_conversation_with_the_box_just_under_it() {
        insta::assert_snapshot!(screens(&conversation(1), |_| None, |_| None));
    }

    #[test]
    fn a_long_conversation_with_the_box_at_the_bottom() {
        insta::assert_snapshot!(screens(&conversation(6), |_| None, |_| None));
    }

    #[test]
    fn a_long_conversation_scrolled_up() {
        insta::assert_snapshot!(screens(&conversation(6), |_| Some(3), |_| None));
    }

    #[test]
    fn after_ctrl_o_the_last_fold_is_open_with_its_line_at_the_top() {
        let mut t = conversation(6);
        let last = t.last_fold();
        if let Some(k) = last {
            t.toggle(k);
        }
        let head = |rows: &[Row]| rows.iter().position(|r| r.head && r.fold == last);
        insta::assert_snapshot!(screens(&t, head, |_| None));
    }

    #[test]
    fn what_the_mouse_selected_is_reversed() {
        // From the middle of the answer's line to the middle of the next.
        let selection = |rows: &[Row]| {
            let at = rows
                .iter()
                .position(|r| draw::plain(&r.cells).starts_with(" Answer"))?;
            Some(Selection {
                from: (at, 8),
                to: (at + 1, 12),
                margin: 1,
            })
        };
        insta::assert_snapshot!(screens(&conversation(1), |_| None, selection));
    }

    #[test]
    fn scrolled_to_the_end_or_past_it_it_follows_the_end_again() {
        let t = conversation(6);
        let rows = t.rows(40);
        let live = || vec![draw::Row::new(); 5];
        let end = screen(&rows, None, None, live(), 10);
        for top in [rows.len() - 5, rows.len(), usize::MAX] {
            let s = screen(&rows, Some(top), None, live(), 10);
            assert_eq!((s.top, s.shown), (None, end.shown), "{top}");
        }
        // One row short of the end stays where it is.
        let s = screen(&rows, Some(rows.len() - 6), None, live(), 10);
        assert_eq!(s.top, Some(rows.len() - 6));
        // On a screen with no room, nothing of it is shown, and no row is
        // more than the screen has.
        let s = screen(&rows, None, None, vec![draw::Row::new(); 12], 10);
        assert_eq!((s.shown.1, s.rows.len()), (0, 10));
    }
}
