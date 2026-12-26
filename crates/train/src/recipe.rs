//! The recipe: `train.toml`, your settings for training (docs/11, 11.6).
//! It is yours alone: the gate refuses a candidate with a commit that
//! changes it (C4).
//!
//! It holds only what eft reads so far. A key that eft does not know is an
//! error, as in `eft.toml`: a limit that is spelt wrong must not be passed
//! over in silence.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use kernel::{Lists, Param, Rule, WindowBudget};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use types::Allow;

use crate::Error;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub objective: Objective,
    pub windows: WindowSizes,
    pub gate: GateLimits,
    #[serde(default)]
    pub params: Params,
    #[serde(default)]
    pub validators: Validators,
    /// What `eft train` runs. A candidate of yours needs neither this nor
    /// the budget.
    pub plugins: Option<Trainers>,
    pub budget: Option<TrainBudget>,
    /// `[settings.<plugin>]`: what you tell a generator, by its name. It
    /// checks its keys itself.
    #[serde(default)]
    pub settings: BTreeMap<String, Map<String, Value>>,
    /// Where a task is run again. Without it, training is replay alone.
    pub fresh: Option<Fresh>,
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
    /// What it measures. Without the key that is the replay.
    #[serde(default)]
    pub evidence: Evidence,
}

/// `evidence = ["replay", "fresh"]`: the replay of a conversation, runs of the
/// cases that were made from it, or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "Vec<String>")]
pub struct Evidence {
    pub replay: bool,
    pub fresh: bool,
}

impl Default for Evidence {
    fn default() -> Evidence {
        Evidence {
            replay: true,
            fresh: false,
        }
    }
}

impl TryFrom<Vec<String>> for Evidence {
    type Error = String;

    fn try_from(all: Vec<String>) -> Result<Evidence, String> {
        match all.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["replay"] => Ok(Evidence::default()),
            _ if all.iter().any(|e| e == "fresh") => {
                Err("the gate can't measure `fresh` yet".into())
            }
            _ => Err("there is `[\"replay\"]`, and no other yet".into()),
        }
    }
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

/// `[params]`: which plugins a candidate may change (T1). A name is a kind,
/// a dot, and a plugin's name or `*` for every plugin of the kind, as
/// `policy.*` and `tool.mine`.
///
/// The lists only freeze more: a plugin of the kernel tier is no
/// candidate's to change, whatever is here, and neither is what the gate
/// keeps for you.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
    /// What a candidate may change. Without the key, every plugin.
    #[serde(default, deserialize_with = "some_names")]
    pub trainable: Option<Vec<Param>>,
    /// What no candidate changes, of what `trainable` names.
    #[serde(default, deserialize_with = "names")]
    pub frozen: Vec<Param>,
}

impl Params {
    /// The two lists, as the gate reads them.
    pub fn lists(&self) -> Lists<'_> {
        Lists {
            trainable: self.trainable.as_deref(),
            frozen: &self.frozen,
        }
    }
}

/// `[validators]`: your checks of a candidate, besides eft's own (C2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Validators {
    /// The names of those in the source: `./validators/no-task-ids` is the
    /// one named `no-task-ids`.
    #[serde(default, deserialize_with = "validators")]
    pub extra: Vec<String>,
}

/// `[plugins]`: the plugins that train the agent, each in the source as
/// `plugins/<name>`. Only you choose them (C4): the gate lets no candidate
/// change this file, nor the crates that it names here.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trainers {
    /// The name of the plugin that says what is to blame.
    #[serde(deserialize_with = "plugin")]
    pub attributor: String,
    /// The name of the one that tries to do better.
    #[serde(deserialize_with = "plugin")]
    pub search: String,
    /// The name of the one that picks the runtime of a fresh run.
    #[serde(default, deserialize_with = "some_plugin")]
    pub resolver: Option<String>,
    /// The name of the one that grades what a fresh run left.
    #[serde(default, deserialize_with = "some_plugin")]
    pub task_verifier: Option<String>,
    /// The names of those that make trajectories from a trajectory, in the
    /// order that they are called.
    #[serde(default, deserialize_with = "plugins")]
    pub transformers: Vec<String>,
    /// The same of those that make artifacts from artifacts. They are called
    /// after the transformers.
    #[serde(default, deserialize_with = "plugins")]
    pub generators: Vec<String>,
    /// The name of the one that chooses what a search looks at.
    #[serde(default, deserialize_with = "some_plugin")]
    pub sampler: Option<String>,
}

impl Trainers {
    /// All of them. No candidate changes one.
    pub fn names(&self) -> impl Iterator<Item = &String> {
        [&self.attributor, &self.search]
            .into_iter()
            .chain(&self.resolver)
            .chain(&self.task_verifier)
            .chain(&self.transformers)
            .chain(&self.generators)
            .chain(&self.sampler)
    }
}

/// `[fresh]`: what runs a task again, and what a run may do there
/// (docs/17). Only you choose it: a plugin picks one of these runtimes, and
/// no other.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fresh {
    pub provider: ProviderName,
    /// The hosts that an environment may ask for.
    #[serde(default)]
    pub hosts: Vec<String>,
    /// The files that may go into a workspace, and be read by what makes
    /// artifacts, although their names often hold secrets or something in them
    /// looks like one: by their paths.
    #[serde(default)]
    pub secret_files: Vec<String>,
    /// Your answer to every ask of a run, given in advance.
    #[serde(default)]
    pub allow: Allow,
    /// The runtimes, each with what you say that it has. They are offered in
    /// the order of their names, not in that of the file.
    pub runtimes: BTreeMap<String, Vec<String>>,
}

/// The providers that eft has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderName {
    /// Containers of Docker.
    Container,
    /// Containers of Podman.
    Podman,
    /// Plays back answers, and runs no program.
    Fixture,
}

impl ProviderName {
    pub const ALL: [ProviderName; 3] = [
        ProviderName::Container,
        ProviderName::Podman,
        ProviderName::Fixture,
    ];

    /// Its name, as the recipe has it.
    pub fn name(self) -> &'static str {
        match self {
            ProviderName::Container => "container",
            ProviderName::Podman => "podman",
            ProviderName::Fixture => "fixture",
        }
    }
}

/// `[budget]`: what one step of training may spend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrainBudget {
    /// How often its plugins may call the model, both together.
    pub model_calls: u32,
    /// How many fresh runs its search may ask for. The gate's are not among
    /// them.
    #[serde(default)]
    pub fresh_runs: u32,
    /// The tokens of those runs, in and out. A run that is under way when they
    /// are spent can go over by one model call.
    #[serde(default)]
    pub fresh_tokens: u64,
}

fn plugin<'de, D: Deserializer<'de>>(from: D) -> Result<String, D::Error> {
    named(String::deserialize(from)?)
}

fn plugins<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<String>, D::Error> {
    let all = Vec::<String>::deserialize(from)?;
    all.into_iter().map(named).collect()
}

/// The name of the plugin that `text` is the path of.
fn named<E: serde::de::Error>(text: String) -> Result<String, E> {
    match text.strip_prefix("plugins/") {
        Some(name) if kernel::is_name(name) => Ok(name.to_string()),
        _ => Err(E::custom(format!(
            "`{text}` names no plugin: one is in the source, as `plugins/search-policy`"
        ))),
    }
}

fn some_plugin<'de, D: Deserializer<'de>>(from: D) -> Result<Option<String>, D::Error> {
    plugin(from).map(Some)
}

fn validators<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<String>, D::Error> {
    let name = |text: String| match text.strip_prefix("./validators/") {
        Some(name) if kernel::is_name(name) => Ok(name.to_string()),
        _ => Err(serde::de::Error::custom(format!(
            "`{text}` names no validator: one is in the source, as `./validators/no-task-ids`"
        ))),
    };
    Vec::<String>::deserialize(from)?
        .into_iter()
        .map(name)
        .collect()
}

fn names<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<Param>, D::Error> {
    let name = |text: String| {
        Param::parse(&text).ok_or_else(|| {
            let kinds = types::PluginKind::ALL.map(|kind| kind.name()).join(", ");
            serde::de::Error::custom(format!(
                "`{text}` names no plugin: a name is a kind, a dot, and a plugin's name or \
                 `*`, as `policy.*`; the kinds are {kinds}"
            ))
        })
    };
    Vec::<String>::deserialize(from)?
        .into_iter()
        .map(name)
        .collect()
}

fn some_names<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Vec<Param>>, D::Error> {
    names(from).map(Some)
}

/// The keys that every recipe has.
const KEYS: [(&str, &str); 9] = [
    ("objective", "outcomes"),
    ("windows", "dev"),
    ("windows", "gate"),
    ("windows", "test"),
    ("gate", "rule"),
    ("gate", "regressions"),
    ("gate", "reproduce"),
    ("gate", "cap"),
    ("gate", "queries"),
];

impl Recipe {
    /// The recipe that `text` is, the content of a `train.toml`.
    pub fn parse(text: &str) -> Result<Recipe, Error> {
        let wrong = |e: toml::de::Error| Error::Recipe(e.to_string());
        // What it lacks is said at once: a recipe of an older eft may lack
        // several keys.
        let has: toml::Table = toml::from_str(text).map_err(wrong)?;
        let lacks =
            |(table, key): &(&str, &str)| has.get(*table).and_then(|t| t.get(key)).is_none();
        let lacks: Vec<_> = KEYS.iter().filter(|key| lacks(key)).collect();
        if !lacks.is_empty() {
            let keys: Vec<_> = lacks.iter().map(|(t, key)| format!("{t}.{key}")).collect();
            return Err(Error::Recipe(format!("it lacks {}", keys.join(", "))));
        }
        let recipe: Recipe = toml::from_str(text).map_err(wrong)?;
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
        let resolver = recipe.plugins.as_ref().and_then(|p| p.resolver.as_ref());
        if recipe.fresh.is_some() && resolver.is_none() {
            let why = "[fresh] needs plugins.resolver, which picks the runtime of a run";
            return Err(Error::Recipe(why.into()));
        }
        let generators = recipe.plugins.iter().flat_map(|p| &p.generators);
        let generators: Vec<_> = generators.collect();
        if let Some(name) = recipe.settings.keys().find(|n| !generators.contains(n)) {
            let why = format!("[settings.{name}]: plugins.generators has no `{name}`");
            return Err(Error::Recipe(why));
        }
        Ok(recipe)
    }
}
