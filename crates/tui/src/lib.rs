//! A small terminal UI: text printed above an input box, and a status line
//! under it, with a menu of commands while you type one.
//!
//! It takes the whole screen. What is printed is kept (`transcript`) and
//! drawn from the top down, the box just under it; once it is longer than
//! the room above the box, the box is at the bottom and the end of what is
//! printed is shown, or where the wheel or Page Up scrolled to. Some lines
//! are folds, which a click opens on the rows under them. A drag selects
//! what it goes over (`select`), and the terminal is told to put its text
//! on the clipboard. When it ends,
//! what was printed is printed again on the screen the terminal had, so
//! it stays in the terminal's history. What is printed starts a column in,
//! and a line too long for the screen is broken between words. The cursor
//! you see is drawn in the box; the terminal's own is hidden.
//!
//! A question takes the place of the box until one of its choices is the
//! answer ([`Question`]).
//!
//! What is printed or set is seen at the next [`Tui::draw`], or once
//! [`Tui::read`] or [`Tui::signaled`] returns: draw before you wait.
//!
//! A program that draws the whole screen itself, with no box, takes a
//! [`Panel`] instead, and draws with ratatui's widgets ([`buffer`]).
//!
//! The crate knows nothing of what is said: it is given text, and returns
//! what you did ([`Event`]). Control characters in the text it is given are
//! shown escaped; only its own escape sequences reach the terminal.
//!
//! The core is pure and tested without a terminal: bytes to keys
//! ([`keys`]), keys to the text in the box ([`input`]), and that text and a
//! width to rows ([`draw`]). [`Tui`] is the thin part that owns the
//! terminal: it sets its mode, and gives it back however the program ends.

mod ask;
pub mod buffer;
pub mod draw;
pub mod input;
pub mod keys;
mod screen;
mod select;
#[cfg(unix)]
pub mod signal;
#[cfg(unix)]
mod term;
mod transcript;

pub use ask::Question;
pub use draw::{Align, Colors, Grid, Spans, Style};
pub use input::Command;
pub use ratatui;
pub use select::Selection;
#[cfg(unix)]
pub use term::{Panel, Tui, restore_and_print};
pub use transcript::{Fold, Print, Printed};

/// What you did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// You pressed Enter: the text in the box, which is empty again.
    Line(String),
    /// Ctrl-D on an empty box, or the end of input.
    Leave,
    /// Left on an empty box.
    Back,
    /// This choice is your answer to the [`Question`], which is gone.
    Chose(usize),
    /// The window changed size; the box is drawn again at the new size.
    Resize,
    /// A paste was dropped: it never answers a [`Question`], nor goes in a
    /// box that takes only what is typed, as [`Tui::only_typed`] said.
    PasteDropped,
}
