//! What eft ships for the agent's source: the default plugins, each as its
//! crate, and what a crate is built with. `eft init` writes them into a new
//! source. eft also has the component that each crate builds into, so a
//! source that holds a default plugin as it is here needs no compiler.

use versions::{Files, Shipped};

/// A default plugin: its name, its crate, and the component that the crate
/// builds into.
pub type Plugin = (&'static str, Files<'static>, &'static [u8]);

/// The default plugins, if `plugins/build.sh` had built them when eft was
/// built, and none was changed since. See `build.rs`.
pub const PLUGINS: Option<&[Plugin]> = include!(concat!(env!("OUT_DIR"), "/plugins.rs"));

/// The default plugin that builds the messages, as `eft init` binds it.
pub const MESSAGES: &str = "context-basic";

/// `wit/` of the source: the interfaces a plugin fills.
pub const WIT: Files<'static> = &[
    ("agent.wit", include_bytes!("../../../wit/agent.wit")),
    ("tasks.wit", include_bytes!("../../../wit/tasks.wit")),
    ("train.wit", include_bytes!("../../../wit/train.wit")),
    ("types.wit", include_bytes!("../../../wit/types.wit")),
];

/// `rust-toolchain.toml` of the source: the compiler that builds a crate.
pub const TOOLCHAIN: &[u8] = include_bytes!("../../../rust-toolchain.toml");

/// The default plugins, as crates that are built already.
pub(crate) fn built() -> Vec<Shipped<'static>> {
    let built = |(_, krate, component): &Plugin| Shipped {
        toolchain: TOOLCHAIN,
        wit: WIT,
        krate,
        component,
    };
    PLUGINS.unwrap_or_default().iter().map(built).collect()
}
