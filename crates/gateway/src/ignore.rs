//! What a `.gitignore` names, for a search to skip.
//!
//! One file's patterns, read as git reads them: a `#` line is a comment,
//! `!` takes a name back, a `/` at the end names directories only, a `/`
//! anywhere else ties the pattern to the file's directory, and `*`, `?`,
//! `[a-z]` and `**` match as in git. A class such as `[[:alpha:]]` is not
//! read. Case counts, as for git with `core.ignoreCase` off. Git turns
//! that setting on in a repository it makes on a file system that ignores
//! case, and then also ignores a name that differs from a pattern in case
//! only: a search does not. Matching takes time in proportion to the
//! pattern times the path, whatever the pattern, so a file from the
//! workspace can't stall a search.

/// The patterns of one `.gitignore`.
pub(crate) struct Ignore {
    rules: Vec<Rule>,
}

struct Rule {
    /// The pattern, one part for each name of a path. The part `**`
    /// stands for any number of names, none too.
    parts: Vec<Vec<char>>,
    /// `!pattern`: what it matches is not ignored after all.
    negated: bool,
    /// `pattern/`: it matches directories only.
    dir_only: bool,
}

const ANY_NAMES: [char; 2] = ['*', '*'];

impl Ignore {
    pub(crate) fn parse(text: &str) -> Ignore {
        Ignore {
            rules: text.lines().filter_map(rule).collect(),
        }
    }

    /// What the file says of `path`, given from the file's directory:
    /// `Some(true)` to ignore it, `Some(false)` to keep it whatever a
    /// `.gitignore` above says, `None` nothing. The last pattern that
    /// matches decides.
    pub(crate) fn names(&self, path: &str, is_dir: bool) -> Option<bool> {
        let names: Vec<Vec<char>> = path.split('/').map(|n| n.chars().collect()).collect();
        // A part that is not `**` matches one name.
        let name = |parts: &[Vec<char>], name: &Vec<char>| {
            matches(parts.first()?, name, |c| *c == '*', item).then_some(1)
        };
        self.rules
            .iter()
            .rev()
            .find(|r| {
                (is_dir || !r.dir_only) && matches(&r.parts, &names, |p| *p == ANY_NAMES, name)
            })
            .map(|r| !r.negated)
    }
}

/// One line of a `.gitignore`, if it is a pattern.
fn rule(line: &str) -> Option<Rule> {
    // Spaces at the end count only after a backslash.
    let mut line = line;
    while line.ends_with(' ') && !line.ends_with("\\ ") {
        line = &line[..line.len() - 1];
    }
    if line.starts_with('#') {
        return None;
    }
    let (negated, line) = match line.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    let (dir_only, line) = match line.strip_suffix('/') {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    // With a `/` at its start or inside it, a pattern is a path from the
    // file's directory. Without one, it is a name at any depth.
    let anywhere = !line.contains('/');
    let line = line.strip_prefix('/').unwrap_or(line);
    if line.is_empty() {
        return None;
    }
    let mut parts: Vec<Vec<char>> = line.split('/').map(|p| p.chars().collect()).collect();
    if anywhere {
        parts.insert(0, ANY_NAMES.to_vec());
    }
    // `a/**` is what is inside `a`, not `a`.
    if parts.last().is_some_and(|p| *p == ANY_NAMES) {
        parts.push(vec!['*']);
    }
    Some(Rule {
        parts,
        negated,
        dir_only,
    })
}

/// Whether the items of `pattern` match those of `text`, in order and to
/// the end. An item that `is_any` matches any run of items of `text`, and
/// another one matches a single item as `one` says. After a mismatch, only
/// the last run is made longer: an earlier one can't do better.
fn matches<P, T>(
    pattern: &[P],
    text: &[T],
    is_any: impl Fn(&P) -> bool,
    one: impl Fn(&[P], &T) -> Option<usize>,
) -> bool {
    let (mut p, mut t) = (0, 0);
    // Where the pattern goes on after the last run, and where that run ends.
    let mut run: Option<(usize, usize)> = None;
    while t < text.len() {
        if pattern.get(p).is_some_and(&is_any) {
            p += 1;
            run = Some((p, t));
        } else if let Some(used) = one(&pattern[p..], &text[t]) {
            p += used;
            t += 1;
        } else if let Some((after, end)) = run {
            p = after;
            t = end + 1;
            run = Some((after, end + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(is_any)
}

/// How many characters of a part its first item takes, if it matches `c`:
/// `?` is any character, `[a-z]` one of a set, `\x` the character `x`.
fn item(part: &[char], c: &char) -> Option<usize> {
    match *part {
        [] => None,
        ['?', ..] => Some(1),
        ['\\', x, ..] => (x == *c).then_some(2),
        ['[', ref rest @ ..] => match set(rest, *c) {
            Some((true, used)) => Some(used + 1),
            Some((false, _)) => None,
            // No `]` closes it: a plain `[`.
            None => (*c == '[').then_some(1),
        },
        [x, ..] => (x == *c).then_some(1),
    }
}

/// Whether `c` is in the set that starts `part`, after its `[`, and how
/// many characters the set takes, with its `]`. `None` if nothing closes it.
fn set(part: &[char], c: char) -> Option<(bool, usize)> {
    let negated = matches!(part.first(), Some('!' | '^'));
    let first = usize::from(negated);
    let mut i = first;
    let mut found = false;
    // One character of the set, after a backslash too.
    let next = |i: &mut usize| {
        if part.get(*i) == Some(&'\\') {
            *i += 1;
        }
        *i += 1;
        part.get(*i - 1).copied()
    };
    loop {
        // A `]` that comes first is in the set.
        if part.get(i) == Some(&']') && i > first {
            return Some((found != negated, i + 1));
        }
        let low = next(&mut i)?;
        // A range, unless the `-` is the last of the set.
        let range = part.get(i) == Some(&'-') && part.get(i + 1).is_some_and(|&c| c != ']');
        let high = if range {
            i += 1;
            next(&mut i)?
        } else {
            low
        };
        found |= (low..=high).contains(&c);
    }
}

#[cfg(test)]
mod tests {
    use super::Ignore;

    /// Whether a file with these lines ignores the file `path`.
    fn ignores(lines: &str, path: &str) -> bool {
        Ignore::parse(lines).names(path, false) == Some(true)
    }

    #[test]
    fn a_name_matches_at_any_depth_and_a_path_from_the_files_directory() {
        assert!(ignores("target", "target"));
        assert!(ignores("target", "a/b/target"));
        assert!(!ignores("target", "targets"));
        // Case counts.
        assert!(!ignores("target", "Target"));
        assert!(ignores("/target", "target"));
        assert!(!ignores("/target", "a/target"));
        assert!(ignores("doc/*.txt", "doc/a.txt"));
        assert!(!ignores("doc/*.txt", "doc/sub/a.txt"));
        assert!(!ignores("doc/*.txt", "x/doc/a.txt"));
    }

    #[test]
    fn stars_marks_and_sets_match_as_in_git() {
        assert!(ignores("*.py[cod]", "a/x.pyc"));
        assert!(!ignores("*.py[cod]", "a/x.py"));
        assert!(ignores("a?c", "abc") && !ignores("a?c", "a/c"));
        assert!(ignores("[!a-c]x", "dx") && !ignores("[!a-c]x", "bx"));
        assert!(ignores("[]-]x", "]x") && ignores("[]-]x", "-x"));
        assert!(ignores("[x", "[x"));
        assert!(ignores("\\#x", "#x") && !ignores("#x", "#x"));
        assert!(ignores("x\\ ", "x ") && ignores("x  ", "x"));
        assert!(ignores("**/b", "b") && ignores("**/b", "a/a/b"));
        assert!(ignores("a/**/b", "a/b") && ignores("a/**/b", "a/x/y/b"));
        assert!(ignores("a/**", "a/b/c") && !ignores("a/**", "a"));
        assert!(ignores("a*b*c", "aXbXbXc") && !ignores("a*b*c", "aXbXb"));
    }

    #[test]
    fn the_last_pattern_decides_and_a_slash_at_the_end_names_directories() {
        let file = Ignore::parse("*.log\n!keep.log\nbuild/\n");
        assert_eq!(file.names("a.log", false), Some(true));
        assert_eq!(file.names("keep.log", false), Some(false));
        assert_eq!(file.names("a.txt", false), None);
        assert_eq!(file.names("build", true), Some(true));
        assert_eq!(file.names("build", false), None);
    }

    #[test]
    fn a_pattern_full_of_stars_is_matched_in_no_time() {
        let stars = "*a".repeat(40) + "b";
        assert!(!ignores(&stars, &"a".repeat(4_000)));
        let any = "**/a/".repeat(40) + "b";
        assert!(!ignores(&any, &"a/".repeat(2_000)));
    }
}
