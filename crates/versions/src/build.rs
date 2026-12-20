//! Builds a plugin from its crate.
//!
//! A plugin with no built file in a commit is a crate there, at
//! `plugins/<name>/`. It is built into a component against the commit's
//! `wit/`, by the compiler that the commit's `rust-toolchain.toml` pins.
//! Those three decide what is built, so the component is kept under their
//! hashes, and a crate is built once.
//!
//! Building runs `cargo`. Cargo runs the crate's build script and macros,
//! and those of every crate it depends on, as you and outside any sandbox,
//! and it fetches the crates that the crate's `Cargo.lock` names. A crate
//! is code that runs on your machine when you load a commit that binds it.

use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use types::Commit;

use crate::{Error, Versions, git};

/// What a crate is built with, besides its own files.
const WIT: &str = "wit";
const TOOLCHAIN: &str = "rust-toolchain.toml";

/// What plugins are built for.
const TARGET: &str = "wasm32-unknown-unknown";

/// Changes when the way a crate is built does, so that nothing built
/// another way is taken for what this way builds.
const RECIPE: &str = "eft build 1";

impl Versions {
    /// The component of the crate at `plugins/<name>/` in `commit`, or
    /// `None` if the commit has no such directory. It is built once and
    /// kept in `kept`.
    pub(crate) fn built(
        &self,
        commit: &Commit,
        name: &str,
        kept: &Path,
    ) -> Result<Option<Vec<u8>>, Error> {
        let path = format!("plugins/{name}");
        let Some(krate) = self.at(commit, &path)?.filter(|o| o.kind == "tree") else {
            return Ok(None);
        };
        let failed = |why: String| Error::Build(name.into(), why);
        let need = |path: &str, kind: &str| match self.at(commit, path)? {
            Some(o) if o.kind == kind => Ok(o),
            _ => Err(failed(format!(
                "the commit has no {path}, which a crate is built with"
            ))),
        };
        let (toolchain, wit) = (need(TOOLCHAIN, "blob")?, need(WIT, "tree")?);
        let key = format!("{RECIPE}\n{}\n{}\n{}", toolchain.id, wit.id, krate.id);
        let key = event_log::line_digest(key.as_bytes()).0;
        let file = kept.join(format!("{}.wasm", key.trim_start_matches("sha256:")));
        if let Ok(component) = fs::read(&file) {
            return Ok(Some(component));
        }

        let build = || -> Result<Vec<u8>, String> {
            // A new directory each time, so nothing built before is used.
            let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
            // Cargo names files by their real path.
            let root = fs::canonicalize(dir.path()).map_err(|e| e.to_string())?;
            write(&root.join(TOOLCHAIN), &toolchain.bytes)?;
            self.export(&wit.id, &root.join(WIT))?;
            self.export(&krate.id, &root.join(&path))?;
            let module = cargo(&root, &root.join(&path))?;
            let component = wit_component::ComponentEncoder::default()
                .validate(true)
                .module(&module)
                .and_then(|encoder| encoder.encode())
                .map_err(|e| format!("{e:#}"))?;
            // Written whole or not at all: another eft may be reading it.
            let keep = |e: std::io::Error| format!("{}: {e}", kept.display());
            fs::create_dir_all(kept).map_err(keep)?;
            let mut whole = tempfile::NamedTempFile::new_in(kept).map_err(keep)?;
            whole.write_all(&component).map_err(keep)?;
            whole.persist(&file).map_err(|e| keep(e.error))?;
            Ok(component)
        };
        build().map(Some).map_err(failed)
    }

    /// Writes the files of the directory `tree` under `into`.
    fn export(&self, tree: &str, into: &Path) -> Result<(), String> {
        let out = git(&self.git_dir)
            .args(["ls-tree", "-r", "-z", tree])
            .output()
            .map_err(|e| format!("git: {e}"))?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            return Err(format!("git ls-tree: {}", said.trim()));
        }
        // `<mode> <kind> <hash>\t<path>`, each ended by a NUL.
        for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let entry = String::from_utf8_lossy(entry);
            let (head, path) = entry.split_once('\t').unwrap_or((&entry, ""));
            let mut words = head.split(' ');
            let (mode, hash) = (words.next(), words.nth(1));
            // A link could name any file of yours, and so could `..`.
            let file = matches!(mode, Some("100644" | "100755"));
            let inside = |c| matches!(c, Component::Normal(_));
            let (true, true, Some(hash)) = (file, Path::new(path).components().all(inside), hash)
            else {
                return Err(format!("{path} is not a plain file"));
            };
            let bytes = match self.object(hash).map_err(|e| e.to_string())? {
                Some(file) => file.bytes,
                None => return Err(format!("{path} is not in the source")),
            };
            write(&into.join(path), &bytes)?;
        }
        Ok(())
    }
}

/// Writes a file and the directories above it.
fn write(file: &Path, bytes: &[u8]) -> Result<(), String> {
    let wrote = fs::create_dir_all(file.parent().expect("a file in a directory"))
        .and_then(|()| fs::write(file, bytes));
    wrote.map_err(|e| format!("{}: {e}", file.display()))
}

/// Builds the crate at `krate`, which is under `root`, and returns its
/// module.
fn cargo(root: &Path, krate: &Path) -> Result<Vec<u8>, String> {
    let mut cargo = Command::new("cargo");
    // The commit decides the build, not what a cargo that runs eft set:
    // `RUSTUP_TOOLCHAIN` would be the compiler in place of the pinned one.
    for (name, _) in std::env::vars_os() {
        let n = name.to_string_lossy();
        let homes = n == "CARGO_HOME" || n == "RUSTUP_HOME";
        if !homes && (n.starts_with("CARGO") || n.starts_with("RUST")) {
            cargo.env_remove(&name);
        }
    }
    // As `plugins/build.sh`: no path of this machine in what is built.
    // The flags are separated by 0x1f, so a path may contain spaces.
    let mut flags = format!("--remap-path-prefix={}=/source", root.display());
    let home = std::env::var_os("CARGO_HOME").map(PathBuf::from);
    let home = home.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cargo")));
    if let Some(home) = home {
        flags += &format!("\x1f--remap-path-prefix={}=/cargo", home.display());
    }
    let target = root.join("target");
    let out = cargo
        .args(["build", "--release", "--locked", "--target", TARGET])
        .arg("--target-dir")
        .arg(&target)
        .current_dir(krate)
        .env("CARGO_ENCODED_RUSTFLAGS", flags)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cargo: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    // The crate chose its name, so its module is the one file built.
    let built = target.join(TARGET).join("release");
    let files = fs::read_dir(&built).map_err(|e| format!("{}: {e}", built.display()))?;
    let mut modules = files
        .filter_map(|f| Some(f.ok()?.path()))
        .filter(|f| f.extension().is_some_and(|x| x == "wasm"));
    match (modules.next(), modules.next()) {
        (Some(module), None) => fs::read(&module).map_err(|e| e.to_string()),
        _ => Err("the crate does not build one .wasm file: \
                  it needs crate-type = [\"cdylib\"]"
            .into()),
    }
}
