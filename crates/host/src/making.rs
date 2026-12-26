//! The plugins that make training artifacts: transformers and generators
//! (docs/17). They get no store and no gateway. All that they import is
//! answered by a [`Making`], and what they return is a proposal.

use std::sync::Arc;

use types::{ArtifactKind, ArtifactRef, Digest};
use wasmtime::component::HasSelf;

use crate::bindings::generator::harness::api::{artifact_read, generator_settings};
use crate::bindings::generator::{Generator as GeneratorWorld, GeneratorPre};
use crate::bindings::resolver::harness::api::task_types as wit;
use crate::bindings::tool::harness::api::types::Event;
use crate::bindings::transformer::{Transformer as TransformerWorld, TransformerPre};
use crate::imports::Ctx;
use crate::training::event;
use crate::{
    ARTIFACT_READ, Artifact, Crash, GENERATOR_SETTINGS, Host, LoadError, PROPOSER_MODEL, Plugin,
    Request, TASK_TYPES, TYPES,
};

pub use wit::{ArtifactDraft, FileEntry, NewFile};

/// `artifact-read` of `wit/tasks.wit`. `None` is the answer for all that the
/// call may not read. An `Err` ends the call as a crash.
pub trait Reading: Send + Sync {
    fn get(&self, r: &ArtifactRef) -> Result<Option<Artifact>, String>;
    /// The events, each with its body as JSON. They may be fewer than
    /// `limit`, but none only if there is no more.
    fn events(
        &self,
        r: &ArtifactRef,
        start: u64,
        limit: u32,
    ) -> Result<Option<Vec<(types::Event, String)>>, String>;
    fn files(&self, r: &ArtifactRef) -> Result<Option<Vec<FileEntry>>, String>;
    fn read_file(
        &self,
        r: &ArtifactRef,
        path: &str,
        start: u64,
        max: u32,
    ) -> Result<Option<Vec<u8>>, String>;
}

/// What such a plugin imports: also `proposer-model` and `generator-settings`,
/// which a transformer has not.
pub trait Making: Reading {
    fn complete(&self, request: &Request) -> Result<String, String>;
    /// A JSON object.
    fn settings(&self) -> String;
}

impl From<wit::ArtifactKind> for ArtifactKind {
    fn from(kind: wit::ArtifactKind) -> ArtifactKind {
        match kind {
            wit::ArtifactKind::Trajectory => ArtifactKind::Trajectory,
            wit::ArtifactKind::Task => ArtifactKind::Task,
            wit::ArtifactKind::Environment => ArtifactKind::Environment,
            wit::ArtifactKind::Verifier => ArtifactKind::Verifier,
        }
    }
}

impl From<wit::ArtifactRef> for ArtifactRef {
    fn from(r: wit::ArtifactRef) -> ArtifactRef {
        ArtifactRef {
            kind: r.kind.into(),
            digest: Digest(r.digest),
        }
    }
}

impl From<&ArtifactRef> for wit::ArtifactRef {
    fn from(r: &ArtifactRef) -> wit::ArtifactRef {
        wit::ArtifactRef {
            kind: match r.kind {
                ArtifactKind::Trajectory => wit::ArtifactKind::Trajectory,
                ArtifactKind::Task => wit::ArtifactKind::Task,
                ArtifactKind::Environment => wit::ArtifactKind::Environment,
                ArtifactKind::Verifier => wit::ArtifactKind::Verifier,
            },
            digest: r.digest.0.clone(),
        }
    }
}

impl Host {
    /// Loads a transformer. Its world has no model.
    pub fn transformer(&self, wasm: &[u8]) -> Result<Transformer, LoadError> {
        self.load(
            wasm,
            &[TYPES, TASK_TYPES, ARTIFACT_READ],
            &["transform"],
            |l| TransformerWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            TransformerPre::new,
        )
    }

    /// Loads a generator, and asks it once which kinds it takes and makes.
    pub fn generator(&self, wasm: &[u8]) -> Result<Generator, LoadError> {
        let Plugin {
            shared,
            limits,
            pre,
        } = self.load(
            wasm,
            &[
                TYPES,
                TASK_TYPES,
                ARTIFACT_READ,
                PROPOSER_MODEL,
                GENERATOR_SETTINGS,
            ],
            &["kinds", "generate"],
            |l| GeneratorWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            GeneratorPre::new,
        )?;
        let kinds = shared
            .run(&limits, None, |store| {
                pre.instantiate(&mut *store)?.call_kinds(store)
            })
            .map_err(LoadError::Crash)?;
        let all = |kinds: Vec<wit::ArtifactKind>| kinds.into_iter().map(Into::into).collect();
        let kinds = Kinds {
            takes: all(kinds.takes),
            makes: all(kinds.makes),
        };
        Ok(Plugin {
            shared,
            limits,
            pre: (pre, kinds),
        })
    }
}

/// What a generator declares.
#[derive(Clone)]
pub struct Kinds {
    takes: Vec<ArtifactKind>,
    makes: Vec<ArtifactKind>,
}

/// Makes trajectories from one trajectory. It calls no model.
pub type Transformer = Plugin<TransformerPre<Ctx>>;

impl Transformer {
    /// What it proposes. `Ok(Err(..))` says why it made nothing; `Err` is a
    /// crash.
    pub fn transform(
        &self,
        making: Arc<dyn Making>,
        input: &ArtifactRef,
        seed: u64,
    ) -> Result<Result<Vec<ArtifactDraft>, String>, Crash> {
        self.shared.run(&self.limits, None, |store| {
            store.data_mut().making = Some(making);
            self.pre
                .instantiate(&mut *store)?
                .call_transform(store, &input.into(), seed)
        })
    }
}

/// Makes artifacts from artifacts. It keeps the kinds that it declared when
/// it was loaded.
pub type Generator = Plugin<(GeneratorPre<Ctx>, Kinds)>;

impl Generator {
    pub fn takes(&self) -> &[ArtifactKind] {
        &self.pre.1.takes
    }

    pub fn makes(&self) -> &[ArtifactKind] {
        &self.pre.1.makes
    }

    /// As [`Transformer::transform`]. Whether the kinds are those that it
    /// declared is the caller's to check.
    pub fn generate(
        &self,
        making: Arc<dyn Making>,
        inputs: &[ArtifactRef],
        seed: u64,
    ) -> Result<Result<Vec<ArtifactDraft>, String>, Crash> {
        let inputs: Vec<_> = inputs.iter().map(Into::into).collect();
        self.shared.run(&self.limits, None, |store| {
            store.data_mut().making = Some(making);
            self.pre
                .0
                .instantiate(&mut *store)?
                .call_generate(store, &inputs, seed)
        })
    }
}

impl Ctx {
    fn reading<T>(&self, f: impl FnOnce(&dyn Reading) -> Result<T, String>) -> wasmtime::Result<T> {
        let read = match (&self.making, &self.index) {
            (Some(making), _) => f(&**making),
            (None, Some(index)) => f(&**index),
            (None, None) => wasmtime::bail!("this call reads no artifact"),
        };
        read.map_err(wasmtime::Error::msg)
    }
}

impl generator_settings::Host for Ctx {
    fn get(&mut self) -> wasmtime::Result<String> {
        match &self.making {
            Some(making) => Ok(making.settings()),
            None => wasmtime::bail!("this call has no settings"),
        }
    }
}

impl artifact_read::Host for Ctx {
    fn get(&mut self, r: wit::ArtifactRef) -> wasmtime::Result<Option<Artifact>> {
        self.reading(|m| m.get(&r.into()))
    }

    fn events(
        &mut self,
        r: wit::ArtifactRef,
        start: u64,
        limit: u32,
    ) -> wasmtime::Result<Option<Vec<Event>>> {
        let events = self.reading(|m| m.events(&r.into(), start, limit))?;
        Ok(events.map(|all| all.into_iter().map(event).collect()))
    }

    fn files(&mut self, r: wit::ArtifactRef) -> wasmtime::Result<Option<Vec<FileEntry>>> {
        self.reading(|m| m.files(&r.into()))
    }

    fn read_file(
        &mut self,
        r: wit::ArtifactRef,
        path: String,
        start: u64,
        max_bytes: u32,
    ) -> wasmtime::Result<Option<Vec<u8>>> {
        self.reading(|m| m.read_file(&r.into(), &path, start, max_bytes))
    }
}
