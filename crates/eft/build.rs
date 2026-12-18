//! Embeds the default plugins for `eft init`: the components that
//! `plugins/build.sh` left in `plugins/target/components/`. Without them eft
//! still builds, and `eft init` says how to get them.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// The default plugins, by name. Each is built as `<name>.wasm`, with `_`
/// for `-`.
const NAMES: [&str; 6] = [
    "context-basic",
    "policy-base",
    "tool-fs",
    "tool-shell",
    "model-http",
    "model-responses",
];

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let built = manifest.join("../../plugins/target/components");

    // Build again when the components change. A path that doesn't exist
    // would build again every time, so watch the nearest one that does.
    let mut watch: &Path = &built;
    while !watch.exists() {
        watch = watch.parent().unwrap();
    }
    println!("cargo::rerun-if-changed={}", watch.display());

    let files: Vec<PathBuf> = NAMES
        .iter()
        .map(|n| built.join(format!("{}.wasm", n.replace('-', "_"))))
        .collect();
    let code = if files.iter().all(|f| f.is_file()) {
        let entries: String = NAMES
            .iter()
            .zip(&files)
            .map(|(name, file)| {
                let file = fs::canonicalize(file).unwrap();
                format!(
                    "({name:?}, include_bytes!({:?})),\n",
                    file.to_str().unwrap()
                )
            })
            .collect();
        format!("{{\nconst P: &[(&str, &[u8])] = &[\n{entries}];\nSome(P)\n}}")
    } else {
        "None".to_string()
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("plugins.rs");
    fs::write(out, code).unwrap();
}
