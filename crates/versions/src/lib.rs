//! The versions of the agent: the commits of its source, a git repo.
//!
//! One commit holds everything that decides how the agent behaves (I6):
//! `eft.toml`, which binds each slot to a plugin by name, and the plugins,
//! each a component at `plugins/<name>.wasm`. [`Versions`] reads both from
//! a commit with the `git` command, never from the files in the source, so
//! what is not committed is not read.
//!
//! It asks one `git cat-file --batch` for everything, because starting git
//! costs more than what it reads.

use std::collections::HashMap;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};

use agent_loop::{LoadedPlugin, Plugins};
use host::Host;
use serde::Deserialize;
use types::{Commit, Digest};

/// What to do with an `eft.toml` made before eft built messages.
const UPGRADE: &str = "[plugins] has no `messages`, the plugin that builds what the model sees. \
Since this eft, context-basic builds the messages and the plugins in `context` only add \
to the system prompt. Under [plugins], add `messages = \"context-basic\"` and take \
\"context-basic\" out of `context`; put this eft's plugins/context-basic.wasm and \
plugins/model-http.wasm in the source (`HOME=$(mktemp -d) eft init` writes them under \
that HOME's .eft/source); then commit";

#[derive(Debug)]
pub enum Error {
    /// The source can't be read: it is not a git repo, a name is no commit
    /// of it, or git failed.
    Source(String),
    /// `eft.toml` is not valid.
    Manifest(String),
    /// The plugin with this name failed to load.
    Plugin(String, host::LoadError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Source(why) => write!(f, "the source: {why}"),
            Error::Manifest(why) => write!(f, "eft.toml: {why}"),
            Error::Plugin(name, e) => write!(f, "plugin `{name}`: {e}"),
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
    /// The log store. A relative path starts at the source.
    pub store: Option<PathBuf>,
    pub plugins: Slots,
    pub model: ModelEntry,
    pub budget: BudgetEntry,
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

/// The header that carries the model's key, and the secret that holds it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyEntry {
    pub secret: String,
    pub header: String,
    pub prefix: String,
}

/// `[budget]`: what one turn may spend. `None` is no limit.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetEntry {
    pub model_calls: u64,
    pub tokens: Option<u64>,
    pub wall_ms: Option<u64>,
}

/// The source, a git repo. Each of its commits is one version.
pub struct Versions {
    objects: Mutex<Objects>,
}

impl Versions {
    /// Opens the source at `path`, which must be a git repo itself, not a
    /// directory inside one.
    pub fn open(path: &Path) -> Result<Versions, Error> {
        if !path.join(".git").exists() {
            let why = format!("{} is not a git repo", path.display());
            return Err(Error::Source(why));
        }
        Ok(Versions {
            objects: Mutex::new(Objects::start(path)?),
        })
    }

    /// The latest version: the commit at `HEAD`.
    pub fn head(&self) -> Result<Commit, Error> {
        self.resolve("HEAD")
    }

    /// The commit that `rev` names, as git reads a name: a hash or the
    /// start of one, a tag, a branch, `HEAD~2`.
    pub fn resolve(&self, rev: &str) -> Result<Commit, Error> {
        match self.objects().get(&format!("{rev}^{{commit}}"))? {
            Some(commit) => Ok(Commit(commit.hash)),
            None => Err(Error::Source(format!("`{rev}` names no commit"))),
        }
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
        Ok(m)
    }

    /// The plugins that `commit` binds, loaded on `host`: each name in its
    /// `eft.toml` is `plugins/<name>.wasm` at that commit.
    pub fn plugins(&self, commit: &Commit, host: &Host) -> Result<Plugins, Error> {
        let s = self.manifest(commit)?.plugins;
        let load = |name: &String| -> Result<(Digest, Vec<u8>), Error> {
            if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\']) {
                return Err(Error::Manifest(format!("`{name}` is not a plugin name")));
            }
            let bytes = self.read(commit, &format!("plugins/{name}.wasm"))?;
            Ok((event_log::line_digest(&bytes), bytes))
        };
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
            plugins.tools.push(named(n, load(n)?, |b| host.tool(b))?);
        }
        for n in &s.models {
            let adapter = named(n, load(n)?, |b| host.model_adapter(b))?;
            plugins.models.insert(n.clone(), adapter);
        }
        Ok(plugins)
    }

    /// The file at `path` in `commit`, byte for byte.
    fn read(&self, commit: &Commit, path: &str) -> Result<Vec<u8>, Error> {
        let mut objects = self.objects();
        match objects.get(&format!("{}:{path}", commit.0))? {
            Some(file) if file.kind == "blob" => Ok(file.bytes),
            Some(_) => Err(Error::Source(format!("{path} is not a file"))),
            None if objects.get(&format!("{}^{{commit}}", commit.0))?.is_none() => {
                Err(Error::Source(format!("`{}` names no commit", commit.0)))
            }
            None => {
                let short = &commit.0[..commit.0.len().min(12)];
                Err(Error::Source(format!("commit {short} has no {path}")))
            }
        }
    }

    fn objects(&self) -> MutexGuard<'_, Objects> {
        self.objects.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a name is in git: a commit, a file (`blob`), a directory (`tree`)
/// or a tag.
struct Object {
    hash: String,
    kind: String,
    bytes: Vec<u8>,
}

/// One `git cat-file --batch` in the source. It reads a name on each line
/// and answers with the object the name is, so a name is never one of its
/// options.
struct Objects {
    git: Child,
    answers: BufReader<ChildStdout>,
    /// What git said before it stopped.
    said: String,
}

impl Objects {
    fn start(source: &Path) -> Result<Objects, Error> {
        let mut git = Command::new("git");
        // No `GIT_*` variable: in a git hook, `GIT_DIR` names another repo.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                git.env_remove(name);
            }
        }
        let mut git = git
            .arg("-C")
            .arg(source)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Source(format!("git: {e}")))?;
        let answers = BufReader::new(git.stdout.take().expect("piped"));
        Ok(Objects {
            git,
            answers,
            said: String::new(),
        })
    }

    /// The object that `name` is, or `None` if it is none.
    fn get(&mut self, name: &str) -> Result<Option<Object>, Error> {
        // A name is one line of what git reads.
        if name.contains('\n') {
            return Ok(None);
        }
        let ask = self.git.stdin.as_mut().expect("piped");
        let asked = writeln!(ask, "{name}").and_then(|()| ask.flush());
        let mut head = String::new();
        if asked.is_err() || !matches!(self.answers.read_line(&mut head), Ok(n) if n > 0) {
            return Err(self.stopped());
        }
        // `<hash> <kind> <size>`. Anything else is the name and why it is
        // no object, which never ends in a number.
        let mut words = head.trim_end().rsplitn(3, ' ');
        let (size, kind, hash) = (words.next(), words.next(), words.next());
        let (Some(Ok(size)), Some(kind), Some(hash)) = (size.map(str::parse), kind, hash) else {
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
            return Err(self.stopped());
        }
        Ok(Some(Object {
            hash: hash.into(),
            kind: kind.into(),
            bytes,
        }))
    }

    /// Why git answers no more.
    fn stopped(&mut self) -> Error {
        if let Some(mut err) = self.git.stderr.take() {
            let _ = err.read_to_string(&mut self.said);
        }
        let said = self.said.trim();
        Error::Source(format!("git cat-file --batch stopped: {said}"))
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        // Closes what git reads, so it ends.
        let _ = self.git.wait();
    }
}
