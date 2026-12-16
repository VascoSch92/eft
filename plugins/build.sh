#!/bin/sh
# Builds every plugin for wasm32-unknown-unknown and wraps each one as a
# component in target/components/. The toolchain is pinned in
# rust-toolchain.toml and wasm-tools in CI. The source and cargo home paths
# are remapped, so the artifacts don't depend on where they are.
set -eu
cd "$(dirname "$0")"
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
# Flags separated by 0x1f, so a path may contain spaces.
CARGO_ENCODED_RUSTFLAGS="$(printf '%s\037%s' "--remap-path-prefix=$cargo_home=/cargo" "--remap-path-prefix=$PWD=/plugins")"
export CARGO_ENCODED_RUSTFLAGS
cargo build --release --target wasm32-unknown-unknown --locked --target-dir target
mkdir -p target/components
for core in target/wasm32-unknown-unknown/release/*.wasm; do
  wasm-tools component new "$core" -o "target/components/$(basename "$core")"
done
