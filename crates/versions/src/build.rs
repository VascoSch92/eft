//! Builds a plugin from its crate.
//!
//! A plugin with no built file in a commit is a crate there, at
//! `plugins/<name>/`. It is built into a component against the commit's
//! `wit/`, by the compiler that the commit's `rust-toolchain.toml` pins.
//! Those three decide what is built, so the component is kept under their
//! hashes, and a crate is built once. A crate that eft ships is not built
//! at all while the three are as eft ships them: eft has its component.
//!
//! Building runs `cargo`. Cargo runs the crate's build script and macros,
//! and those of every crate it depends on, as you and outside any sandbox,
//! and it fetches the crates that the crate's `Cargo.lock` names. A crate
//! is code that runs on your machine when you load a commit that binds it.
//!
//! Two things outside the commit can still change what is built, and are
//! no part of the hash: your cargo's own configuration, and a cargo that
//! is not rustup's, which does not read the pin. A file is written without
//! its executable bit.

use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use types::Commit;

use crate::{Error, Object, Versions, git};

/// What a crate is built with, besides its own files.
const WIT: &str = "wit";
const TOOLCHAIN: &str = "rust-toolchain.toml";

/// What plugins are built for.
const TARGET: &str = "wasm32-unknown-unknown";

/// Changes when the way a crate is built does, so that nothing built
/// another way is taken for what this way builds.
const RECIPE: &str = "eft build 1";

/// The start of the name of a directory that a crate is built in.
const BUILD: &str = ".build-";

/// No build takes this long: a directory this old is of a build that was
/// stopped.
const STOPPED: Duration = Duration::from_secs(24 * 60 * 60);

/// The files of a directory: the path of each in it, and its bytes.
pub type Files<'a> = &'a [(&'a str, &'a [u8])];

/// A crate that is built already, as eft ships its default plugins.
pub struct Shipped<'a> {
    /// What it was built with: `rust-toolchain.toml` and `wit/`.
    pub toolchain: &'a [u8],
    pub wit: Files<'a>,
    /// The crate.
    pub krate: Files<'a>,
    /// What the three build into.
    pub component: &'a [u8],
}

/// The component that `module` is wrapped as: what `cargo` built of a
/// plugin's crate. `plugins/build.sh` wraps eft's own plugins with it, so
/// that eft ships what a build here gives.
pub fn component(module: &[u8]) -> Result<Vec<u8>, String> {
    wit_component::ComponentEncoder::default()
        .validate(true)
        .module(module)
        .and_then(|encoder| encoder.encode())
        .map_err(|e| format!("{e:#}"))
}

/// What a crate of a commit is built from, and where its component is
/// kept.
struct Recipe {
    /// `plugins/<name>`.
    path: String,
    toolchain: Object,
    /// The hashes of the directories `wit/` and `plugins/<name>/`.
    wit: String,
    krate: String,
    /// The file in `kept`, named by the hash of the three.
    file: PathBuf,
}

impl Versions {
    /// The component of `krate`, the directory `plugins/<name>/` of
    /// `commit`. It is built once and kept in `kept`, unless it is one of
    /// `shipped`, which is kept as it is.
    pub(crate) fn built(
        &self,
        commit: &Commit,
        name: &str,
        krate: &Object,
        kept: &Path,
        shipped: &[Shipped<'_>],
    ) -> Result<Vec<u8>, Error> {
        let r = self.recipe(commit, name, krate, kept)?;
        if let Ok(component) = fs::read(&r.file) {
            return Ok(component);
        }
        let build = || -> Result<Vec<u8>, String> {
            let (wit, krate) = (self.files(&r.wit)?, self.files(&r.krate)?);
            let ready = shipped.iter().find(|s| {
                s.toolchain == r.toolchain.bytes && same(&wit, s.wit) && same(&krate, s.krate)
            });
            let component = match ready {
                Some(shipped) => shipped.component.to_vec(),
                None => compile(&r, &wit, &krate, kept)?,
            };
            keep(kept, &r.file, &component)?;
            Ok(component)
        };
        build().map_err(|why| Error::Build(name.into(), why))
    }

    /// Builds `krate`, the directory `plugins/<name>/` of `commit`, anew,
    /// and keeps its component. `false` if the crate does not build into
    /// one file: the build is not what is kept for it or, with nothing
    /// kept, two builds differ. What is kept is then left as it was.
    pub(crate) fn rebuilt(
        &self,
        commit: &Commit,
        name: &str,
        krate: &Object,
        kept: &Path,
    ) -> Result<bool, Error> {
        let r = self.recipe(commit, name, krate, kept)?;
        let build = || -> Result<bool, String> {
            let (wit, krate) = (self.files(&r.wit)?, self.files(&r.krate)?);
            let new = compile(&r, &wit, &krate, kept)?;
            let other = match fs::read(&r.file) {
                Ok(kept) => kept,
                Err(_) => compile(&r, &wit, &krate, kept)?,
            };
            if new != other {
                return Ok(false);
            }
            keep(kept, &r.file, &new)?;
            Ok(true)
        };
        build().map_err(|why| Error::Build(name.into(), why))
    }

    /// What `krate`, the directory `plugins/<name>/` of `commit`, is built
    /// from.
    fn recipe(
        &self,
        commit: &Commit,
        name: &str,
        krate: &Object,
        kept: &Path,
    ) -> Result<Recipe, Error> {
        let need = |path: &str, kind: &str| match self.at(commit, path)? {
            Some(o) if o.kind == kind => Ok(o),
            _ => Err(Error::Build(
                name.into(),
                format!("the commit has no {path}, which a crate is built with"),
            )),
        };
        let (toolchain, wit) = (need(TOOLCHAIN, "blob")?, need(WIT, "tree")?);
        let key = format!("{RECIPE}\n{}\n{}\n{}", toolchain.id, wit.id, krate.id);
        let key = event_log::line_digest(key.as_bytes()).0;
        Ok(Recipe {
            path: format!("plugins/{name}"),
            toolchain,
            wit: wit.id,
            krate: krate.id.clone(),
            file: kept.join(format!("{}.wasm", key.trim_start_matches("sha256:"))),
        })
    }

    /// The files of the directory `tree`, each with its path in it.
    fn files(&self, tree: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
        let out = git(&self.git_dir)
            .args(["ls-tree", "-r", "-z", tree])
            .output()
            .map_err(|e| format!("git: {e}"))?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            return Err(format!("git ls-tree: {}", said.trim()));
        }
        let mut files = Vec::new();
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
            files.push((path.to_string(), bytes));
        }
        Ok(files)
    }
}

/// Whether the files of a commit are those that eft ships, no more and no
/// fewer.
fn same(files: &[(String, Vec<u8>)], shipped: Files<'_>) -> bool {
    let has = |(path, bytes): &(&str, &[u8])| files.iter().any(|(p, b)| p == path && b == bytes);
    files.len() == shipped.len() && shipped.iter().all(has)
}

/// Builds a crate from its files in a new directory in `kept`, and returns
/// its component. Nothing that was built before is used.
fn compile(
    r: &Recipe,
    wit: &[(String, Vec<u8>)],
    krate: &[(String, Vec<u8>)],
    kept: &Path,
) -> Result<Vec<u8>, String> {
    let keep = |e: std::io::Error| format!("{}: {e}", kept.display());
    fs::create_dir_all(kept).map_err(keep)?;
    sweep(kept);
    // It is in `kept`, not where the system keeps temporary files: cargo
    // reads the `.cargo/config.toml` and the `Cargo.toml` of every
    // directory above it, and anyone may write those of `/tmp`.
    let dir = tempfile::Builder::new().prefix(BUILD).tempdir_in(kept);
    let dir = dir.map_err(keep)?;
    // Cargo names files by their real path.
    let root = fs::canonicalize(dir.path()).map_err(keep)?;
    write(&root.join(TOOLCHAIN), &r.toolchain.bytes)?;
    for (file, bytes) in wit {
        write(&root.join(WIT).join(file), bytes)?;
    }
    for (file, bytes) in krate {
        write(&root.join(&r.path).join(file), bytes)?;
    }
    component(&cargo(&root, &root.join(&r.path))?)
}

/// Keeps `component` as `file` in `kept`. It is written whole or not at
/// all: another eft may be reading it, and the machine may stop.
fn keep(kept: &Path, file: &Path, component: &[u8]) -> Result<(), String> {
    let keep = |e: std::io::Error| format!("{}: {e}", kept.display());
    fs::create_dir_all(kept).map_err(keep)?;
    let mut whole = tempfile::NamedTempFile::new_in(kept).map_err(keep)?;
    whole.write_all(component).map_err(keep)?;
    whole.as_file().sync_all().map_err(keep)?;
    whole.persist(file).map_err(|e| keep(e.error))?;
    Ok(())
}

/// Removes from `kept` the directories of builds that were stopped.
fn sweep(kept: &Path) {
    let stopped = |dir: &fs::DirEntry| {
        let age = dir
            .metadata()
            .and_then(|m| m.modified())
            .map(|t| t.elapsed());
        dir.file_name().to_string_lossy().starts_with(BUILD)
            && matches!(age, Ok(Ok(age)) if age > STOPPED)
    };
    for dir in fs::read_dir(kept).into_iter().flatten().flatten() {
        if stopped(&dir) {
            let _ = fs::remove_dir_all(dir.path());
        }
    }
}

/// Writes a new file and the directories above it. A file that is there
/// already is another of the commit that this file system gives the same
/// name, as `A.rs` and `a.rs`: neither is written over the other.
fn write(file: &Path, bytes: &[u8]) -> Result<(), String> {
    let wrote = fs::create_dir_all(file.parent().expect("a file in a directory"))
        .and_then(|()| fs::File::create_new(file))
        .and_then(|mut new| new.write_all(bytes));
    wrote.map_err(|e| format!("{}: {e}", file.display()))
}

/// Builds the crate at `krate`, which is under `root`, and returns its
/// module.
fn cargo(root: &Path, krate: &Path) -> Result<Vec<u8>, String> {
    let mut cargo = Command::new("cargo");
    // The commit decides the build, not what a cargo that runs eft set:
    // `RUSTUP_TOOLCHAIN` would be the compiler in place of the pinned one.
    // Your proxy and your registries stay.
    let decides = |n: &str| {
        let starts = ["RUSTC", "CARGO_BUILD_", "CARGO_PROFILE_", "CARGO_TARGET_"];
        matches!(n, "RUSTUP_TOOLCHAIN" | "RUSTFLAGS" | "CARGO_INCREMENTAL")
            || starts.iter().any(|s| n.starts_with(s))
    };
    for (name, _) in std::env::vars_os() {
        if decides(&name.to_string_lossy()) {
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
        // The library only: a program in the crate is built under the
        // library's name, and takes its place.
        .args(["build", "--lib", "--release", "--locked"])
        // What it says is read and kept, not shown as it comes: no
        // colours, whatever `CARGO_TERM_COLOR` asks for.
        .args(["--color", "never"])
        .args(["--target", TARGET, "--target-dir"])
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
