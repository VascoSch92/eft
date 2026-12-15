# eft

eft — a personal, self-improving, plugin-based agent harness.

The design lives in the architecture repo:
[VascoSch92/agent-framework-architecture](https://github.com/VascoSch92/agent-framework-architecture).

## Layout

- `crates/` — the native Rust workspace (`eft-types`, `eft-kernel`, `eft-log`,
  `eft-gateway`, `eft-host`, `eft-loop`, `eft-versions`, and `eft`, the library and CLI).
- `wit/` — the WIT contract between kernel and plugins, copied from the architecture repo.
- `plugins/` — plugins, a separate workspace built for `wasm32-unknown-unknown`.

## Build

The toolchain is pinned in `rust-toolchain.toml`; rustup installs it on first use.

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p eft
```

Plugins need [`wasm-tools`](https://github.com/bytecodealliance/wasm-tools):

```sh
cd plugins
cargo build --release --target wasm32-unknown-unknown
wasm-tools component new target/wasm32-unknown-unknown/release/hello.wasm -o target/hello.component.wasm
wasm-tools validate target/hello.component.wasm
```
