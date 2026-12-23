//! The versions of the agent as git draws them: `main` in a straight line
//! at the left, and what was forked from it beside it. Only the drawing:
//! nothing here reads the source.

use std::collections::{HashMap, HashSet};

/// The rows each commit has: its own, and two on the way to the next.
pub const ROWS: usize = 3;

/// A commit, or what is not committed yet, by a name of its own.
pub struct Node<'a> {
    pub id: &'a str,
    pub parents: Vec<&'a str>,
    /// It is drawn as a ring: it is not committed.
    pub open: bool,
}

/// A piece of the drawing: the lane whose line it is, and what it shows.
pub type Piece = (usize, char);

/// A lane: the commit its line leads to, and whether the line has begun.
type Lane<'a> = Option<(&'a str, bool)>;

/// The drawing beside each of `nodes`, which are in the order they are
/// shown in, a commit before those it was made from. The line of `main`, its
/// last commit, is always the first.
pub fn draw(nodes: &[Node], main: &str) -> Vec<[Vec<Piece>; ROWS]> {
    let mut lanes: Vec<Lane> = vec![Some((main, false))];
    nodes.iter().map(|node| row(node, &mut lanes)).collect()
}

fn row<'a>(node: &Node<'a>, lanes: &mut Vec<Lane<'a>>) -> [Vec<Piece>; ROWS] {
    let leads = |lane: &Lane, to: &str| lane.is_some_and(|(id, _)| id == to);
    let here: Vec<usize> = (0..lanes.len())
        .filter(|&k| leads(&lanes[k], node.id))
        .collect();
    let first = node.parents.first().copied();
    let at = match (here.first(), first) {
        (Some(&k), _) => k,
        // What is not committed on `main` is at the head of its line.
        (None, Some(parent)) if node.open && lanes[0] == Some((parent, false)) => 0,
        // The first lane is of `main` alone.
        (None, _) => free(lanes, 1),
    };
    // The lines that end here were forked from this commit.
    let end = here.last().copied().unwrap_or(at).max(at);
    let mut own = Vec::new();
    for (k, lane) in lanes.iter().enumerate() {
        let line = match k {
            k if k == at => (at, if node.open { '○' } else { '●' }),
            k if here.contains(&k) && k == end => (k, '╯'),
            k if here.contains(&k) => (k, '┴'),
            k if lane.is_some_and(|(_, begun)| begun) => {
                (k, if k < end && k > at { '┼' } else { '│' })
            }
            k if k > at && k < end => (end, '─'),
            _ => (k, ' '),
        };
        own.push(line);
        own.push((end, if k >= at && k < end { '─' } else { ' ' }));
    }

    for k in here {
        lanes[k] = None;
    }
    lanes[at] = first.map(|parent| (parent, true));
    // A merge: a line begins for each other commit it was made from.
    let mut last = at;
    let mut begun = Vec::new();
    for parent in node.parents.iter().skip(1) {
        last = free(lanes, last + 1);
        lanes[last] = Some((parent, true));
        begun.push(last);
    }
    let mut under = Vec::new();
    let mut after = Vec::new();
    for (k, lane) in lanes.iter().enumerate() {
        let on = lane.is_some_and(|(_, begun)| begun);
        let line = match k {
            k if k == at && last > at => (at, '├'),
            k if begun.contains(&k) => (k, if k == last { '╮' } else { '┬' }),
            k if on => (k, if k > at && k < last { '┼' } else { '│' }),
            k if k > at && k < last => (last, '─'),
            _ => (k, ' '),
        };
        under.push(line);
        under.push((last, if k >= at && k < last { '─' } else { ' ' }));
        after.extend([(k, if on { '│' } else { ' ' }), (k, ' ')]);
    }
    while lanes.len() > 1 && lanes.last() == Some(&None) {
        lanes.pop();
    }
    [own, under, after]
}

/// The first lane from `from` on that has no line.
fn free(lanes: &mut Vec<Lane>, from: usize) -> usize {
    match (from..lanes.len()).find(|&k| lanes[k].is_none()) {
        Some(k) => k,
        None => {
            lanes.push(None);
            lanes.len() - 1
        }
    }
}

/// How many commits `tip` has that `main` does not, and `main` that `tip`
/// does not.
pub fn apart(parents: &HashMap<&str, Vec<&str>>, tip: &str, main: &str) -> (usize, usize) {
    let (tip, main) = (reached(parents, tip), reached(parents, main));
    (tip.difference(&main).count(), main.difference(&tip).count())
}

/// `from` and all it was made from.
fn reached<'a>(parents: &HashMap<&'a str, Vec<&'a str>>, from: &str) -> HashSet<&'a str> {
    let mut seen = HashSet::new();
    let mut next: Vec<&str> = vec![from];
    while let Some(id) = next.pop() {
        if let Some((id, made_from)) = parents.get_key_value(id)
            && seen.insert(*id)
        {
            next.extend(made_from);
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The drawing of `nodes`: each an id, `○` before one not committed,
    /// and those it was made from.
    fn drawn(nodes: &[(&str, &str)], main: &str) -> String {
        let nodes: Vec<Node> = nodes
            .iter()
            .map(|(id, parents)| Node {
                id: id.trim_start_matches('○'),
                parents: parents.split_whitespace().collect(),
                open: id.starts_with('○'),
            })
            .collect();
        let mut out = String::new();
        for (node, rows) in nodes.iter().zip(draw(&nodes, main)) {
            for (k, row) in rows.iter().enumerate() {
                let line: String = row.iter().map(|p| p.1).collect();
                let name = if k == 0 { node.id } else { "" };
                out.push_str(format!("{line}{name}").trim_end());
                out.push('\n');
            }
        }
        out
    }

    #[test]
    fn main_is_straight_and_the_forks_are_beside_it() {
        let shown = [
            ("only main", drawn(&[("b", "a"), ("a", "")], "b")),
            (
                "a fork of its last commit, and one of the commit before",
                drawn(
                    &[("y", "x"), ("z", "a"), ("x", "b"), ("b", "a"), ("a", "")],
                    "b",
                ),
            ),
            (
                "main went on, with changes not committed on both",
                drawn(
                    &[
                        ("○w", "c"),
                        ("c", "b"),
                        ("○v", "x"),
                        ("x", "a"),
                        ("b", "a"),
                        ("a", ""),
                    ],
                    "c",
                ),
            ),
            (
                "a merge into main, and one of main into a fork",
                drawn(
                    &[
                        ("m", "c x"),
                        ("y", "x c"),
                        ("c", "a"),
                        ("x", "a"),
                        ("a", ""),
                    ],
                    "m",
                ),
            ),
            (
                "three forks of one commit, and another start",
                drawn(
                    &[("x", "a"), ("y", "a"), ("z", "a"), ("o", ""), ("a", "")],
                    "a",
                ),
            ),
        ];
        let shown = shown.map(|(what, drawing)| format!("{what}:\n{drawing}"));
        insta::assert_snapshot!(shown.join("\n"));
    }

    #[test]
    fn how_far_a_fork_is_from_main() {
        let parents: HashMap<&str, Vec<&str>> = [
            ("c", vec!["b"]),
            ("b", vec!["a"]),
            ("y", vec!["x"]),
            ("x", vec!["a"]),
            ("a", vec![]),
        ]
        .into();
        assert_eq!(apart(&parents, "y", "c"), (2, 2));
        assert_eq!(apart(&parents, "b", "c"), (0, 1));
        assert_eq!(apart(&parents, "c", "c"), (0, 0));
        assert_eq!(apart(&parents, "gone", "c"), (0, 3));
    }
}
