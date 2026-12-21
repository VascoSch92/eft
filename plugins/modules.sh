#!/bin/sh
# Builds the module of every plugin for wasm32-unknown-unknown, in target/.
# Each plugin is a crate of its own, built as `cargo` in
# crates/versions/src/build.rs builds a crate of the agent's source: with
# the same flags, without what your shell set for cargo, and with the paths
# of this machine remapped to the same names. So a module doesn't depend
# on where it is built, or by whom. The toolchain is pinned in
# rust-toolchain.toml.
set -eu
cd "$(dirname "$0")"
plugins="$(pwd -P)"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
# The source decides the build, not your shell.
unset RUSTUP_TOOLCHAIN RUSTFLAGS CARGO_INCREMENTAL
set="$(env | sed -n -E 's/^((RUSTC|CARGO_BUILD_|CARGO_PROFILE_|CARGO_TARGET_)[A-Za-z0-9_]*)=.*/\1/p')"
for name in $set; do
  unset "$name"
done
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
