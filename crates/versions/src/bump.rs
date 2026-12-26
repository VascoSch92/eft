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
use toml_edit::{Array, DocumentMut, RawString, Value};
use types::Commit;

use crate::gate::{MAIN, brief, plain, said};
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
    /// The plugins that are bound no more, each with why, in one line.
    pub unbound: Vec<(String, String)>,
}

/// Whether a build failed because the compiler refused a crate, and not
/// because it could not run. Cargo ends then with a line as
/// ``error: could not compile `mine` (lib) due to 2 previous errors``.
fn refused(said: &str) -> bool {
    let compiler =
        |line: &str| line.starts_with("error: could not compile") && line.contains(" due to ");
    said.lines().any(compiler)
}

/// `eft.toml` without the plugins of `failed`, each with the slot that it
/// fails in. The slot for the messages gets `messages`. The rest stays as
/// it was written, with its comments.
fn unbind(text: &str, failed: &[(&str, &String)], messages: &str) -> Result<String, Error> {
    let invalid = |e: toml_edit::TomlError| Error::Manifest(e.to_string());
    let mut all: DocumentMut = text.parse().map_err(invalid)?;
    let plugins = &mut all["plugins"];
    if failed.iter().any(|(slot, _)| *slot == "messages")
        && let Some(bound) = plugins["messages"].as_value_mut()
    {
        // The comment on its line stays.
        let decor = bound.decor().clone();
        *bound = messages.into();
        *bound.decor_mut() = decor;
    }
    for slot in ["context", "policies", "tools", "models"] {
        let gone = |name: &str| failed.iter().any(|(s, n)| *s == slot && *n == name);
        if let Some(names) = plugins[slot].as_array_mut() {
            take_out(names, gone);
        }
    }
    Ok(all.to_string())
}

/// Takes the names that are `gone` out of a list, each with the comment
/// on its line. To `toml_edit` the comment after a name is in front of
/// the next name, or at the end of the list.
pub(crate) fn take_out(names: &mut Array, gone: impl Fn(&str) -> bool) {
    let text = |raw: Option<&RawString>| {
        raw.and_then(RawString::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let mut at = 0;
    while at < names.len() {
        if !names.get(at).and_then(Value::as_str).is_some_and(&gone) {
            at += 1;
            continue;
        }
        // In front of the name: the comment of the name before it, and
        // where its own line starts.
        let before = text(names.remove(at).decor().prefix());
        let Some(next) = names.get_mut(at) else {
            let after = text(Some(names.trailing()));
            let kept = match before.split_once('\n') {
                Some((kept, _)) => format!("{kept}\n"),
                None if after.contains('\n') => "\n".into(),
                None => String::new(),
            };
            let rest = after.split_once('\n').map_or(&after[..], |(_, rest)| rest);
            names.set_trailing(format!("{kept}{rest}"));
            continue;
        };
        let after = text(next.decor().prefix());
        let front = match (before.split_once('\n'), after.split_once('\n')) {
            (Some((kept, _)), Some((_, starts))) => format!("{kept}\n{starts}"),
            _ => before,
        };
        next.decor_mut().set_prefix(front);
    }
}

/// An index of its own, so that neither the files of the source nor what
/// is staged there are touched.
pub(crate) struct Index<'a> {
    versions: &'a Versions,
    file: PathBuf,
}

impl<'a> Index<'a> {
    /// An empty one, for `what`.
    pub(crate) fn new(versions: &'a Versions, what: &str) -> Index<'a> {
        let file = format!("{what}.{}", std::process::id());
        let file = versions.git_dir.join(file);
        Index { versions, file }
    }

    /// Fills it with what is in `commit`.
    pub(crate) fn read(&self, commit: &Commit) -> Result<(), Error> {
        let mut read = self.git();
        read.args(["read-tree", &commit.0]);
        said(read, "read-tree").map(drop)
    }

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
    pub(crate) fn add(&self, path: &str, bytes: &[u8]) -> Result<(), Error> {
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
        add.args(["update-index", "--add", "--replace", "--cacheinfo"])
            .arg(format!("100644,{object},{path}"));
        said(add, "update-index").map(drop)
    }

    /// The tree of what is in it.
    pub(crate) fn tree(&self) -> Result<String, Error> {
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
        let index = Index::new(self, "bump");
        index.read(&base)?;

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
        // Each slot that a plugin fails in, and each such plugin once.
        let mut failed: Vec<(&str, &String)> = Vec::new();
        let mut unbound: Vec<(String, String)> = Vec::new();
        for (slot, name) in bound {
            if ours(name) || failed.contains(&(slot, name)) {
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
            let why = match loads {
                Ok(()) => continue,
                // What was built is not what its slot holds, or the
                // compiler refused it.
                Err(why @ Error::Plugin(..)) => why.to_string(),
                Err(Error::Build(_, said)) if refused(&said) => said,
                // Anything else may be this machine's and not the
                // plugin's, as a cargo that is not there. Nothing is
                // taken then: a policy is not unbound on a guess.
                Err(Error::Build(name, said)) => return Err(Error::Build(name, plain(&said))),
                Err(e) => return Err(e),
            };
            let why = plain(brief(&why));
            if *name == manifest.model.adapter {
                let why = format!(
                    "the model's adapter `{name}` does not work with what {} ships, and \
                     only you choose another: {why}",
                    upstream.by
                );
                return Err(Error::Source(why));
            }
            failed.push((slot, name));
            if !unbound.iter().any(|(n, _)| n == name) {
                unbound.push((name.clone(), why));
            }
        }

        let commit = if unbound.is_empty() {
            first
        } else {
            let text = self.read(&first, "eft.toml")?;
            let text = unbind(&String::from_utf8_lossy(&text), &failed, upstream.messages)?;
            index.add("eft.toml", text.as_bytes())?;
            let mut said = took;
            for (name, why) in &unbound {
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
    pub(crate) fn commit(
        &self,
        tree: &str,
        parent: &Commit,
        message: &str,
    ) -> Result<Commit, Error> {
        let mut commit = git(&self.git_dir);
        commit
            .args(["-c", "user.name=eft", "-c", "user.email=eft@localhost"])
            .args(["commit-tree", tree, "-p", &parent.0, "-m", message]);
        Ok(Commit(said(commit, "commit-tree")?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_crate_that_the_compiler_refused_no_longer_builds() {
        let said = "   Compiling mine v0.1.0 (/source/plugins/mine)\nerror[E0433]: failed to resolve\n\
                    error: could not compile `mine` (lib) due to 1 previous error";
        assert!(refused(said));
        // The machine's: no cargo, no network, a compiler that was stopped.
        assert!(!refused("cargo: No such file or directory (os error 2)"));
        assert!(!refused(
            "error: failed to get `wit-bindgen` as a dependency of package `mine`"
        ));
        let stopped = "error: could not compile `mine` (lib)\n\nCaused by:\n  process didn't exit successfully";
        assert!(!refused(stopped));
    }

    #[test]
    fn a_plugin_is_taken_out_of_its_slot_and_the_rest_stays_as_written() {
        let text = "# yours\n[plugins]\nmessages = \"mine\"   # the chat\ncontext = []\n\
                    policies = [\n  \"policy-base\", # base\n  \"guard\", # mine too\n]\n\
                    tools = [\"guard\", \"tool-fs\", \"tool-shell\"] # all\nmodels = [\"model-http\"]\n";
        let (mine, guard, fs) = (
            "mine".to_string(),
            "guard".to_string(),
            "tool-fs".to_string(),
        );
        // Nothing failed: nothing changes.
        assert_eq!(unbind(text, &[], "context-basic").unwrap(), text);
        // The slot for the messages gets eft's, and keeps its comment. A
        // name goes with the comment on its line, and from the slot it
        // fails in only.
        let failed = [("messages", &mine), ("policies", &guard), ("tools", &fs)];
        let left = "# yours\n[plugins]\nmessages = \"context-basic\"   # the chat\ncontext = []\n\
                    policies = [\n  \"policy-base\", # base\n]\n\
                    tools = [\"guard\", \"tool-shell\"] # all\nmodels = [\"model-http\"]\n";
        assert_eq!(unbind(text, &failed, "context-basic").unwrap(), left);
        // The first of a list, the one in the middle, and all of them.
        let list = |names: &str, gone: &[&str]| {
            let gone: Vec<String> = gone.iter().map(|n| n.to_string()).collect();
            let failed: Vec<_> = gone.iter().map(|n| ("tools", n)).collect();
            let text = format!("[plugins]\ntools = {names}\n");
            let left = unbind(&text, &failed, "").unwrap();
            left.strip_prefix("[plugins]\ntools = ")
                .unwrap()
                .trim_end()
                .to_string()
        };
        assert_eq!(list("[\"a\", \"b\", \"c\"]", &["a"]), "[\"b\", \"c\"]");
        assert_eq!(list("[\"a\", \"b\", \"c\"]", &["b"]), "[\"a\", \"c\"]");
        assert_eq!(list("[\"a\", \"b\", \"c\"]", &["a", "b", "c"]), "[]");
        let lines = "[\n  \"a\", # one\n  \"b\", # two\n  \"c\", # three\n]";
        assert_eq!(
            list(lines, &["a"]),
            "[\n  \"b\", # two\n  \"c\", # three\n]"
        );
        assert_eq!(
            list(lines, &["b"]),
            "[\n  \"a\", # one\n  \"c\", # three\n]"
        );
        assert_eq!(list(lines, &["c"]), "[\n  \"a\", # one\n  \"b\", # two\n]");
        // In one line, as `plugins = { … }` and as `plugins.tools`.
        let inline = "plugins = { messages = \"mine\", tools = [\"tool-fs\"] }\n";
        let left = unbind(inline, &failed, "context-basic").unwrap();
        assert_eq!(
            left,
            "plugins = { messages = \"context-basic\", tools = [] }\n"
        );
        let dotted = "plugins.messages = \"mine\"\nplugins.tools = [\"tool-fs\"]\n";
        let left = unbind(dotted, &failed, "context-basic").unwrap();
        assert_eq!(
            left,
            "plugins.messages = \"context-basic\"\nplugins.tools = []\n"
        );
    }
}
