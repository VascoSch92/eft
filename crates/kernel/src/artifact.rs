//! Who may read what is made from conversations to train on (docs/17).
//!
//! An artifact is in the window of its family, all that comes from one
//! conversation. `window` is where that family is now. It is `None` for one
//! that is in no window, since its conversation is not there any more.

use types::{ArtifactKind, Window};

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

/// What a read, a file or a draft counts for at least, in bytes: each costs
/// eft work, also if it is empty.
pub const LEAST: u64 = 16 << 10;

/// What is left of `left` bytes after `bytes` more. `None` if they are too
/// many.
pub fn spend(left: u64, bytes: u64) -> Option<u64> {
    left.checked_sub(bytes.max(LEAST))
}

/// What one call of a plugin may propose.
#[derive(Clone, Copy, Debug)]
pub struct MakeLimits {
    pub drafts: usize,
    /// Of all their bodies and files.
    pub bytes: u64,
}

/// Why nothing is made of what a plugin proposes: `drafts` has the kind of
/// each, and the size of its body and of each file with its path. `makes`
/// are the kinds that the plugin declared.
pub fn refuses(
    makes: &[ArtifactKind],
    drafts: &[(ArtifactKind, Vec<u64>)],
    limits: MakeLimits,
) -> Option<String> {
    if let Some((kind, _)) = drafts.iter().find(|(kind, _)| !makes.contains(kind)) {
        return Some(format!("it does not declare that it makes a {kind:?}"));
    }
    if drafts.len() > limits.drafts {
        let (has, most) = (drafts.len(), limits.drafts);
        return Some(format!(
            "it proposes {has} artifacts, and {most} may be made"
        ));
    }
    let mut sizes = drafts.iter().flat_map(|(_, sizes)| sizes);
    match sizes.try_fold(limits.bytes, |left, size| spend(left, *size)) {
        Some(_) => None,
        None => Some(format!("it proposes more than {} bytes", limits.bytes)),
    }
}

/// Whether a case counts in `window`. Where it is held back, no case does
/// that a search has `seen` in another family.
pub fn may_enter(window: Window, seen: bool) -> bool {
    window < Window::Gate || !seen
}
