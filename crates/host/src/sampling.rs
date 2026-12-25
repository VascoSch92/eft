//! The sampler: it chooses what a search looks at (docs/17). All that it
//! imports is answered by a [`Training`] and an [`Index`], and what it
//! returns is checked by whoever calls it.

use std::sync::Arc;

use types::{ArtifactKind, ArtifactRef};
use wasmtime::component::HasSelf;

use crate::bindings::resolver::harness::api::task_types as wit;
use crate::bindings::sampler::harness::api::artifact_index;
use crate::bindings::sampler::{Sampler as SamplerWorld, SamplerPre};
use crate::imports::Ctx;
use crate::making::Reading;
use crate::{
    ARTIFACT_INDEX, ARTIFACT_READ, Crash, Host, LoadError, Plugin, TASK_TYPES, TRAIN_DATA, TYPES,
    Training, Window,
};

pub use wit::{Example, RunCase};

/// `artifact-index` of `wit/tasks.wit`, for a search and a sampler, and what
/// they read of what it lists. An `Err` ends the call as a crash.
pub trait Index: Reading {
    fn find(&self, window: Window, kind: ArtifactKind) -> Result<Vec<ArtifactRef>, String>;
    fn cases(&self, window: Window) -> Result<Vec<RunCase>, String>;
}

impl Host {
    /// Loads a sampler. Its world has no model, and starts no run.
    pub fn sampler(&self, wasm: &[u8]) -> Result<Sampler, LoadError> {
        self.load(
            wasm,
            &[TYPES, TRAIN_DATA, TASK_TYPES, ARTIFACT_INDEX, ARTIFACT_READ],
            &["sample"],
            |l| SamplerWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            SamplerPre::new,
        )
    }
}

/// Chooses examples, each to be replayed or run.
pub type Sampler = Plugin<SamplerPre<Ctx>>;

impl Sampler {
    /// What it chose. `Ok(Err(..))` says why it chose nothing; `Err` is a
    /// crash.
    pub fn sample(
        &self,
        training: Arc<dyn Training>,
        index: Arc<dyn Index>,
        window: Window,
        want: u32,
        seed: u64,
    ) -> Result<Result<Vec<Example>, String>, Crash> {
        self.shared.run(&self.limits, None, |store| {
            store.data_mut().training = Some(training);
            store.data_mut().index = Some(index);
            self.pre
                .instantiate(&mut *store)?
                .call_sample(store, window, want, seed)
        })
    }
}

impl Ctx {
    fn index<T>(&self, f: impl FnOnce(&dyn Index) -> Result<T, String>) -> wasmtime::Result<T> {
        match &self.index {
            Some(index) => f(&**index).map_err(wasmtime::Error::msg),
            None => wasmtime::bail!("this call lists no artifact"),
        }
    }
}

impl artifact_index::Host for Ctx {
    fn find(
        &mut self,
        w: Window,
        kind: wit::ArtifactKind,
    ) -> wasmtime::Result<Vec<wit::ArtifactRef>> {
        let found = self.index(|i| i.find(w, kind.into()))?;
        Ok(found.iter().map(Into::into).collect())
    }

    fn cases(&mut self, w: Window) -> wasmtime::Result<Vec<RunCase>> {
        self.index(|i| i.cases(w))
    }
}
