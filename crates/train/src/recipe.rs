//! The recipe: `train.toml`, your settings for training (docs/11, 11.6).
//! It is yours alone: the gate refuses a candidate with a commit that
//! changes it (C4).
//!
//! It holds only what eft reads so far. A key that eft does not know is an
//! error, as in `eft.toml`: a limit that is spelt wrong must not be passed
//! over in silence.

use std::num::NonZeroU32;

use kernel::{Rule, WindowBudget};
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

/// `[gate]`: when the gate of training accepts a candidate, and what one
/// gate window may spend (T4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateLimits {
    /// `net_gain >= 3`: how many more conversations of the window it must
    /// fix than it breaks.
    pub rule: NetGain,
    /// How many conversations it may break.
    pub regressions: u32,
    /// How often each conversation is measured. A fix counts only if every
    /// measurement has it (T6).
    pub reproduce: NonZeroU32,
    /// How many candidates it may accept.
    pub cap: NonZeroU32,
    /// How many candidates it may be asked about.
    pub queries: NonZeroU32,
}

/// The `N` of a rule `net_gain >= N`, the one rule there is so far.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct NetGain(pub u32);

impl TryFrom<String> for NetGain {
    type Error = String;

    fn try_from(rule: String) -> Result<NetGain, String> {
        let n = rule.trim().strip_prefix("net_gain").and_then(|rest| {
            let n = rest.trim_start().strip_prefix(">=")?;
            n.trim_start().parse().ok()
        });
        n.map(NetGain)
            .ok_or_else(|| format!("`{rule}` is no rule; there is `net_gain >= N`"))
    }
}

impl GateLimits {
    pub(crate) fn rule(&self) -> Rule {
        Rule {
            net_gain: self.rule.0,
            regressions: self.regressions,
        }
    }

    pub(crate) fn budget(&self) -> WindowBudget {
        WindowBudget {
            cap: self.cap.get(),
            queries: self.queries.get(),
        }
    }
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
