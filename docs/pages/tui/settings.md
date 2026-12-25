# Settings

Press `s` on the screen of `eft`, or click `[⚙]`. Choose a value, press
`Enter`, type the new one and press `Enter` again.

Each change is saved in `~/.eft/source/eft.toml` as a git commit, so you can
[go back](../harness/versions.md#go-back). A chat that is open has it from its next turn.

You can type a number as `64000`, `64,000` or `64k`.

## The model

| Setting | In `eft.toml` | What it is |
|---|---|---|
| Model | `model.name` | the model's name at the provider |
| URL | `model.url` | the server; `https`, or `http` on this machine |
| Key | `model.key.secret` | the name of the [secret](../harness/permissions.md#secrets) that holds the key |
| Longest reply | `model.max_tokens` | the most tokens one reply may use, reasoning included |
| Context | `model.context_tokens` | the most tokens of the conversation sent with each request |

## Limits of a turn

A turn is all the agent does between your message and its answer. It stops
when it reaches one of these:

| Setting | In `eft.toml` | What it limits |
|---|---|---|
| Calls per turn | `budget.model_calls` | requests to the model |
| Tokens per turn | `budget.tokens` | tokens in and out; each request counts all it sends again |
| Time per turn | `budget.wall_ms` | time, with the wait for your answers |

Type `no limit` to take away the limit on tokens or time.

## Questions

| Setting | In `eft.toml` | What it is |
|---|---|---|
| Permissions | `allow` | what a new conversation may do [without asking](../harness/permissions.md#ask-less): `ask`, `edits` or `all` |
| Wait for you | `ask_ms` | how long a question waits before the call is refused |

## Only in the file

Some things are changed only by hand, in `~/.eft/source/eft.toml`:

- `[plugins]`: which plugins the agent has,
- `model.effort`: how hard the model reasons, such as `"high"`,
- `model.stream`: `false` if the server can't send a reply in pieces,
- `store`: where conversations are kept.

In the file, times are in milliseconds. eft reads the last commit, not the
file as it is, so commit your change:

```sh
cd ~/.eft/source
git commit -am "Reason harder"
```
