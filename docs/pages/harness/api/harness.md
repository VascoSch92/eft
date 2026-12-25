# Harness

One version of the agent, with its plugins and settings loaded. It takes
three things:

```rust
use std::sync::Arc;
use harness::{FileSecrets, Harness};

let source = harness::default_source().ok_or("HOME is not set")?;
let secrets = harness::default_secrets().ok_or("HOME is not set")?;
let secrets = Arc::new(FileSecrets::open(&secrets)?);
let agent = Harness::load(&source, None, secrets)?;
```

- **The source:** the agent's git repository, `~/.eft/source` by default.
- **The version:** a commit of it, or `None` for the one that runs now.
- **The secrets:** where the model's key is. See [below](#your-own-secrets).

Two versions side by side are two `Harness` values.

## Functions

| Function | What it does |
|---|---|
| `start(spec)` | starts a [conversation](conversation.md) |
| `resume(id)` | gives a handle on one that exists |
| `replay(id)` | how the policies of this version would decide its calls; nothing runs |
| `version()` | the commit that was loaded |
| `model()` | the model, as `eft.toml` sets it |
| `allow()` | the [permissions](conversation.md#answer-its-questions) that `eft.toml` sets for a new conversation; it is for you to pass them on |
| `store()` | the folder with the logs |

## Start in a folder

`ConversationSpec` says where the agent works, and what a turn may spend:

```rust
use harness::ConversationSpec;
use kernel::Budget;

let mut spec = ConversationSpec::new("/home/me/code/app");
spec.budget = Some(Budget {
    model_calls: 10,
    tokens: 100_000,
    wall_ms: 60_000,
    cost_micro_usd: Budget::UNLIMITED,
});
let chat = agent.start(spec)?;
```

Without a `budget`, it is that of `eft.toml`. `Budget` is in the crate `kernel`,
at `../eft/crates/kernel`.

## Your own secrets

`FileSecrets` reads `~/.eft/secrets.toml`. To take the keys from somewhere else,
write the trait `Secrets` of the crate `gateway`:

```rust
use gateway::{Secret, Secrets};

struct FromEnv;

impl Secrets for FromEnv {
    fn resolve(&self, name: &str) -> Option<Secret> {
        std::env::var(name.to_uppercase()).ok().map(Secret::new)
    }
}
```

`name` is what `eft.toml` calls the secret, such as `openai`.

## Errors

What fails gives a `harness::Error`. These are the ones to expect:

| Error | Why |
|---|---|
| `Source`, `Manifest` | the source or its `eft.toml` can't be read |
| `Build`, `Plugin` | a plugin was not built, or does not load |
| `Workspace` | the folder is not one |
| `NotFound` | no conversation has this id |
| `Leased` | another program runs this conversation |
| `NotAsking` | the call does not wait for an answer |
