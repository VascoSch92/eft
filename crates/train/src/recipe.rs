//! The recipe: `train.toml`, your settings for training (docs/11, 11.6).
//! It is yours alone: the gate refuses a candidate with a commit that
//! changes it (C4).
//!
//! It holds only what eft reads so far. A key that eft does not know is an
//! error, as in `eft.toml`: a limit that is spelt wrong must not be passed
//! over in silence.

use std::num::NonZeroU32;

use serde::Deserialize;

use crate::Error;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub objective: Objective,
    pub windows: WindowSizes,
    pub gate: GateLimits,
}

/// `[objective]`: what a conversation is scored by.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Objective {
    /// The checks that count, each one of [`kernel::CHECKS`]. A
    /// conversation that has none of them counts for no window's size.
    pub outcomes: Vec<String>,
}

/// `[windows]`: how many conversations with an outcome each window holds
/// (T5). The train window has no size: it is what is older.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSizes {
    pub dev: NonZeroU32,
    pub gate: NonZeroU32,
    pub test: NonZeroU32,
}

/// `[gate]`: what one gate window may spend (T4). The gate of training
/// reads them. Until it is built, nothing does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateLimits {
    /// How many candidates it may accept.
    pub cap: NonZeroU32,
    /// How many candidates it may be asked about.
    pub queries: NonZeroU32,
}

impl Recipe {
    /// The recipe that `text` is, the content of a `train.toml`.
    pub fn parse(text: &str) -> Result<Recipe, Error> {
        let recipe: Recipe = toml::from_str(text).map_err(|e| Error::Recipe(e.to_string()))?;
        let outcomes = &recipe.objective.outcomes;
        let known = kernel::CHECKS.join(", ");
        if outcomes.is_empty() {
            let why = format!("objective.outcomes names no check; there are {known}");
            return Err(Error::Recipe(why));
        }
        let unknown = |name: &&String| !kernel::CHECKS.contains(&name.as_str());
        if let Some(name) = outcomes.iter().find(unknown) {
            let why = format!("objective.outcomes: no check is named `{name}`; there are {known}");
            return Err(Error::Recipe(why));
        }
        Ok(recipe)
    }
}
