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
//! Where a candidate is, is in the [`Ledger`]: each step that the gate
//! takes with it is a line there, and the state machine of the kernel
//! says which steps there are (docs/15, level 2).
//!
//! The gate here is the mechanical one. It asks whether a candidate may
//! land, not whether it is better. With a recipe, `train.toml`, that is
//! the gate of training's to say, and `promote` takes its verdict:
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
use kernel::{CandStep, Judged, Lists, Verdict, cand_next, tells_why};
use types::{CandId, CandState, CandStateChange, Commit, Seq};

use crate::ledger::{At, Held, over};
use crate::{Error, Ledger, Shipped, Versions, git};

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
    /// Where it is, by the ledger. One that the ledger does not know is a
    /// draft, and so is one with a commit since its last run ended: that
    /// is decided again, never on the old verdict (V3).
    pub state: CandState,
    /// How often `main` moved under it, since it was made, landed or was
    /// stopped.
    pub superseded: u32,
    /// The last commit of `main` that was counted for that, or that it
    /// was made at.
    seen: Option<Commit>,
    /// Why the gate refused `commit`, if it did and that may be told.
    pub rejected: Option<String>,
    /// Its last line in the ledger, and what it says.
    last: Option<(Seq, CandStateChange)>,
}

/// A candidate that the mechanical gate passed: it is at the gate of
/// training. Only [`Versions::gate`] makes one, so nothing is promoted
/// without it.
#[derive(Debug)]
pub struct Passed {
    id: CandId,
    commit: Commit,
    /// The last commit of `main` when it passed.
    base: Commit,
    /// Its line in the ledger then. It lands only from there: not once it
    /// was stopped, or submitted again.
    at: Seq,
}

impl Passed {
    /// The commit that passed.
    pub fn commit(&self) -> &Commit {
        &self.commit
    }

    /// The last commit of `main` that it was checked against.
    pub fn main(&self) -> &Commit {
        &self.base
    }
}

/// What no candidate changes of the plugins, besides what the gate keeps
/// for you whatever is here: a policy that `main` binds, and the model's
/// adapter.
#[derive(Clone, Copy)]
pub struct Frozen<'a> {
    /// The commit of `main` that the recipe was read at. The gate checks
    /// against it: what passes lands only if `main` is still there.
    pub main: &'a Commit,
    /// The plugins that eft ships, by name.
    pub upstream: &'a [&'a str],
    /// `[params]` of the recipe of `main` (T1).
    pub params: Lists<'a>,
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
    /// This plugin has no `plugin.toml`, or one that is not valid, or one
    /// that says another kind or tier than its slot takes.
    PluginFile(String, String),
    /// It changes this crate, which no slot is bound to.
    Unbound(String),
    /// This crate did not build.
    Build(String, String),
    /// This crate does not build into one file.
    Hash(String),
    /// Its plugins do not load.
    Load(String),
    /// The gate of training rejected it. That is all it says (T3).
    Gate,
    /// The gate of training has no window for it: the last one is spent,
    /// and the next is not full yet (T4).
    Deferred,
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
            // In one line: it may quote what the candidate wrote.
            Rejected::PluginFile(name, why) => {
                write!(f, "plugin `{name}`: {}", plain(why).replace('\n', "\\n"))
            }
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
            Rejected::Gate => f.write_str("rejected"),
            Rejected::Deferred => f.write_str(
                "deferred: it waits for the next gate window, which opens when enough \
                 new conversations have an outcome. Submit it again then",
            ),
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

/// Whether a stop cancels a candidate in `state`: one that was not
/// accepted, and has not ended.
fn stops(state: CandState) -> bool {
    cand_next(state, CandStep::Stop) == Some(CandState::Cancelled)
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
    /// directory in `dir` to change its files in. It is a draft.
    pub fn new_candidate(&self, dir: &Path, ledger: &Ledger) -> Result<Candidate, Error> {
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
        let made = At {
            commit: &base,
            main: &base,
            reason: None,
        };
        let seq = match ledger.begin(&id, None, made) {
            Ok(seq) => seq,
            // There is no candidate that the ledger does not have.
            Err(e) => {
                let mut remove = self.tree();
                remove.args(["worktree", "remove", "--force"]).arg(&at);
                let _ = said(remove, "worktree remove");
                let mut branch = git(&self.git_dir);
                branch.args(["branch", "-q", "-D", &format!("{BRANCH}{}", id.0)]);
                let _ = said(branch, "branch");
                return Err(e);
            }
        };
        let line = CandStateChange {
            state: CandState::Draft,
            commit: Some(base.clone()),
            main: Some(base.clone()),
            reason: None,
        };
        Ok(Candidate {
            id,
            seen: Some(base.clone()),
            commit: base,
            dir: Some(at),
            state: CandState::Draft,
            superseded: 0,
            rejected: None,
            last: Some((seq, line)),
        })
    }

    /// The candidates: every branch `cand/<id>`, each with where the
    /// ledger says it is.
    pub fn candidates(&self, ledger: &Ledger) -> Result<Vec<Candidate>, Error> {
        let mut refs = git(&self.git_dir);
        let format = "--format=%(refname) %(objectname)";
        refs.args(["for-each-ref", format, &format!("refs/heads/{BRANCH}")]);
        let refs = said(refs, "for-each-ref")?;
        let mut records = ledger.records()?;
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
            let (id, commit) = (CandId(id.into()), Commit(commit.into()));
            let record = records.remove(&id).unwrap_or_default();
            let last = record.last.map(|e| (e.seq, e.change));
            let state = match &last {
                None => CandState::Draft,
                // Its last run is over, and it was changed since.
                Some((_, was)) if over(was.state) && was.commit.as_ref() != Some(&commit) => {
                    CandState::Draft
                }
                Some((_, was)) => was.state,
            };
            let why = last.as_ref().and_then(|(_, was)| was.reason.clone());
            all.push(Candidate {
                dir: dir(&id.0),
                id,
                commit,
                state,
                superseded: record.superseded,
                rejected: why.filter(|_| state == CandState::Rejected),
                seen: record.seen,
                last,
            });
        }
        Ok(all)
    }

    /// Checks the candidate `id` against `frozen.main`, a commit of `main`. What
    /// passes may be promoted. Each step is a line of the ledger, and so is
    /// why it was rejected. `frozen` is what no candidate changes.
    pub fn gate(
        &self,
        id: &CandId,
        ledger: &Ledger,
        host: &Host,
        kept: &Path,
        shipped: &[Shipped<'_>],
        frozen: Frozen<'_>,
    ) -> Result<Passed, Error> {
        let all = self.candidates(ledger)?;
        let Some(cand) = all.iter().find(|c| &c.id == id) else {
            return Err(Error::Source(format!("there is no candidate `{}`", id.0)));
        };
        let (base, tip) = (frozen.main.clone(), &cand.commit);
        let refused = |why| Err(Error::Rejected(id.clone(), why));
        let mut last = cand.last.as_ref().map(|(seq, _)| *seq);
        let mut was = cand.last.as_ref().map(|(_, was)| was.state);
        // It landed, and the ledger lacks the line: it has it now.
        if let Some(landed) = self.landed(cand.last.as_ref().map(|(_, was)| was), &base) {
            let at = At {
                commit: landed,
                main: &base,
                reason: None,
            };
            last = Some(ledger.step(id, last, CandStep::Pass, at)?);
            was = Some(CandState::Accepted);
        }
        // One that waits, or has nothing to land, may pass later as it
        // is: no step is taken with it.
        self.waits(id, &all, &base)?;
        if self.before(tip, &base)? {
            return refused(Rejected::Empty);
        }

        let mut take = |step: Option<CandStep>, reason: Option<String>| {
            let at = At {
                commit: tip,
                main: &base,
                reason,
            };
            let seq = match step {
                Some(step) => ledger.step(id, last, step, at)?,
                None => ledger.begin(id, last, at)?,
            };
            last = Some(seq);
            Ok::<Seq, Error>(seq)
        };
        // One that is at the gate of training, or waits for a window of
        // it, was checked, and goes on from there while neither it nor
        // `main` changed.
        let starts = self.before(&base, tip)?;
        let checked = cand.last.as_ref().filter(|(_, was)| {
            matches!(was.state, CandState::Gating | CandState::Deferred)
                && was.commit.as_ref() == Some(tip)
        });
        if let Some((at, was)) = checked
            && was.main.as_ref() == Some(&base)
        {
            return Ok(Passed {
                id: id.clone(),
                commit: tip.clone(),
                base,
                at: *at,
            });
        }
        // The gate takes it up. A run that ended is over (V4), and one
        // that an eft left on its way to the gate is cancelled: this is
        // another, of a draft. One that `main` moved under while it was
        // there is superseded, in the same run.
        if was != Some(CandState::Superseded) && (checked.is_none() || starts) {
            if was.is_some_and(|was| was != CandState::Draft && stops(was)) {
                take(Some(CandStep::Stop), None)?;
            }
            if was != Some(CandState::Draft) {
                take(None, None)?;
            }
            take(Some(CandStep::Submit), None)?;
        }
        if !starts {
            // `main` moved under it, or it never started there: said once
            // for each commit that `main` is at.
            let said = was == Some(CandState::Superseded) && cand.seen.as_ref() == Some(&base);
            if !said {
                take(Some(CandStep::Supersede), None)?;
            }
            return refused(Rejected::Superseded);
        }
        let build = match was {
            Some(CandState::Superseded) => CandStep::Rebase,
            _ => CandStep::Build,
        };
        take(Some(build), None)?;
        let why = match self.check(cand, &base, host, kept, shipped, frozen)? {
            // It builds, and what was built loads. There is no validator
            // yet, so it is at the gate of training.
            Ok(()) => {
                take(Some(CandStep::Pass), None)?;
                take(Some(CandStep::Pass), None)?;
                let at = take(Some(CandStep::Pass), None)?;
                return Ok(Passed {
                    id: id.clone(),
                    commit: tip.clone(),
                    base,
                    at,
                });
            }
            Err(why) => why,
        };
        let line = match &why {
            // Of all that a build says, the line with the error.
            Rejected::Build(name, said) => {
                format!("plugin `{name}` was not built: {}", plain(brief(said)))
            }
            why => why.to_string(),
        };
        let line = line.lines().next().unwrap_or_default().to_string();
        // Its plugins were built, if what failed is to load them.
        let mut at = CandState::Building;
        if matches!(why, Rejected::Load(_)) {
            take(Some(CandStep::Pass), None)?;
            at = CandState::Mechanical;
        }
        take(Some(CandStep::Fail), tells_why(at).then_some(line))?;
        refused(why)
    }

    /// What a candidate that starts at `base` changes, and whether it
    /// builds and loads.
    fn check(
        &self,
        cand: &Candidate,
        base: &Commit,
        host: &Host,
        kept: &Path,
        shipped: &[Shipped<'_>],
        frozen: Frozen<'_>,
    ) -> Result<Result<(), Rejected>, Error> {
        let tip = &cand.commit;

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
                Some((name, _)) if frozen.upstream.contains(&name) || !plain_name(name) => {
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
        let policies = &old.plugins.policies;
        if let Some(gone) = policies.iter().find(|p| !new.policies.contains(p)) {
            let what = format!("the policies: it takes `{gone}` out");
            return Ok(Err(Rejected::Frozen(what)));
        }
        // What each plugin says it is, and whose it is to change (T1).
        // Nothing is built for a crate that is refused.
        let (was, now) = ((base, &old.plugins), (tip, &new));
        if let Err(why) = self.plugin_files(was, now, &crates, frozen)? {
            return Ok(Err(why));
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
        Ok(Ok(()))
    }

    /// The candidate that `id` waits for, if there is one (W5).
    fn waits(&self, id: &CandId, all: &[Candidate], main: &Commit) -> Result<(), Error> {
        match self.goes_first(all, main)?.filter(|first| first != id) {
            Some(first) => Err(Error::Rejected(id.clone(), Rejected::Waits(first))),
            None => Ok(()),
        }
    }

    /// Whether what passed may land still: its candidate is where it left
    /// it, `main` has not moved, and it waits for no other. To be asked
    /// before the gate of training spends anything on it, with the record
    /// of that gate held. If `main` moved, the ledger has it as
    /// superseded, as after [`promote`](Versions::promote).
    pub fn may_land(&self, passed: &Passed, ledger: &Ledger) -> Result<(), Error> {
        let Passed {
            id,
            commit,
            base,
            at,
        } = passed;
        {
            let held = ledger.hold()?;
            held.state(id, Some(*at))?;
            let main = self.resolve(MAIN)?;
            if main != *base {
                // Another submit of it landed it, and was stopped before
                // the ledger had it: the next one writes that line.
                if self.before(commit, &main)? {
                    return Err(Error::Rejected(id.clone(), Rejected::Empty));
                }
                let now = At {
                    commit,
                    main: &main,
                    reason: None,
                };
                held.step(id, Some(*at), CandStep::Supersede, now)?;
                return Err(Error::Rejected(id.clone(), Rejected::Superseded));
            }
        }
        self.waits(id, &self.candidates(ledger)?, base)
    }

    /// Lands what passed: moves `main` forward to it and tags it, as
    /// `h/2026-12-21.1`. If `main` moved since it passed, it is
    /// superseded: nothing lands that was not checked as it is. Nor does
    /// one that was stopped since (V5). Returns the tag.
    ///
    /// `judged` is what the gate of training said of it, on this `main`.
    /// It lands only on an accept: a reject ends its run, with no reason in the ledger
    /// (V6), and a defer lets it wait. `None` is only for a `main` with
    /// no recipe, which has no such gate.
    pub fn promote(
        &self,
        passed: Passed,
        judged: Option<Judged>,
        ledger: &Ledger,
    ) -> Result<String, Error> {
        let Passed {
            id,
            commit,
            base,
            at: from,
        } = passed;
        let verdict = match judged {
            Some(of) if (&of.commit, &of.main) != (&commit, &base) => {
                let why = format!(
                    "the gate of training judged another commit of candidate `{}`, or on \
                     another main",
                    id.0
                );
                return Err(Error::Source(why));
            }
            Some(of) => of.verdict,
            None if self.recipe_text(&base)?.is_some() => {
                let why = format!(
                    "candidate `{}` was not at the gate of training, and main has a {}",
                    id.0,
                    crate::RECIPE
                );
                return Err(Error::Source(why));
            }
            None => Verdict::Accept,
        };
        // One that waited for a gate window has it now.
        let resume = |held: &Held| -> Result<Seq, Error> {
            if held.state(&id, Some(from))? != Some(CandState::Deferred) {
                return Ok(from);
            }
            let at = At {
                commit: &commit,
                main: &base,
                reason: None,
            };
            held.step(&id, Some(from), CandStep::Resume, at)
        };
        if verdict != Verdict::Accept {
            let held = ledger.hold()?;
            let at = At {
                commit: &commit,
                main: &base,
                reason: None,
            };
            let why = match verdict {
                Verdict::Reject => {
                    held.step(&id, Some(resume(&held)?), CandStep::Fail, at)?;
                    Rejected::Gate
                }
                _ => {
                    // One that waits already goes on waiting.
                    if held.state(&id, Some(from))? != Some(CandState::Deferred) {
                        held.step(&id, Some(from), CandStep::Defer, at)?;
                    }
                    Rejected::Deferred
                }
            };
            drop(held);
            return Err(Error::Rejected(id, why));
        }
        let all = self.candidates(ledger)?;
        self.waits(&id, &all, &base)?;
        let cand = all.iter().find(|c| c.id == id);
        // With the ledger held, a stop comes before it lands or after.
        let (landed, line) = {
            let held = ledger.hold()?;
            let from = resume(&held)?;
            let landed = self.land(&commit, &base)?;
            let (step, main) = match landed {
                true => (CandStep::Pass, commit.clone()),
                false => (CandStep::Supersede, self.resolve(MAIN)?),
            };
            let at = At {
                commit: &commit,
                main: &main,
                reason: None,
            };
            (landed, held.step(&id, Some(from), step, at))
        };
        if !landed {
            line?;
            return Err(Error::Rejected(id, Rejected::Superseded));
        }

        // Its branch and directory have no more use, unless something
        // was changed there since. A directory with files that are not
        // committed stays, and holds nobody up.
        if cand.is_some_and(|c| c.commit == commit) {
            let _ = self.drop_candidate(&id, ledger);
        }
        // It landed, whatever becomes of its tag and of its line. The
        // next submit or drop of it writes a line that is not there.
        let tag = self.tag(&commit).map_err(|e| {
            let at = &commit.0[..commit.0.len().min(12)];
            let why = format!(
                "candidate `{}` is on main, at {at}, without a tag: {e}",
                id.0
            );
            Error::Source(why)
        })?;
        match line {
            Ok(_) => Ok(tag),
            Err(e) => {
                let why = format!("candidate `{}` is on main, as {tag}: {e}", id.0);
                Err(Error::Source(why))
            }
        }
    }

    /// The commit that the ledger has at the gate, if it is on `main`
    /// now: the candidate landed, and the eft that landed it was stopped
    /// before the ledger had it. A commit that git no longer has is not
    /// on `main`.
    fn landed<'a>(&self, last: Option<&'a CandStateChange>, main: &Commit) -> Option<&'a Commit> {
        let last = last.filter(|last| last.state == CandState::Gating)?;
        let commit = last.commit.as_ref()?;
        self.before(commit, main).unwrap_or(false).then_some(commit)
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
    /// directory with changes that are not committed. That is a stop: one
    /// that was not accepted is cancelled, wherever it is (V5).
    pub fn drop_candidate(&self, id: &CandId, ledger: &Ledger) -> Result<(), Error> {
        let all = self.candidates(ledger)?;
        let Some(cand) = all.iter().find(|c| &c.id == id) else {
            return Err(Error::Source(format!("there is no candidate `{}`", id.0)));
        };
        let main = self.resolve(MAIN)?;
        {
            // With the ledger held, the stop is of where the candidate
            // is now: a submit of it that runs takes no step after it.
            let held = ledger.hold()?;
            let last = held.last(id)?;
            if let Some(dir) = &cand.dir {
                let mut remove = self.tree();
                remove.args(["worktree", "remove"]).arg(dir);
                said(remove, "worktree remove")?;
            }
            // Its branch goes once the ledger has it.
            if let Some(last) = last {
                let landed = self.landed(Some(&last.change), &main);
                let step = match landed {
                    Some(_) => Some(CandStep::Pass),
                    None => stops(last.change.state).then_some(CandStep::Stop),
                };
                if let Some(step) = step {
                    let at = At {
                        commit: landed.unwrap_or(&cand.commit),
                        main: &main,
                        reason: None,
                    };
                    held.step(id, Some(last.seq), step, at)?;
                }
            }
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
            state: CandState::Draft,
            superseded,
            rejected: None,
            seen: None,
            last: None,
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
