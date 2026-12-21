//! A small terminal UI: text printed above an input box, and a status line
//! under it, with a menu of commands while you type one.
//!
//! It is inline, not full screen: what is printed stays in the terminal's
//! own scrollback, and only the box and the status line, at the bottom, are
//! drawn again. What is printed starts a column in, and a line too long
//! for the screen is broken between words. The cursor you see is drawn in the box; the terminal's own
//! is hidden and kept at the top left of the box, so the box can be drawn
//! again from there, after a resize too.
//!
//! The crate knows nothing of what is said: it is given text, and returns
//! what you did ([`Event`]). Control characters in the text it is given are
//! shown escaped; only its own escape sequences reach the terminal.
//!
//! The core is pure and tested without a terminal: bytes to keys
//! ([`keys`]), keys to the text in the box ([`input`]), and that text and a
//! width to rows ([`draw`]). [`Tui`] is the thin part that owns the
//! terminal: it sets its mode, and gives it back however the program ends.

pub mod draw;
pub mod input;
pub mod keys;
#[cfg(unix)]
mod term;
pub mod viewer;

pub use draw::{Colors, Style};
pub use input::Command;
#[cfg(unix)]
pub use term::{Tui, restore};
pub use viewer::Fold;

/// What you did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// You pressed Enter: the text in the box, which is empty again.
    Line(String),
    /// Ctrl-D on an empty box, or the end of input.
    Leave,
    /// The window changed size; the box is drawn again at the new size.
    Resize,
    /// A paste was dropped: the box takes only what is typed, as
    /// [`Tui::only_typed`] said.
    PasteDropped,
    /// Ctrl-O.
    CtrlO,
}
