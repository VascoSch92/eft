//! Who may read what is made from conversations to train on (docs/17).
//!
//! An artifact is in the window of its family, all that comes from one
//! conversation. `window` is where that family is now. It is `None` for one
//! that is in no window, since its conversation is not there any more.

use types::Window;

/// Who asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reader {
    /// What looks for a better agent: a search, or a sampler for it.
    Search,
    /// eft itself, to make, run or grade what the recipe says.
    Host,
}

/// Whether `reader` may learn that an artifact is there, and hand it on by
/// its name.
pub fn may_name(reader: Reader, window: Option<Window>) -> bool {
    match window {
        None => false,
        Some(window) => reader == Reader::Host || window < Window::Gate,
    }
}

/// Whether `reader` may see what is in it. A search never sees how a result
/// is checked.
pub fn may_read(reader: Reader, window: Option<Window>, verifier: bool) -> bool {
    may_name(reader, window) && !(reader == Reader::Search && verifier)
}

/// Whether a case counts in `window`. Where it is held back, no case does
/// that a search has `seen` in another family.
pub fn may_enter(window: Window, seen: bool) -> bool {
    window < Window::Gate || !seen
}
