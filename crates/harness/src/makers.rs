//! The plugins of the recipe that make training artifacts: transformers and
//! generators (docs/17, "Fresh runs").
//!
//! [`Makers::make`] is one call of one plugin. [`Makers::make_all`] calls all
//! of them for one family, in the order of the recipe, so that order and what
//! is made are yours to choose there.
//!
//! A plugin reads through a [`Call`] and proposes. What it took, what it was
//! refused and what it proposes is checked here and in the registry, which
//! writes all that one call made or nothing of it. Nothing here admits a
//! case or decides on a candidate, whatever a verifier says of itself.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};

use gateway::Secrets;
use host::{ArtifactDraft, FileEntry, Generator, Request, Transformer};
use kernel::MakeLimits;
use serde_json::{Map, Value, json};
use train::{Access, ArtifactError, Draft, Files, Maker, NewFile, Registry};
use types::{ArtifactKind, ArtifactRef, Commit, Digest, Event};
use versions::Versions;

use crate::contents::Contents;
use crate::fresh::may_hold_secret;
use crate::harness::{loader, store};
use crate::trainer::Asks;
use crate::{Error, shipped, snapshot};

/// What one call may read of its inputs, in bytes. Its memory holds no more.
const READS: u64 = 64 << 20;

/// What one call may make.
const MAKES: MakeLimits = MakeLimits {
    drafts: 16,
    bytes: train::MAKES,
};

/// What [`Makers::make_all`] makes for one family at most.
const FAMILY: usize = 64;

/// About what one answer to `events` holds, in bytes.
pub(crate) const PAGE: usize = 1 << 20;

/// The transformers and generators of a recipe, with one budget of model
/// calls for all that is asked of them.
pub struct Makers {
    registry: Arc<Registry>,
    transformers: Vec<Loaded>,
    generators: Vec<Loaded>,
    asks: Arc<Asks>,
    /// The store, where the snapshots are.
    root: PathBuf,
    contents: Arc<Contents>,
}

struct Loaded {
    name: String,
    build: Digest,
    /// What the recipe tells it.
    settings: Map<String, Value>,
    plugin: Kind,
}

enum Kind {
    Transformer(Transformer),
    Generator(Generator),
}

impl Loaded {
    fn takes(&self) -> &[ArtifactKind] {
        match &self.plugin {
            Kind::Transformer(_) => &[ArtifactKind::Trajectory],
            Kind::Generator(g) => g.takes(),
        }
    }

    fn makes(&self) -> &[ArtifactKind] {
        match &self.plugin {
            Kind::Transformer(_) => &[ArtifactKind::Trajectory],
            Kind::Generator(g) => g.makes(),
        }
    }
}

impl Makers {
    /// Those that `train.toml` of the `main` of the agent at `source` names.
    /// The model that a generator asks is the agent's own, with the key from
    /// `secrets`, and `[budget] model_calls` times at most. Without that key
    /// it may ask none.
    pub fn open(source: &Path, secrets: Box<dyn Secrets>) -> Result<Makers, Error> {
        let secrets: Arc<dyn Secrets> = secrets.into();
        let contents = Contents::open(source, secrets.clone())?;
        let asks = Asks::open(source, Box::new(secrets))?;
        Makers::asking(source, Arc::new(asks), Arc::new(contents))
    }

    /// The same with calls of the model that something else counts too.
    pub(crate) fn asking(
        source: &Path,
        asks: Arc<Asks>,
        contents: Arc<Contents>,
    ) -> Result<Makers, Error> {
        let versions = Versions::open(source)?;
        let main = versions.resolve("refs/heads/main")?;
        let recipe = train::Recipe::parse(&versions.recipe_file(&main)?.text)?;
        let manifest = versions.manifest(&main)?;
        let root = store(source, manifest.store)?;
        let (host, kept) = loader(source, &versions)?;
        let built = shipped::built();
        let bad = |name: &str, e| Error::Plugin(name.into(), e);
        let load = |names: &[String], transforms: bool| {
            let load = |name: &String| {
                let (build, bytes) = versions.plugin(&main, name, &kept, &built)?;
                let plugin = match transforms {
                    true => host.transformer(&bytes).map(Kind::Transformer),
                    false => host.generator(&bytes).map(Kind::Generator),
                };
                Ok::<_, Error>(Loaded {
                    name: name.clone(),
                    build,
                    settings: recipe.settings.get(name).cloned().unwrap_or_default(),
                    plugin: plugin.map_err(|e| bad(name, e))?,
                })
            };
            names.iter().map(load).collect::<Result<Vec<_>, _>>()
        };
        let (transformers, generators) = match &recipe.plugins {
            Some(all) => (
                load(&all.transformers, true)?,
                load(&all.generators, false)?,
            ),
            None => (vec![], vec![]),
        };
        Ok(Makers {
            registry: Arc::new(Registry::open(&root)),
            transformers,
            generators,
            asks,
            root,
            contents,
        })
    }

    /// The build of each, by its name.
    pub(crate) fn builds(&self) -> Vec<(&str, &Digest)> {
        let all = self.transformers.iter().chain(&self.generators);
        all.map(|maker| (&*maker.name, &maker.build)).collect()
    }

    /// Where all that they make is kept.
    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// Calls the plugin that the recipe names `name` once. It gets `inputs`,
    /// which are of one family and which `access` may name. All that it
    /// proposes is made, or nothing: [`Error::Makes`] says why. The reason can
    /// have what the plugin read in it, so of a window that is held back it is
    /// for you alone.
    pub fn make(
        &self,
        access: &Access,
        name: &str,
        inputs: &[ArtifactRef],
        seed: u64,
    ) -> Result<Vec<ArtifactRef>, Error> {
        let mut all = self.transformers.iter().chain(&self.generators);
        let maker = all.find(|maker| maker.name == name);
        let maker = maker.ok_or_else(|| {
            let why = "the recipe has no transformer and no generator of that name";
            Error::Makes(name.into(), why.into())
        })?;
        let made = self.call(access, maker, inputs, seed, MAKES.drafts);
        made.map_err(|(_, why)| Error::Makes(name.into(), why))
    }

    /// The same of a generator alone, for a search: it says which kind of
    /// failure it is, since the search may not learn the reason of each.
    pub(crate) fn generate(
        &self,
        access: &Access,
        name: &str,
        inputs: &[ArtifactRef],
        seed: u64,
    ) -> Result<Vec<ArtifactRef>, (Unmade, String)> {
        let maker = self.generators.iter().find(|maker| maker.name == name);
        let none = || "the recipe names no such generator".to_string();
        let maker = maker.ok_or_else(|| (Unmade::Refused, none()))?;
        self.call(access, maker, inputs, seed, MAKES.drafts)
    }

    /// Calls every transformer and then every generator, in the order of the
    /// recipe, for the family that `from` are of. Each gets what there is by
    /// then, `from` and what was made here, of the kinds that it takes: a
    /// generator all at once, a transformer one trajectory for each call. One
    /// that finds nothing to take is not called.
    ///
    /// It ends with the first call that fails. What the calls before it made
    /// is whole, and stays.
    pub fn make_all(
        &self,
        access: &Access,
        from: &[ArtifactRef],
        seed: u64,
    ) -> Result<Vec<ArtifactRef>, Error> {
        let made = self.family(access, from, seed);
        made.map_err(|(_, name, why)| Error::Makes(name, why))
    }

    /// The same, with which kind of failure it is and whose.
    pub(crate) fn family(
        &self,
        access: &Access,
        from: &[ArtifactRef],
        seed: u64,
    ) -> Result<Vec<ArtifactRef>, (Unmade, String, String)> {
        let (mut family, mut made) = (from.to_vec(), Vec::new());
        for maker in self.transformers.iter().chain(&self.generators) {
            let mut takes = family.clone();
            takes.retain(|r| maker.takes().contains(&r.kind));
            let calls = match maker.plugin {
                Kind::Transformer(_) => takes.into_iter().map(|r| vec![r]).collect(),
                Kind::Generator(_) if takes.is_empty() => vec![],
                Kind::Generator(_) => vec![takes],
            };
            for inputs in calls {
                let most = MAKES.drafts.min(FAMILY - made.len());
                let new = self.call(access, maker, &inputs, seed, most);
                for new in new.map_err(|(kind, why)| (kind, maker.name.clone(), why))? {
                    if !family.contains(&new) {
                        family.push(new.clone());
                        made.push(new);
                    }
                }
            }
        }
        Ok(made)
    }

    fn call(
        &self,
        access: &Access,
        maker: &Loaded,
        inputs: &[ArtifactRef],
        seed: u64,
        drafts: usize,
    ) -> Result<Vec<ArtifactRef>, (Unmade, String)> {
        let failed = |why: String| (Unmade::Failed, why);
        if let Some(r) = inputs.iter().find(|r| !maker.takes().contains(&r.kind)) {
            let why = format!("it does not take a {:?}", r.kind);
            return Err((Unmade::Refused, why));
        }
        if let (Kind::Transformer(_), false) = (&maker.plugin, inputs.len() == 1) {
            let why = "it takes one trajectory for each call";
            return Err((Unmade::Refused, why.into()));
        }
        let mut config = json!({});
        if !maker.settings.is_empty() {
            config["settings"] = maker.settings.clone().into();
        }
        let by = Maker {
            plugin: maker.name.clone(),
            artifact: maker.build.clone(),
            config,
            seed,
        };
        let making = self.registry.making(access.clone(), by, inputs);
        let call = Arc::new(Call {
            making: making.map_err(|e| {
                let kind = match e {
                    ArtifactError::Unavailable => Unmade::Unavailable,
                    ArtifactError::Refused(_) => Unmade::Refused,
                    _ => Unmade::Failed,
                };
                (kind, e.to_string())
            })?,
            asks: self.asks.clone(),
            root: self.root.clone(),
            contents: self.contents.clone(),
            kept_back: Mutex::new(None),
            registry: self.registry.clone(),
            settings: Value::from(maker.settings.clone()).to_string(),
            left: Mutex::new(READS),
            forbidden: AtomicBool::new(false),
            asked: AtomicBool::new(false),
            spent: AtomicBool::new(false),
            unanswered: AtomicBool::new(false),
        });
        let proposed = match &maker.plugin {
            Kind::Transformer(t) => t.transform(call.clone(), &inputs[0], seed),
            Kind::Generator(g) => g.generate(call.clone(), inputs, seed),
        };
        let made_none = |why: String| {
            let kept_back = call.kept_back.lock();
            let kept_back = kept_back.unwrap_or_else(PoisonError::into_inner);
            let why = match &*kept_back {
                Some(kept_back) => format!("{why}. eft kept something back: {kept_back}"),
                None => why,
            };
            let kind = if call.spent.load(Relaxed) {
                Unmade::Spent
            } else if call.unanswered.load(Relaxed) {
                Unmade::Unanswered
            } else {
                Unmade::Failed
            };
            (kind, why)
        };
        let proposed = proposed.map_err(|e| made_none(e.to_string()))?;
        let proposed = proposed.map_err(made_none)?;
        // The plugin's instance is gone, and with it the other handle.
        let call = Arc::into_inner(call).ok_or_else(|| failed("it still runs".into()))?;
        if call.forbidden.into_inner() {
            let why = "it asked for an artifact that it may not read";
            return Err(failed(why.into()));
        }
        let sizes: Vec<_> = proposed.iter().map(sizes).collect();
        let limits = MakeLimits { drafts, ..MAKES };
        if let Some(why) = kernel::refuses(maker.makes(), &sizes, limits) {
            return Err(failed(why));
        }
        let mut making = call.making;
        if call.asked.into_inner() {
            making.maker.config["model"] = self.asks.model.name.clone().into();
        }
        let drafts = proposed.into_iter().map(draft).collect();
        making.finish(drafts).map_err(|e| failed(e.to_string()))
    }
}

/// Why a call made nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unmade {
    /// An input is not there, held back or revoked.
    Unavailable,
    /// The inputs may be named, but are not what it takes. The plugin was not
    /// called.
    Refused,
    /// No call of the model was left.
    Spent,
    /// The model's provider gave no reply.
    Unanswered,
    /// All else. The reason can have what the plugin read in it.
    Failed,
}

/// The kind of a draft, and the size of its body and of each file.
fn sizes(draft: &ArtifactDraft) -> (ArtifactKind, Vec<u64>) {
    let files = draft.files.iter().map(|f| f.path.len() + f.data.len());
    let sizes = [draft.body.len()].into_iter().chain(files);
    (draft.kind.into(), sizes.map(|size| size as u64).collect())
}

fn draft(draft: ArtifactDraft) -> Draft {
    let file = |f: host::NewFile| NewFile {
        path: f.path,
        data: f.data,
        executable: f.executable,
    };
    Draft {
        kind: draft.kind.into(),
        schema: draft.schema,
        body: draft.body,
        files: draft.files.into_iter().map(file).collect(),
    }
}

/// What one call of a plugin is answered with.
struct Call {
    making: train::Making,
    asks: Arc<Asks>,
    registry: Arc<Registry>,
    root: PathBuf,
    contents: Arc<Contents>,
    /// The first that it did not get, since it has a secret in it.
    kept_back: Mutex<Option<String>>,
    settings: String,
    /// The bytes that it may still read.
    left: Mutex<u64>,
    /// Whether it asked for what is not among its inputs, or was revoked.
    forbidden: AtomicBool,
    /// Whether it asked the model.
    asked: AtomicBool,
    /// Whether it did when no call of it was left.
    spent: AtomicBool,
    /// Whether it did, and the provider gave no reply.
    unanswered: AtomicBool,
}

impl Call {
    /// Notes why something was kept back, for the owner. The plugin is not
    /// told.
    fn keeps_back(&self, why: String) {
        let kept_back = self.kept_back.lock();
        kept_back
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(why);
    }

    /// `body` as the plugin gets it, and `of` is what it is of.
    fn body(&self, body: String, of: &str) -> String {
        let (body, had) = self.contents.body(body);
        if let Some(what) = had {
            self.keeps_back(format!("{of} has {what} in it"));
        }
        body
    }

    /// What the plugin gets: nothing for what it may not read, and then
    /// nothing is made of the call either. `size` counts against what it may
    /// read.
    fn answer<T>(
        &self,
        read: Result<T, ArtifactError>,
        size: impl FnOnce(&T) -> usize,
    ) -> Result<Option<T>, String> {
        let bytes = read.as_ref().map_or(0, |read| size(read) as u64);
        let mut left = self.left.lock().unwrap_or_else(PoisonError::into_inner);
        *left = kernel::spend(*left, bytes)
            .ok_or_else(|| format!("it read more than {READS} bytes"))?;
        match read {
            Ok(read) => Ok(Some(read)),
            Err(ArtifactError::Unavailable) => {
                self.forbidden.store(true, Relaxed);
                Ok(None)
            }
            // It has no such file, or is no trajectory.
            Err(ArtifactError::Refused(_)) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// An artifact as a plugin sees it.
pub(crate) fn seen(a: train::Artifact) -> host::Artifact {
    let parents = a.manifest.parents.iter();
    host::Artifact {
        schema: a.manifest.schema,
        body: a.body,
        parents: parents.map(|p| (&p.artifact).into()).collect(),
    }
}

/// The files as a plugin sees them, or `None` if they are not known.
pub(crate) fn listed(root: &Path, files: Files) -> Result<Option<Vec<FileEntry>>, String> {
    Ok(match files {
        Files::Kept(files) => {
            let entry = |f: train::SourceFile| FileEntry {
                path: f.path,
                size: f.data.size,
                executable: f.executable,
            };
            Some(files.into_iter().map(entry).collect())
        }
        Files::Snapshot(commit) => {
            let entry = |f: snapshot::Kept| FileEntry {
                path: f.path,
                size: f.size,
                executable: f.executable,
            };
            let files = snapshot::list(root, &commit)?;
            Some(files.into_iter().map(entry).collect())
        }
        Files::Unknown => None,
    })
}

/// Bytes of a file that a workspace started from, for a plugin: nothing of
/// one that was redacted, or whose name often holds secrets and is not
/// allowed. The outer error is that the snapshot can't be read.
pub(crate) fn started_from(
    registry: &Registry,
    commit: &Commit,
    allowed: &[String],
    path: &str,
) -> Result<Result<Vec<u8>, ArtifactError>, String> {
    let files = snapshot::list(registry.root(), commit)?;
    let shown = |f: &&snapshot::Kept| f.path == path && !f.link;
    let shown = files.iter().find(shown);
    // As for a run: a plugin may put it in what it makes.
    let Some(file) = shown.filter(|f| !may_hold_secret(&f.path, allowed)) else {
        return Ok(Err(ArtifactError::Refused("it has no such file".into())));
    };
    let data = snapshot::read(registry.root(), &[file])?.remove(0);
    Ok(match registry.was_redacted(&data) {
        Ok(true) => Err(ArtifactError::Unavailable),
        Ok(false) => Ok(data),
        Err(e) => Err(e),
    })
}

/// The part of a file that a plugin asked for. The whole of it is looked at
/// first: if it has a secret in it, `kept_back` gets why, and the plugin gets
/// what it gets for one that is not there.
pub(crate) fn part(
    contents: &Contents,
    path: &str,
    whole: Result<Vec<u8>, ArtifactError>,
    (start, max): (u64, u32),
    kept_back: impl FnOnce(String),
) -> Result<Vec<u8>, ArtifactError> {
    let whole = whole?;
    if let Some(why) = contents.file(path, &whole) {
        kept_back(why);
        return Err(ArtifactError::Refused("it has no such file".into()));
    }
    let start = usize::try_from(start).unwrap_or(usize::MAX);
    Ok(whole.into_iter().skip(start).take(max as usize).collect())
}

impl host::Reading for Call {
    fn get(&self, r: &ArtifactRef) -> Result<Option<host::Artifact>, String> {
        let artifact = self.answer(self.making.get(r), |a| a.body.len())?;
        Ok(artifact.map(|mut a| {
            a.body = self.body(a.body, "the body of an input");
            seen(a)
        }))
    }

    fn events(
        &self,
        r: &ArtifactRef,
        start: u64,
        limit: u32,
    ) -> Result<Option<Vec<(Event, String)>>, String> {
        let keep_back = |event: &Event, text: &str| {
            let what = self.contents.text(text);
            let why = |what| self.keeps_back(format!("event {} has {what} in it", event.seq));
            what.map(why).is_some()
        };
        let shown = self.making.shown(r, start, limit, PAGE, &keep_back);
        let shown = self.answer(shown, |all| all.iter().map(|(_, body)| body.len()).sum())?;
        let look = |(event, body): (Event, String)| {
            let body = self.body(body, &format!("event {}", event.seq));
            (event, body)
        };
        Ok(shown.map(|all| all.into_iter().map(look).collect()))
    }

    fn files(&self, r: &ArtifactRef) -> Result<Option<Vec<FileEntry>>, String> {
        let files = match self.making.files(r) {
            Ok(files) => Ok(listed(&self.root, files)?),
            Err(e) => Err(e),
        };
        let size = |files: &Option<Vec<FileEntry>>| {
            let files = files.iter().flatten();
            files.map(|f| f.path.len()).sum()
        };
        Ok(self.answer(files, size)?.flatten())
    }

    fn read_file(
        &self,
        r: &ArtifactRef,
        path: &str,
        start: u64,
        max: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        let whole = match self.making.files(r) {
            Ok(Files::Snapshot(commit)) => {
                started_from(&self.registry, &commit, self.contents.allowed(), path)?
            }
            Ok(_) => self.making.read_file(r, path, 0, usize::MAX),
            Err(e) => Err(e),
        };
        let kept_back = |why| self.keeps_back(why);
        let read = part(&self.contents, path, whole, (start, max), kept_back);
        self.answer(read, Vec::len)
    }
}

impl host::Making for Call {
    fn settings(&self) -> String {
        self.settings.clone()
    }

    fn complete(&self, request: &Request) -> Result<String, String> {
        self.asked.store(true, Relaxed);
        // A plugin that went on without the model would make something else
        // than with it, and the manifest would still name the model.
        let spent = || {
            self.spent.store(true, Relaxed);
            "the budget of model calls is spent".to_string()
        };
        let reply = self.asks.complete(request).ok_or_else(spent)?;
        reply.map_err(|none| {
            self.unanswered.fetch_or(none.outage, Relaxed);
            none.why
        })
    }
}
