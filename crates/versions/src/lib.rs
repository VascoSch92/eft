//! The versions of the agent: the commits of its source, a git repo.
//!
//! One commit holds everything that decides how the agent behaves (I6):
//! `eft.toml`, which binds each slot to a plugin by name, and the plugins.
//! A plugin is a crate at `plugins/<name>/` that is built into a component,
//! or a component at `plugins/<name>.wasm`. [`Versions`] reads all of it
//! from a commit with the `git` command, never from the files in the
//! source, so what is not committed is not read.
//!
//! `train.toml`, your settings for training, is in the source too. It is
//! no part of a version: it is read from `main`, as it is now.
//!
//! Starting git costs more than what it reads, so the files of every
//! commit come from one `git cat-file --batch`, which is asked only for
//! whole hashes. A name that you give is another matter: git reads some
//! names as it reads no hash, so each is resolved by a git of its own.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Mutex, PoisonError};

use agent_loop::{LoadedPlugin, Plugins};
use host::{Host, ToolSettings, Validator};
use kernel::is_name;
use serde::{Deserialize, Deserializer, Serialize};
use types::{Allow, CandId, Commit, Digest, Timestamp};

mod build;
mod bump;
mod gate;
mod learn;
mod ledger;
mod plugin;
mod settings;

pub use build::{Files, Shipped, component};
pub use bump::{Bumped, Upstream};
pub use gate::{Candidate, Passed, Rejected, Review, Rules, SUPERSEDED, brief};
pub use ledger::{Entry, Ledger};
pub use plugin::PluginFile;
pub use settings::{MCP_TOOL, SKILLS, Setting, check_server};

/// What to do with an `eft.toml` made before eft built messages.
const UPGRADE: &str = "[plugins] has no `messages`, the plugin that builds what the model sees. \
Since this eft, context-basic builds the messages and the plugins in `context` only add \
to the system prompt. Under [plugins], add `messages = \"context-basic\"` and take \
\"context-basic\" out of `context`; in the source, put this eft's plugins/context-basic/ \
and plugins/model-http/ in place of plugins/context-basic.wasm and plugins/model-http.wasm, \
and add its wit/ and rust-toolchain.toml (`HOME=$(mktemp -d) eft init` writes them all \
under that HOME's .eft/source); then commit";

#[derive(Debug)]
pub enum Error {
    /// The source can't be read: it is not a git repo, a name is no commit
    /// of it, or git failed.
    Source(String),
    /// `eft.toml` is not valid.
    Manifest(String),
    /// The plugin with this name failed to load.
    Plugin(String, host::LoadError),
    /// The plugin with this name is a crate, and it was not built.
    Build(String, String),
    /// The gate did not pass this candidate.
    Rejected(CandId, Rejected),
    /// The ledger can't be read or written, or it refused a step.
    Ledger(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Source(why) => write!(f, "the source: {why}"),
            Error::Manifest(why) => write!(f, "eft.toml: {why}"),
            Error::Plugin(name, e) => write!(f, "plugin `{name}`: {e}"),
            Error::Build(name, why) => write!(f, "plugin `{name}` was not built: {why}"),
            Error::Rejected(id, why) => write!(f, "candidate `{}`: {why}", id.0),
            Error::Ledger(why) => write!(f, "the ledger: {why}"),
        }
    }
}

impl std::error::Error for Error {}

/// `eft.toml` at one commit.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// How long an ask waits for you, in milliseconds.
    pub ask_ms: Option<u64>,
    /// What a new conversation may do without asking you.
    #[serde(default)]
    pub allow: Allow,
    /// The log store. A relative path starts at the source.
    pub store: Option<PathBuf>,
    pub plugins: Slots,
    pub model: ModelEntry,
    pub budget: BudgetEntry,
    /// The MCP servers that the plugin `tool-mcp` uses, by name.
    #[serde(default)]
    pub mcp: BTreeMap<String, McpServer>,
}

/// `[mcp.<name>]`: a remote MCP server.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    /// `https`, or `http` to this machine.
    pub url: String,
    /// What it is for, so that the agent knows when to use it.
    pub about: Option<String>,
    /// The key it needs. The name of a secret alone is sent as
    /// `authorization: Bearer <the secret>`.
    #[serde(default, deserialize_with = "key")]
    pub key: Option<KeyEntry>,
}

/// The key of an MCP server: the name of a secret, or a whole entry.
fn key<'de, D: Deserializer<'de>>(d: D) -> Result<Option<KeyEntry>, D::Error> {
    #[derive(Deserialize)]
    #[serde(
        untagged,
        expecting = "the name of a secret, or { secret, header, prefix }"
    )]
    enum Key {
        Secret(String),
        Entry(KeyEntry),
    }
    Ok(Some(match Key::deserialize(d)? {
        Key::Secret(secret) => KeyEntry::bearer(secret),
        Key::Entry(entry) => entry,
    }))
}

/// `[plugins]`: the plugin in each slot, by name.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slots {
    /// Builds the messages of each request.
    #[serde(default)]
    pub messages: String,
    /// Each adds text to the system prompt.
    #[serde(default)]
    pub context: Vec<String>,
    #[serde(default)]
    pub policies: Vec<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

/// `[model]`: the model the loop calls.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEntry {
    /// One of [`Slots::models`].
    pub adapter: String,
    /// The model's name at the provider.
    pub name: String,
    pub url: Option<String>,
    pub max_tokens: u32,
    pub effort: Option<String>,
    pub stream: Option<bool>,
    pub context_tokens: u32,
    pub key: Option<KeyEntry>,
}

/// The header that carries a key, and the secret that holds it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KeyEntry {
    pub secret: String,
    pub header: String,
    pub prefix: String,
}

impl KeyEntry {
    /// `secret`, sent as `authorization: Bearer <its value>`.
    pub fn bearer(secret: String) -> KeyEntry {
        KeyEntry {
            secret,
            header: "authorization".into(),
            prefix: "Bearer ".into(),
        }
    }
}

/// `[budget]`: what one turn may spend. `None` is no limit.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetEntry {
    pub model_calls: u64,
    pub tokens: Option<u64>,
    pub wall_ms: Option<u64>,
}

/// `train.toml` on `main`: your settings for training (docs/11, 11.6). Only
/// you change it, by a commit. The gate refuses a candidate with a commit
/// that does (C4).
pub struct RecipeFile {
    pub text: String,
    /// When each commit of `main` changed the file, oldest first. The
    /// first of them wrote it.
    pub changed: Vec<Timestamp>,
    /// The last of those commits.
    pub commit: Commit,
}

/// Where the recipe is in the source.
const RECIPE: &str = "train.toml";

/// One version of the agent, as `main` has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub commit: Commit,
    pub at: Timestamp,
    /// The tags that the gate gave it, as `h/2026-12-21.1`.
    pub tags: Vec<String>,
    /// The first line of its commit message.
    pub subject: String,
    /// The commits it was made from: more than one if it is a merge.
    pub parents: Vec<Commit>,
    /// The branches it is the last commit of, as `main` or `cand/3f9a1c2e`.
    pub branches: Vec<String>,
}

/// What git says of a name that is no commit, when it says no more.
const NO_COMMIT: &str = "fatal: Needed a single revision";

/// A plugin that is in a version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub name: String,
    /// Where it is in the source: a crate's directory, or a built file.
    pub path: String,
    /// What its `Cargo.toml` says it is. Empty for a built file.
    pub description: String,
}

/// The source, a git repo. Each of its commits is one version.
pub struct Versions {
    /// The source, where its files are.
    source: PathBuf,
    /// The source's `.git`. Git is given it and looks for no other, so a
    /// `.git` that is no repo is never taken for a repo around it.
    git_dir: PathBuf,
    /// The git that reads files, started when one is first read.
    objects: Mutex<Option<Objects>>,
}

impl Versions {
    /// Opens the source at `path`, which must be a git repo itself, not a
    /// directory inside one.
    pub fn open(path: &Path) -> Result<Versions, Error> {
        // Whole, as git runs in the source and not where eft was started.
        let whole = |e: std::io::Error| Error::Source(format!("{}: {e}", path.display()));
        let source = std::path::absolute(path).map_err(whole)?;
        let git_dir = source.join(".git");
        if !git_dir.exists() {
            let why = format!("{} is not a git repo", path.display());
            return Err(Error::Source(why));
        }
        Ok(Versions {
            source,
            git_dir,
            objects: Mutex::new(None),
        })
    }

    /// The version that runs: the commit at `HEAD`. That is the last one
    /// of `main`, unless [`rollback`](Versions::rollback) put it on an
    /// earlier one.
    pub fn head(&self) -> Result<Commit, Error> {
        self.resolve("HEAD")
    }

    /// The commit that `rev` names, as git reads a name: a hash or the
    /// start of one, a tag, a branch, `HEAD~2`.
    pub fn resolve(&self, rev: &str) -> Result<Commit, Error> {
        let none = |why: &str| Error::Source(format!("`{rev}` names no commit{why}"));
        // A leading `-` would be an option of git, and no name holds a NUL.
        if rev.starts_with('-') || rev.contains('\0') {
            return Err(none(""));
        }
        let out = git(&self.git_dir)
            .args(["rev-parse", "--verify", &format!("{rev}^{{commit}}")])
            .output()
            .map_err(|e| Error::Source(format!("git: {e}")))?;
        if out.status.success() {
            let hash = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return Ok(Commit(hash));
        }
        let said = String::from_utf8_lossy(&out.stderr);
        if !said.contains(NO_COMMIT) {
            return Err(Error::Source(format!("git rev-parse: {}", said.trim())));
        }
        // Git's reason, when it has one: two commits share a short hash.
        match said.lines().find_map(|l| l.strip_prefix("error: ")) {
            Some(why) => Err(none(&format!(": {why}"))),
            None => Err(none("")),
        }
    }

    /// Every version `main` has had, the latest first.
    pub fn history(&self) -> Result<Vec<Version>, Error> {
        self.log(&["refs/heads/main"])
    }

    /// Every commit of every branch, and of the version that runs: the
    /// latest first, and each before those it was made from.
    pub fn graph(&self) -> Result<Vec<Version>, Error> {
        self.log(&["--date-order", "--branches", "HEAD"])
    }

    /// The commits that `revs` name for `git log`.
    fn log(&self, revs: &[&str]) -> Result<Vec<Version>, Error> {
        let mut log = git(&self.git_dir);
        log.args(["log", "-z", "--no-show-signature", "--decorate=full"])
            .args([
                "--decorate-refs=refs/tags/h/*",
                "--decorate-refs=refs/heads/*",
            ])
            .args(["--format=%H%n%P%n%ct%n%D%n%s"])
            .args(revs)
            .arg("--");
        let out = log
            .output()
            .map_err(|e| Error::Source(format!("git: {e}")))?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            return Err(Error::Source(format!("git log: {}", said.trim())));
        }
        // As `HEAD -> refs/heads/main, tag: refs/tags/h/2026-12-21.1`.
        let named = |names: &str, of: &str| -> Vec<String> {
            let names = names.split(", ");
            let names = names.map(|n| n.strip_prefix("HEAD -> ").unwrap_or(n));
            let names = names.filter_map(|n| n.strip_prefix(of));
            names.map(Into::into).collect()
        };
        let version = |entry: &str| {
            let mut lines = entry.splitn(5, '\n');
            let commit = Commit(lines.next()?.into());
            let parents = lines.next()?.split_whitespace();
            let parents = parents.map(|p| Commit(p.into())).collect();
            let at = Timestamp::from_ms(lines.next()?.parse::<u64>().ok()? * 1000);
            let names = lines.next()?;
            Some(Version {
                commit,
                at,
                tags: named(names, "tag: refs/tags/"),
                subject: lines.next()?.into(),
                parents,
                branches: named(names, "refs/heads/"),
            })
        };
        let out = String::from_utf8_lossy(&out.stdout);
        Ok(out.split('\0').filter_map(version).collect())
    }

    /// The files in `dir`, the source or the directory of a candidate, that
    /// are not as its last commit has them.
    pub fn changed(&self, dir: &Path) -> Result<Vec<String>, Error> {
        let mut status = git(&self.git_dir);
        // Of the repo that `dir` is of, and without a lock on it: something
        // else may be at work there.
        status.arg("--no-optional-locks").current_dir(dir);
        status.arg("--git-dir").arg(dir.join(".git"));
        status.arg("--work-tree").arg(dir);
        status.args(["status", "--porcelain"]);
        let out = gate::said(status, "status")?;
        // Each after two letters that say how it changed. The first line
        // may have lost a space at its start.
        let file = |line: &str| line.trim_start().split_once(' ').map(|l| l.1.trim().into());
        Ok(out.lines().filter_map(file).collect())
    }

    /// `eft.toml` at `commit`.
    pub fn manifest(&self, commit: &Commit) -> Result<Manifest, Error> {
        let text = self.read(commit, "eft.toml")?;
        let text = String::from_utf8(text).map_err(|e| Error::Manifest(e.to_string()))?;
        let m: Manifest = toml::from_str(&text).map_err(|e| Error::Manifest(e.to_string()))?;
        if m.plugins.messages.is_empty() {
            return Err(Error::Manifest(UPGRADE.into()));
        }
        if !m.plugins.models.contains(&m.model.adapter) {
            let why = format!(
                "model.adapter `{}` is not in plugins.models",
                m.model.adapter
            );
            return Err(Error::Manifest(why));
        }
        for (name, server) in &m.mcp {
            check_server(name, &server.url)
                .map_err(|why| Error::Manifest(format!("[mcp.{name}]: {why}")))?;
        }
        Ok(m)
    }

    /// `eft.toml` of `commit` without `[plugins]`: no candidate changes it.
    pub fn settings(&self, commit: &Commit) -> Result<toml::Table, Error> {
        let text = self.read(commit, "eft.toml")?;
        let text = String::from_utf8_lossy(&text);
        let mut all: toml::Table =
            toml::from_str(&text).map_err(|e| Error::Manifest(e.to_string()))?;
        all.remove("plugins");
        Ok(all)
    }

    /// The recipe at `main`, a commit of `main`, and when it changed. It is
    /// not read from the version that runs: `main` keeps every commit, so a
    /// rollback takes no change of it back.
    pub fn recipe_file(&self, main: &Commit) -> Result<RecipeFile, Error> {
        let text = self.read(main, RECIPE)?;
        let text = String::from_utf8(text).map_err(|e| Error::Source(format!("{RECIPE}: {e}")))?;
        // Git has the time in whole seconds. What began in that second
        // was there when the file changed: the time is the second's end.
        let time = |line: &str| match line.split(' ').next().map(str::parse::<u64>) {
            Some(Ok(seconds)) => Ok(Timestamp::from_ms(
                seconds.saturating_mul(1000).saturating_add(999),
            )),
            _ => Err(Error::Source(format!("git rev-list: `{line}` has no time"))),
        };
        let changed = self.recipe_changes(main)?;
        let last = changed.lines().last().and_then(|line| line.split_once(' '));
        let commit = last.map_or_else(|| main.clone(), |(_, commit)| Commit(commit.into()));
        let changed = changed.lines().map(time).collect::<Result<_, _>>()?;
        Ok(RecipeFile {
            text,
            changed,
            commit,
        })
    }

    /// What the recipe of `commit` says, or `None` if it has no recipe.
    pub fn recipe_text(&self, commit: &Commit) -> Result<Option<String>, Error> {
        if self.at(commit, RECIPE)?.is_none() {
            return Ok(None);
        }
        let text = self.read(commit, RECIPE)?;
        let text = String::from_utf8(text).map_err(|e| Error::Source(format!("{RECIPE}: {e}")))?;
        Ok(Some(text))
    }

    /// The commits that changed the recipe on the way to `tip`, oldest
    /// first: on each line the time of one, in seconds, and the commit.
    /// The way is by first parents, so what a merge brings in changes the
    /// recipe when it is merged.
    fn recipe_changes(&self, tip: &Commit) -> Result<String, Error> {
        let mut list = git(&self.git_dir);
        list.args(["rev-list", "--reverse", "--first-parent", "--timestamp"]);
        list.args([&tip.0, "--", RECIPE]);
        gate::said(list, "rev-list")
    }

    /// Every plugin that is in `commit`, by name, whether its `eft.toml`
    /// names it or not.
    pub fn installed(&self, commit: &Commit) -> Result<Vec<Installed>, Error> {
        self.installed_in(commit, "plugins")
    }

    /// The same for the validators.
    pub fn installed_validators(&self, commit: &Commit) -> Result<Vec<Installed>, Error> {
        self.installed_in(commit, "validators")
    }

    fn installed_in(&self, commit: &Commit, place: &str) -> Result<Vec<Installed>, Error> {
        let dir = self.at(commit, place)?;
        let Some(dir) = dir.filter(|dir| dir.kind == "tree") else {
            return Ok(Vec::new());
        };
        // A row of a tree is `<mode> <name>`, a zero byte, and a hash of
        // half as many bytes as its text has.
        let mut rest = &dir.bytes[..];
        let mut all = Vec::new();
        while let Some(end) = rest.iter().position(|&b| b == 0) {
            let row = String::from_utf8_lossy(&rest[..end]).into_owned();
            rest = rest.get(end + 1 + commit.0.len() / 2..).unwrap_or(&[]);
            let (mode, file) = row.split_once(' ').unwrap_or(("", &row));
            let name = file.strip_suffix(".wasm").unwrap_or(file);
            if !is_name(name) {
                continue;
            }
            let path = format!("{place}/{file}");
            let description = if mode == "40000" {
                // Without one it is no crate.
                let Some(krate) = self.at(commit, &format!("{path}/Cargo.toml"))? else {
                    continue;
                };
                let krate = String::from_utf8_lossy(&krate.bytes);
                let krate: toml::Table = toml::from_str(&krate).unwrap_or_default();
                let says = krate.get("package").and_then(|p| p.get("description"));
                says.and_then(|d| d.as_str()).unwrap_or("").into()
            } else if name != file {
                String::new()
            } else {
                continue;
            };
            all.push(Installed {
                name: name.into(),
                path,
                description,
            });
        }
        Ok(all)
    }

    /// The plugins that `commit` binds, loaded on `host`. Each name in its
    /// `eft.toml` is the crate at `plugins/<name>/` of that commit, or the
    /// built file `plugins/<name>.wasm`. A crate is built once and kept in
    /// `kept`; one of `shipped` is not built, its component is kept.
    pub fn plugins(
        &self,
        commit: &Commit,
        host: &Host,
        kept: &Path,
        shipped: &[Shipped<'_>],
    ) -> Result<Plugins, Error> {
        let Manifest {
            plugins: s, mcp, ..
        } = self.manifest(commit)?;
        let mcp = serde_json::to_string(&mcp).expect("names and text");
        let settings = ToolSettings::new([("mcp".to_string(), mcp)].into());
        let load = |name: &String| self.plugin(commit, name, kept, shipped);
        fn named<T>(
            name: &str,
            (artifact, bytes): (Digest, Vec<u8>),
            load: impl FnOnce(&[u8]) -> Result<T, host::LoadError>,
        ) -> Result<LoadedPlugin<T>, Error> {
            Ok(LoadedPlugin {
                name: name.into(),
                artifact,
                plugin: load(&bytes).map_err(|e| Error::Plugin(name.into(), e))?,
            })
        }
        let mut plugins = Plugins {
            messages: named(&s.messages, load(&s.messages)?, |b| host.messages(b))?,
            context: Vec::new(),
            models: HashMap::new(),
            tools: Vec::new(),
            policies: Vec::new(),
        };
        for n in &s.context {
            plugins
                .context
                .push(named(n, load(n)?, |b| host.projection(b))?);
        }
        for n in &s.policies {
            plugins
                .policies
                .push(named(n, load(n)?, |b| host.policy(b))?);
        }
        for n in &s.tools {
            let tool = named(n, load(n)?, |b| host.tool_with(b, settings.clone()))?;
            plugins.tools.push(tool);
        }
        for n in &s.models {
            let adapter = named(n, load(n)?, |b| host.model_adapter(b))?;
            plugins.models.insert(n.clone(), adapter);
        }
        Ok(plugins)
    }

    /// The component of the plugin `name` of `commit`, and its hash: the
    /// built file `plugins/<name>.wasm`, or what the crate `plugins/<name>/`
    /// builds into.
    pub fn plugin(
        &self,
        commit: &Commit,
        name: &str,
        kept: &Path,
        shipped: &[Shipped<'_>],
    ) -> Result<(Digest, Vec<u8>), Error> {
        if !is_name(name) {
            return Err(Error::Manifest(format!("`{name}` is not a plugin name")));
        }
        self.component(commit, &format!("plugins/{name}"), kept, shipped)
    }

    /// The validators of `main` with these names, loaded on `host`. Each is
    /// the crate at `validators/<name>/`, or the built file
    /// `validators/<name>.wasm`. No candidate changes them: the gate lets
    /// none change a path there (C4).
    pub fn validators(
        &self,
        main: &Commit,
        names: &[String],
        host: &Host,
        kept: &Path,
    ) -> Result<Vec<(String, Validator)>, Error> {
        let load = |name: &String| {
            let path = format!("validators/{name}");
            let (_, bytes) = self.component(main, &path, kept, &[])?;
            let loaded = host.validator(&bytes);
            let loaded = loaded.map_err(|e| Error::Plugin(path, e))?;
            Ok((name.clone(), loaded))
        };
        names.iter().map(load).collect()
    }

    /// The component at `path` in `commit`, and its hash: the built file
    /// `<path>.wasm`, or what the crate `<path>/` builds into.
    fn component(
        &self,
        commit: &Commit,
        path: &str,
        kept: &Path,
        shipped: &[Shipped<'_>],
    ) -> Result<(Digest, Vec<u8>), Error> {
        let file = format!("{path}.wasm");
        let krate = self.at(commit, path)?;
        let krate = krate.filter(|dir| dir.kind == "tree");
        let hash = &commit.0[..12];
        let bytes = match (self.at(commit, &file)?, krate) {
            // Which of the two would be the plugin? With the built
            // file, a change to the crate would change nothing.
            (Some(_), Some(_)) => {
                let why = format!("commit {hash} has both {file} and {path}/");
                return Err(Error::Source(why));
            }
            (Some(built), None) if built.kind == "blob" => built.bytes,
            (Some(_), None) => return Err(Error::Source(format!("{file} is not a file"))),
            (None, Some(krate)) => self.built(commit, path, &krate, kept, shipped)?,
            (None, None) => {
                let why = format!("commit {hash} has no {file}, and no {path}/");
                return Err(Error::Source(why));
            }
        };
        Ok((event_log::line_digest(&bytes), bytes))
    }

    /// The file at `path` in `commit`, byte for byte.
    fn read(&self, commit: &Commit, path: &str) -> Result<Vec<u8>, Error> {
        match self.at(commit, path)? {
            Some(file) if file.kind == "blob" => Ok(file.bytes),
            Some(_) => Err(Error::Source(format!("{path} is not a file"))),
            None => Err(Error::Source(format!(
                "commit {} has no {path}",
                &commit.0[..12]
            ))),
        }
    }

    /// What is at `path` in `commit`, a file or a directory, or `None` if
    /// nothing is. `commit` is a whole hash, as
    /// [`resolve`](Versions::resolve) gives it.
    fn at(&self, commit: &Commit, path: &str) -> Result<Option<Object>, Error> {
        let hash = &commit.0;
        let none = || Error::Source(format!("`{hash}` names no commit"));
        if !matches!(hash.len(), 40 | 64) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(none());
        }
        // `^{commit}`, so the hash of a directory is not read as a commit.
        match self.object(&format!("{hash}^{{commit}}:{path}"))? {
            None if self.object(&format!("{hash}^{{commit}}"))?.is_none() => Err(none()),
            found => Ok(found),
        }
    }

    /// The object that `name` is, or `None` if it is none. A git that
    /// stopped, as one that a Ctrl-C in the terminal reached, is started
    /// again, once.
    fn object(&self, name: &str) -> Result<Option<Object>, Error> {
        let mut objects = self.objects.lock().unwrap_or_else(PoisonError::into_inner);
        for _ in 0..2 {
            let git = match objects.as_mut() {
                Some(git) => git,
                None => objects.insert(Objects::start(&self.git_dir)?),
            };
            match git.get(name) {
                Ok(object) => return Ok(object),
                Err(Stopped) => *objects = None,
            }
        }
        Err(Error::Source("git cat-file --batch stopped".into()))
    }
}

/// `git` on the repo at `git_dir`. It gets no `GIT_*` variable: in a git
/// hook, `GIT_DIR` names another repo. It speaks English, so that what it
/// says can be read.
///
/// It runs in the repo, not where eft was started. Git reads the
/// directory it runs in, and that one may be gone: a candidate's is, once
/// the candidate has landed.
fn git(git_dir: &Path) -> Command {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    git.env("LC_ALL", "C").arg("--git-dir").arg(git_dir);
    if let Some(repo) = git_dir.parent() {
        git.current_dir(repo);
    }
    git
}

/// What a name is in git: a commit, a file (`blob`), a directory (`tree`)
/// or a tag.
struct Object {
    /// Its hash.
    id: String,
    kind: String,
    bytes: Vec<u8>,
}

/// Git answers no more.
struct Stopped;

/// One `git cat-file --batch`. It reads a name on each line and answers
/// with the object the name is, so a name is never one of its options.
struct Objects {
    git: Child,
    answers: BufReader<ChildStdout>,
}

impl Objects {
    fn start(git_dir: &Path) -> Result<Objects, Error> {
        // What it says of a name that is no object is not read, so it
        // goes nowhere: a pipe that nobody reads fills up.
        let mut git = git(git_dir)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::Source(format!("git: {e}")))?;
        let answers = BufReader::new(git.stdout.take().expect("piped"));
        Ok(Objects { git, answers })
    }

    /// The object that `name` is, or `None` if it is none.
    fn get(&mut self, name: &str) -> Result<Option<Object>, Stopped> {
        // A name is one line of what git reads, and git cuts it at a NUL.
        if name.contains(['\n', '\0']) {
            return Ok(None);
        }
        let ask = self.git.stdin.as_mut().expect("piped");
        let asked = writeln!(ask, "{name}").and_then(|()| ask.flush());
        let mut head = String::new();
        if asked.is_err() || !matches!(self.answers.read_line(&mut head), Ok(n) if n > 0) {
            return Err(Stopped);
        }
        // `<hash> <kind> <size>`. Anything else is the name and why it is
        // no object, which never ends in a number.
        let mut words = head.trim_end().rsplitn(3, ' ');
        let (size, kind) = (words.next(), words.next());
        let (Some(Ok(size)), Some(kind), Some(id)) = (size.map(str::parse), kind, words.next())
        else {
            return Ok(None);
        };
        // The bytes, and the line end git puts after them.
        let mut bytes = vec![0; size];
        let mut end = [0];
        let read = self.answers.read_exact(&mut bytes);
        if read
            .and_then(|()| self.answers.read_exact(&mut end))
            .is_err()
        {
            return Err(Stopped);
        }
        Ok(Some(Object {
            id: id.into(),
            kind: kind.into(),
            bytes,
        }))
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        // It only reads, so it can be stopped at any point.
        let _ = self.git.kill();
        let _ = self.git.wait();
    }
}
