# Plugin API

A plugin is a Rust crate that fills one **world**: what it has to give, and
what it may call. The worlds are written in
[WIT](https://component-model.bytecodealliance.org/design/wit.html), and your
agent has them in `~/.eft/source/wit/`. [Write a plugin](plugins.md#write-a-plugin)
goes through one from start to end.

## The worlds

| World | You write | You may call |
|---|---|---|
| `policy` | `vote_on(proposal) -> vote` | the log |
| `tool` | `spec()`, `declare(args) -> claims`, `invoke(args, grant) -> output` | the log, the gateway and the model |
| `projection` | `files() -> paths`, `view(at, budget_tokens) -> text` | the log |
| `messages` | `build(at, budget_tokens, system) -> messages` | the log |
| `model-adapter` | `encode(request)`, `decode(response)`, `piece(events)` | nothing |

`wit/agent.wit` has more worlds, such as `driver` and `verifier`. eft does not
load those yet. The worlds of training are in
`wit/train.wit` and `wit/tasks.wit`.

Name the world of your plugin at the top of its `src/lib.rs`:

```rust
wit_bindgen::generate!({ path: "../../wit", world: "harness:api/policy" });
```

## Projection

`files` names the files of the workspace that `view` needs, 16 at most, such as
`AGENTS.md`. eft reads each once in a conversation and logs it, and `view` finds
it in the log. It returns an empty list if it needs none.

## Policy

It gets a **proposal** and gives a **vote**:

| Of the proposal | What it is |
|---|---|
| `call` | the id of the call |
| `tool` | the tool, such as `shell` or `fs` |
| `args` | its arguments, as JSON text |
| `claims` | what the tool said it touches |

A vote is `Vote::Cast((decision, reason))`, with `Decision::Allow`, `Ask` or
`Deny`, or it is `Vote::Abstain`, which leaves the call to the others.

## Tool

- `spec` gives its name, what it does and the JSON schema of its arguments. The
  model reads these.
- `declare` says what a call with these arguments would touch. It does nothing
  yet.
- `invoke` does it, with the **grant** that the core made for this call.

### Claims

A claim lists the keys that a call `reads` and `writes`, and its `risk`:
`read-only`, `reversible` or `destructive`.

| Key | What it is |
|---|---|
| `file:/abs/a.py` | one file |
| `dir:/abs/src/` | a folder and what is below it |
| `workspace:*` | the whole workspace; a command needs it, in `writes` |
| `host:api.example.com` | the network, to one host, in `reads` |
| `secret:NAME` | one of your secrets, in `reads` |

### The gateway

Each function takes the grant, and fails with `not-granted` if the claims don't
cover it:

| Function | What it does |
|---|---|
| `read_file` | reads a file, and gives its version |
| `write_file` | writes one, and fails if it changed since the version you read |
| `list_dir` | lists a folder |
| `search_text` | finds a text in the files below a folder |
| `exec` | runs a command, with your secrets as variables if you name them |
| `fetch` | sends an HTTP request |

### The model

A tool that reads a lot and gives back little can ask the model that you set,
with `side_model::ask(grant, instructions, text)`. The model sees only these two
texts, not the conversation. It counts in the budget of the turn.

## The log

Every world but `model-adapter` can read [the events](log.md) of its
conversation, and only those:

| Function | What it does |
|---|---|
| `head()` | the number of the last event |
| `read(start, limit)` | the events from `start` on |
| `blob(hash, max_bytes)` | the start of a text that an event refers to |
| `blob_range(hash, start, max_bytes)` | a part of it |

## Limits

A call to a plugin has a limit on its time, its memory and its work. When it
goes over one, or crashes, a policy counts as a no, and any other call fails.
