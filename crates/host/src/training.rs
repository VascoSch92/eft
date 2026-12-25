//! The plugins that train the agent: the attributor and the search. The
//! host gives them no store and no gateway. All that they import is
//! answered by a [`Training`], which says what they may see and do (T2, T3).

use std::sync::Arc;

use crate::bindings::attributor::{Attributor as AttributorWorld, AttributorPre};
use crate::bindings::search::harness::api::{
    candidates, ledger, proposer_model, train_data, train_types,
};
use crate::bindings::task_search::{TaskSearch, TaskSearchPre};
use crate::bindings::tool::harness::api::types::Event;
use crate::imports::Ctx;
use crate::{
    ARTIFACT_INDEX, ARTIFACT_READ, CANDIDATES, Crash, EXAMPLES, Examples, Host, Index, LEDGER,
    LoadError, PROPOSER_MODEL, Plugin, TASK_TYPES, TRAIN_DATA, TRAIN_TYPES, TYPES,
};
use wasmtime::component::HasSelf;

pub use candidates::{BuildReport, Rejection};
pub use ledger::Attempt;
pub use proposer_model::Request;
pub use train_data::{Outcome, ParamInfo, Window};
pub use train_types::{Critique, SearchOutcome};

/// What a training plugin imports: `train-data`, `ledger`, `candidates` and
/// `proposer-model` of `wit/train.wit`, by the names there. An outer `Err`
/// ends the plugin's call as a crash; an inner one is the plugin's to read.
///
/// Whoever implements it holds a conversation back by refusing its name.
pub trait Training: Send + Sync {
    fn conversations(&self, window: Window) -> Result<Vec<String>, String>;
    /// The events of a conversation, each with its body as JSON.
    fn trace(&self, conversation: &str) -> Result<Vec<(types::Event, String)>, String>;
    fn score(&self, conversation: &str, at: &str) -> Result<Outcome, String>;
    fn params(&self) -> Result<Vec<ParamInfo>, String>;
    fn source(&self, param: &str) -> Result<String, String>;
    fn attempts(&self) -> Result<Vec<Attempt>, String>;
    fn new_candidate(&self, base: &str) -> Result<String, String>;
    fn write(
        &self,
        cand: &str,
        param: &str,
        path: &str,
        data: String,
    ) -> Result<Result<(), String>, String>;
    fn build(&self, cand: &str) -> Result<Result<BuildReport, String>, String>;
    fn eval_dev(&self, cand: &str, on: &[String]) -> Result<Vec<Outcome>, String>;
    fn submit(&self, cand: &str, param: &str) -> Result<Result<bool, Rejection>, String>;
    fn complete(&self, request: &Request) -> Result<Result<String, String>, String>;
}

impl Host {
    /// Loads an attributor, which says what is to blame for a failure.
    pub fn attributor(&self, wasm: &[u8]) -> Result<Attributor, LoadError> {
        self.load(
            wasm,
            &[TYPES, TRAIN_DATA, TRAIN_TYPES, PROPOSER_MODEL],
            &["blame"],
            |l| AttributorWorld::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            AttributorPre::new,
        )
    }

    /// Loads a search, which tries to do better. Its world is `task-search`:
    /// a `search` has the same export and fewer imports.
    pub fn search(&self, wasm: &[u8]) -> Result<Search, LoadError> {
        self.load(
            wasm,
            &[
                TYPES,
                TRAIN_DATA,
                TRAIN_TYPES,
                PROPOSER_MODEL,
                LEDGER,
                CANDIDATES,
                TASK_TYPES,
                ARTIFACT_INDEX,
                ARTIFACT_READ,
                EXAMPLES,
            ],
            &["step"],
            |l| TaskSearch::add_to_linker::<_, HasSelf<_>>(l, |c| c),
            TaskSearchPre::new,
        )
    }
}

/// The backward pass: blames failures on parameters.
pub type Attributor = Plugin<AttributorPre<Ctx>>;

impl Attributor {
    pub fn blame(
        &self,
        training: Arc<dyn Training>,
        failures: &[String],
    ) -> Result<Vec<Critique>, Crash> {
        self.shared.run(&self.limits, None, |store| {
            store.data_mut().training = Some(training);
            self.pre
                .instantiate(&mut *store)?
                .call_blame(store, failures)
        })
    }
}

/// The optimizer: tries a change to one parameter, and submits it.
pub type Search = Plugin<TaskSearchPre<Ctx>>;

impl Search {
    pub fn step(
        &self,
        training: Arc<dyn Training>,
        index: Arc<dyn Index>,
        examples: Arc<dyn Examples>,
        critiques: &[Critique],
    ) -> Result<SearchOutcome, Crash> {
        self.shared.run(&self.limits, None, |store| {
            store.data_mut().training = Some(training);
            store.data_mut().index = Some(index);
            store.data_mut().examples = Some(examples);
            self.pre
                .instantiate(&mut *store)?
                .call_step(store, critiques)
        })
    }
}

/// An event as a plugin sees it, with its body as JSON.
pub(crate) fn event((e, body): (types::Event, String)) -> Event {
    Event {
        seq: e.seq,
        at_ms: e.ts.as_ms(),
        kind: e.kind().into(),
        body,
        call: e.call.map(|c| c.0),
    }
}

impl Ctx {
    /// Asks the [`Training`] of this call. What it refuses is a trap: the
    /// function has no error of its own in the world.
    fn ask<T>(&self, f: impl FnOnce(&dyn Training) -> Result<T, String>) -> wasmtime::Result<T> {
        match &self.training {
            Some(training) => f(&**training).map_err(wasmtime::Error::msg),
            None => wasmtime::bail!("this call trains nothing"),
        }
    }
}

impl train_types::Host for Ctx {}

impl train_data::Host for Ctx {
    fn conversations(&mut self, w: Window) -> wasmtime::Result<Vec<String>> {
        self.ask(|t| t.conversations(w))
    }

    fn trace(&mut self, c: String) -> wasmtime::Result<Vec<Event>> {
        self.ask(|t| Ok(t.trace(&c)?.into_iter().map(event).collect()))
    }

    fn score(&mut self, c: String, at: String) -> wasmtime::Result<Outcome> {
        self.ask(|t| t.score(&c, &at))
    }

    fn params(&mut self) -> wasmtime::Result<Vec<ParamInfo>> {
        self.ask(|t| t.params())
    }

    fn source(&mut self, param: String) -> wasmtime::Result<String> {
        self.ask(|t| t.source(&param))
    }
}

impl ledger::Host for Ctx {
    fn attempts(&mut self) -> wasmtime::Result<Vec<Attempt>> {
        self.ask(|t| t.attempts())
    }
}

impl candidates::Host for Ctx {
    fn new_candidate(&mut self, base: String) -> wasmtime::Result<String> {
        self.ask(|t| t.new_candidate(&base))
    }

    fn write(
        &mut self,
        c: String,
        param: String,
        path: String,
        data: String,
    ) -> wasmtime::Result<Result<(), String>> {
        self.ask(|t| t.write(&c, &param, &path, data))
    }

    fn build(&mut self, c: String) -> wasmtime::Result<Result<BuildReport, String>> {
        self.ask(|t| t.build(&c))
    }

    fn eval_dev(&mut self, c: String, s: Vec<String>) -> wasmtime::Result<Vec<Outcome>> {
        self.ask(|t| t.eval_dev(&c, &s))
    }

    fn submit(&mut self, c: String, param: String) -> wasmtime::Result<Result<bool, Rejection>> {
        self.ask(|t| t.submit(&c, &param))
    }
}

impl proposer_model::Host for Ctx {
    fn complete(&mut self, req: Request) -> wasmtime::Result<Result<String, String>> {
        match &self.making {
            Some(making) => making.complete(&req).map(Ok).map_err(wasmtime::Error::msg),
            None => self.ask(|t| t.complete(&req)),
        }
    }
}
