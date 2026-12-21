//! Taking a new eft into the source.
//!
//! What eft ships is upstream's: the compiler pin, `wit/` and the default
//! plugins. A new eft comes into the source as one commit on `main` that
//! replaces them (U2). `main` is never rebased, so every earlier commit
//! stays the one that ran.
//!
//! The commit does not wait on the gate, and not on the agent (U3). The
//! plugins that are not eft's are checked against what came: one that no
//! longer builds or loads is bound no more, in the same commit, and the
//! slot for the messages gets eft's own plugin back.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use host::Host;
use toml_edit::DocumentMut;
use types::Commit;

use crate::gate::{MAIN, said};
use crate::{Error, Files, Shipped, Versions, git};

/// What an eft ships for the source: what `eft init` writes, but for
/// `eft.toml`.
pub struct Upstream<'a> {
    /// Who ships it, as `eft 0.1.0`.
    pub by: &'a str,
    /// `rust-toolchain.toml`.
    pub toolchain: &'a [u8],
    pub wit: Files<'a>,
    /// The default plugins: the name of each, and its crate.
    pub plugins: &'a [(&'a str, Files<'a>)],
    /// The one of them that builds the messages.
    pub messages: &'a str,
}

/// What a bump did.
#[derive(Debug)]
pub struct Bumped {
    /// The commit that `main` is at now.
    pub commit: Commit,
    /// The plugins that are bound no more, each with why.
    pub unbound: Vec<(String, String)>,
}

/// An index of its own, so that neither the files of the source nor what
/// is staged there are touched.
struct Index<'a> {
    versions: &'a Versions,
    file: PathBuf,
}

impl Index<'_> {
    fn git(&self) -> Command {
        let mut git = self.versions.tree();
        git.env("GIT_INDEX_FILE", &self.file);
        git
    }

    /// Takes `paths` out, files and directories.
    fn remove(&self, paths: &[String]) -> Result<(), Error> {
        let mut rm = self.git();
        rm.args(["rm", "-r", "-q", "-f", "--cached", "--ignore-unmatch", "--"]);
        rm.args(paths);
        said(rm, "rm").map(drop)
    }

    /// Puts the file `path` in, with these bytes.
    fn add(&self, path: &str, bytes: &[u8]) -> Result<(), Error> {
        let failed = |e: std::io::Error| Error::Source(format!("git hash-object: {e}"));
        let mut hash = git(&self.versions.git_dir)
            .args(["hash-object", "-w", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(failed)?;
        let written = hash.stdin.take().expect("piped").write_all(bytes);
        let out = hash.wait_with_output().map_err(failed)?;
        written.map_err(failed)?;
        let object = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() || object.is_empty() {
            return Err(Error::Source(format!("git hash-object: {path}")));
        }
        let mut add = self.git();
        add.args(["update-index", "--add", "--cacheinfo"])
            .arg(format!("100644,{object},{path}"));
        said(add, "update-index").map(drop)
    }

    /// The tree of what is in it.
    fn tree(&self) -> Result<String, Error> {
        let mut write = self.git();
        write.arg("write-tree");
        said(write, "write-tree")
    }
}

impl Drop for Index<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

impl Versions {
    /// Takes what `upstream` ships into the source, as one commit on
    /// `main`: the compiler pin, `wit/` and the default plugins, each as
    /// its crate. A plugin that is not eft's and no longer builds or loads
    /// with them is bound no more. `None` if the source has it all.
    ///
    /// Fails, and moves nothing, if the model's adapter is such a plugin:
    /// `[model]` is yours. And if what would be left does not load.
    pub fn bump(
        &self,
        upstream: &Upstream<'_>,
        host: &Host,
        kept: &Path,
        shipped: &[Shipped<'_>],
    ) -> Result<Option<Bumped>, Error> {
        let base = self.resolve(MAIN)?;
        let index = Index {
            versions: self,
            file: self.git_dir.join(format!("bump.{}", std::process::id())),
        };
        let mut read = index.git();
        read.args(["read-tree", &base.0]);
        said(read, "read-tree")?;

        // Upstream's paths, as upstream has them now.
        let mut gone = vec!["rust-toolchain.toml".to_string(), "wit".to_string()];
        for (name, _) in upstream.plugins {
            gone.push(format!("plugins/{name}"));
            // The crate takes the place of a file that was built from it.
            gone.push(format!("plugins/{name}.wasm"));
        }
        index.remove(&gone)?;
        index.add("rust-toolchain.toml", upstream.toolchain)?;
        for (path, bytes) in upstream.wit {
            index.add(&format!("wit/{path}"), bytes)?;
        }
        for (name, krate) in upstream.plugins {
            for (path, bytes) in *krate {
                index.add(&format!("plugins/{name}/{path}"), bytes)?;
            }
        }
        let tree = index.tree()?;
        let mut had = git(&self.git_dir);
        had.args(["rev-parse", &format!("{}^{{tree}}", base.0)]);
        if said(had, "rev-parse")? == tree {
            return Ok(None);
        }
        let took = format!("Take what {} ships", upstream.by);
        let first = self.commit(&tree, &base, &took)?;

        // What is not eft's, against what came (U3).
        let manifest = self.manifest(&first)?;
        let slots = &manifest.plugins;
        let ours = |name: &str| upstream.plugins.iter().any(|(n, _)| *n == name);
        let mut bound: Vec<(&str, &String)> = vec![("messages", &slots.messages)];
        bound.extend(slots.context.iter().map(|n| ("context", n)));
        bound.extend(slots.policies.iter().map(|n| ("policies", n)));
        bound.extend(slots.tools.iter().map(|n| ("tools", n)));
        bound.extend(slots.models.iter().map(|n| ("models", n)));
        let mut unbound: Vec<(String, String)> = Vec::new();
        for (slot, name) in bound {
            if ours(name) || unbound.iter().any(|(n, _)| n == name) {
                continue;
            }
            let loads = self.plugin(&first, name, kept, shipped).and_then(|(_, b)| {
                let loaded = match slot {
                    "messages" => host.messages(&b).map(drop),
                    "context" => host.projection(&b).map(drop),
                    "policies" => host.policy(&b).map(drop),
                    "tools" => host.tool(&b).map(drop),
                    _ => host.model_adapter(&b).map(drop),
                };
                loaded.map_err(|e| Error::Plugin(name.clone(), e))
            });
            let Err(why) = loads else {
                continue;
            };
            if *name == manifest.model.adapter {
                let why = format!(
                    "the model's adapter `{name}` does not work with what {} ships, and \
                     only you choose another: {why}",
                    upstream.by
                );
                return Err(Error::Source(why));
            }
            unbound.push((name.clone(), why.to_string()));
        }

        let commit = if unbound.is_empty() {
            first
        } else {
            let text = self.read(&first, "eft.toml")?;
            let text = String::from_utf8_lossy(&text);
            let invalid = |e: toml_edit::TomlError| Error::Manifest(e.to_string());
            let mut all: DocumentMut = text.parse().map_err(invalid)?;
            let gone = |name: &str| unbound.iter().any(|(n, _)| n == name);
            if gone(&slots.messages) {
                all["plugins"]["messages"] = toml_edit::value(upstream.messages);
            }
            for slot in ["context", "policies", "tools", "models"] {
                if let Some(names) = all["plugins"][slot].as_array_mut() {
                    names.retain(|name| !name.as_str().is_some_and(gone));
                }
            }
            index.add("eft.toml", all.to_string().as_bytes())?;
            let mut said = took;
            for (name, why) in &unbound {
                let why = why.lines().next().unwrap_or_default();
                said.push_str(&format!("\n\nUnbound `{name}`: {why}"));
            }
            self.commit(&index.tree()?, &base, &said)?
        };
        // What is left loads, and a loop can start with it.
        let loaded = self.plugins(&commit, host, kept, shipped)?;
        let adapter = self.manifest(&commit)?.model.adapter;
        if let Err(e) = loaded.check(&adapter) {
            return Err(Error::Source(format!(
                "with what {} ships: {e}",
                upstream.by
            )));
        }
        if !self.land(&commit, &base)? {
            let why = "main moved while eft looked at what it ships: run it again";
            return Err(Error::Source(why.into()));
        }
        Ok(Some(Bumped { commit, unbound }))
    }

    /// A commit of `tree` after `parent`, by eft.
    fn commit(&self, tree: &str, parent: &Commit, message: &str) -> Result<Commit, Error> {
        let mut commit = git(&self.git_dir);
        commit
            .args(["-c", "user.name=eft", "-c", "user.email=eft@localhost"])
            .args(["commit-tree", tree, "-p", &parent.0, "-m", message]);
        Ok(Commit(said(commit, "commit-tree")?))
    }
}
