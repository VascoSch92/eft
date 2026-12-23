//! What a candidate may change of the plugins (T1): the tier of a plugin
//! decides, and then the recipe's lists.

use types::{PluginKind, Tier};

/// The tiers that a plugin of `kind` is in (docs/10), the strictest first.
/// A slot takes a plugin of one of them.
pub fn tiers(kind: PluginKind) -> &'static [Tier] {
    match kind {
        PluginKind::Messages | PluginKind::ModelAdapter => &[Tier::Gated],
        PluginKind::Projection => &[Tier::Gated, Tier::Free],
        PluginKind::Policy => &[Tier::Kernel, Tier::Free],
        PluginKind::Tool => &[Tier::Free],
    }
}

/// A name in the recipe's `trainable` or `frozen`: `policy.*` is every
/// policy, and `policy.mine` the one named `mine`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub kind: PluginKind,
    /// `None` is every name.
    pub name: Option<String>,
}

impl Param {
    /// The name that `text` is, if it is one: a kind, a dot, and the name
    /// of a plugin or `*`.
    pub fn parse(text: &str) -> Option<Param> {
        let (kind, name) = text.split_once('.')?;
        let kind = PluginKind::ALL.into_iter().find(|k| k.name() == kind)?;
        let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_';
        let name = match name {
            "*" => None,
            name if !name.is_empty() && name.chars().all(plain) => Some(name.to_string()),
            _ => return None,
        };
        Some(Param { kind, name })
    }

    /// Whether it names the plugin `name`, of this kind.
    pub fn names(&self, kind: PluginKind, name: &str) -> bool {
        self.kind == kind && self.name.as_deref().is_none_or(|own| own == name)
    }
}

/// `[params]` of the recipe: what a candidate may change, and what it may
/// not.
#[derive(Clone, Copy, Debug, Default)]
pub struct Lists<'a> {
    /// `None` is every plugin.
    pub trainable: Option<&'a [Param]>,
    pub frozen: &'a [Param],
}

/// What freezes a plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrozenBy {
    /// Its tier, the kernel's.
    Tier,
    /// The recipe's `frozen`, which names it.
    Frozen,
    /// The recipe's `trainable`, which does not name it.
    Trainable,
}

/// T1: what freezes the plugin `name`, of this tier and kind, if no
/// candidate changes it. The kernel tier is frozen whatever the recipe
/// says. Of the rest, a candidate changes what `trainable` names and
/// `frozen` does not.
pub fn frozen(tier: Tier, kind: PluginKind, name: &str, lists: Lists) -> Option<FrozenBy> {
    let names = |list: &[Param]| list.iter().any(|param| param.names(kind, name));
    if tier == Tier::Kernel {
        Some(FrozenBy::Tier)
    } else if names(lists.frozen) {
        Some(FrozenBy::Frozen)
    } else if lists.trainable.is_some_and(|list| !names(list)) {
        Some(FrozenBy::Trainable)
    } else {
        None
    }
}
