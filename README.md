# eft

eft — a personal, self-improving, plugin-based agent harness.

The design lives in the architecture repo:
[VascoSch92/agent-framework-architecture](https://github.com/VascoSch92/agent-framework-architecture).

## Layout

- `crates/` — the native Rust workspace (`types`, `kernel`, `event-log`,
  `gateway`, `host`, `agent-loop`, `versions`, which reads the agent's
  source at a commit and builds the plugins that are crates there, `tui`,
  the input box of `eft run`, and `eft`, the library and CLI).
- `wit/` — the WIT contract between kernel and plugins, copied from the architecture repo.
- `RULES.md` — the rules that comments cite by a code, such as L2.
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
plugins/build.sh
```

It builds every plugin and wraps each one as a component in
`plugins/target/components/`.
