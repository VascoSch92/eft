//! Claims and the scheduler: which calls may run together (P1, I7, L3, W2, W3).
//!
//! Follows `docs/05-parallel-calls-and-condensation.md` and the claims part
//! of `formal/lean/HarnessProgress.lean` in the architecture repo.

use types::{Claims, Risk};

/// A claim key, read as the set of resources it names.
#[derive(Clone, Copy)]
enum Key<'a> {
    /// `workspace:*`: every file and directory.
    Workspace,
    /// `dir:/abs/path/`: the directory and everything below it. The root is `""`.
    Dir(&'a str),
    /// `file:/abs/path`.
    File(&'a str),
    /// `host:name`: ASCII, no port, a trailing dot dropped, compared
    /// without case.
    Host(&'a str),
    /// `secret:name`: the secret of that name, which only a call that
    /// claims to read it may use. Letters, digits, `-`, `_` and `.`,
    /// compared exactly.
    Secret(&'a str),
    /// A malformed key, an unknown kind, or `*`. It fails closed: it
    /// overlaps every key and covers none (P1).
    Unknown,
}

impl<'a> Key<'a> {
    fn parse(key: &'a str) -> Self {
        if key == "workspace:*" {
            Key::Workspace
        } else if let Some(p) = key.strip_prefix("dir:") {
            path(p).map_or(Key::Unknown, Key::Dir)
        } else if let Some(p) = key.strip_prefix("file:") {
            path(p)
                .filter(|p| !p.is_empty())
                .map_or(Key::Unknown, Key::File)
        } else if let Some(h) = key.strip_prefix("host:") {
            let h = h.strip_suffix('.').unwrap_or(h);
            let ok = !h.is_empty()
                && h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
            if ok { Key::Host(h) } else { Key::Unknown }
        } else if let Some(n) = key.strip_prefix("secret:") {
            let ok = !n.is_empty()
                && n.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.');
            if ok { Key::Secret(n) } else { Key::Unknown }
        } else {
            Key::Unknown
        }
    }
}

/// An absolute path without its trailing slash, or `None` if it is relative
/// or has an empty, `.` or `..` segment.
fn path(p: &str) -> Option<&str> {
    let rest = p.strip_prefix('/')?;
    if rest.is_empty() {
        return Some("");
    }
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    rest.split('/')
        .all(|s| !s.is_empty() && s != "." && s != "..")
        .then_some(&p[..rest.len() + 1])
}

/// Whether path `p` is directory `d` or below it, spelled exactly.
fn at_or_below(p: &str, d: &str) -> bool {
    p.strip_prefix(d)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/') || d.is_empty())
}

/// Whether path `p` may be directory `d` or below it on a disk that ignores
/// case. A path with non-ASCII bytes may be spelled in several ways, so it
/// is assumed to match.
fn may_be_at_or_below(p: &str, d: &str) -> bool {
    !p.is_ascii()
        || !d.is_ascii()
        || (p.len() >= d.len()
            && p[..d.len()].eq_ignore_ascii_case(d)
            && (p.len() == d.len() || p.as_bytes()[d.len()] == b'/' || d.is_empty()))
}

/// Whether two keys may name a common resource.
fn overlaps(a: Key, b: Key) -> bool {
    use Key::*;
    match (a, b) {
        (Unknown, _) | (_, Unknown) => true,
        (Workspace, Workspace | Dir(_) | File(_)) | (Dir(_) | File(_), Workspace) => true,
        (Dir(d), Dir(e)) => may_be_at_or_below(d, e) || may_be_at_or_below(e, d),
        (Dir(d), File(f)) | (File(f), Dir(d)) => may_be_at_or_below(f, d),
        (File(f), File(g)) => may_be_at_or_below(f, g) && may_be_at_or_below(g, f),
        (Host(h), Host(g)) => h.eq_ignore_ascii_case(g),
        (Host(_), _) | (_, Host(_)) => false,
        (Secret(s), Secret(t)) => s == t,
        (Secret(_), _) | (_, Secret(_)) => false,
    }
}

/// Whether every resource key `b` names is also named by key `a`.
fn covers(a: Key, b: Key) -> bool {
    use Key::*;
    match (a, b) {
        (Unknown, _) | (_, Unknown) => false,
        (Workspace, Workspace | Dir(_) | File(_)) => true,
        (Dir(""), Workspace) => true,
        (Dir(d), Dir(e) | File(e)) => at_or_below(e, d),
        (File(f), File(g)) => f == g,
        (Host(h), Host(g)) => h.eq_ignore_ascii_case(g),
        (Secret(s), Secret(t)) => s == t,
        _ => false,
    }
}

fn keys(ks: &[String]) -> impl Iterator<Item = Key<'_>> + Clone {
    ks.iter().map(|k| Key::parse(k))
}

fn any_overlap(a: &[String], b: &[String]) -> bool {
    keys(a).any(|x| keys(b).any(|y| overlaps(x, y)))
}

/// The claims of a call that declared none: it may write anything, so it
/// conflicts with every call that touches something (P1, I7).
pub fn undeclared() -> Claims {
    Claims {
        reads: vec![],
        writes: vec!["*".into()],
        risk: Risk::Destructive,
    }
}

/// Whether two calls may not run together: one writes what the other reads
/// or writes, W ∩ (R ∪ W).
pub fn conflict(a: &Claims, b: &Claims) -> bool {
    any_overlap(&a.writes, &b.reads)
        || any_overlap(&a.writes, &b.writes)
        || any_overlap(&b.writes, &a.reads)
}

/// Whether `child` lies inside `grant`: each read is covered by a key the
/// grant reads or writes, and each write by a key it writes (W3).
pub fn within(child: &Claims, grant: &Claims) -> bool {
    child
        .reads
        .iter()
        .all(|r| covered(r, &grant.reads) || covered(r, &grant.writes))
        && child.writes.iter().all(|w| covered(w, &grant.writes))
}

/// Whether one of `by` names everything `key` names.
pub(crate) fn covered(key: &str, by: &[String]) -> bool {
    let k = Key::parse(key);
    keys(by).any(|g| covers(g, k))
}

/// Which calls of one model response run together. Whatever the groups,
/// results are appended in model order (L3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schedule {
    /// Groups run one after another; the calls of one group may run
    /// together. Each holds indices into the calls, in model order.
    pub groups: Vec<Vec<usize>>,
    /// Calls refused because their claims lie outside their ancestors'
    /// grants (W3).
    pub refused: Vec<usize>,
}

/// Schedules the calls of one model response, in model order. A call with
/// no declaration gets [`undeclared`] claims (P1, I7).
///
/// `held_by_ancestors` holds the grants of the calls that started this
/// subagent, and is empty for a top-level call. A subagent's call must lie
/// inside each of them, and never waits for them (W3). A call takes all its
/// claims at once (W2): it goes in the group after the last earlier call it
/// conflicts with.
pub fn schedule(calls: &[Option<Claims>], held_by_ancestors: &[Claims]) -> Schedule {
    let none = undeclared();
    let claims: Vec<&Claims> = calls.iter().map(|c| c.as_ref().unwrap_or(&none)).collect();
    let mut group = vec![None; claims.len()];
    let mut refused = Vec::new();
    for (i, c) in claims.iter().enumerate() {
        if !held_by_ancestors.iter().all(|g| within(c, g)) {
            refused.push(i);
            continue;
        }
        let after = (0..i)
            .filter_map(|j| group[j].filter(|_| conflict(claims[j], c)))
            .max();
        group[i] = Some(after.map_or(0, |g: usize| g + 1));
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, g) in group.iter().enumerate() {
        if let Some(g) = *g {
            if groups.len() <= g {
                groups.resize(g + 1, Vec::new());
            }
            groups[g].push(i);
        }
    }
    Schedule { groups, refused }
}
