//! `plugin.toml`: what a plugin says it is. It is in the plugin's crate,
//! next to its `Cargo.toml` (docs/10).
//!
//! It holds only what eft reads so far. A key that eft does not know is an
//! error, as in `eft.toml`: a tier that is spelt wrong must not be passed
//! over in silence.

use std::collections::BTreeSet;

use kernel::{FrozenBy, Lists, frozen_unknown, is_name, tiers};
use serde::Deserialize;
use types::{Commit, ConversationId, PluginKind, Tier};

use crate::gate::{Frozen, Rejected};
use crate::{Error, Slots, Versions};

/// The `plugin.toml` of a crate.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginFile {
    /// The WIT world that its component fills.
    pub kind: PluginKind,
    /// Who changes it.
    pub tier: Tier,
    /// The conversations that it was learned from. Empty for a plugin that
    /// was not learned.
    #[serde(default)]
    pub learned_from: Vec<ConversationId>,
    /// What those conversations showed. `None` for a plugin that was not
    /// learned.
    pub signal: Option<String>,
}

impl PluginFile {
    /// What `text` says, the content of a `plugin.toml`. A learned plugin
    /// names its conversations and says what they showed: neither comes
    /// without the other.
    pub fn parse(text: &str) -> Result<PluginFile, String> {
        let file: PluginFile = toml::from_str(text).map_err(|e| e.message().to_string())?;
        let blank = |text: &str| text.trim().is_empty();
        if file.learned_from.iter().any(|id| blank(&id.0)) {
            return Err("learned_from names a conversation with no id".into());
        }
        match (&file.signal, file.learned_from.is_empty()) {
            (None, false) => Err("it has learned_from and no signal, \
                                  which says what those conversations showed"
                .into()),
            (Some(_), true) => Err("it has signal and no learned_from, \
                                    which names the conversations that showed it"
                .into()),
            (Some(signal), false) if blank(signal) => Err("signal says nothing".into()),
            _ => Ok(file),
        }
    }
}

/// A plugin that a slot binds: the slot, the kind that the slot takes, and
/// the plugin's name.
type Bound<'a> = (&'static str, PluginKind, &'a str);

impl Slots {
    /// Every plugin that a slot binds.
    fn bound(&self) -> Vec<Bound<'_>> {
        let slots = [
            (
                "messages",
                PluginKind::Messages,
                std::slice::from_ref(&self.messages),
            ),
            ("context", PluginKind::Projection, &self.context[..]),
            ("policies", PluginKind::Policy, &self.policies[..]),
            ("tools", PluginKind::Tool, &self.tools[..]),
            ("models", PluginKind::ModelAdapter, &self.models[..]),
        ];
        let mut bound = Vec::new();
        for (slot, kind, names) in slots {
            bound.extend(names.iter().map(|name| (slot, kind, name.as_str())));
        }
        bound
    }
}

/// The plugins that a slot binds, in its order.
fn names<'a>(bound: &[Bound<'a>], slot: &str) -> Vec<&'a str> {
    let of = bound.iter().filter(|(of, _, _)| *of == slot);
    of.map(|(_, _, name)| *name).collect()
}

/// What is wrong with a plugin that says this, in this slot.
fn misfit(file: &PluginFile, slot: &str, kind: PluginKind) -> Option<String> {
    let (what, takes, says) = if file.kind != kind {
        ("kind", kind.name().to_string(), file.kind.name())
    } else if !tiers(kind).contains(&file.tier) {
        let takes: Vec<&str> = tiers(kind).iter().map(|tier| tier.name()).collect();
        ("tier", takes.join(" or "), file.tier.name())
    } else {
        return None;
    };
    Some(format!(
        "`{slot}` binds it, which takes a plugin of the {what} {takes}, and its plugin.toml \
         says {says}"
    ))
}

/// Why a candidate is refused for a `plugin.toml` that `main` has.
fn of_main(why: &str) -> String {
    format!(
        "main has a plugin.toml for it that is not right: {why}. That is not the \
         candidate's doing, and no candidate can fix it: fix it with a commit on main"
    )
}

/// What a plugin of a commit is.
struct Is {
    /// Whether the commit has it.
    there: bool,
    /// Each kind that it is taken for, with its tier. Empty if nothing
    /// says a kind.
    kinds: Vec<(PluginKind, Tier)>,
}

impl Versions {
    /// What the `plugin.toml` of the crate `plugins/<name>/` of `commit`
    /// says, or `None` if there is none: the crate has no such file, or the
    /// plugin is a built file.
    pub fn plugin_file(&self, commit: &Commit, name: &str) -> Result<Option<PluginFile>, Error> {
        match self.says(commit, name)? {
            Some(Ok(file)) => Ok(Some(file)),
            Some(Err(why)) => {
                let why = format!("plugins/{name}/plugin.toml: {why}");
                Err(Error::Source(why))
            }
            None => Ok(None),
        }
    }

    /// The `plugin.toml` of a crate, or why it is not valid.
    fn says(
        &self,
        commit: &Commit,
        name: &str,
    ) -> Result<Option<Result<PluginFile, String>>, Error> {
        if !is_name(name) {
            return Ok(None);
        }
        let Some(file) = self.at(commit, &format!("plugins/{name}/plugin.toml"))? else {
            return Ok(None);
        };
        if file.kind != "blob" {
            return Ok(Some(Err("it is not a file".into())));
        }
        let text = String::from_utf8(file.bytes).map_err(|e| e.to_string());
        Ok(Some(text.and_then(|text| PluginFile::parse(&text))))
    }

    /// What the plugin `name` of `commit` is: of the kind that its
    /// `plugin.toml` says, and of that of each slot that binds it. Without
    /// the file it is at the strictest tier of the kind: a policy that says
    /// no tier is the kernel's.
    fn is(
        &self,
        commit: &Commit,
        bound: &[Bound<'_>],
        name: &str,
    ) -> Result<Result<Is, String>, Error> {
        let file = match self.says(commit, name)? {
            Some(Ok(file)) => Some(file),
            Some(Err(why)) => return Ok(Err(why)),
            None => None,
        };
        let at = |path: String| Ok::<bool, Error>(self.at(commit, &path)?.is_some());
        let there = is_name(name)
            && (at(format!("plugins/{name}"))? || at(format!("plugins/{name}.wasm"))?);
        let mut kinds: Vec<_> = file.iter().map(|file| (file.kind, file.tier)).collect();
        if there {
            let binds = bound.iter().filter(|(_, _, plugin)| *plugin == name);
            kinds.extend(binds.map(|(_, kind, _)| {
                let tier = file.as_ref().map_or(tiers(*kind)[0], |file| file.tier);
                (*kind, tier)
            }));
        }
        Ok(Ok(Is { there, kinds }))
    }

    /// The names in the recipe's lists that no plugin of `commit` has: each
    /// may be spelt wrong, or be of a plugin that is still to come.
    pub fn unmatched(&self, commit: &Commit, params: Lists<'_>) -> Result<Vec<String>, Error> {
        let slots = self.manifest(commit)?.plugins;
        let bound = slots.bound();
        let mut none = Vec::new();
        for param in params.trainable.into_iter().flatten().chain(params.frozen) {
            let Some(name) = &param.name else { continue };
            // Of a file that is not valid, the gate says so.
            let Ok(is) = self.is(commit, &bound, name)? else {
                continue;
            };
            let kind = is.kinds.iter().any(|(kind, _)| *kind == param.kind);
            if !is.there || !(is.kinds.is_empty() || kind) {
                none.push(format!("{}.{name}", param.kind.name()));
            }
        }
        Ok(none)
    }

    /// Whether a candidate's plugins say what they are, and whether what
    /// it changes of them is a candidate's to change (T1). `base` is the
    /// commit of `main` that it starts at, with `old` for its `[plugins]`,
    /// and `crates` are the crates that it changes.
    ///
    /// A crate that it changes, or binds to a slot that did not have it,
    /// has a `plugin.toml`, with the kind that its slot takes and a tier
    /// of that kind. A crate that eft ships may lack the file, in a source
    /// from before it was there: no candidate can add it.
    ///
    /// A plugin is changed by a change to its crate, and by one to the
    /// slots that bind it. A slot is a list, and its order counts: the
    /// frozen plugins of each stay as they are, in their order, and others
    /// may come and go between them.
    pub(crate) fn plugin_files(
        &self,
        (base, old): (&Commit, &Slots),
        (tip, new): (&Commit, &Slots),
        crates: &BTreeSet<String>,
        Frozen {
            upstream, params, ..
        }: Frozen<'_>,
    ) -> Result<Result<(), Rejected>, Error> {
        let refused = |name: &str, why: String| Ok(Err(Rejected::PluginFile(name.into(), why)));
        let (was, now) = (old.bound(), new.bound());
        for bound @ &(slot, kind, name) in &now {
            let wrong = match self.says(base, name)? {
                Some(Err(why)) => Some(why),
                Some(Ok(file)) if was.contains(bound) => misfit(&file, slot, kind),
                _ => None,
            };
            if let Some(why) = wrong {
                return refused(name, of_main(&why));
            }
            let file = match self.says(tip, name)? {
                Some(Ok(file)) => file,
                Some(Err(why)) => return refused(name, format!("its plugin.toml: {why}")),
                None => {
                    let anew = crates.contains(name) || !was.contains(bound);
                    let anew = anew && !upstream.contains(&name);
                    let krate = match is_name(name) {
                        true => self.at(tip, &format!("plugins/{name}"))?,
                        false => None,
                    };
                    if anew && krate.is_some_and(|dir| dir.kind == "tree") {
                        let why = format!(
                            "it has no plugin.toml: a crate that a candidate changes, or binds \
                             to a slot, says its kind and its tier in plugins/{name}/plugin.toml"
                        );
                        return refused(name, why);
                    }
                    continue;
                }
            };
            if let Some(why) = misfit(&file, slot, kind) {
                return refused(name, why);
            }
        }

        let frozen = |name: &str| -> Result<Result<Option<String>, Rejected>, Error> {
            let refused = |why| Ok(Err(Rejected::PluginFile(name.into(), why)));
            let main = match self.is(base, &was, name)? {
                Ok(is) => is,
                Err(why) => return refused(of_main(&why)),
            };
            let own = match self.is(tip, &now, name)? {
                Ok(is) => is.kinds,
                Err(why) => return refused(format!("its plugin.toml: {why}")),
            };
            let because = |by, what: String| match by {
                FrozenBy::Tier => format!("{what} of the kernel tier"),
                FrozenBy::Frozen => format!("{what}, frozen by train.toml"),
                FrozenBy::Trainable => format!("{what}, not trainable by train.toml"),
            };
            // What it was on main counts too: a candidate that says
            // another kind or tier of it frees nothing. If main does not
            // say its kind, it had the strictest tier of the one that the
            // candidate says.
            let mut kinds = main.kinds;
            if main.there && kinds.is_empty() && crates.contains(name) {
                if let Some(by) = frozen_unknown(name, params) {
                    let what = format!("the plugin `{name}`, which says no kind on main");
                    return Ok(Ok(Some(because(by, what))));
                }
                kinds.extend(own.iter().map(|(kind, _)| (*kind, tiers(*kind)[0])));
            }
            kinds.extend(own);
            Ok(Ok(kinds.into_iter().find_map(|(kind, tier)| {
                let by = kernel::frozen(tier, kind, name, params)?;
                Some(because(by, format!("the {} `{name}`", kind.name())))
            })))
        };
        for name in crates {
            match frozen(name)? {
                Ok(None) => {}
                Ok(Some(what)) => return Ok(Err(Rejected::Frozen(what))),
                Err(why) => return Ok(Err(why)),
            }
        }
        for slot in ["messages", "context", "policies", "tools", "models"] {
            let (was, now) = (names(&was, slot), names(&now, slot));
            if was == now {
                continue;
            }
            let mut held: [Vec<(&str, String)>; 2] = Default::default();
            for (names, held) in [&was, &now].into_iter().zip(&mut held) {
                for &name in names {
                    match frozen(name)? {
                        Ok(None) => {}
                        Ok(Some(what)) => held.push((name, what)),
                        Err(why) => return Ok(Err(why)),
                    }
                }
            }
            let [was, now] = held;
            let times = |list: &[(&str, String)], name: &str| {
                list.iter().filter(|(of, _)| *of == name).count()
            };
            let other = |(name, _): &&(&str, String)| times(&was, name) != times(&now, name);
            if let Some((_, what)) = was.iter().chain(&now).find(other) {
                return Ok(Err(Rejected::Frozen(what.clone())));
            }
            if let Some(((_, what), _)) = was.iter().zip(&now).find(|(a, b)| a.0 != b.0) {
                let what = format!("the order of `{slot}`: it moves {what}");
                return Ok(Err(Rejected::Frozen(what)));
            }
        }
        Ok(Ok(()))
    }
}
