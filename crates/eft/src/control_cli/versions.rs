//! The page of versions: the graph of the commits and the candidates.

use tui::{Spans, Style};
use versions::Version;

use super::Control;
use super::archive::task;
use super::list::{Item, TALL, command, count, day, field, short, some, title};
use crate::graph;
use crate::graph::Node;
use crate::overview::{Agent, Candidate, Changes, Talk, manifest};
use crate::story::thousands;
use crate::text::{clean_line, home_short};

/// What is in the graph of the versions, from the top.
pub(super) enum Shown<'a> {
    Commit(&'a Version),
    Changes(&'a Changes),
}

/// The colours of the lines of the graph: that of `main`, then the forks.
const LINES: [Style; 5] = [
    Style::Rgb(97, 175, 239),
    Style::Ask,
    Style::Code,
    Style::You,
    Style::Math,
];

impl Control {
    /// The commits of the agent, each beside its place in the graph.
    pub(super) fn graph(&self, agent: &Agent) -> Vec<Item> {
        let shown = shown(agent);
        let dirs: Vec<String> = agent.changes.iter().map(Changes::id).collect();
        let mut dirs = dirs.iter();
        let nodes: Vec<Node> = shown
            .iter()
            .map(|shown| match shown {
                Shown::Commit(v) => Node {
                    id: &v.commit.0,
                    parents: v.parents.iter().map(|p| p.0.as_str()).collect(),
                    open: false,
                },
                Shown::Changes(c) => Node {
                    id: dirs.next().map_or("", String::as_str),
                    parents: vec![&c.on.0],
                    open: true,
                },
            })
            .collect();
        let main = agent.versions.first().map_or("", |v| &v.commit.0);
        let drawn = graph::draw(&nodes, main);
        let items = shown.iter().zip(drawn);
        let item = |(shown, drawn): (&Shown, [Vec<graph::Piece>; TALL])| {
            let mut item = match shown {
                Shown::Commit(v) => self.commit(agent, v),
                Shown::Changes(c) => {
                    let files = count(c.files.len(), "file");
                    let about = format!("{files} · eft uses only what is committed");
                    let of = |cand: &&Candidate| cand.dir.as_ref() == Some(&c.dir);
                    let on = match agent.candidates.iter().find(of) {
                        Some(cand) => format!("cand/{}", cand.id),
                        None => "the source".into(),
                    };
                    let name = format!("Not committed in {}", clean_line(&on));
                    Item::new(name, vec![(Style::Dim, about)])
                }
            };
            item.before = drawn.map(|row| {
                let piece = |(lane, c): (usize, char)| (LINES[lane % LINES.len()], c.into());
                row.into_iter().map(piece).collect()
            });
            item
        };
        items.map(item).collect()
    }

    /// A commit in the list: its message, and the branches it is the last
    /// of.
    fn commit(&self, agent: &Agent, v: &Version) -> Item {
        let mut about: Spans = Vec::new();
        let mut say = |style, text: String| {
            about.push((style, text));
            about.push((Style::Dim, " · ".into()));
        };
        if v.commit == agent.live {
            say(Style::Math, "live".into());
        }
        for branch in &v.branches {
            let cand = agent.candidate(branch);
            match cand {
                None if branch == "main" => say(LINES[0], "main".into()),
                None => say(Style::Ask, clean_line(branch)),
                Some(c) => {
                    let style = match c.rejected {
                        Some(_) => Style::Error,
                        None => Style::Ask,
                    };
                    say(style, format!("{} {}", clean_line(branch), c.state));
                }
            }
        }
        let mut rest = format!(
            "{} · {}",
            short(&v.commit),
            day(v.at).split(' ').next().unwrap_or_default()
        );
        match self.seen.ran_on(&v.commit).count() {
            0 => {}
            n => rest.push_str(&format!(" · ran {}", count(n, "time"))),
        }
        about.push((Style::Dim, rest));
        Item::new(clean_line(&v.subject), about)
    }

    /// What a commit opens on.
    pub(super) fn about_version(&self, agent: &Agent, v: &Version) -> Vec<Spans> {
        let mut out = vec![
            field("version", &v.commit.0),
            field("change", &v.subject),
            field("date", &day(v.at)),
        ];
        if !v.tags.is_empty() {
            out.push(field("tags", &v.tags.join(", ")));
        }
        for branch in &v.branches {
            let far = match agent.apart(v) {
                _ if branch == "main" => String::new(),
                (0, 0) => ", where main is".into(),
                (ahead, behind) => {
                    format!(", {ahead} ahead of main and {behind} behind")
                }
            };
            out.push(field("branch", &format!("{branch}{far}")));
            let Some(c) = agent.candidate(branch) else {
                continue;
            };
            out.push(field("state", &c.state));
            if let Some(why) = &c.rejected {
                out.push(field("rejected", why));
            }
            if let Some(dir) = &c.dir {
                out.push(field("directory", &home_short(&dir.display().to_string())));
            }
        }
        out.push(Vec::new());
        match manifest(self.source.as_deref(), &v.commit) {
            Ok(m) => out.extend([
                field("model", &m.model.name),
                field("policies", &some(m.plugins.policies.join(", "))),
                field("tools", &some(m.plugins.tools.join(", "))),
                field("context", &some(m.plugins.context.join(", "))),
            ]),
            Err(e) => out.push(field("eft.toml", &e)),
        }
        out.push(Vec::new());
        // Yes and no to a conversation of two versions count in both.
        let on: Vec<&Talk> = self.seen.ran_on(&v.commit).collect();
        if !on.is_empty() {
            let sum = |of: fn(&Talk) -> u64| thousands(on.iter().map(|t| of(t)).sum());
            out.push(title("Conversations that ran on it"));
            out.push(vec![(
                Style::Dim,
                format!(
                    "you allowed {} calls and denied {}, for {} tokens",
                    sum(|t| t.allowed as u64),
                    sum(|t| t.denied as u64),
                    sum(|t| t.tokens)
                ),
            )]);
            for t in on {
                out.push(field(&day(t.last), &format!("{}  {}", t.id, task(t))));
            }
            out.push(Vec::new());
        }
        out.push(command(&format!("eft run --version {}", short(&v.commit))));
        // Only a commit of main can be gone back to.
        if agent.versions.iter().any(|m| m.commit == v.commit) {
            out.push(command(&format!("eft rollback {}", short(&v.commit))));
        }
        for c in v.branches.iter().filter_map(|b| agent.candidate(b)) {
            out.push(command(&format!("eft cand submit {}", c.id)));
        }
        out
    }
}

impl Changes {
    /// A name of its own in the graph, which no commit has.
    pub(super) fn id(&self) -> String {
        format!("in {}", self.dir.display())
    }
}

impl Agent {
    /// The branches beside `main`.
    pub(super) fn forks(&self) -> impl Iterator<Item = &String> {
        let all = self.graph.iter().flat_map(|v| &v.branches);
        all.filter(|branch| *branch != "main")
    }

    /// The candidate whose branch this is.
    fn candidate(&self, branch: &str) -> Option<&Candidate> {
        let id = branch.strip_prefix("cand/")?;
        self.candidates.iter().find(|c| c.id == id)
    }

    /// How many commits `v` has that `main` does not, and the other way.
    fn apart(&self, v: &Version) -> (usize, usize) {
        let made_from =
            |v: &'_ Version| -> Vec<String> { v.parents.iter().map(|p| p.0.clone()).collect() };
        let all: Vec<(String, Vec<String>)> = self
            .graph
            .iter()
            .map(|v| (v.commit.0.clone(), made_from(v)))
            .collect();
        let parents = all
            .iter()
            .map(|(id, from)| (id.as_str(), from.iter().map(String::as_str).collect()))
            .collect();
        let main = self.versions.first().map_or("", |v| &v.commit.0);
        graph::apart(&parents, &v.commit.0, main)
    }
}

/// The commits of `agent`, the latest first, and what is not committed just
/// before the commit it was changed from.
pub(super) fn shown(agent: &Agent) -> Vec<Shown<'_>> {
    let mut all = Vec::new();
    for v in &agent.graph {
        let on = agent.changes.iter().filter(|c| c.on == v.commit);
        all.extend(on.map(Shown::Changes));
        all.push(Shown::Commit(v));
    }
    all
}

/// What changes that are not committed open on.
pub(super) fn about_changes(c: &Changes) -> Vec<Spans> {
    const FILES: usize = 30;
    let dir = home_short(&c.dir.display().to_string());
    let mut out = vec![
        field("directory", &dir),
        field("changed from", &short(&c.on)),
        Vec::new(),
        title("Files that are not committed"),
    ];
    let files = c.files.iter().take(FILES);
    out.extend(files.map(|file| vec![(Style::Plain, clean_line(file))]));
    if c.files.len() > FILES {
        let more = format!("… {} more", c.files.len() - FILES);
        out.push(vec![(Style::Dim, more)]);
    }
    out.push(Vec::new());
    out.push(title("To make a version of them"));
    out.push(command(&format!("cd {dir} && git add -A && git commit")));
    out
}
