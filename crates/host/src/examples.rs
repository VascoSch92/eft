//! What a search may ask for besides replay (docs/17): examples from the
//! sampler, artifacts from a generator, and how a version does on examples.
//! All of it is answered by an [`Examples`], which decides on each request
//! and pays for it.

use types::ArtifactRef;

use crate::bindings::resolver::harness::api::task_types as wit;
use crate::bindings::task_search::harness::api::examples;
use crate::imports::Ctx;
use crate::{Example, Window};

pub use examples::Evaluation;
pub use wit::{RequestError, RunEnd, RunReport, Version};

/// `examples` of `wit/tasks.wit`. An outer `Err` ends the search's call as a
/// crash. The inner one is the search's to read, so it has nothing of what
/// the search may not see.
pub trait Examples: Send + Sync {
    fn sample(
        &self,
        window: Window,
        want: u32,
        seed: u64,
    ) -> Result<Result<Vec<Example>, RequestError>, String>;
    fn generate(
        &self,
        generator: &str,
        inputs: &[ArtifactRef],
        seed: u64,
    ) -> Result<Result<Vec<ArtifactRef>, RequestError>, String>;
    fn evaluate(
        &self,
        version: &Version,
        on: &[Example],
        seed: u64,
    ) -> Result<Result<Vec<Evaluation>, RequestError>, String>;
}

impl Ctx {
    fn examples<T>(
        &self,
        f: impl FnOnce(&dyn Examples) -> Result<Result<T, RequestError>, String>,
    ) -> wasmtime::Result<Result<T, RequestError>> {
        match &self.examples {
            Some(examples) => f(&**examples).map_err(wasmtime::Error::msg),
            None => wasmtime::bail!("this call asks for no examples"),
        }
    }
}

impl examples::Host for Ctx {
    fn sample(
        &mut self,
        w: Window,
        want: u32,
        seed: u64,
    ) -> wasmtime::Result<Result<Vec<Example>, RequestError>> {
        self.examples(|e| e.sample(w, want, seed))
    }

    fn generate(
        &mut self,
        generator: String,
        inputs: Vec<wit::ArtifactRef>,
        seed: u64,
    ) -> wasmtime::Result<Result<Vec<wit::ArtifactRef>, RequestError>> {
        let inputs: Vec<_> = inputs.into_iter().map(Into::into).collect();
        let made = self.examples(|e| e.generate(&generator, &inputs, seed))?;
        Ok(made.map(|made| made.iter().map(Into::into).collect()))
    }

    fn evaluate(
        &mut self,
        v: Version,
        on: Vec<Example>,
        seed: u64,
    ) -> wasmtime::Result<Result<Vec<Evaluation>, RequestError>> {
        self.examples(|e| e.evaluate(&v, &on, seed))
    }
}
