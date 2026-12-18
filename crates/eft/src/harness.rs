//! One version of the agent, loaded from its source.

use std::collections::HashMap;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_loop::{Config, LoadedPlugin, Model, Plugins};
use event_log::{EventDraft, JsonlStore, LocalBlobStore, Log, LogStore};
use gateway::{ModelKey, SandboxBackend, Secrets, UnconfinedBackend};
use host::Host;
use kernel::Budget;
use serde::Deserialize;
use types::{Body, By, Commit, ConversationId, ConversationStarted, Decision, Digest, Timestamp};

use crate::{Conversation, Error};

/// What each plugin call may use (W1).
const PLUGIN_LIMITS: host::Limits = host::Limits {
    fuel: 1_000_000_000,
    time_ms: 5_000,
    memory_bytes: 64 << 20,
};

/// How long an ask waits for you, unless `eft.toml` says otherwise.
const ASK_MS: u64 = 5 * 60 * 1000;

/// What to do with an `eft.toml` made before eft built messages.
const UPGRADE: &str = "[plugins] has no `messages`, the plugin that builds what the model sees. \
Since this eft, context-basic builds the messages and the plugins in `context` only add \
to the system prompt. Under [plugins], add `messages = \"context-basic\"` and take \
\"context-basic\" out of `context`; put this eft's plugins/context-basic.wasm and \
plugins/model-http.wasm in the source (`HOME=$(mktemp -d) eft init` writes them under \
that HOME's .eft/source); then commit";

/// `~/.eft/source`, or `None` if `HOME` is not set.
pub fn default_source() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".eft").join("source"))
}

/// `eft.toml`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    ask_ms: Option<u64>,
    store: Option<PathBuf>,
    plugins: Slots,
    model: ModelEntry,
    budget: BudgetEntry,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Slots {
    /// `None` in an `eft.toml` made before eft built messages.
    messages: Option<String>,
    #[serde(default)]
    context: Vec<String>,
    #[serde(default)]
    policies: Vec<String>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    models: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelEntry {
    adapter: String,
    name: String,
    url: Option<String>,
    max_tokens: u32,
    effort: Option<String>,
    stream: Option<bool>,
    context_tokens: u32,
    key: Option<KeyEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyEntry {
    secret: String,
    header: String,
    prefix: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BudgetEntry {
    model_calls: u64,
    tokens: Option<u64>,
    wall_ms: Option<u64>,
}

/// What a harness shares with its conversations.
pub(crate) struct Shared {
    pub(crate) log: Arc<Log>,
    pub(crate) blobs: Arc<LocalBlobStore>,
    pub(crate) plugins: Plugins,
    pub(crate) config: Config,
    pub(crate) secrets: Arc<dyn Secrets>,
}

/// One version of the agent, with its plugins loaded and its log store
/// open. Two versions side by side are two `Harness` values.
pub struct Harness {
    shared: Arc<Shared>,
}

/// How to start a conversation.
pub struct ConversationSpec {
    /// The directory the conversation works in.
    pub workspace: PathBuf,
    /// What runs its commands.
    pub sandbox: Box<dyn SandboxBackend>,
    /// What one turn may spend, instead of the source's budget.
    pub budget: Option<Budget>,
}

impl ConversationSpec {
    /// A conversation in `workspace`, with the `none` sandbox and the
    /// source's budget.
    pub fn new(workspace: impl Into<PathBuf>) -> ConversationSpec {
        ConversationSpec {
            workspace: workspace.into(),
            sandbox: Box::new(UnconfinedBackend),
            budget: None,
        }
    }
}

impl Harness {
    /// Loads the version of the agent at `version` of `source`: `None` is
    /// its `HEAD`, the only commit that can be loaded yet. The gateway
    /// finds the model's key, and every other secret, in `secrets`.
    pub fn load(
        source: &Path,
        version: Option<&Commit>,
        secrets: Arc<dyn Secrets>,
    ) -> Result<Harness, Error> {
        if !source.join(".git").exists() {
            let why = format!("{} is not a git repo", source.display());
            return Err(Error::Source(why));
        }
        let commit = resolve(source, "HEAD")?;
        if let Some(v) = version
            && (v.0.starts_with('-') || resolve(source, &v.0)? != commit)
        {
            return Err(Error::NotHead(v.clone()));
        }
        let text = show(source, &commit, "eft.toml")?;
        let text = String::from_utf8(text).map_err(|e| Error::Manifest(e.to_string()))?;
        let m: Manifest = toml::from_str(&text).map_err(|e| Error::Manifest(e.to_string()))?;
        let Some(builder) = &m.plugins.messages else {
            return Err(Error::Manifest(UPGRADE.into()));
        };
        if !m.plugins.models.contains(&m.model.adapter) {
            let why = format!(
                "model.adapter `{}` is not in plugins.models",
                m.model.adapter
            );
            return Err(Error::Manifest(why));
        }
        let budget = Budget {
            tokens: m.budget.tokens.unwrap_or(Budget::UNLIMITED),
            cost_micro_usd: Budget::UNLIMITED,
            model_calls: m.budget.model_calls,
            wall_ms: m.budget.wall_ms.unwrap_or(Budget::UNLIMITED),
        };
        check(&budget)?;

        let root = match m.store {
            Some(store) => source.join(store),
            None => event_log::default_store()
                .ok_or_else(|| Error::Manifest("HOME is not set; set store".into()))?,
        };
        let store = Arc::new(JsonlStore::new(&root));
        let log = Arc::new(Log::new(store));
        let blobs = Arc::new(LocalBlobStore::new(&root));
        let host = Host::new(log.clone(), blobs.clone(), PLUGIN_LIMITS)
            .map_err(|e| Error::Host(format!("{e:#}")))?;

        // Each plugin by name, from `plugins/<name>.wasm` at the commit.
        let load = |name: &String| -> Result<(Digest, Vec<u8>), Error> {
            if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\']) {
                return Err(Error::Manifest(format!("`{name}` is not a plugin name")));
            }
            let bytes = show(source, &commit, &format!("plugins/{name}.wasm"))?;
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
        let s = &m.plugins;
        let mut plugins = Plugins {
            messages: named(builder, load(builder)?, |b| host.messages(b))?,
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

        let config = Config {
            gate: kernel::GateSettings {
                base: Decision::Allow,
                ask_ms: m.ask_ms.unwrap_or(ASK_MS),
            },
            budget,
            context_tokens: m.model.context_tokens,
            model: Model {
                adapter: m.model.adapter,
                name: m.model.name,
                max_tokens: m.model.max_tokens,
                effort: m.model.effort,
                stream: m.model.stream.unwrap_or(true),
                key: m.model.key.map(|k| ModelKey {
                    secret: k.secret,
                    header: k.header,
                    prefix: k.prefix,
                }),
                url: m.model.url,
            },
            commit,
        };
        Ok(Harness {
            shared: Arc::new(Shared {
                log,
                blobs,
                plugins,
                config,
                secrets,
            }),
        })
    }

    /// The commit of the source this version is.
    pub fn version(&self) -> &Commit {
        &self.shared.config.commit
    }

    /// The model its conversations call, as `eft.toml` sets it.
    pub fn model(&self) -> &Model {
        &self.shared.config.model
    }

    /// Starts a new conversation. Its first event, `conversation.started`,
    /// records its workspace.
    pub fn start(&self, spec: ConversationSpec) -> Result<Conversation, Error> {
        let bad = |e| Error::Workspace(spec.workspace.clone(), e);
        let workspace = fs::canonicalize(&spec.workspace).map_err(bad)?;
        if !workspace.is_dir() {
            return Err(bad(std::io::Error::other("not a directory")));
        }
        let workspace = workspace
            .to_str()
            .ok_or_else(|| bad(std::io::Error::other("not UTF-8")))?
            .to_string();
        let budget = spec.budget.unwrap_or(self.shared.config.budget);
        check(&budget)?;

        let id = new_id();
        let log = &self.shared.log;
        let fence = log.acquire(&id)?;
        let started = match log.head(&id) {
            Ok(0) => {
                let draft = EventDraft {
                    ts: Timestamp::from_ms(now_ms()),
                    call: None,
                    cand: None,
                    by: By::Kernel,
                    body: Body::ConversationStarted(ConversationStarted { workspace }),
                };
                log.append(&id, draft, fence).map(|_| ())
            }
            Ok(_) => Err(event_log::Error::Corrupt(format!(
                "{} exists already",
                id.0
            ))),
            Err(e) => Err(e),
        };
        let released = log.release(&id, fence);
        started?;
        released?;
        Conversation::new(self.shared.clone(), id, spec.sandbox, budget)
    }

    /// A handle on a conversation, with the `none` sandbox and the source's
    /// budget. It takes no lease until you send, steer or answer, so a
    /// conversation that runs elsewhere can still be watched.
    pub fn resume(&self, id: &ConversationId) -> Result<Conversation, Error> {
        if self.shared.log.head(id)? == 0 {
            return Err(Error::NotFound(id.clone()));
        }
        let budget = self.shared.config.budget;
        Conversation::new(
            self.shared.clone(),
            id.clone(),
            Box::new(UnconfinedBackend),
            budget,
        )
    }
}

/// A budget the loop can keep: a finite number of model calls, and no
/// cost limit, since nothing meters cost yet.
fn check(budget: &Budget) -> Result<(), Error> {
    if Budget::is_limited(budget.cost_micro_usd) {
        return Err(Error::Loop(agent_loop::Error::CostNotMetered));
    }
    if !Budget::is_limited(budget.model_calls) {
        return Err(Error::Loop(agent_loop::Error::UnlimitedModelCalls));
    }
    Ok(())
}

/// Runs `git` in `source` and returns what it prints. It gets no `GIT_*`
/// variable: in a git hook, `GIT_DIR` names another repo.
fn git(source: &Path, args: &[&str]) -> Result<Vec<u8>, Error> {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            git.env_remove(name);
        }
    }
    let out = git
        .arg("-C")
        .arg(source)
        .args(args)
        .output()
        .map_err(|e| Error::Source(format!("git: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(Error::Source(format!(
            "git {}: {}",
            args.join(" "),
            err.trim()
        )));
    }
    Ok(out.stdout)
}

/// The commit that `rev` names.
fn resolve(source: &Path, rev: &str) -> Result<Commit, Error> {
    let out = git(
        source,
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
    )?;
    Ok(Commit(String::from_utf8_lossy(&out).trim().to_string()))
}

/// The file at `path` in `commit`.
fn show(source: &Path, commit: &Commit, path: &str) -> Result<Vec<u8>, Error> {
    git(source, &["show", &format!("{}:{path}", commit.0)])
}

/// `conv_` and 16 characters: the time in milliseconds, then random bits,
/// in Crockford's base32, so ids sort by when they started.
fn new_id() -> ConversationId {
    const DIGITS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let ms = now_ms();
    let random = RandomState::new().hash_one(ms);
    let mut id = String::from("conv_");
    for (v, n) in [(ms, 9), (random, 7)] {
        for k in (0..n).rev() {
            id.push(DIGITS[((v >> (5 * k)) & 31) as usize] as char);
        }
    }
    ConversationId(id)
}

pub(crate) fn now_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}
