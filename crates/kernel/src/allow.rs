//! What you allow a conversation without asking: an answer you give in
//! advance to the asks it covers (A6). It only answers asks, so a deny
//! stays a deny.

use types::{Allow, Claims, Risk};

// One list for the policy, the gateway and this, the policy being another
// workspace.
#[path = "../../../plugins/policy-base/src/secret_names.rs"]
mod secret_names;

use secret_names::may_hold_secret;

/// Whether `allow` answers yes to an ask about a call with `claims`, in
/// a conversation that works in `workspace`.
///
/// `edits` covers a call that reads files and directories and writes
/// files, all inside the workspace, none with a name that often holds
/// secrets or eft's own (`.eft`), and destroys nothing. The gateway does
/// those reads and writes itself, within the claims, so the call can't
/// touch more. A write to a directory would let it write any name below,
/// a call that names nothing may do what the gateway doesn't see, and a
/// command claims the whole workspace and is destructive: none of them is
/// covered.
pub fn covers(allow: Allow, claims: &Claims, workspace: &str) -> bool {
    match allow {
        Allow::Ask => false,
        Allow::Edits => {
            let files = |key: &String| key.starts_with("file:");
            claims.risk != Risk::Destructive
                && !(claims.reads.is_empty() && claims.writes.is_empty())
                && claims.writes.iter().all(files)
                && claims
                    .reads
                    .iter()
                    .chain(&claims.writes)
                    .all(|key| inside(key, workspace))
        }
        Allow::All => true,
    }
}

/// Whether `key` is a file below `root`, or `root` or a directory below
/// it, and no name below `root` often holds secrets or is `.eft`, where
/// eft keeps its logs. A root of `/`, or an empty one, of a workspace not
/// known, has nothing below it here.
fn inside(key: &str, root: &str) -> bool {
    if root.is_empty() || root == "/" {
        return false;
    }
    let below = |p: &str| {
        let names = p.strip_prefix(root).and_then(|p| p.strip_prefix('/'));
        names.is_some_and(|names| {
            names.split('/').all(|name| {
                !matches!(name, "" | "." | "..")
                    && !may_hold_secret(name)
                    && !name.eq_ignore_ascii_case(".eft")
            })
        })
    };
    if let Some(p) = key.strip_prefix("file:") {
        below(p)
    } else if let Some(p) = key.strip_prefix("dir:") {
        // `dir:/w` and `dir:/w/` are one key.
        let p = p.strip_suffix('/').unwrap_or(p);
        p == root || below(p)
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(reads: &[&str], writes: &[&str], risk: Risk) -> Claims {
        let keys = |k: &[&str]| k.iter().map(|k| k.to_string()).collect();
        Claims {
            reads: keys(reads),
            writes: keys(writes),
            risk,
        }
    }

    #[test]
    fn edits_covers_files_inside_the_workspace_and_no_more() {
        let yes = [
            claims(&[], &["file:/w/a.txt"], Risk::Reversible),
            claims(
                &["file:/w/src/a.rs"],
                &["file:/w/src/a.rs"],
                Risk::Reversible,
            ),
            claims(&["dir:/w/"], &[], Risk::ReadOnly),
            claims(&["dir:/w/src"], &[], Risk::ReadOnly),
        ];
        for c in &yes {
            assert!(covers(Allow::Edits, c, "/w"), "{c:?}");
        }
        let no = [
            // A command.
            claims(&[], &["workspace:*"], Risk::Destructive),
            claims(&[], &["*"], Risk::Destructive),
            // Destructive, even inside.
            claims(&[], &["file:/w/a.txt"], Risk::Destructive),
            // Outside, or out through `..`, or a prefix that is not a parent.
            claims(&[], &["file:/etc/passwd"], Risk::Reversible),
            claims(&[], &["file:/w/../etc/passwd"], Risk::Reversible),
            claims(&[], &["file:/work/a.txt"], Risk::Reversible),
            claims(&["dir:/"], &[], Risk::ReadOnly),
            // A name that often holds secrets, as a file or on the way.
            claims(&["file:/w/.env"], &[], Risk::ReadOnly),
            claims(&[], &["file:/w/.git/config"], Risk::Reversible),
            claims(&["file:/w/keys/server.pem"], &[], Risk::ReadOnly),
            // A secret, or the network.
            claims(&["secret:openai"], &[], Risk::ReadOnly),
            claims(&["net:example.com"], &[], Risk::ReadOnly),
            // A write to a directory: any name below it, `.env` too.
            claims(&[], &["dir:/w/"], Risk::Reversible),
            claims(&[], &["dir:/w/src"], Risk::Reversible),
            // eft's own logs, where the workspace holds them.
            claims(&[], &["file:/w/.eft/store/log.jsonl"], Risk::Reversible),
            claims(&["dir:/w/.eft/"], &[], Risk::ReadOnly),
            // Nothing named, and not only a read.
            claims(&[], &[], Risk::Reversible),
        ];
        for c in &no {
            assert!(!covers(Allow::Edits, c, "/w"), "{c:?}");
        }
        // With no workspace known, nothing is inside it; nor with `/`,
        // however a key is spelled.
        for c in &yes {
            assert!(!covers(Allow::Edits, c, ""), "{c:?}");
        }
        for key in ["file:/etc/passwd", "file://etc/passwd", "dir://", "dir:/"] {
            let c = claims(&[key], &[], Risk::ReadOnly);
            assert!(!covers(Allow::Edits, &c, "/"), "{key}");
        }
    }

    #[test]
    fn ask_covers_nothing_and_all_covers_everything() {
        let c = claims(&[], &["workspace:*"], Risk::Destructive);
        assert!(!covers(Allow::Ask, &c, "/w"));
        assert!(covers(Allow::All, &c, "/w"));
        let none = claims(&[], &[], Risk::ReadOnly);
        assert!(!covers(Allow::Ask, &none, "/w"));
    }
}
