//! What a search writes: a candidate that is a branch and no directory.
//! Its files go into git as they are, so nothing is written to your disk
//! but there, and no link in the source leads out of it.

use std::collections::BTreeMap;

use toml_edit::DocumentMut;
use types::{CandId, Commit, PluginKind};

use crate::bump::Index;
use crate::gate::{BRANCH, said};
use crate::{Error, Manifest, Versions, git};

/// The list in `[plugins]` of `eft.toml` that a new plugin of `kind` goes
/// into. The messages and the model's adapter have none: one plugin has
/// the slot, and it is taken.
fn slot(kind: PluginKind) -> Option<&'static str> {
    match kind {
        PluginKind::Policy => Some("policies"),
        PluginKind::Projection => Some("context"),
        PluginKind::Tool => Some("tools"),
        PluginKind::Messages | PluginKind::ModelAdapter => None,
    }
}

impl Versions {
    /// The one plugin whose crate differs between `main` and `commit`, and
    /// its kind by the `plugin.toml` there. `None` if there is not one, or
    /// git no longer has the commits.
    pub fn changes(&self, main: &Commit, commit: &Commit) -> Option<(PluginKind, String)> {
        let crates = self.crates_changed(main, commit).ok()?;
        let mut crates = crates.into_iter();
        let (Some(name), None) = (crates.next(), crates.next()) else {
            return None;
        };
        let file = self.plugin_file(commit, &name).ok()??;
        Some((file.kind, name))
    }

    /// The files of the crate `plugins/<name>/` of `commit`, each with its
    /// path in the source.
    pub fn crate_files(
        &self,
        commit: &Commit,
        name: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, Error> {
        let path = format!("plugins/{name}");
        let Some(krate) = self.at(commit, &path)?.filter(|dir| dir.kind == "tree") else {
            return Err(Error::Source(format!("main has no crate {path}/")));
        };
        let files = self.files(&krate.id).map_err(Error::Source)?;
        let whole = |(file, bytes)| (format!("{path}/{file}"), bytes);
        Ok(files.into_iter().map(whole).collect())
    }

    /// Makes the candidate `id` one commit after `base` that writes `files`
    /// into the crate `plugins/<name>/`, and returns it. The rest of a crate
    /// that `base` has stays, and one that `base` does not bind is bound to
    /// the slot of its kind.
    pub fn learn(
        &self,
        id: &CandId,
        base: &Commit,
        (kind, name): (PluginKind, &str),
        files: &BTreeMap<String, String>,
        message: &str,
    ) -> Result<Commit, Error> {
        let branch = format!("refs/heads/{BRANCH}{}", id.0);
        let was = self.resolve(&branch)?;
        let index = Index::new(self, &format!("learn.{}", id.0));
        index.read(base)?;
        for (path, text) in files {
            index.add(&format!("plugins/{name}/{path}"), text.as_bytes())?;
        }
        let Manifest { plugins, model, .. } = self.manifest(base)?;
        let lists = [
            plugins.context,
            plugins.policies,
            plugins.tools,
            plugins.models,
        ];
        let single = [plugins.messages, model.adapter];
        if !lists
            .concat()
            .iter()
            .chain(&single)
            .any(|bound| bound == name)
        {
            let text = self.read(base, "eft.toml")?;
            let invalid = |e: String| Error::Manifest(e);
            let mut all: DocumentMut = String::from_utf8_lossy(&text)
                .parse()
                .map_err(|e: toml_edit::TomlError| invalid(e.to_string()))?;
            let names = slot(kind).and_then(|slot| all["plugins"][slot].as_array_mut());
            let names = names.ok_or_else(|| {
                invalid(format!(
                    "[plugins] has no list that takes a new {}",
                    kind.name()
                ))
            })?;
            names.push(name);
            index.add("eft.toml", all.to_string().as_bytes())?;
        }
        let tree = index.tree()?;
        // Submitted again as it is, it is the same commit.
        let mut has = git(&self.git_dir);
        has.args(["rev-parse", &format!("{}^{{tree}}", was.0)]);
        if said(has, "rev-parse")? == tree {
            return Ok(was);
        }
        let commit = self.commit(&tree, base, message)?;
        let mut update = git(&self.git_dir);
        update.args(["update-ref", &branch, &commit.0, &was.0]);
        said(update, "update-ref")?;
        Ok(commit)
    }
}
