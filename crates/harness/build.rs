//! Embeds the default plugins: the crate of each, as `eft init` writes it
//! into the agent's source, and the component that `plugins/build.sh` built
//! of it in `plugins/target/components/`. Without the components eft still
//! builds, and `eft init` says how to get them.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The default plugins, by name. Each is built as `<name>.wasm`, with `_`
/// for `-`.
const NAMES: &[&str] = &[
    "context-agents-md",
    "context-basic",
    "context-skills",
    "policy-base",
    "tool-agent",
    "tool-fetch",
    "tool-fs",
    "tool-mcp",
    "tool-shell",
    "model-http",
    "model-responses",
    "attrib-trace",
    "search-policy",
    "resolve-first",
    "grade-tests",
    "task-original",
    "env-snapshot",
    "verify-tests",
    "sample-failures",
];

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let repo = fs::canonicalize(manifest.join("../..")).unwrap();
    let plugins = repo.join("plugins");
    let built = plugins.join("target/components");

    // Build again when the components change. A path that doesn't exist
    // would build again every time, so watch the nearest one that does.
    let mut watch: &Path = &built;
    while !watch.exists() {
        watch = watch.parent().unwrap();
    }
    println!("cargo::rerun-if-changed={}", watch.display());

    // What a component was built from: its crate, and what every crate is
    // built with. `plugins/build.sh` leaves `began` when it starts, so a
    // source that changed since, or a build that did not finish, is seen:
    // eft would ship a crate with what the crate does not build into.
    let with = [repo.join("wit"), repo.join("rust-toolchain.toml")];
    let began = changed(&built.join("began"));
    let mut entries = String::new();
    let mut whole = began.is_some();
    for name in NAMES {
        let krate = plugins.join(name);
        let mut files: Vec<PathBuf> = ["Cargo.toml", "Cargo.lock"]
            .map(|file| krate.join(file))
            .into();
        // A plugin that trains the agent has none: it is in no slot of
        // `eft.toml`, and no candidate changes it.
        files.extend(Some(krate.join("plugin.toml")).filter(|file| file.exists()));
        below(&krate.join("src"), &mut files);
        files.sort();
        let component = built.join(format!("{}.wasm", name.replace('-', "_")));
        // The directory too: a file may be added to it.
        for from in files.iter().chain(&with).chain([&krate.join("src")]) {
            println!("cargo::rerun-if-changed={}", from.display());
        }
        let newer = |from: &PathBuf| changed(from) > began;
        if changed(&component) < began || files.iter().chain(&with).any(newer) {
            whole = false;
            continue;
        }
        let files: String = files
            .iter()
            .map(|file| {
                let path = file.strip_prefix(&krate).unwrap().to_str().unwrap();
                format!(
                    "({:?}, include_bytes!({file:?})), ",
                    path.replace('\\', "/")
                )
            })
            .collect();
        entries += &format!("({name:?}, &[{files}], include_bytes!({component:?})),\n");
    }
    let code = if whole {
        format!("{{\nconst P: &[Plugin] = &[\n{entries}];\nSome(P)\n}}")
    } else {
        if began.is_some() {
            println!(
                "cargo::warning=the plugins changed since plugins/build.sh built them, \
                 or it did not finish: run it again"
            );
        }
        "None".to_string()
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("plugins.rs");
    fs::write(out, code).unwrap();
}

/// Adds the files below `dir` to `files`. One whose name starts with a
/// dot is none of the crate: it is what a Finder or an editor left.
fn below(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry.path() {
            _ if entry.file_name().to_string_lossy().starts_with('.') => {}
            path if path.is_dir() => below(&path, files),
            path => files.push(path),
        }
    }
}

/// When `path` last changed: for a directory, when a file below it did.
/// `None` if there is no `path`.
fn changed(path: &Path) -> Option<SystemTime> {
    if path.is_dir() {
        let mut files = Vec::new();
        below(path, &mut files);
        return files.iter().filter_map(|f| changed(f)).max();
    }
    fs::metadata(path).and_then(|m| m.modified()).ok()
}
