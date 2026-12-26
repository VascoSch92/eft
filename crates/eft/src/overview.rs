//! What `eft` alone shows, read from the logs and the agent's source.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::cand_cli::listed;
use crate::names;
use agent_loop::is_model_call;
use event_log::{BlobStore, Content, JsonlStore, LocalBlobStore, LogStore};
use kernel::Said;
use train::Recipe;
use types::{
    Body, By, Commit, ConversationId, ConversationState, Event, Snapshot, Timestamp, Vote,
};
use versions::{Installed, Ledger, Manifest, Version, Versions};

/// Bytes read of one message.
const MESSAGE_BYTES: usize = 4000;

/// All of it, as it was when it was read.
pub struct Overview {
    /// The latest first.
    pub conversations: Vec<Talk>,
    /// The latest first, or why the source can't be read.
    pub agent: Result<Agent, String>,
    /// The logs that can't be read, and why.
    pub unread: Vec<String>,
}

/// The agent's source.
pub struct Agent {
    /// The version that runs.
    pub live: Commit,
    pub versions: Vec<Version>,
    pub candidates: Vec<Candidate>,
    /// The commits of every branch, the latest first.
    pub graph: Vec<Version>,
    /// What is not committed.
    pub changes: Vec<Changes>,
    /// The plugins of the version that runs: those that are on first.
    pub plugins: Result<Vec<Plugin>, String>,
    /// Why `train.toml` can't be read, if it is there and can't.
    pub untrained: Option<String>,
}

/// A plugin, and what its version uses it for: nothing if it is off.
pub struct Plugin {
    pub name: String,
    /// `None` if `eft.toml` names it and it is not there.
    pub is: Option<Installed>,
    pub on: Vec<&'static str>,
}

/// Files that are not as the last commit of their branch has them.
pub struct Changes {
    /// The source, or the directory of a candidate.
    pub dir: PathBuf,
    /// The commit they were changed from.
    pub on: Commit,
    pub files: Vec<String>,
}

/// A change to the agent that waits for the gate.
pub struct Candidate {
    pub id: String,
    pub commit: Commit,
    pub dir: Option<PathBuf>,
    /// Where it is on its way to `main`, in a word.
    pub state: String,
    /// Why the gate refused it, if it did.
    pub rejected: Option<String>,
}

/// One conversation.
#[derive(Clone)]
pub struct Talk {
    pub id: String,
    /// The name you gave it.
    pub name: Option<String>,
    pub state: ConversationState,
    pub last: Timestamp,
    pub workspace: Option<String>,
    pub snapshot: Option<Snapshot>,
    /// The versions that its turns ran on, each once, in order.
    pub versions: Vec<Commit>,
    /// What you sent.
    pub said: Vec<String>,
    /// How many tool calls you were asked about, and allowed or denied.
    pub allowed: usize,
    pub denied: usize,
    /// How many tool calls there were.
    pub calls: usize,
    /// In and out.
    pub tokens: u64,
    /// What each plugin did in it, as far as the log says.
    pub did: BTreeMap<String, Did>,
    /// An eft runs a turn of it now.
    pub live: bool,
    /// The last seq of its log, to tell whether there is more.
    pub size: u64,
}

/// How often a plugin did something.
#[derive(Clone, Default)]
pub struct Did {
    /// Replies of a model.
    pub replies: usize,
    /// Tool calls it ran.
    pub calls: usize,
    /// Its votes on tool calls. One that failed is a no.
    pub allowed: usize,
    pub asked: usize,
    pub denied: usize,
}

impl Talk {
    /// The files it started from, or why they were not kept.
    pub fn files(&self) -> Result<&Commit, &str> {
        match &self.snapshot {
            None => Err("it started before eft kept them"),
            Some(s) => match &s.commit {
                Some(commit) => Ok(commit),
                None => Err(s.error.as_deref().unwrap_or("unknown")),
            },
        }
    }
}

impl Overview {
    pub fn read(store: &Path, source: Option<&Path>) -> Result<Overview, String> {
        let (conversations, unread) = talks(store, Vec::new())?;
        let agent = match source {
            Some(source) => agent(source, store).map_err(|e| e.to_string()),
            None => Err("HOME is not set".into()),
        };
        Ok(Overview {
            conversations,
            agent,
            unread,
        })
    }

    /// Reads what the conversations did since, and not the agent's source.
    /// If the store can't be read, what was there stays.
    pub fn follow(&mut self, store: &Path) {
        if let Ok((now, unread)) = talks(store, self.conversations.clone()) {
            (self.conversations, self.unread) = (now, unread);
        }
    }

    /// The conversations with a turn that ran on `version`.
    pub fn ran_on(&self, version: &Commit) -> impl Iterator<Item = &Talk> {
        let version = version.clone();
        let ran = move |t: &&Talk| t.versions.contains(&version);
        self.conversations.iter().filter(ran)
    }
}

fn agent(source: &Path, shown: &Path) -> Result<Agent, versions::Error> {
    let versions = Versions::open(source)?;
    // Of the agent's store, whichever store is shown. With an `eft.toml`
    // that does not say which that is, of the one that is shown.
    let ledger = harness::ledger(source).unwrap_or_else(|_| Ledger::open(shown));
    let candidates: Vec<Candidate> = versions
        .candidates(&ledger)?
        .into_iter()
        .map(|c| Candidate {
            state: listed(c.state, None, c.superseded),
            id: c.id.0,
            commit: c.commit,
            dir: c.dir,
            rejected: c.rejected,
        })
        .collect();
    let live = versions.head()?;
    // One that can't be read says nothing here: its page does.
    let changes = |dir: &Path, on: &Commit| {
        let files = versions.changed(dir).unwrap_or_default();
        let (dir, on) = (dir.to_path_buf(), on.clone());
        (!files.is_empty()).then_some(Changes { dir, on, files })
    };
    let of_cands = candidates
        .iter()
        .filter_map(|c| changes(c.dir.as_deref()?, &c.commit));
    let changes = changes(source, &live).into_iter().chain(of_cands).collect();
    let (recipe, untrained) = match recipe(&versions, &live) {
        Ok(recipe) => (recipe, None),
        Err(e) => (None, Some(e)),
    };
    Ok(Agent {
        plugins: plugins(&versions, &live, recipe).map_err(|e| e.to_string()),
        untrained,
        live,
        versions: versions.history()?,
        graph: versions.graph()?,
        changes,
        candidates,
    })
}

/// `train.toml` of `version`, if it has one.
fn recipe(versions: &Versions, version: &Commit) -> Result<Option<Recipe>, String> {
    let text = versions.recipe_text(version).map_err(|e| e.to_string())?;
    text.map(|text| Recipe::parse(&text).map_err(|e| e.to_string()))
        .transpose()
}

/// The plugins of `version`, in the order of its `eft.toml`, then those of
/// `recipe`, then those that neither names.
fn plugins(
    versions: &Versions,
    version: &Commit,
    recipe: Option<Recipe>,
) -> Result<Vec<Plugin>, versions::Error> {
    let slots = versions.manifest(version)?.plugins;
    let mut uses = vec![("messages", slots.messages)];
    let mut name = |what, names: Vec<String>| uses.extend(names.into_iter().map(|n| (what, n)));
    name("context", slots.context);
    name("policy", slots.policies);
    name("tool", slots.tools);
    name("model", slots.models);
    let mut validators = Vec::new();
    if let Some(recipe) = recipe {
        if let Some(trainers) = recipe.plugins {
            name("attributor", vec![trainers.attributor]);
            name("search", vec![trainers.search]);
            name("resolver", trainers.resolver.into_iter().collect());
        }
        validators = recipe.validators.extra;
    }
    let mut installed = versions.installed(version)?;
    let mut all: Vec<Plugin> = Vec::new();
    for (what, name) in uses {
        if let Some(p) = all.iter_mut().find(|p| p.name == name) {
            p.on.push(what);
            continue;
        }
        let at = installed.iter().position(|is| is.name == name);
        all.push(Plugin {
            is: at.map(|k| installed.remove(k)),
            name,
            on: vec![what],
        });
    }
    // They are in a place of their own.
    let mut there = versions.installed_validators(version)?;
    all.extend(validators.into_iter().map(|name| {
        Plugin {
            is: there
                .iter()
                .position(|is| is.name == name)
                .map(|k| there.remove(k)),
            name,
            on: vec!["validator"],
        }
    }));
    all.extend(installed.into_iter().map(|is| Plugin {
        name: is.name.clone(),
        is: Some(is),
        on: Vec::new(),
    }));
    Ok(all)
}

/// The conversations of `store`, the latest first, and the logs that can't be
/// read. Of those in `known`, only a log that is longer now is read.
fn talks(store: &Path, mut known: Vec<Talk>) -> Result<(Vec<Talk>, Vec<String>), String> {
    let log = JsonlStore::new(store);
    let blobs = LocalBlobStore::new(store);
    let (mut all, mut unread) = (Vec::new(), Vec::new());
    // Names that can't be read are said when you give one.
    let mut names = names::read(store).unwrap_or_default();
    for id in log.conversations().map_err(|e| e.to_string())? {
        // Before it is read: what comes meanwhile is read the next time.
        // Not the size of its files: they can have a line that no reader sees yet.
        let size = log.head(&id).unwrap_or(0);
        let same = known.iter().position(|t| t.id == id.0 && t.size == size);
        let mut talk = match same {
            Some(k) => known.swap_remove(k),
            None => match log.read(&id, 1, u32::MAX) {
                Ok(events) => match talk(&id, &events, &blobs) {
                    Some(talk) => Talk { size, ..talk },
                    None => continue,
                },
                Err(e) => {
                    unread.push(format!("{}: {e}", id.0));
                    continue;
                }
            },
        };
        let runs = matches!(
            talk.state,
            ConversationState::Running { .. }
                | ConversationState::AwaitingAnswer
                | ConversationState::Recovering
        );
        talk.name = names.remove(&id.0);
        talk.live = runs && log.held(&id).unwrap_or(false);
        all.push(talk);
    }
    all.sort_by(|a, b| (b.last, &a.id).cmp(&(a.last, &b.id)));
    Ok((all, unread))
}

/// `eft.toml` of `version`.
pub fn manifest(source: Option<&Path>, version: &Commit) -> Result<Manifest, String> {
    let source = source.ok_or("HOME is not set")?;
    let versions = Versions::open(source).map_err(|e| e.to_string())?;
    versions.manifest(version).map_err(|e| e.to_string())
}

/// What the log of `id` says, or `None` for a log with no event.
fn talk(id: &ConversationId, events: &[Event], blobs: &LocalBlobStore) -> Option<Talk> {
    let mut t = Talk {
        id: id.0.clone(),
        name: None,
        state: ConversationState::Idle,
        last: events.last()?.ts,
        workspace: None,
        snapshot: None,
        versions: Vec::new(),
        said: Vec::new(),
        allowed: 0,
        denied: 0,
        calls: 0,
        tokens: 0,
        did: BTreeMap::new(),
        live: false,
        size: 0,
    };
    for e in events {
        if let By::Plugin { plugin, .. } = &e.by {
            let did = t.did.entry(plugin.clone()).or_default();
            match &e.body {
                Body::ModelResponse(_) => did.replies += 1,
                Body::CallResult(_) if !e.call.as_ref().is_some_and(is_model_call) => {
                    did.calls += 1;
                }
                Body::CallVote(v) => match v.vote {
                    Vote::Allow => did.allowed += 1,
                    Vote::Ask => did.asked += 1,
                    Vote::Deny | Vote::Failed => did.denied += 1,
                    Vote::Abstain => {}
                },
                _ => {}
            }
        }
        if let Some(tokens) = e.body.tokens() {
            t.tokens += tokens.input + tokens.output;
        }
        match &e.body {
            Body::ConversationStarted(s) => {
                (t.workspace, t.snapshot) = (Some(s.workspace.clone()), s.snapshot.clone());
            }
            Body::ConversationState(s) => t.state = s.clone(),
            Body::InputUser(m) => {
                t.said
                    .push(match blobs.get_prefix(&m.message.blob, MESSAGE_BYTES) {
                        Ok(Content::Present(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
                        Ok(Content::Redacted { reason }) => format!("[redacted: {reason}]"),
                        Ok(Content::Missing) => "[missing]".into(),
                        Err(e) => format!("[can't be read: {e}]"),
                    })
            }
            Body::TurnEnded(end) if !t.versions.contains(&end.commit) => {
                t.versions.push(end.commit.clone());
            }
            _ => {}
        }
    }
    let decided = train::decided(events);
    let count = |said| decided.iter().filter(|d| d.said == Some(said)).count();
    (t.allowed, t.denied) = (count(Said::Allow), count(Said::Deny));
    t.calls = decided.len();
    Some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::process::Command;
    use std::sync::Arc;

    use event_log::Log;
    use host::{Host, Limits};

    fn git(dir: &Path, args: &[&str]) {
        let mut git = Command::new("git");
        git.arg("-C").arg(dir);
        git.args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"]);
        let out = git.arg("commit.gpgsign=false").args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    #[test]
    fn a_candidate_is_as_the_ledger_of_the_agents_store_has_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (source, shown) = (tmp.path().join("source"), tmp.path().join("shown"));
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&shown).unwrap();
        git(&source, &["init", "-q", "-b", "main"]);
        let manifest = "store = \"mine\"\n\n[plugins]\nmessages = \"bare\"\n\
            policies = [\"p\"]\nmodels = [\"m\"]\n\n[model]\nadapter = \"m\"\nname = \"x\"\n\
            max_tokens = 1\ncontext_tokens = 1000\n\n[budget]\nmodel_calls = 1\n";
        fs::write(source.join("eft.toml"), manifest).unwrap();
        git(&source, &["add", "eft.toml"]);
        git(&source, &["commit", "-q", "-m", "first"]);

        // A candidate that changes what is yours: the gate says so, in
        // the ledger of the store that `eft.toml` names.
        let versions = Versions::open(&source).unwrap();
        let ledger = harness::ledger(&source).unwrap();
        let cands = tmp.path().join("candidates");
        let cand = versions.new_candidate(Some(&cands), &ledger).unwrap();
        let dir = cand.dir.unwrap();
        let more = manifest.replace("model_calls = 1", "model_calls = 2");
        fs::write(dir.join("eft.toml"), more).unwrap();
        git(&dir, &["commit", "-q", "-a", "-m", "change"]);
        let store = source.join("mine");
        let log = Arc::new(Log::new(Arc::new(JsonlStore::new(&store))));
        let limits = Limits {
            fuel: 1_000_000,
            time_ms: 1_000,
            memory_bytes: 1 << 20,
        };
        let host = Host::new(log, Arc::new(LocalBlobStore::new(&store)), limits).unwrap();
        let kept = tmp.path().join("kept");
        let main = versions.resolve("main").unwrap();
        let frozen = versions::Rules {
            main: &main,
            upstream: &[],
            params: Default::default(),
            validators: &[],
            trainers: &[],
        };
        let gate = versions.gate(&cand.id, &ledger, &host, &kept, &[], frozen);
        assert!(gate.is_err());

        // Another store is shown than the agent's.
        fs::write(dir.join("new.md"), "x").unwrap();
        let seen = Overview::read(&shown, Some(&source)).unwrap();
        let mut agent = seen.agent.unwrap();
        // Its commit is beside main, and what is not committed on it too.
        assert_eq!((agent.graph.len(), agent.versions.len()), (2, 1));
        let own = agent.changes.iter().find(|c| c.dir != source).unwrap();
        assert_eq!(
            (&own.on, &own.files[..]),
            (&agent.graph[0].commit, &["new.md".to_string()][..])
        );
        assert_eq!(agent.candidates[0].state, "rejected");
        let why = agent.candidates.remove(0).rejected;
        assert!(why.is_some_and(|why| why.contains("eft.toml")));
    }

    #[test]
    fn a_line_that_no_reader_saw_yet_is_read_once_it_is_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, id) = (tmp.path(), ConversationId("c".into()));
        let log = JsonlStore::new(store);
        let fence = log.acquire(&id).unwrap();
        let append = |state| {
            let draft = event_log::EventDraft {
                ts: types::Timestamp::from_ms(1),
                call: None,
                cand: None,
                by: By::Kernel,
                body: Body::ConversationState(state),
            };
            log.append(&id, draft, fence).unwrap();
        };
        append(ConversationState::Running { step: 1 });
        // The page is drawn while the next line waits for its fsync: the head
        // file does not name it yet.
        let head = store.join("conversations/c/head");
        let before = fs::read(&head).unwrap();
        append(ConversationState::AwaitingAnswer);
        let after = fs::read(&head).unwrap();
        fs::write(&head, before).unwrap();
        let (seen, _) = talks(store, Vec::new()).unwrap();
        assert_eq!(seen[0].state, ConversationState::Running { step: 1 });
        assert!(seen[0].live);

        fs::write(&head, after).unwrap();
        let (seen, _) = talks(store, seen).unwrap();
        assert_eq!(seen[0].state, ConversationState::AwaitingAnswer);
        assert!(seen[0].live);
    }

    #[test]
    fn what_each_plugin_did_is_counted_and_a_model_call_is_no_tool_call() {
        let plugin = |name: &str| serde_json::json!({"plugin": name, "artifact": "0".repeat(64)});
        let blob = serde_json::json!({"blob": "0".repeat(64), "size": 0});
        let result = serde_json::json!({"state": "Done", "output": blob, "retention": "pinned"});
        let response = serde_json::json!({
            "model": "m", "response": blob, "tokens": {"in": 1, "out": 1},
        });
        let vote = |vote: &str| serde_json::json!({ "vote": vote });
        let rows = [
            ("model.response", None, "http", response),
            ("call.result", Some("t1.s1.model"), "http", result.clone()),
            ("call.vote", Some("c1"), "p", vote("allow")),
            ("call.vote", Some("c2"), "p", vote("ask")),
            ("call.vote", Some("c3"), "p", vote("deny")),
            ("call.vote", Some("c4"), "p", vote("failed")),
            ("call.vote", Some("c5"), "p", vote("abstain")),
            ("call.result", Some("c1"), "fs", result),
        ];
        let events = rows
            .into_iter()
            .enumerate()
            .map(|(k, (kind, call, by, body))| {
                let mut event = serde_json::json!({
                    "v": 1, "seq": k + 1, "ts": "2026-12-04T10:15:02.123Z",
                    "conversation": "conv_1", "kind": kind, "by": plugin(by), "body": body,
                });
                if let Some(call) = call {
                    event["call"] = call.into();
                }
                serde_json::from_value(event).unwrap()
            });
        let events: Vec<Event> = events.collect();
        let tmp = tempfile::tempdir().unwrap();
        let id = ConversationId("conv_1".into());
        let t = talk(&id, &events, &LocalBlobStore::new(tmp.path())).unwrap();
        let did = |name: &str| {
            let d = &t.did[name];
            [d.replies, d.calls, d.allowed, d.asked, d.denied]
        };
        assert_eq!(did("http"), [1, 0, 0, 0, 0]);
        assert_eq!(did("p"), [0, 0, 1, 1, 2]);
        assert_eq!(did("fs"), [0, 1, 0, 0, 0]);
    }

    #[test]
    fn the_plugins_of_training_are_those_of_train_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let (source, store) = (tmp.path().join("source"), tmp.path().join("store"));
        for dir in ["source/plugins", "source/validators", "store"] {
            fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        git(&source, &["init", "-q", "-b", "main"]);
        for file in [
            "plugins/chat",
            "plugins/m",
            "plugins/blame",
            "plugins/pick",
            "validators/mine",
        ] {
            fs::write(source.join(format!("{file}.wasm")), "x").unwrap();
        }
        let toml = "[plugins]\nmessages = \"chat\"\nmodels = [\"m\"]\n[model]\nadapter = \"m\"\nname = \"m\"\n\
                    max_tokens = 1\ncontext_tokens = 1000\n[budget]\nmodel_calls = 1\n";
        fs::write(source.join("eft.toml"), toml).unwrap();
        let recipe = "[objective]\noutcomes = [\"denied_not_allowed\"]\n\
                      [windows]\ndev = 1\ngate = 1\ntest = 1\n\
                      [gate]\nrule = \"net_gain >= 1\"\nregressions = 0\nreproduce = 1\n\
                      cap = 1\nqueries = 1\n\
                      [plugins]\nattributor = \"plugins/blame\"\nsearch = \"plugins/gone\"\n\
                      resolver = \"plugins/pick\"\n\
                      [validators]\nextra = [\"./validators/mine\"]\n";
        fs::write(source.join("train.toml"), recipe).unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-q", "-m", "one"]);
        let agent = Overview::read(&store, Some(&source))
            .unwrap()
            .agent
            .unwrap();
        assert_eq!(agent.untrained, None);
        let all = agent.plugins.unwrap();
        let seen: Vec<_> = all
            .iter()
            .map(|p| (p.name.as_str(), p.is.is_some(), p.on.join(" ")))
            .collect();
        let row = |name, is, on: &str| (name, is, on.to_string());
        assert_eq!(
            seen,
            [
                row("chat", true, "messages"),
                row("m", true, "model"),
                row("blame", true, "attributor"),
                row("gone", false, "search"),
                row("pick", true, "resolver"),
                row("mine", true, "validator"),
            ]
        );
        // One that can't be read leaves the plugins of a turn.
        fs::write(source.join("train.toml"), "no").unwrap();
        git(&source, &["commit", "-q", "-a", "-m", "two"]);
        let agent = Overview::read(&store, Some(&source))
            .unwrap()
            .agent
            .unwrap();
        assert!(agent.untrained.is_some());
        assert_eq!(agent.plugins.unwrap()[0].name, "chat");
    }

    #[test]
    fn the_plugins_are_in_the_order_of_eft_toml_with_what_is_off_or_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path();
        git(source, &["init", "-q", "-b", "main"]);
        fs::create_dir(source.join("plugins")).unwrap();
        for name in ["both", "chat", "extra", "http"] {
            fs::write(source.join(format!("plugins/{name}.wasm")), "x").unwrap();
        }
        let toml = "[plugins]\nmessages = \"chat\"\npolicies = [\"typo\", \"both\"]\n\
                    tools = [\"both\"]\nmodels = [\"http\"]\n[model]\nadapter = \"http\"\n\
                    name = \"m\"\nmax_tokens = 1\ncontext_tokens = 1000\n\
                    [budget]\nmodel_calls = 1\n";
        fs::write(source.join("eft.toml"), toml).unwrap();
        git(source, &["add", "."]);
        git(source, &["commit", "-q", "-m", "one"]);
        let versions = Versions::open(source).unwrap();
        let live = versions.head().unwrap();
        let all = plugins(&versions, &live, None).unwrap();
        let seen: Vec<_> = all
            .iter()
            .map(|p| (p.name.as_str(), p.is.is_some(), p.on.join(" ")))
            .collect();
        let row = |name, is, on: &str| (name, is, on.to_string());
        assert_eq!(
            seen,
            [
                row("chat", true, "messages"),
                row("typo", false, "policy"),
                row("both", true, "policy tool"),
                row("http", true, "model"),
                row("extra", true, ""),
            ]
        );
    }
}
