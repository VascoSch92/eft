//! One version of the agent, loaded from its source.

use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_loop::{Config, Model, Plugins};
use event_log::{EventDraft, JsonlStore, LocalBlobStore, Log, LogStore};
use gateway::{SandboxBackend, SecretHeader, Secrets, UnconfinedBackend};
use host::Host;
use kernel::{Budget, Judged};
use train::{Asked, Held, Record};
use types::{
    Allow, Body, By, CandId, Commit, ConversationId, ConversationStarted, Decision, Timestamp,
};
use versions::{Bumped, Ledger, Passed, RecipeFile, Review, Rules, Upstream, Versions};

use crate::{Conversation, Error, fresh, shipped, snapshot};

/// What each plugin call may use (W1).
const PLUGIN_LIMITS: host::Limits = host::Limits {
    fuel: 1_000_000_000,
    time_ms: 5_000,
    memory_bytes: 64 << 20,
};

/// The kernel's own decision on a call, before any policy votes.
pub(crate) const BASE: Decision = Decision::Allow;

/// How long an ask waits for you, unless `eft.toml` says otherwise.
pub const ASK_MS: u64 = 5 * 60 * 1000;

/// A failed model call is tried again after about 1, 2, 4, 8 and 16 s: long
/// enough for a short failure to pass, and then the turn fails.
const RETRY: kernel::RetrySettings = kernel::RetrySettings {
    attempts: 6,
    first_ms: 1000,
};

/// `~/.eft/source`, or `None` if `HOME` is not set.
pub fn default_source() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".eft").join("source"))
}

/// The log store that `eft.toml` names, or the default one.
pub(crate) fn store(source: &Path, named: Option<PathBuf>) -> Result<PathBuf, Error> {
    match named {
        Some(store) => Ok(source.join(store)),
        None => event_log::default_store()
            .ok_or_else(|| Error::Manifest("HOME is not set; set store".into())),
    }
}

/// The plugins that eft ships: what is eft's in a source, and not the
/// loop's.
pub(crate) fn own() -> Result<&'static [shipped::Plugin], Error> {
    let why = "this eft was built without its plugins, and can't tell them from yours";
    shipped::PLUGINS.ok_or_else(|| Error::Source(why.into()))
}

/// A host to load the plugins of `main` with, and where their components
/// are kept.
pub(crate) fn loader(source: &Path, versions: &Versions) -> Result<(Host, PathBuf), Error> {
    let main = versions.resolve("refs/heads/main")?;
    let root = store(source, versions.manifest(&main)?.store)?;
    let log = Arc::new(Log::new(Arc::new(JsonlStore::new(&root))));
    let blobs = Arc::new(LocalBlobStore::new(&root));
    let host = Host::new(log, blobs, PLUGIN_LIMITS).map_err(|e| Error::Host(format!("{e:#}")))?;
    Ok((host, root.join("artifacts")))
}

/// The ledger of the agent at `source`: what happened to each of its
/// candidates. It is in the store of `main`.
pub fn ledger(source: &Path) -> Result<Ledger, Error> {
    Ok(Ledger::open(&agent_store(source)?))
}

/// The log store of the agent at `source`: that of its conversations.
pub fn agent_store(source: &Path) -> Result<PathBuf, Error> {
    let versions = Versions::open(source)?;
    let main = versions.resolve("refs/heads/main")?;
    store(source, versions.manifest(&main)?.store)
}

/// `[params]` of the recipe of `main`, or none if it has no recipe.
fn params(versions: &Versions, main: &Commit) -> Result<train::Params, Error> {
    Ok(match versions.recipe_text(main)? {
        Some(text) => train::Recipe::parse(&text)?.params,
        None => train::Params::default(),
    })
}

/// The names in `[params]` of the recipe that no plugin of `main` has.
pub fn unmatched_params(source: &Path) -> Result<Vec<String>, Error> {
    let versions = Versions::open(source)?;
    let main = versions.resolve("refs/heads/main")?;
    let params = params(&versions, &main)?;
    Ok(versions.unmatched(&main, params.lists())?)
}

/// Checks the candidate `id` of the agent at `source` and, if it passes
/// the gate, lands it on `main`. Returns the tag that it got.
///
/// With a recipe, `train.toml`, on `main`, the candidate goes through the
/// gate of training too: it lands only if it is better on the gate window.
pub fn submit(source: &Path, id: &CandId) -> Result<String, Error> {
    let versions = Versions::open(source)?;
    // A candidate may not change any plugin that eft ships, nor what the
    // recipe freezes (T1). Without a recipe, a plugin's tier says alone
    // whether a candidate changes it.
    let upstream: Vec<&str> = own()?.iter().map(|plugin| plugin.0).collect();
    let main = versions.resolve("refs/heads/main")?;
    // Read once: what freezes and what the gate of training goes by are of
    // one commit, the one that the candidate is checked against.
    let recipe = match versions.recipe_text(&main)? {
        Some(_) => {
            let file = versions.recipe_file(&main)?;
            Some((train::Recipe::parse(&file.text)?, file))
        }
        None => None,
    };
    let none = train::Params::default();
    let params = recipe.as_ref().map_or(&none, |(recipe, _)| &recipe.params);
    let (host, kept) = loader(source, &versions)?;
    // One that does not build or load is `main`'s to fix: nothing is asked
    // of the candidate, and no step is taken.
    let extra = recipe
        .as_ref()
        .map_or(&[][..], |(r, _)| &r.validators.extra);
    let trainers = recipe.as_ref().and_then(|(r, _)| r.plugins.as_ref());
    let trainers = trainers.map_or(Vec::new(), |t| t.names().cloned().collect());
    let validators = versions.validators(&main, extra, &host, &kept)?;
    let rules = Rules {
        main: &main,
        upstream: &upstream,
        params: params.lists(),
        validators: &validators,
        trainers: &trainers,
    };
    let ledger = ledger(source)?;
    let passed = versions.gate(id, &ledger, &host, &kept, &shipped::built(), rules)?;
    let Some(recipe) = &recipe else {
        return Ok(versions.promote(passed, None, &ledger)?);
    };
    let root = store(source, versions.manifest(passed.main())?.store)?;
    let record = Record::open(&root);
    // Held until the ledger has the answer, so that of two submits of one
    // candidate the second finds it where the first brought it. What may
    // not land any more is not measured, and nothing is spent on it.
    let held = record.hold()?;
    versions.may_land(&passed, &ledger)?;
    let judged = judge(&root, &held, &versions, recipe, id, &passed, (&host, &kept))?;
    Ok(versions.promote(passed, Some(judged), &ledger)?)
}

/// The candidate `id`, which waits for your review, with what it changes.
pub fn review(source: &Path, id: &CandId) -> Result<Review, Error> {
    Ok(Versions::open(source)?.review(id, &ledger(source)?)?)
}

/// Your answer to it. A yes lands it, and returns the tag that it got.
pub fn answer(source: &Path, review: Review, yes: bool) -> Result<Option<String>, Error> {
    Ok(Versions::open(source)?.answer(review, yes, &ledger(source)?)?)
}

/// What the gate of training says of a candidate that the mechanical gate
/// passed. What it measured is in the gate's record, for you, and in no
/// line of the ledger (T3). Nor is it in an error: one of a conversation
/// does not say of which.
fn judge(
    root: &Path,
    held: &Held,
    versions: &Versions,
    (recipe, file): &(train::Recipe, RecipeFile),
    id: &CandId,
    passed: &Passed,
    (host, kept): (&Host, &Path),
) -> Result<Judged, Error> {
    let (log, blobs) = (JsonlStore::new(root), LocalBlobStore::new(root));
    let policies = |commit| -> Result<_, Error> {
        let plugins = versions.plugins(commit, host, kept, &shipped::built())?;
        Ok(plugins.policies)
    };
    let (before, after) = (policies(passed.main())?, policies(passed.commit())?);
    let gate = train::Gate {
        record: held,
        log: &log,
        ids: &log.conversations()?,
        recipe,
        at: &file.commit,
        closed: file.changed.get(1..).unwrap_or_default(),
    };
    let cand = Asked {
        id,
        commit: passed.commit(),
        main: passed.main(),
    };
    let outcomes = &recipe.objective.outcomes;
    Ok(gate.judge(cand, &|c, head| {
        train::measure(&log, &blobs, (c, head), BASE, [&before, &after], outcomes)
    })?)
}

/// The conversations of the agent at `source`, each in its window of
/// training, oldest first (T5). The recipe, `train.toml`, and the store are
/// those of `main`.
///
/// A commit of `main` that changes the recipe closes the gate window: what
/// it held is shown, in the dev window and in train. The commit that wrote
/// the recipe closes none. Those that the gate closed, and the window that
/// it reads, are in its record.
pub fn windows(source: &Path) -> Result<Vec<train::Placed>, Error> {
    let versions = Versions::open(source)?;
    let main = versions.resolve("refs/heads/main")?;
    let file = versions.recipe_file(&main)?;
    let recipe = train::Recipe::parse(&file.text)?;
    let root = store(source, versions.manifest(&main)?.store)?;
    let recorded = Record::open(&root).now(&recipe, &file.commit)?;
    let store = JsonlStore::new(root);
    let closed = file.changed.get(1..).unwrap_or_default();
    Ok(train::windows(
        &store,
        &store.conversations()?,
        &recipe,
        closed,
        &recorded,
    )?)
}

/// Takes what this eft ships into the agent at `source`, as one commit on
/// `main`: the compiler pin, `wit/` and the default plugins. A plugin of
/// yours that no longer works with them is bound no more. `None` if the
/// source has it all.
pub fn bump(source: &Path) -> Result<Option<Bumped>, Error> {
    let versions = Versions::open(source)?;
    let plugins: Vec<_> = own()?
        .iter()
        .map(|(name, krate, _)| (*name, *krate))
        .collect();
    let upstream = Upstream {
        by: concat!("eft ", env!("CARGO_PKG_VERSION")),
        toolchain: shipped::TOOLCHAIN,
        wit: shipped::WIT,
        plugins: &plugins,
        messages: shipped::MESSAGES,
    };
    let (host, kept) = loader(source, &versions)?;
    Ok(versions.bump(&upstream, &host, &kept, &shipped::built())?)
}

/// Deletes the conversation `id` of the store at `root` for good: its log and
/// those of its sub-agents,
/// the messages, outputs and files that no other conversation has too, and
/// all that was made from it to train on, with the fresh runs of that. A
/// workspace that is open now goes when its run ends.
/// Fails with [`Error::Leased`] while a turn of it runs, and with
/// [`Error::Running`] while a fresh run of it does. With [`Error::Left`] it is
/// deleted, but a workspace that a run left is not.
pub fn delete(root: &Path, id: &ConversationId) -> Result<(), Error> {
    let log = JsonlStore::new(root);
    let registry = train::Registry::open(root);
    // Without a log there may still be what was made from it: a deletion that
    // was cut short leaves that, and so did one of an older eft.
    let there = log.exists(id)?;
    if !there && !registry.holds(id)? {
        return Err(Error::NotFound(id.clone()));
    }
    if log.held(id)? {
        return Err(Error::Leased);
    }
    // The log goes last: it is what says that there is something to delete.
    // What was made from it to train on goes first. From then on none of
    // that is read, also if this is cut short.
    fresh::idle(root, &registry, id)?;
    let forget = || snapshot::forget(root, id).map_err(Error::Snapshot);
    let revoke = || {
        registry.revoke_after(id, |gone| {
            let left = fresh::sweep(root, &registry, id, gone)?;
            // Without a log only what was made says that something is left.
            if !there {
                forget()?;
            }
            Ok::<_, Error>(left)
        })
    };
    let revoked = revoke()?;
    let cleaned = fresh::clean(root);
    if there {
        forget()?;
        // Its sub-agents before it: their ids say that they are its.
        for agent in log.agents(id)? {
            log.delete(&agent)?;
        }
        log.delete(id)?;
    }
    // The first of all artifacts may have been made meanwhile.
    if !revoked {
        revoke()?;
    }
    cleaned
}

/// What a harness shares with its conversations.
pub(crate) struct Shared {
    /// The store, where the snapshots of workspaces are too.
    root: PathBuf,
    pub(crate) log: Arc<Log>,
    pub(crate) blobs: Arc<LocalBlobStore>,
    pub(crate) plugins: Plugins,
    pub(crate) config: Config,
    allow: Allow,
    pub(crate) secrets: Arc<dyn Secrets>,
}

/// One version of the agent, with its plugins loaded and its log store
/// open. Two versions side by side are two `Harness` values.
pub struct Harness {
    pub(crate) shared: Arc<Shared>,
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
    /// Loads the version of the agent at `version` of `source`: a commit,
    /// by any name git has for it, or its `HEAD` for `None`. The gateway
    /// finds the model's key, and every other secret, in `secrets`.
    pub fn load(
        source: &Path,
        version: Option<&Commit>,
        secrets: Arc<dyn Secrets>,
    ) -> Result<Harness, Error> {
        Harness::load_in(source, version, secrets, |store| store)
    }

    /// The same with its logs in the store that `logs` makes of the
    /// agent's. The plugins that were built stay in the agent's.
    pub(crate) fn load_in(
        source: &Path,
        version: Option<&Commit>,
        secrets: Arc<dyn Secrets>,
        logs: impl FnOnce(PathBuf) -> PathBuf,
    ) -> Result<Harness, Error> {
        let versions = Versions::open(source)?;
        let commit = match version {
            Some(v) => versions.resolve(&v.0)?,
            None => versions.head()?,
        };
        let m = versions.manifest(&commit)?;
        let budget = Budget {
            tokens: m.budget.tokens.unwrap_or(Budget::UNLIMITED),
            cost_micro_usd: Budget::UNLIMITED,
            model_calls: m.budget.model_calls,
            wall_ms: m.budget.wall_ms.unwrap_or(Budget::UNLIMITED),
        };
        check(&budget)?;

        // A plugin that is a crate is built once, and kept with the log.
        // One that eft ships is not built.
        let root = store(source, m.store)?;
        let kept = root.join("artifacts");
        let root = logs(root);
        let store = Arc::new(JsonlStore::new(&root));
        let log = Arc::new(Log::new(store));
        let blobs = Arc::new(LocalBlobStore::new(&root));
        let host = Host::new(log.clone(), blobs.clone(), PLUGIN_LIMITS)
            .map_err(|e| Error::Host(format!("{e:#}")))?;
        let plugins = versions.plugins(&commit, &host, &kept, &shipped::built())?;

        let config = Config {
            gate: kernel::GateSettings {
                base: BASE,
                ask_ms: m.ask_ms.unwrap_or(ASK_MS),
            },
            budget,
            retry: RETRY,
            context_tokens: m.model.context_tokens,
            model: Model {
                adapter: m.model.adapter,
                name: m.model.name,
                max_tokens: m.model.max_tokens,
                effort: m.model.effort,
                stream: m.model.stream.unwrap_or(true),
                key: m.model.key.map(|k| SecretHeader {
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
                root,
                log,
                blobs,
                plugins,
                config,
                allow: m.allow,
                secrets,
            }),
        })
    }

    /// The commit of the source this version is.
    pub fn version(&self) -> &Commit {
        &self.shared.config.commit
    }

    /// The store its conversations are in.
    pub fn store(&self) -> &Path {
        &self.shared.root
    }

    /// Conversation `id` as this version's policies would have decided it:
    /// they vote again on each call in its log, on the log as it was at the
    /// call. No model is called, and nothing is run or written.
    pub fn replay(&self, id: &ConversationId) -> Result<train::Replay, Error> {
        let s = &self.shared;
        if s.log.head(id)? == 0 {
            return Err(Error::NotFound(id.clone()));
        }
        let (base, policies) = (s.config.gate.base, &s.plugins.policies);
        Ok(train::replay(
            &*s.log,
            &*s.blobs,
            id,
            u64::MAX,
            base,
            policies,
        )?)
    }

    /// The model its conversations call, as `eft.toml` sets it.
    pub fn model(&self) -> &Model {
        &self.shared.config.model
    }

    /// What a new conversation may do without asking you, as `eft.toml` sets
    /// it. It is for the caller to say so to the conversation, with
    /// [`Conversation::allow`].
    pub fn allow(&self) -> Allow {
        self.shared.allow
    }

    /// Starts a new conversation. Its first event, `conversation.started`,
    /// records its workspace and keeps the files it holds, as `snapshot`
    /// says.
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
        let snapshot = snapshot::take(&self.shared.root, &id, Path::new(&workspace));
        let log = &self.shared.log;
        let fence = log.acquire(&id)?;
        let started = match log.head(&id) {
            Ok(0) => {
                let draft = EventDraft {
                    ts: Timestamp::from_ms(now_ms()),
                    call: None,
                    cand: None,
                    by: By::Kernel,
                    body: Body::ConversationStarted(ConversationStarted {
                        workspace,
                        snapshot: Some(snapshot),
                    }),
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

/// `conv_` and 16 characters: the time in milliseconds, then random bits,
/// in Crockford's base32, so ids sort by when they started.
pub(crate) fn new_id() -> ConversationId {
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

#[cfg(test)]
mod tests {
    use super::*;

    use event_log::{BlobStore, Content};

    #[test]
    fn a_deleted_conversation_takes_what_was_made_from_it_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (log, id) = (JsonlStore::new(root), ConversationId("c".into()));
        let started = ConversationStarted {
            workspace: "/w".into(),
            snapshot: None,
        };
        let draft = EventDraft {
            ts: Timestamp::from_ms(1),
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::ConversationStarted(started),
        };
        let fence = log.acquire(&id).unwrap();
        log.append(&id, draft, fence).unwrap();
        // With a sub-agent that it started.
        let agent = event_log::agent_id(&id, &types::CallId("1.1.1".into()), 1);
        let draft = EventDraft {
            ts: Timestamp::from_ms(2),
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::ConversationStarted(ConversationStarted {
                workspace: "/w".into(),
                snapshot: None,
            }),
        };
        let its = log.acquire(&agent).unwrap();
        log.append(&agent, draft, its).unwrap();
        let blobs = LocalBlobStore::new(root);
        let reply = blobs.put(b"what it read").unwrap();
        let draft = EventDraft {
            ts: Timestamp::from_ms(3),
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::ModelResponse(types::ModelResponse {
                model: "m".into(),
                response: reply.clone(),
                tokens: types::Tokens {
                    input: 1,
                    output: 1,
                    reasoning: 0,
                },
                reasoning: None,
            }),
        };
        log.append(&agent, draft, its).unwrap();
        log.release(&agent, its).unwrap();
        assert_eq!(log.conversations().unwrap(), std::slice::from_ref(&id));
        assert_eq!(log.agents(&id).unwrap(), std::slice::from_ref(&agent));
        let registry = train::Registry::open(root);
        let made = registry.record(&id, 1, 1).unwrap();
        let kept = LocalBlobStore::new(root.join(event_log::REGISTRY));
        let manifest = kept.path(&made.digest).unwrap();

        // Not while a turn of it runs.
        assert!(matches!(delete(root, &id), Err(Error::Leased)));
        registry.verify(&made).unwrap();
        assert!(manifest.exists());

        log.release(&id, fence).unwrap();
        delete(root, &id).unwrap();
        assert!(registry.verify(&made).is_err());
        assert!(!manifest.exists());
        assert!(!log.exists(&agent).unwrap());
        assert_eq!(blobs.get(&reply.blob).unwrap(), Content::Missing);
    }

    /// eft may make the first artifact of a store while its conversation is
    /// being deleted: once the files that it started from go, and before its
    /// log does.
    #[test]
    fn what_is_made_during_a_deletion_is_deleted_too() {
        for _ in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let (root, work) = (dir.path().join("store"), dir.path().join("work"));
            fs::create_dir_all(&work).unwrap();
            fs::write(work.join("a.txt"), "a").unwrap();
            let (log, id) = (JsonlStore::new(&root), ConversationId("c".into()));
            let fence = log.acquire(&id).unwrap();
            let snapshot = snapshot::take(&root, &id, &work);
            assert_eq!(snapshot.error, None);
            let started = ConversationStarted {
                workspace: "/w".into(),
                snapshot: Some(snapshot),
            };
            let draft = EventDraft {
                ts: Timestamp::from_ms(1),
                call: None,
                cand: None,
                by: By::Kernel,
                body: Body::ConversationStarted(started),
            };
            log.append(&id, draft, fence).unwrap();
            log.release(&id, fence).unwrap();
            let files = root.join("snapshots.git/refs/snapshots/c");
            assert!(files.exists());
            let made = std::thread::scope(|scope| {
                let deleted = scope.spawn(|| delete(&root, &id));
                while files.exists() && !deleted.is_finished() {
                    std::thread::yield_now();
                }
                let made = train::Registry::open(&root).record(&id, 1, 1);
                deleted.join().unwrap().unwrap();
                made
            });
            // Else the log was gone first.
            if let Ok(made) = made {
                let kept = LocalBlobStore::new(root.join(event_log::REGISTRY));
                assert!(!kept.path(&made.digest).unwrap().exists());
            }
        }
    }
}
