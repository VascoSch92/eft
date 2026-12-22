//! Candidates, the gate, promotion and rollback.
//!
//! `main` is the agent's history. A change that the agent proposes is a
//! candidate: commits on a branch `cand/<id>` that starts at `main`, with
//! a directory of its own to change the files in. For a candidate, only
//! [`Versions::promote`] moves `main`, only to a commit that
//! [`Versions::gate`] passed, and only by a fast-forward, so what lands is
//! the tree that was checked (U4). What a new eft ships comes by
//! [`Versions::bump`], without the gate (U3). The version that runs is `HEAD`: the
//! last commit of `main`, until [`Versions::rollback`] puts it on an
//! earlier one. `main` keeps every commit, so a conversation can always be
//! loaded again at the commit it ran (U2).
//!
//! The gate here is the mechanical one. It asks whether a candidate may
//! land, not whether it is better:
//!
//! - It changes only what is the loop's: `eft.toml` and the crates of
//!   plugins that eft does not ship (U1), each with a plain name.
//! - In `eft.toml` it changes only `[plugins]` (T1). The rest is yours:
//!   the model, its key, the budget.
//! - It takes no policy out and changes the crate of none. A policy that
//!   is added can only refuse more (I4); one that is taken out or changed
//!   may let more through. Nor does it change the crate of the model's
//!   adapter, which says where the model's key is sent.
//! - Each crate it changes builds into one file, whenever it is built.
//!   What is kept for a crate is then what its source builds into.
//! - Every plugin it binds loads as the kind its slot needs, and a loop
//!   can start with them.
//!
//! A crate's code runs when it is built. On macOS the build is held to
//! its own directory. Elsewhere there is no sandbox yet: it runs as you,
//! and a crate is only as safe to submit as its code is to run. So the
//! first three are checked before anything is built.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use host::Host;
use types::{CandId, Commit};

use crate::{Error, Shipped, Versions, git};

/// The agent's history.
pub(crate) const MAIN: &str = "refs/heads/main";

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
    /// The last commit of `main` that was counted for that, or that it
    /// was made at.
    seen: Option<String>,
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
    /// Its plugin has the name of this other one, but for the case.
    Name(String, String),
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
                "it does not start at the last commit of main: rebase it onto main \
                 (`git rebase main` in its directory) and submit it again",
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
                 plugins, plugins/<name>/ with a name in lowercase letters, digits, - and \
                 _, not what eft ships"
            ),
            Rejected::Name(name, other) => write!(
                f,
                "its plugin `{name}` and plugins/{other} differ only in case, and some \
                 file systems hold the two as one"
            ),
            Rejected::Frozen(what) => write!(f, "it changes {what}, which only you change"),
            Rejected::Unbound(name) => write!(
                f,
                "it changes the crate plugins/{name}/, which eft.toml binds to no slot"
            ),
            Rejected::Build(name, why) => {
                write!(f, "plugin `{name}` was not built: {}", plain(why))
            }
            Rejected::Hash(name) => write!(
                f,
                "plugin `{name}` does not build into one file: two builds of it differ, or \
                 a build differs from what is kept for it"
            ),
            Rejected::Load(why) => f.write_str(&plain(why)),
        }
    }
}

/// What `git` wrote, as it wrote it, or why it failed.
pub(crate) fn wrote(mut git: Command, what: &str) -> Result<Vec<u8>, Error> {
    let out = git
        .output()
        .map_err(|e| Error::Source(format!("git: {e}")))?;
    if out.status.success() {
        return Ok(out.stdout);
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(Error::Source(format!("git {what}: {}", said.trim())))
}

/// What `git` says, or why it failed.
pub(crate) fn said(git: Command, what: &str) -> Result<String, Error> {
    let wrote = wrote(git, what)?;
    Ok(String::from_utf8_lossy(&wrote).trim().to_string())
}

/// `text` with nothing in it that a terminal obeys or shows as another
/// text. A candidate chose its paths, and what its build says.
pub(crate) fn plain(text: &str) -> String {
    let mut plain = String::new();
    for c in text.chars() {
        if c.is_ascii_graphic() || c == ' ' || c == '\n' {
            plain.push(c);
        } else {
            plain.extend(c.escape_default());
        }
    }
    plain
}

/// Why a build failed, in one line: the first that starts with `error`,
/// or else the first. Before it, cargo says what it compiles.
pub fn brief(said: &str) -> &str {
    let mut lines = said.lines().filter(|line| !line.trim().is_empty());
    let error = lines
        .clone()
        .find(|line| line.trim_start().starts_with("error"));
    error.or_else(|| lines.next()).unwrap_or_default().trim()
}

/// Whether `name` may name a plugin of a candidate: lowercase letters,
/// digits, `-` and `_`. Every file system holds such a name as it is
/// written, and no two of them as one.
fn plain_name(name: &str) -> bool {
    let start = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    name.starts_with(start) && name.chars().all(|c| start(c) || c == '-' || c == '_')
}

/// Of these candidates, the one that the others wait for, if there is one
/// (W5).
fn first<'a>(all: impl IntoIterator<Item = &'a Candidate>) -> Option<&'a CandId> {
    all.into_iter()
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
    pub(crate) fn tree(&self) -> Command {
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

    /// Counts that `main`, now at `main`, moved under `cand`: once for
    /// each commit it moved to, however often the candidate is submitted.
    fn count(&self, cand: &Candidate, main: &Commit) -> Result<(), Error> {
        if cand.seen.as_deref() == Some(&main.0) {
            return Ok(());
        }
        let n = (cand.superseded + 1).to_string();
        self.note(&cand.id, "superseded", &n)?;
        self.note(&cand.id, "seen", &main.0)
    }

    /// The candidate that the others wait for, if there is one (W5). One
    /// that has no commit that `main` lacks has nothing to wait for.
    fn goes_first(&self, all: &[Candidate], main: &Commit) -> Result<Option<CandId>, Error> {
        let mut open = Vec::new();
        for cand in all.iter().filter(|c| c.superseded >= SUPERSEDED) {
            if !self.before(&cand.commit, main)? {
                open.push(cand);
            }
        }
        Ok(first(open).cloned())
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
        let id = CandId(id);
        self.note(&id, "seen", &base.0)?;
        Ok(Candidate {
            id,
            seen: Some(base.0.clone()),
            commit: base,
            dir: Some(at),
            superseded: 0,
            rejected: None,
        })
    }

    /// The candidates: every branch `cand/<id>`.
    pub fn candidates(&self) -> Result<Vec<Candidate>, Error> {
        let mut refs = git(&self.git_dir);
        let format = "--format=%(refname) %(objectname)";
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
        let prefix = format!("refs/heads/{BRANCH}");
        for (name, commit) in refs.lines().filter_map(|l| l.split_once(' ')) {
            let Some(id) = name.strip_prefix(&prefix) else {
                continue;
            };
            let rejected = note(id, "rejected").and_then(|r| r.strip_prefix(commit));
            all.push(Candidate {
                id: CandId(id.into()),
                commit: Commit(commit.into()),
                dir: dir(id),
                superseded: note(id, "superseded")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0),
                rejected: rejected.map(|why| why.trim().to_string()),
                seen: note(id, "seen").map(str::to_string),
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
        let base = self.resolve(MAIN)?;
        let why = match self.check(cand, &all, &base, host, kept, shipped, upstream)? {
            Ok(passed) => return Ok(passed),
            Err(why) => why,
        };
        match &why {
            // It may pass later as it is.
            Rejected::Empty | Rejected::Waits(_) => {}
            Rejected::Superseded => self.count(cand, &base)?,
            _ => {
                let line = match &why {
                    // Of all that a build says, the line with the error.
                    Rejected::Build(name, said) => {
                        format!("plugin `{name}` was not built: {}", plain(brief(said)))
                    }
                    why => why.to_string(),
                };
                let line = line.lines().next().unwrap_or_default();
                self.note(id, "rejected", &format!("{} {line}", cand.commit.0))?;
            }
        }
        Err(Error::Rejected(id.clone(), why))
    }

    #[allow(clippy::too_many_arguments)]
    fn check(
        &self,
        cand: &Candidate,
        all: &[Candidate],
        base: &Commit,
        host: &Host,
        kept: &Path,
        shipped: &[Shipped<'_>],
        upstream: &[&str],
    ) -> Result<Result<Passed, Rejected>, Error> {
        if let Some(first) = self
            .goes_first(all, base)?
            .filter(|first| *first != cand.id)
        {
            return Ok(Err(Rejected::Waits(first)));
        }
        let tip = &cand.commit;
        if self.before(tip, base)? {
            return Ok(Err(Rejected::Empty));
        }
        if !self.before(base, tip)? {
            return Ok(Err(Rejected::Superseded));
        }

        // The recipe is yours, and its commits say when a gate window
        // closed (C4). A commit that changes it and another that puts it
        // back leave the files as they were, and are refused too.
        if self.recipe_changes(tip)? != self.recipe_changes(base)? {
            return Ok(Err(Rejected::Path(crate::RECIPE.into())));
        }

        // What it changes. A crate's code runs when it is built, so this
        // comes before any build. A submodule is a change like another,
        // whatever a `.gitmodules` where eft was started says.
        let mut diff = git(&self.git_dir);
        diff.args(["diff", "--name-only", "-z", "--no-renames"])
            .arg("--ignore-submodules=none")
            .args([&base.0, &tip.0]);
        let diff = wrote(diff, "diff")?;
        let mut crates = BTreeSet::new();
        for path in diff.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            // Git gives each path as it is, with nothing cut from it.
            let shown = plain(&String::from_utf8_lossy(path)).replace('\n', "\\n");
            let Ok(path) = std::str::from_utf8(path) else {
                return Ok(Err(Rejected::Path(shown)));
            };
            let krate = path
                .strip_prefix("plugins/")
                .and_then(|p| p.split_once('/'));
            match krate {
                Some((name, _)) if upstream.contains(&name) || !plain_name(name) => {
                    return Ok(Err(Rejected::Path(shown)));
                }
                // A file of a crate has a name that a file system holds.
                Some((name, _)) if !path.contains(char::is_control) => {
                    crates.insert(name.to_string());
                }
                None if path == "eft.toml" => {}
                _ => return Ok(Err(Rejected::Path(shown))),
            }
        }
        // On a file system that takes `Mine` and `mine` for one name, the
        // files of the one would be written into the other.
        let mut names = git(&self.git_dir);
        names.args(["ls-tree", "-z", "--name-only", &tip.0, "plugins/"]);
        let names = wrote(names, "ls-tree")?;
        for other in names.split(|b| *b == 0) {
            let other = String::from_utf8_lossy(other);
            let other = other.trim_start_matches("plugins/");
            let same = |name: &&String| *name != other && **name == other.to_lowercase();
            if let Some(name) = crates.iter().find(same) {
                return Ok(Err(Rejected::Name(name.clone(), plain(other))));
            }
        }
        // A policy that main has stays as it is, and so does the crate
        // that says where the model's key goes.
        let old = self.manifest(base)?;
        for name in &crates {
            if old.plugins.policies.contains(name) {
                return Ok(Err(Rejected::Frozen(format!("the policy `{name}`"))));
            }
            if *name == old.model.adapter {
                let what = format!("the model's adapter `{name}`");
                return Ok(Err(Rejected::Frozen(what)));
            }
        }
        let (adapter, new) = match self.manifest(tip) {
            Ok(new) => (new.model.adapter, new.plugins),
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
        if rest(base)? != rest(tip)? {
            let what = "eft.toml outside [plugins]";
            return Ok(Err(Rejected::Frozen(what.into())));
        }
        let old = old.plugins.policies;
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
        // They load, and a loop can start with them.
        let loaded = match self.plugins(tip, host, kept, shipped) {
            Ok(loaded) => loaded,
            Err(e) => return Ok(Err(Rejected::Load(e.to_string()))),
        };
        if let Err(e) = loaded.check(&adapter) {
            return Ok(Err(Rejected::Load(e.to_string())));
        }
        Ok(Ok(Passed {
            id: cand.id.clone(),
            commit: tip.clone(),
            base: base.clone(),
        }))
    }

    /// Lands what passed: moves `main` forward to it and tags it, as
    /// `h/2026-12-21.1`. If `main` moved since it passed, it is
    /// superseded: nothing lands that was not checked as it is. Returns
    /// the tag.
    pub fn promote(&self, passed: Passed) -> Result<String, Error> {
        let Passed { id, commit, base } = passed;
        let all = self.candidates()?;
        if let Some(first) = self.goes_first(&all, &base)?.filter(|first| *first != id) {
            return Err(Error::Rejected(id, Rejected::Waits(first)));
        }
        let cand = all.iter().find(|c| c.id == id);
        let landed = self.land(&commit, &base)?;
        if !landed {
            if let Some(cand) = cand {
                self.count(cand, &self.resolve(MAIN)?)?;
            }
            return Err(Error::Rejected(id, Rejected::Superseded));
        }

        // Its branch and directory have no more use, unless something
        // was changed there since. A directory with files that are not
        // committed stays, and holds nobody up.
        if cand.is_some_and(|c| c.commit == commit) {
            let _ = self.drop_candidate(&id);
        }
        // It landed, whatever becomes of its tag.
        self.tag(&commit).map_err(|e| {
            let at = &commit.0[..commit.0.len().min(12)];
            let why = format!(
                "candidate `{}` is on main, at {at}, without a tag: {e}",
                id.0
            );
            Error::Source(why)
        })
    }

    /// Moves `main` from `base` forward to `commit`, with the files of
    /// the source if they are on `main`. `false` if `main` is no longer
    /// at `base`: then nothing moved.
    pub(crate) fn land(&self, commit: &Commit, base: &Commit) -> Result<bool, Error> {
        let moved = || Ok::<bool, Error>(self.resolve(MAIN)? != *base);
        // On `main`, the files of the source move with it. `main` moves
        // only from `base`, whoever else moves it.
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
        if moved()? {
            return Ok(false);
        }
        match said(land, "merge") {
            Ok(_) => Ok(true),
            // Another eft moved `main` just now. Any other failure is
            // git's, as files in the source that are in the way.
            Err(_) if moved()? => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Tags `commit` as the next of today: `h/2026-12-21.1`, then `.2`.
    fn tag(&self, commit: &Commit) -> Result<String, Error> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let day = date(now.map_or(0, |d| d.as_secs() / 86_400) as i64);
        let mut tries = 0;
        loop {
            let mut tags = git(&self.git_dir);
            tags.args(["tag", "-l", &format!("h/{day}.*")]);
            let last = said(tags, "tag")?;
            let last = last
                .lines()
                .filter_map(|t| t.rsplit_once('.')?.1.parse().ok());
            let tag = format!("h/{day}.{}", last.max().unwrap_or(0u32) + 1);
            // A plain name for the commit, whatever your git does with
            // the tags you make: one that is signed asks for a message.
            let mut name = git(&self.git_dir);
            name.args(["-c", "tag.gpgSign=false", "tag", &tag, &commit.0]);
            match said(name, "tag") {
                Ok(_) => return Ok(tag),
                // Another eft may have taken the name: then the next.
                Err(_) if tries < 2 => tries += 1,
                Err(e) => return Err(e),
            }
        }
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
    fn the_error_of_a_build_is_the_line_that_says_so() {
        let said = "   Compiling mine v0.1.0 (/tmp/x)\nerror[E0433]: failed to resolve\n --> src/lib.rs:1:1\n";
        assert_eq!(brief(said), "error[E0433]: failed to resolve");
        assert_eq!(
            brief("\n  cargo: No such file\nmore"),
            "cargo: No such file"
        );
        assert_eq!(brief(""), "");
    }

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
            seen: None,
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
