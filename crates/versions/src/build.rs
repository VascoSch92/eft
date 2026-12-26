//! Builds a plugin from its crate.
//!
//! A plugin with no built file in a commit is a crate there, at
//! `plugins/<name>/`. It is built into a component against the commit's
//! `wit/`, by the compiler that the commit's `rust-toolchain.toml` pins.
//! Those three decide what is built, so the component is kept under their
//! hashes, and a crate is built once. A crate that eft ships is not built
//! at all while the three are as eft ships them: eft has its component.
//!
//! Building runs `cargo`, twice. First it fetches the crates that the
//! crate's `Cargo.lock` names. Then it builds, and that runs the crate's
//! build script and macros, and those of every crate it depends on. Both
//! are held to the directory of the build by [`gateway::confine`]: they
//! read the system's files and the compiler, and write nowhere else. Only
//! the fetch has the network, and no code of the crate runs in it: a
//! crate with a `.cargo` of its own, which could name a program for cargo
//! to run there, is not built. Each build has a cargo home of its own in
//! its directory, so nothing that one build wrote is read by another, and
//! none of your environment: your cargo's configuration is not read.
//! What a build leaves is then read without following a link.
//!
//! That holds on macOS, with the Command Line Tools, and on Linux. On a
//! Linux whose kernel can't hold a build, a crate is not built. Elsewhere
//! there is no sandbox yet, and a build runs as you: a crate is then code
//! that runs on your machine when you load a commit that binds it.
//!
//! One thing outside the commit can still change what is built, and is no
//! part of the hash: a compiler that is not rustup's, which does not read
//! the pin. A file is written without its executable bit.

use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use gateway::confine::{Reach, confined};
use types::Commit;

use crate::{Error, Object, Versions, git};

/// What a crate is built with, besides its own files.
const WIT: &str = "wit";
const TOOLCHAIN: &str = "rust-toolchain.toml";

/// What plugins are built for.
const TARGET: &str = "wasm32-unknown-unknown";

/// Changes when the way a crate is built does, so that nothing built
/// another way is taken for what this way builds.
const RECIPE: &str = "eft build 2";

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
    /// `plugins/<name>`, or `validators/<name>`.
    path: String,
    toolchain: Object,
    /// The hashes of the directories `wit/` and `path`.
    wit: String,
    krate: String,
    /// The file in `kept`, named by the hash of the three.
    file: PathBuf,
}

impl Versions {
    /// The component of `krate`, the directory `path` of `commit`, as
    /// `plugins/<name>`. It is built once and kept in `kept`, unless it is one of
    /// `shipped`, which is kept as it is.
    pub(crate) fn built(
        &self,
        commit: &Commit,
        path: &str,
        krate: &Object,
        kept: &Path,
        shipped: &[Shipped<'_>],
    ) -> Result<Vec<u8>, Error> {
        let r = self.recipe(commit, path, krate, kept)?;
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
        build().map_err(|why| Error::Build(named(path), why))
    }

    /// Builds `krate`, the directory `path` of `commit`, anew,
    /// and keeps its component. `false` if the crate does not build into
    /// one file: the build is not what is kept for it or, with nothing
    /// kept, two builds differ. What is kept is then left as it was.
    pub(crate) fn rebuilt(
        &self,
        commit: &Commit,
        path: &str,
        krate: &Object,
        kept: &Path,
    ) -> Result<bool, Error> {
        let r = self.recipe(commit, path, krate, kept)?;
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
        build().map_err(|why| Error::Build(named(path), why))
    }

    /// What `krate`, the directory `path` of `commit`, is built from.
    fn recipe(
        &self,
        commit: &Commit,
        path: &str,
        krate: &Object,
        kept: &Path,
    ) -> Result<Recipe, Error> {
        let need = |needed: &str, kind: &str| match self.at(commit, needed)? {
            Some(o) if o.kind == kind => Ok(o),
            _ => Err(Error::Build(
                named(path),
                format!("the commit has no {needed}, which a crate is built with"),
            )),
        };
        let (toolchain, wit) = (need(TOOLCHAIN, "blob")?, need(WIT, "tree")?);
        let key = format!("{RECIPE}\n{}\n{}\n{}", toolchain.id, wit.id, krate.id);
        let key = event_log::line_digest(key.as_bytes()).0;
        Ok(Recipe {
            path: path.into(),
            toolchain,
            wit: wit.id,
            krate: krate.id.clone(),
            file: kept.join(format!("{}.wasm", key.trim_start_matches("sha256:"))),
        })
    }

    /// The files of the directory `tree`, each with its path in it.
    pub(crate) fn files(&self, tree: &str) -> Result<Vec<(String, Vec<u8>)>, String> {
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

/// The name of the crate at `path`: `mine` for `plugins/mine`. A validator
/// is named by its path.
fn named(path: &str) -> String {
    path.strip_prefix("plugins/").unwrap_or(path).into()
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
    // reads the `Cargo.toml` of the directories above it, and anyone may
    // write that of `/tmp`.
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
    // Cargo would read it as its configuration, and run a program that it
    // names when it fetches. The file system says whether the crate has
    // one: on some, `.Cargo` is it too.
    if fs::symlink_metadata(root.join(&r.path).join(".cargo")).is_ok() {
        return Err("the crate has a `.cargo` of its own: \
                    how cargo is set up is not a crate's to say"
            .into());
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

/// Where the compiler that `root` pins is. This runs as you: it is your
/// rustup, which reads the pin of the directory it is run in, and gets
/// the compiler if you don't have it.
fn sysroot(root: &Path) -> Result<PathBuf, String> {
    let out = Command::new("rustc")
        .args(["--print", "sysroot"])
        // The commit decides the compiler, not a cargo that runs eft.
        .env_remove("RUSTUP_TOOLCHAIN")
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("rustc: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let sysroot = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    fs::canonicalize(&sysroot).map_err(|e| format!("{}: {e}", sysroot.display()))
}

/// Builds the crate at `krate`, which is under `root`, and returns its
/// module.
fn cargo(root: &Path, krate: &Path) -> Result<Vec<u8>, String> {
    gateway::confine::check().map_err(|why| {
        format!("{why}. A plugin that is as eft ships it is not built, and still works")
    })?;
    let sysroot = sysroot(root)?;
    let bin = sysroot.join("bin");
    // What cargo and the programs it runs keep is kept in `root`.
    let (home, tmp) = (root.join("home"), root.join("tmp"));
    for dir in [&home, &tmp] {
        fs::create_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // It is the cargo beside the pinned compiler, and no pin in the crate
    // is read. It gets none of your environment: a variable may hold a
    // secret, and may change what is built.
    let run = |network: bool, args: &[&str], with: &[(&str, &OsStr)]| -> Result<Output, String> {
        let reach = Reach {
            read: &[&sysroot],
            write: &[root],
            network,
        };
        let program = bin.join("cargo");
        let mut cargo = match confined(&reach, &program)? {
            Some(held) => held,
            // No sandbox on this system yet: it runs as you.
            None => {
                let mut plain = Command::new(program);
                plain.env_clear();
                plain
            }
        };
        // What it says is read and kept, not shown as it comes: no
        // colours.
        cargo.args(args).args(["--locked", "--color", "never"]);
        cargo.arg("--manifest-path").arg(krate.join("Cargo.toml"));
        cargo.env("HOME", &home).env("TMPDIR", &tmp);
        let path = std::env::join_paths([bin.as_path(), "/usr/bin".as_ref(), "/bin".as_ref()]);
        cargo.env("PATH", path.map_err(|e| e.to_string())?);
        // Your proxy stays: without it the fetch may reach nothing.
        let proxy = ["http_proxy", "https_proxy", "all_proxy", "no_proxy"];
        for name in proxy.iter().flat_map(|n| [n.to_string(), n.to_uppercase()]) {
            if let (true, Some(to)) = (network, std::env::var_os(&name)) {
                cargo.env(name, to);
            }
        }
        cargo.envs(with.iter().copied());
        // Cargo looks for its configuration in the directory it runs in
        // and in each above it. Yours is above the crate, where a held
        // cargo sees it, may not read it, and stops.
        let out = cargo.current_dir("/").stdin(Stdio::null()).output();
        let out = out.map_err(|e| format!("cargo: {e}"))?;
        match out.status.success() {
            true => Ok(out),
            false => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        }
    };
    run(true, &["fetch"], &[])?;

    // As `plugins/build.sh`: no path of this machine in what is built.
    // The flags are separated by 0x1f, so a path may contain spaces. The
    // last one that fits a path is the one taken.
    let flags = format!(
        "--remap-path-prefix={}=/source\x1f--remap-path-prefix={}=/cargo",
        root.display(),
        home.join(".cargo").display()
    );
    let target = root.join("target");
    // The library only: a program in the crate is built under the
    // library's name, and takes its place.
    let build = [
        "build",
        "--lib",
        "--release",
        "--offline",
        "--target",
        TARGET,
    ];
    let with = [
        ("CARGO_ENCODED_RUSTFLAGS", flags.as_ref()),
        ("CARGO_TARGET_DIR", target.as_ref()),
    ];
    run(false, &build, &with)?;
    // The crate chose its name, so its module is the one file built. A
    // build may leave a link there that leads out of `root`: it is not
    // followed, and is no file.
    let files = gateway::files_in(root, &["target", TARGET, "release"]);
    let files = files.map_err(|e| format!("{}: {e}", target.display()))?;
    let wasm = |name: &OsStr| Path::new(name).extension().is_some_and(|x| x == "wasm");
    let mut modules = files.into_iter().filter(|(name, _)| wasm(name));
    match (modules.next(), modules.next()) {
        (Some((_, mut file)), None) => {
            let mut module = Vec::new();
            let read = file.read_to_end(&mut module);
            read.map(|_| module).map_err(|e| e.to_string())
        }
        _ => Err("the crate does not build one .wasm file: \
                  it needs crate-type = [\"cdylib\"]"
            .into()),
    }
}
