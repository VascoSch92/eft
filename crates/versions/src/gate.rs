//! Candidates, the gate, promotion and rollback.
//!
//! `main` is the agent's history. A change that the agent proposes is a
//! candidate: commits on a branch `cand/<id>` that starts at `main`, with
//! a directory of its own to change the files in. Only
//! [`Versions::promote`] moves `main`, only to a commit that
//! [`Versions::gate`] passed, and only by a fast-forward, so what lands is
//! the tree that was checked (U4). The version that runs is `HEAD`: the
//! last commit of `main`, until [`Versions::rollback`] puts it on an
//! earlier one. `main` keeps every commit, so a conversation can always be
//! loaded again at the commit it ran (U2).
//!
//! The gate here is the mechanical one. It asks whether a candidate may
//! land, not whether it is better:
//!
//! - It changes only what is the loop's: `eft.toml` and the crates of
//!   plugins that eft does not ship (U1).
//! - In `eft.toml` it changes only `[plugins]`, and takes no policy out of
//!   it (T1). The rest is yours: the model, its key, the budget. A policy
//!   that is added can only refuse more (I4); one that is taken out lets
//!   more through.
//! - Each crate it changes builds into one file, whenever it is built.
//!   What is kept for a crate is then what its source builds into.
//! - Every plugin it binds loads as the kind its slot needs.
//!
//! A crate's code runs when it is built, so the first two are checked
//! before anything is built.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use host::Host;
use types::{CandId, Commit};

use crate::{Error, Shipped, Versions, git};

/// The agent's history.
const MAIN: &str = "refs/heads/main";

/// The start of the name of a candidate's branch.
const BRANCH: &str = "cand/";

/// How often `main` may move under a candidate before the other
/// candidates wait for it (W5). Without that, others could land before it
/// for ever.
pub const SUPERSEDED: u32 = 3;

/// A change that has not landed: the branch `cand/<id>`.
#[derive(Debug)]
pub struct Candidate {
    pub id: CandId,
    /// The last commit on its branch.
    pub commit: Commit,
    /// Where its files are changed: a worktree of the source.
    pub dir: Option<PathBuf>,
    /// How often `main` moved under it.
    pub superseded: u32,
    /// Why the gate refused `commit`, if it did.
    pub rejected: Option<String>,
}

/// A candidate that the gate passed. Only [`Versions::gate`] makes one, so
/// nothing is promoted without it.
#[derive(Debug)]
pub struct Passed {
    id: CandId,
    commit: Commit,
    /// The last commit of `main` when it passed.
    base: Commit,
}

impl Passed {
    /// The commit that passed.
    pub fn commit(&self) -> &Commit {
        &self.commit
    }
}

/// Why a candidate did not pass.
#[derive(Debug, PartialEq)]
pub enum Rejected {
    /// It has no commit that `main` lacks.
    Empty,
    /// `main` moved under it. It is rebased and gated again.
    Superseded,
    /// This candidate was superseded [`SUPERSEDED`] times, and goes first.
    Waits(CandId),
    /// It changes this path, which is not the loop's.
    Path(String),
    /// It changes this, which only you change.
    Frozen(String),
    /// It changes this crate, which no slot is bound to.
    Unbound(String),
    /// This crate did not build.
    Build(String, String),
    /// This crate does not build into one file.
    Hash(String),
    /// Its plugins do not load.
    Load(String),
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rejected::Empty => f.write_str("it has no commit that main lacks"),
            Rejected::Superseded => f.write_str(
                "main moved under it: rebase it onto main (`git rebase main` in its \
                 directory) and submit it again",
            ),
            Rejected::Waits(id) => write!(
                f,
                "it waits for candidate `{}`, which main moved under {SUPERSEDED} times: \
                 submit or drop that one first",
                id.0
            ),
            Rejected::Path(path) => write!(
                f,
                "it changes {path}: a candidate changes eft.toml and the crates of its own \
                 plugins, plugins/<name>/, not what eft ships"
            ),
            Rejected::Frozen(what) => write!(f, "it changes {what}, which only you change"),
            Rejected::Unbound(name) => write!(
                f,
                "it changes the crate plugins/{name}/, which eft.toml binds to no slot"
            ),
            Rejected::Build(name, why) => write!(f, "plugin `{name}` was not built: {why}"),
            Rejected::Hash(name) => write!(
                f,
                "plugin `{name}` does not build into one file: two builds of it differ, or \
                 a build differs from what is kept for it"
            ),
            Rejected::Load(why) => f.write_str(why),
        }
    }
}

/// What `git` says, or why it failed.
fn said(mut git: Command, what: &str) -> Result<String, Error> {
    let out = git
        .output()
        .map_err(|e| Error::Source(format!("git: {e}")))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(Error::Source(format!("git {what}: {}", said.trim())))
}

/// The candidate that the others wait for, if there is one (W5).
fn first(all: &[Candidate]) -> Option<&CandId> {
    all.iter()
        .filter(|c| c.superseded >= SUPERSEDED)
        .max_by(|a, b| a.superseded.cmp(&b.superseded).then(b.id.cmp(&a.id)))
        .map(|c| &c.id)
}

/// The date that is `days` after 1 January 1970, as `2026-12-21`. After
/// Howard Hinnant's `civil_from_days`.
fn date(days: i64) -> String {
    let z = days + 719_468;
    let (era, day) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let of_year = day - (365 * year + year / 4 - year / 100);
    let m = (5 * of_year + 2) / 153;
    let d = of_year - (153 * m + 2) / 5 + 1;
    let m = if m < 10 { m + 3 } else { m - 9 };
    let y = year + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

impl Versions {
    /// `git` in the source, for what changes its files.
    fn tree(&self) -> Command {
        let mut git = git(&self.git_dir);
        git.arg("--work-tree")
            .arg(&self.source)
            .current_dir(&self.source);
        git
    }

    /// Whether `a` is `b` or a commit before it.
    fn before(&self, a: &Commit, b: &Commit) -> Result<bool, Error> {
        let out = git(&self.git_dir)
            .args(["merge-base", "--is-ancestor", &a.0, &b.0])
            .output()
            .map_err(|e| Error::Source(format!("git: {e}")))?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => {
                let said = String::from_utf8_lossy(&out.stderr);
                Err(Error::Source(format!("git merge-base: {}", said.trim())))
            }
        }
    }

    /// Notes `value` for the candidate `id`, with its branch: git forgets
    /// it when the branch goes.
    fn note(&self, id: &CandId, name: &str, value: &str) -> Result<(), Error> {
        let mut config = git(&self.git_dir);
        config.args(["config", &format!("branch.{BRANCH}{}.{name}", id.0), value]);
        said(config, "config").map(drop)
    }

    /// Makes a candidate: a branch at the last commit of `main`, and a
    /// directory in `dir` to change its files in.
    pub fn new_candidate(&self, dir: &Path) -> Result<Candidate, Error> {
        let base = self.resolve(MAIN)?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let seed = format!("{} {:?} {}", base.0, now, std::process::id());
        let id = event_log::line_digest(seed.as_bytes()).0;
        let id = id.trim_start_matches("sha256:")[..8].to_string();
        let at = dir.join(&id);
        let mut add = self.tree();
        add.args(["worktree", "add", "-q", "-b"])
            .arg(format!("{BRANCH}{id}"))
            .arg(&at)
            .arg(&base.0);
        said(add, "worktree add")?;
        Ok(Candidate {
            id: CandId(id),
            commit: base,
            dir: Some(at),
            superseded: 0,
            rejected: None,
        })
    }

    /// The candidates: every branch `cand/<id>`.
    pub fn candidates(&self) -> Result<Vec<Candidate>, Error> {
        let mut refs = git(&self.git_dir);
        let format = "--format=%(refname:short) %(objectname)";
        refs.args(["for-each-ref", format, &format!("refs/heads/{BRANCH}")]);
        let refs = said(refs, "for-each-ref")?;
        // What was noted for each: `<key>\n<value>`, each ended by a NUL.
        // Git fails when there is none.
        let notes = git(&self.git_dir)
            .args(["config", "-z", "--get-regexp"])
            .arg(format!("^branch\\.{BRANCH}"))
            .output()
            .map_err(|e| Error::Source(format!("git: {e}")))?;
        let notes = String::from_utf8_lossy(&notes.stdout).into_owned();
        let note = |id: &str, name: &str| {
            let key = format!("branch.{BRANCH}{id}.{name}");
            let found = notes.split('\0').filter_map(|n| n.split_once('\n'));
            found.filter(|(k, _)| *k == key).map(|(_, v)| v).next_back()
        };
        let mut trees = self.tree();
        trees.args(["worktree", "list", "--porcelain"]);
        let trees = said(trees, "worktree list")?;
        let dir = |id: &str| {
            let branch = format!("branch refs/heads/{BRANCH}{id}");
            let tree = trees
                .split("\n\n")
                .find(|t| t.lines().any(|l| l == branch))?;
            let path = tree.lines().find_map(|l| l.strip_prefix("worktree "))?;
            Some(PathBuf::from(path))
        };
        let mut all = Vec::new();
        for (name, commit) in refs.lines().filter_map(|l| l.split_once(' ')) {
            let id = name.trim_start_matches(BRANCH);
            let rejected = note(id, "rejected").and_then(|r| r.strip_prefix(commit));
            all.push(Candidate {
                id: CandId(id.into()),
                commit: Commit(commit.into()),
                dir: dir(id),
                superseded: note(id, "superseded")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0),
                rejected: rejected.map(|why| why.trim().to_string()),
            });
        }
        Ok(all)
    }

    /// Checks the candidate `id` against the last commit of `main`. What
    /// passes may be promoted; why another did not is noted with it.
    /// `upstream` names the plugins that eft ships, which no candidate
    /// changes.
    pub fn gate(
        &self,
        id: &CandId,
        host: &Host,
        kept: &Path,
        shipped: &[Shipped<'_>],
        upstream: &[&str],
    ) -> Result<Passed, Error> {
        let all = self.candidates()?;
        let Some(cand) = all.iter().find(|c| &c.id == id) else {
            return Err(Error::Source(format!("there is no candidate `{}`", id.0)));
        };
        let why = match self.check(cand, &all, host, kept, shipped, upstream)? {
            Ok(passed) => return Ok(passed),
            Err(why) => why,
        };
        match &why {
            // It may pass later as it is.
            Rejected::Empty | Rejected::Waits(_) => {}
            Rejected::Superseded => {
                self.note(id, "superseded", &(cand.superseded + 1).to_string())?
            }
            _ => {
                let line = why.to_string();
                let line = line.lines().next().unwrap_or_default();
                self.note(id, "rejected", &format!("{} {line}", cand.commit.0))?;
            }
        }
        Err(Error::Rejected(id.clone(), why))
    }

    fn check(
        &self,
        cand: &Candidate,
        all: &[Candidate],
        host: &Host,
        kept: &Path,
        shipped: &[Shipped<'_>],
        upstream: &[&str],
    ) -> Result<Result<Passed, Rejected>, Error> {
        if let Some(first) = first(all).filter(|first| **first != cand.id) {
            return Ok(Err(Rejected::Waits(first.clone())));
        }
        let (base, tip) = (self.resolve(MAIN)?, &cand.commit);
        if self.before(tip, &base)? {
            return Ok(Err(Rejected::Empty));
        }
        if !self.before(&base, tip)? {
            return Ok(Err(Rejected::Superseded));
        }

        // What it changes. A crate's code runs when it is built, so this
        // comes before any build.
        let mut diff = git(&self.git_dir);
        diff.args(["diff", "--name-only", "-z", "--no-renames"])
            .args([&base.0, &tip.0]);
        let diff = said(diff, "diff")?;
        let mut crates = BTreeSet::new();
        for path in diff.split('\0').filter(|p| !p.is_empty()) {
            let krate = path
                .strip_prefix("plugins/")
                .and_then(|p| p.split_once('/'));
            match krate {
                Some((name, _)) if !upstream.contains(&name) => {
                    crates.insert(name.to_string());
                }
                None if path == "eft.toml" => {}
                _ => return Ok(Err(Rejected::Path(path.into()))),
            }
        }
        let new = match self.manifest(tip) {
            Ok(new) => new.plugins,
            Err(e) => return Ok(Err(Rejected::Load(e.to_string()))),
        };
        let rest = |commit: &Commit| -> Result<toml::Table, Error> {
            let text = self.read(commit, "eft.toml")?;
            let text = String::from_utf8_lossy(&text);
            let mut all: toml::Table =
                toml::from_str(&text).map_err(|e| Error::Manifest(e.to_string()))?;
            all.remove("plugins");
            Ok(all)
        };
        if rest(&base)? != rest(tip)? {
            let what = "eft.toml outside [plugins]";
            return Ok(Err(Rejected::Frozen(what.into())));
        }
        let old = self.manifest(&base)?.plugins.policies;
        if let Some(gone) = old.iter().find(|p| !new.policies.contains(p)) {
            let what = format!("the policies: it takes `{gone}` out");
            return Ok(Err(Rejected::Frozen(what)));
        }

        let bound = [&new.messages].into_iter().chain(&new.context);
        let bound = bound.chain(&new.policies).chain(&new.tools);
        let bound: Vec<&String> = bound.chain(&new.models).collect();
        for name in &crates {
            let krate = self.at(tip, &format!("plugins/{name}"))?;
            // It may take a crate out.
            let Some(krate) = krate.filter(|dir| dir.kind == "tree") else {
                continue;
            };
            if !bound.contains(&name) {
                return Ok(Err(Rejected::Unbound(name.clone())));
            }
            match self.rebuilt(tip, name, &krate, kept) {
                Ok(true) => {}
                Ok(false) => return Ok(Err(Rejected::Hash(name.clone()))),
                Err(Error::Build(_, why)) => return Ok(Err(Rejected::Build(name.clone(), why))),
                Err(e) => return Err(e),
            }
        }
        if let Err(e) = self.plugins(tip, host, kept, shipped) {
            return Ok(Err(Rejected::Load(e.to_string())));
        }
        Ok(Ok(Passed {
            id: cand.id.clone(),
            commit: tip.clone(),
            base,
        }))
    }

    /// Lands what passed: moves `main` forward to it and tags it, as
    /// `h/2026-12-21.1`. If `main` moved since it passed, it is
    /// superseded: nothing lands that was not checked as it is. Returns
    /// the tag.
    pub fn promote(&self, passed: Passed) -> Result<String, Error> {
        let Passed { id, commit, base } = passed;
        let all = self.candidates()?;
        if let Some(first) = first(&all).filter(|first| **first != id) {
            return Err(Error::Rejected(id, Rejected::Waits(first.clone())));
        }
        let cand = all.iter().find(|c| c.id == id);
        let moved = || Ok::<bool, Error>(self.resolve(MAIN)? != base);
        // On `main`, the files of the source move with it. `main` moves
        // only from the commit the gate saw, whoever else moves it.
        let mut head = git(&self.git_dir);
        head.args(["symbolic-ref", "-q", "HEAD"]);
        let land = if said(head, "symbolic-ref").is_ok_and(|head| head == MAIN) {
            let mut merge = self.tree();
            merge.args(["merge", "-q", "--ff-only", &commit.0]);
            merge
        } else {
            let mut update = git(&self.git_dir);
            update.args(["update-ref", MAIN, &commit.0, &base.0]);
            update
        };
        let landed = if moved()? {
            false
        } else {
            match said(land, "merge") {
                Ok(_) => true,
                // Another eft moved `main` just now. Any other failure
                // is git's, as files in the source that are in the way.
                Err(_) if moved()? => false,
                Err(e) => return Err(e),
            }
        };
        if !landed {
            if let Some(cand) = cand {
                self.note(&id, "superseded", &(cand.superseded + 1).to_string())?;
            }
            return Err(Error::Rejected(id, Rejected::Superseded));
        }

        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let day = date(now.map_or(0, |d| d.as_secs() / 86_400) as i64);
        let mut tags = git(&self.git_dir);
        tags.args(["tag", "-l", &format!("h/{day}.*")]);
        let last = said(tags, "tag")?;
        let last = last
            .lines()
            .filter_map(|t| t.rsplit_once('.')?.1.parse().ok());
        let tag = format!("h/{day}.{}", last.max().unwrap_or(0u32) + 1);
        // A plain name for the commit, whatever your git does with the
        // tags you make: one that is signed asks for a message.
        let mut name = git(&self.git_dir);
        name.args(["-c", "tag.gpgSign=false", "tag", &tag, &commit.0]);
        said(name, "tag")?;
        // Its branch and directory have no more use, unless something
        // was changed there since.
        if cand.is_some_and(|c| c.commit == commit) {
            let _ = self.drop_candidate(&id);
        }
        Ok(tag)
    }

    /// Removes the candidate `id`: its directory and its branch. Not a
    /// directory with changes that are not committed.
    pub fn drop_candidate(&self, id: &CandId) -> Result<(), Error> {
        let all = self.candidates()?;
        let Some(cand) = all.iter().find(|c| &c.id == id) else {
            return Err(Error::Source(format!("there is no candidate `{}`", id.0)));
        };
        if let Some(dir) = &cand.dir {
            let mut remove = self.tree();
            remove.args(["worktree", "remove"]).arg(dir);
            said(remove, "worktree remove")?;
        }
        let mut branch = git(&self.git_dir);
        branch.args(["branch", "-q", "-D", &format!("{BRANCH}{}", id.0)]);
        said(branch, "branch").map(drop)
    }

    /// Makes `rev` the version that runs: a commit that `main` has. `main`
    /// keeps what came after it, and `rollback("main")` runs that again.
    /// Returns the commit.
    pub fn rollback(&self, rev: &str) -> Result<Commit, Error> {
        let (to, main) = (self.resolve(rev)?, self.resolve(MAIN)?);
        if !self.before(&to, &main)? {
            let why = format!("`{rev}` is no commit that main has");
            return Err(Error::Source(why));
        }
        let mut checkout = self.tree();
        checkout.args(["checkout", "-q"]);
        if to == main {
            checkout.arg("main");
        } else {
            checkout.args(["--detach", &to.0]);
        }
        said(checkout, "checkout")?;
        Ok(to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_is_a_date() {
        for (days, day) in [
            (0, "1970-01-01"),
            (11_016, "2000-02-29"),
            (11_017, "2000-03-01"),
            (19_723, "2024-01-01"),
            (20_808, "2026-12-21"),
        ] {
            assert_eq!(date(days), day);
        }
    }

    #[test]
    fn the_candidate_superseded_most_goes_first() {
        let cand = |id: &str, superseded| Candidate {
            id: CandId(id.into()),
            commit: Commit(String::new()),
            dir: None,
            superseded,
            rejected: None,
        };
        let below = [cand("a", SUPERSEDED - 1), cand("b", 0)];
        assert_eq!(first(&below), None);
        let one = [cand("a", 0), cand("b", SUPERSEDED), cand("c", 1)];
        assert_eq!(first(&one), Some(&CandId("b".into())));
        // Of two, the one that waited longer; of two alike, one, always
        // the same.
        let two = [cand("b", SUPERSEDED), cand("a", SUPERSEDED + 1)];
        assert_eq!(first(&two), Some(&CandId("a".into())));
        let alike = [cand("b", SUPERSEDED), cand("a", SUPERSEDED)];
        assert_eq!(first(&alike), Some(&CandId("a".into())));
    }
}
