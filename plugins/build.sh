#!/bin/sh
# Builds every plugin and wraps each one as a component in
# target/components/. A plugin is built and wrapped as `versions` builds a
# crate of the agent's source, so what eft ships for a plugin is what the
# source that it writes builds into.
set -eu
cd "$(dirname "$0")"
plugins="$(pwd -P)"
# When this build began. eft embeds a plugin's source with its component,
# and only if the source did not change since.
mkdir -p target/components
: > target/components/began
./modules.sh
# Wrapped by the code that wraps a crate of the agent's source. It is run
# from the repository's root: .cargo/config.toml here is for the plugins.
(cd .. && cargo run --quiet --locked -p versions --example component -- \
  "$plugins/target/wasm32-unknown-unknown/release" "$plugins/target/components")
