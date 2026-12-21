//! Wraps each module of a directory as a component, as a crate of the
//! agent's source is wrapped when it is built. `plugins/build.sh` runs it
//! on eft's own plugins.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [modules, components] = &args[..] else {
        eprintln!("usage: component MODULES COMPONENTS");
        return ExitCode::FAILURE;
    };
    match wrap(modules, components) {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("component: {why}");
            ExitCode::FAILURE
        }
    }
}

/// Wraps every `.wasm` file of `modules` into a file of that name in
/// `components`.
fn wrap(modules: &Path, components: &Path) -> Result<(), String> {
    let at = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    fs::create_dir_all(components).map_err(|e| at(components, e))?;
    for file in fs::read_dir(modules).map_err(|e| at(modules, e))? {
        let file = file.map_err(|e| at(modules, e))?.path();
        if file.extension().is_some_and(|x| x == "wasm") {
            let module = fs::read(&file).map_err(|e| at(&file, e))?;
            let component =
                versions::component(&module).map_err(|why| format!("{}: {why}", file.display()))?;
            let into = components.join(file.file_name().expect("a file has a name"));
            fs::write(&into, component).map_err(|e| at(&into, e))?;
        }
    }
    Ok(())
}
