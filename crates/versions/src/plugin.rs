//! `plugin.toml`: what a plugin says it is. It is in the plugin's crate,
//! next to its `Cargo.toml` (docs/10).
//!
//! It holds only what eft reads so far. A key that eft does not know is an
//! error, as in `eft.toml`: a tier that is spelt wrong must not be passed
//! over in silence.

use std::collections::BTreeSet;

use kernel::{FrozenBy, frozen, tiers};
use serde::Deserialize;
use types::{Commit, ConversationId, PluginKind, Tier};

use crate::gate::{Frozen, Rejected};
use crate::{Error, Slots, Versions, is_name};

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

/// The names of what `from` binds and `to` does not.
fn only<'a>(from: &[Bound<'a>], to: &[Bound<'a>]) -> Vec<&'a str> {
    let gone = from.iter().filter(|bound| !to.contains(bound));
    gone.map(|(_, _, name)| *name).collect()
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

    /// What the plugin `name` of `commit` is: the kind and the tier that
    /// its `plugin.toml` says. Without the file it is what each slot that
    /// binds it takes, at the strictest tier of that kind: a policy
    /// that says no tier is the kernel's. A name that is no plugin of the
    /// commit is nothing.
    fn is(
        &self,
        commit: &Commit,
        bound: &[Bound<'_>],
        name: &str,
    ) -> Result<Result<Vec<(PluginKind, Tier)>, String>, Error> {
        match self.says(commit, name)? {
            Some(Ok(file)) => return Ok(Ok(vec![(file.kind, file.tier)])),
            Some(Err(why)) => return Ok(Err(why)),
            None => {}
        }
        let there = |path: String| Ok::<bool, Error>(self.at(commit, &path)?.is_some());
        if !is_name(name)
            || !(there(format!("plugins/{name}"))? || there(format!("plugins/{name}.wasm"))?)
        {
            return Ok(Ok(Vec::new()));
        }
        let binds = bound.iter().filter(|(_, _, plugin)| *plugin == name);
        Ok(Ok(binds
            .map(|(_, kind, _)| (*kind, tiers(*kind)[0]))
            .collect()))
    }

    /// Whether a candidate's plugins say what they are, and whether what
    /// it changes of them is a candidate's to change (T1). `base` is the
    /// commit of `main` that it starts at, with `old` for its `[plugins]`,
    /// and `crates` are the crates that it changes.
    ///
    /// A crate that it changes, or binds to a slot that did not have it,
    /// has a `plugin.toml`, with the kind that its slot takes and a tier
    /// of that kind. A plugin is changed by a change to its crate, and by
    /// one to the slots that bind it. A crate that eft ships may lack the
    /// file, in a source from before it was there: no candidate can add it.
    pub(crate) fn plugin_files(
        &self,
        (base, old): (&Commit, &Slots),
        (tip, new): (&Commit, &Slots),
        crates: &BTreeSet<String>,
        Frozen { upstream, params }: Frozen<'_>,
    ) -> Result<Result<(), Rejected>, Error> {
        let refused = |name: &str, why: String| Ok(Err(Rejected::PluginFile(name.into(), why)));
        let (was, now) = (old.bound(), new.bound());
        for bound @ &(slot, kind, name) in &now {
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
            if file.kind != kind {
                let why = format!(
                    "`{slot}` binds it, which takes a plugin of the kind {}, and its \
                     plugin.toml says {}",
                    kind.name(),
                    file.kind.name()
                );
                return refused(name, why);
            }
            if !tiers(kind).contains(&file.tier) {
                let takes: Vec<&str> = tiers(kind).iter().map(|tier| tier.name()).collect();
                let why = format!(
                    "`{slot}` binds it, which takes a plugin of the tier {}, and its \
                     plugin.toml says {}",
                    takes.join(" or "),
                    file.tier.name()
                );
                return refused(name, why);
            }
        }

        let mut changed: BTreeSet<&str> = crates.iter().map(String::as_str).collect();
        changed.extend(only(&was, &now));
        changed.extend(only(&now, &was));
        for name in changed {
            // What it was on main counts too: a change of its tier frees
            // nothing.
            for (commit, bound, on) in [(base, &was, " on main"), (tip, &now, "")] {
                let is = match self.is(commit, bound, name)? {
                    Ok(is) => is,
                    Err(why) => return refused(name, format!("its plugin.toml{on}: {why}")),
                };
                for (kind, tier) in is {
                    let Some(by) = frozen(tier, kind, name, params) else {
                        continue;
                    };
                    let kind = kind.name();
                    let what = match by {
                        FrozenBy::Tier => format!("the {kind} `{name}` of the kernel tier"),
                        FrozenBy::Frozen => format!("the {kind} `{name}`, frozen by train.toml"),
                        FrozenBy::Trainable => {
                            format!("the {kind} `{name}`, not trainable by train.toml")
                        }
                    };
                    return Ok(Err(Rejected::Frozen(what)));
                }
            }
        }
        Ok(Ok(()))
    }
}
