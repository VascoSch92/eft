//! What a call puts out while it runs, shown as it comes.

use std::sync::mpsc::Receiver;

use gateway::Pipe;
use harness::Chunk;

use crate::call::Tail;
use crate::markdown::Markdown;
use crate::text::clean;
use crate::view::{Kind, Show};

/// What a call puts out while it runs: a command's output, or the reply
/// a model writes.
pub(crate) struct Stream {
    rx: Receiver<Chunk>,
    /// The end of a character of a command's output that was cut in two.
    cut: Vec<u8>,
    /// The last lines of that output, for the box.
    pub tail: Tail,
    /// The part of the model's reply the last piece was of: its reasoning
    /// or its text.
    part: Option<Pipe>,
    /// Something of that part is shown.
    shown: bool,
    /// The whitespace that part has at its end so far. It is shown once
    /// more of the part comes, so a part ends as a whole reply does.
    held: String,
    /// Some reasoning was shown, and some text.
    thought: bool,
    said: bool,
    /// Reads the text as the Markdown it is, for the box.
    markdown: Markdown,
}

impl Stream {
    /// Of the pieces that `rx` receives, none shown yet.
    pub(crate) fn new(rx: Receiver<Chunk>) -> Stream {
        Stream {
            rx,
            cut: Vec::new(),
            tail: Tail::default(),
            part: None,
            shown: false,
            held: String::new(),
            thought: false,
            said: false,
            markdown: Markdown::default(),
        }
    }
}

/// Shows what came since last time: what a command printed, stdout and
/// stderr alike, or what a model wrote. Returns whether its tail changed.
pub(crate) fn print_stream(view: &mut dyn Show, s: &mut Stream) -> bool {
    let mut text = String::new();
    while let Ok(chunk) = s.rx.try_recv() {
        match chunk.pipe {
            Pipe::Stdout | Pipe::Stderr => text.push_str(&decode(&mut s.cut, &chunk.bytes)),
            Pipe::Text if !view.live() => {}
            part => print_piece(view, s, part, &String::from_utf8_lossy(&chunk.bytes)),
        }
    }
    s.tail.push(&text);
    view.printed(&clean(&text));
    !text.is_empty()
}

/// Shows a piece of the reply a model writes, as the whole reply is shown
/// once it is there: its reasoning under `thinking`, then its text.
fn print_piece(view: &mut dyn Show, s: &mut Stream, part: Pipe, piece: &str) {
    if s.part != Some(part) {
        end_part(view, s);
        (s.part, s.shown) = (Some(part), false);
        s.held.clear();
    }
    let reasoning = part == Pipe::Reasoning;
    let piece = [&s.held, piece].concat();
    let mut text = piece.trim_end();
    s.held = piece[text.len()..].into();
    if !s.shown {
        if reasoning {
            text = text.trim_start();
        }
        if text.is_empty() {
            // Reasoning starts at its first word; text keeps what it starts with.
            if !reasoning {
                s.held = piece;
            }
            return;
        }
        if reasoning {
            view.say_line(Kind::Thought, "thinking");
            view.say(Kind::Thought, "  ");
        } else {
            view.end_line(Kind::Doing);
        }
        s.shown = true;
    }
    let text = clean(text);
    if reasoning {
        s.thought = true;
        view.say(Kind::Thought, &text.replace('\n', "\n  "));
    } else {
        s.said = true;
        view.written(&mut s.markdown, &text);
    }
}

/// Ends the line of the part of the model's reply that was shown last.
fn end_part(view: &mut dyn Show, s: &mut Stream) {
    if !s.shown {
        return;
    }
    if s.part == Some(Pipe::Text) {
        view.written_all(&mut s.markdown);
    } else {
        view.end_line(Kind::Doing);
    }
}

/// Shows the rest of a stream whose call is over. Returns whether some
/// reasoning was shown, and some text.
pub(crate) fn end_stream(view: &mut dyn Show, mut s: Stream) -> (bool, bool) {
    print_stream(view, &mut s);
    let rest = clean(&String::from_utf8_lossy(&s.cut));
    view.printed(&rest);
    end_part(view, &mut s);
    (s.thought, s.said)
}

/// Adds `bytes` to `cut`, the end of the last piece, and returns the text
/// they make. A character cut in two at the end waits in `cut`.
fn decode(cut: &mut Vec<u8>, bytes: &[u8]) -> String {
    cut.extend_from_slice(bytes);
    let mut text = String::new();
    loop {
        match std::str::from_utf8(cut) {
            Ok(s) => {
                text.push_str(s);
                cut.clear();
                return text;
            }
            Err(e) => {
                let good = e.valid_up_to();
                text.push_str(&String::from_utf8_lossy(&cut[..good]));
                match e.error_len() {
                    None => {
                        cut.drain(..good);
                        return text;
                    }
                    Some(bad) => {
                        text.push('\u{fffd}');
                        cut.drain(..good + bad);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{Boxed, PROMPT};

    #[test]
    fn decode_keeps_a_character_cut_in_two_for_the_next_piece() {
        let mut cut = Vec::new();
        let e = "é".as_bytes();
        assert_eq!(decode(&mut cut, &[b'a', e[0]]), "a");
        assert_eq!(decode(&mut cut, &[e[1], b'b']), "éb");
        assert_eq!(decode(&mut cut, &[0xff, b'c']), "\u{fffd}c");
        assert!(cut.is_empty());
    }

    fn stream() -> (std::sync::mpsc::Sender<Chunk>, Stream) {
        let (tx, rx) = std::sync::mpsc::channel();
        (tx, Stream::new(rx))
    }

    /// `text`, a reply of the model, as the box shows it: through the
    /// stream, the Markdown and the screen, in pieces of `size` bytes or
    /// a little more, so as not to cut a character.
    fn reply(text: &str, size: usize) -> tui::Printed {
        let (_tx, mut s) = stream();
        let mut view = Boxed::new(tui::Printed::default());
        let mut rest = text;
        while !rest.is_empty() {
            let mut k = size.min(rest.len());
            while !rest.is_char_boundary(k) {
                k += 1;
            }
            print_piece(&mut view, &mut s, Pipe::Text, &rest[..k]);
            rest = &rest[k..];
        }
        end_part(&mut view, &mut s);
        view.tui
    }

    /// Each reply in `tests/markdown` at 40 and 80 columns: what it looks
    /// like, and that it looks the same however it comes in pieces.
    #[test]
    fn markdown_from_the_models_text_to_the_rows() {
        insta::glob!("../tests/markdown", "*.md", |path| {
            let text = std::fs::read_to_string(path).unwrap();
            let whole = reply(&text, text.len());
            let shown: Vec<String> = [40, 80]
                .map(|w| {
                    for size in [1, 7] {
                        let cut = reply(&text, size).rows(w);
                        assert_eq!(cut, whole.rows(w), "{path:?} in pieces of {size}");
                    }
                    format!("width {w}:\n{}", tui::draw::snapshot(&whole.rows(w), w))
                })
                .into();
            insta::assert_snapshot!(shown.join("\n"));
        });
    }

    /// What you sent, the model's thinking, its tool calls, its reply and
    /// an error: each kind set apart from the one before by an empty line.
    #[test]
    fn kinds_are_set_apart_by_an_empty_line() {
        let (_tx, mut s) = stream();
        let mut view = Boxed::new(tui::Printed::default());
        view.item(Kind::You, PROMPT, "What does a.txt say?");
        print_piece(&mut view, &mut s, Pipe::Reasoning, "I should read it.");
        let fold = tui::Fold {
            head: "1 tool call".into(),
            rows: vec![("fs read".into(), "a.txt".into())],
        };
        view.count(0, fold);
        print_piece(
            &mut view,
            &mut s,
            Pipe::Text,
            "It says **hello**.\n\n- one\n- two",
        );
        end_part(&mut view, &mut s);
        view.say_line(Kind::Doing, "Worked for 2s · done 9:00 AM");
        view.say_line(Kind::Error, "error: the model said no more");
        view.frame("help", &[("Esc", "Stop the turn")]);
        let rows = view.tui.rows(60);
        insta::assert_snapshot!(tui::draw::snapshot(&rows, 60));
    }
}
