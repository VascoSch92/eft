#!/bin/sh
# Builds the module of every plugin for wasm32-unknown-unknown, in target/.
# Each plugin is a crate of its own, built as `versions` builds a crate of
# the agent's source: with the same flags, and with the paths of this
# machine remapped to the same names, so that a module doesn't depend on
# where it is built. The toolchain is pinned in rust-toolchain.toml.
set -eu
cd "$(dirname "$0")"
plugins="$(pwd -P)"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
# Flags separated by 0x1f, so a path may contain spaces. Of two prefixes
# that match a path, rustc takes the later one.
flags="$(printf '%s\037%s\037%s' \
  "--remap-path-prefix=$(dirname "$plugins")=/source" \
  "--remap-path-prefix=$plugins/target=/source/target" \
  "--remap-path-prefix=$cargo_home=/cargo")"
for crate in */Cargo.toml; do
  (cd "${crate%/*}" && CARGO_ENCODED_RUSTFLAGS="$flags" cargo build \
    --lib --release --locked --target wasm32-unknown-unknown --target-dir ../target)
done
