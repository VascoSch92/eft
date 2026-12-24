# Rust

The crate `harness` is the agent without a screen. `eft` itself is built on it,
so your program can do what `eft run` does.

It is not on crates.io. Clone eft beside your project, not in it, build the
plugins, and name the crates by their path:

```sh
git clone https://github.com/VascoSch92/eft
eft/plugins/build.sh
```

```toml
[dependencies]
harness = { path = "../eft/crates/harness" }
event-log = { path = "../eft/crates/event-log" }
types = { path = "../eft/crates/types" }
serde_json = "1"
```

It uses the agent in `~/.eft/source`, so run `eft init` first.

## An example

This sends one message and prints the answer. It is
[`crates/harness/examples/chat.rs`](https://github.com/VascoSch92/eft/blob/main/crates/harness/examples/chat.rs).

```rust
--8<-- "crates/harness/examples/chat.rs:9"
```

## `Harness`

One version of the agent, with its plugins loaded.

| Function | What it does |
|---|---|
| `Harness::load(source, version, secrets)` | loads a commit of the source, or the one that runs for `None` |
| `start(spec)` | starts a conversation in a folder |
| `resume(id)` | goes on with one |
| `replay(id)` | how this version's policies would decide a past conversation; nothing runs |
| `version()`, `model()`, `store()` | what was loaded |

`ConversationSpec::new(folder)` uses the agent's budget. Set its `budget` for
another.

## `Conversation`

A handle on one conversation. Its turns run on a thread of their own, so these
return at once:

| Function | What it does |
|---|---|
| `send(text)` | sends a message; it opens the next turn |
| `steer(text)` | says something to the turn that runs, at its next step |
| `answer(call, answer)` | answers a question: `Allow`, `Deny` or `Edit` with other arguments |
| `allow(level)` | what runs without asking from now on: `Ask`, `Edits` or `All` |
| `stop()` | stops the turn |
| `subscribe(from)` | each [event](events.md) from a number on, the old ones first |
| `watch()` | only the changes of its state |
| `stream(call)` | what a call puts out while it runs |
| `blob(ref)` | a text that an event refers to |
| `failure()` | why its thread stopped, if it did |

Dropping the handle stops the turn that runs. The conversation is its log, so it
stays, and `resume` goes on with it. Only one program at a time can run a
conversation.

`cargo doc --open -p harness` has all of it.
