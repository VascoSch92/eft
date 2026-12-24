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

/// Whether `eft.toml` can name a plugin so. With a line's end in it, what
/// git is asked would be two things.
pub fn is_name(name: &str) -> bool {
    let odd = |c: char| c == '/' || c == '\\' || c.is_control();
    !name.is_empty() && !name.starts_with('.') && !name.contains(odd)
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
        let name = match name {
            "*" => None,
            name if is_name(name) => Some(name.to_string()),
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

/// Whether a change to a plugin of `kind` needs your review: it is of the
/// gated tier. `main` is its tier on `main`, and `now` the one that the
/// candidate says. A candidate can't take a plugin out of the review: for
/// one that `main` does not have as this kind, a kind that may be gated is.
pub fn reviewed(kind: PluginKind, main: Option<Tier>, now: Option<Tier>) -> bool {
    now == Some(Tier::Gated)
        || main.map_or(tiers(kind).contains(&Tier::Gated), |t| t == Tier::Gated)
}

/// What freezes the plugin `name` if nothing says its kind, so that it may
/// be of any. The lists are read for the safe side: `frozen` names it if
/// an entry of any kind does, and `trainable` only with its own name.
pub fn frozen_unknown(name: &str, lists: Lists) -> Option<FrozenBy> {
    let own = |param: &Param| param.name.as_deref() == Some(name);
    if lists.frozen.iter().any(|p| p.name.is_none() || own(p)) {
        Some(FrozenBy::Frozen)
    } else if lists.trainable.is_some_and(|list| !list.iter().any(own)) {
        Some(FrozenBy::Trainable)
    } else {
        None
    }
}
