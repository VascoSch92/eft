# The log

A conversation *is* its log: a file with one event per line, in the order things
happened. The screen, the context of the model and the answer to "why did it do
that?" are all made from it.

```sh
eft log show conv_01JE7Q      # the events
eft log tail conv_01JE7Q      # and each new one as it comes
eft log verify conv_01JE7Q    # check that nobody changed it
```

`eft list` has the ids.

## What you can count on

- **It is written first.** A call is in the log before it runs, and its result
  right after. A crash can't hide what happened.
- **It only grows.** No line is ever changed. Each holds the hash of the line
  before it, so a line that was edited shows up in `eft log verify`.
- **Only the core writes it.** Plugins can read it, and nothing more.
- **Everything the model saw is there.** Each request can be built again.

## Where it is

Everything is on your machine, in `~/.eft/store`:

| Folder | What is there |
|---|---|
| `conversations` | the log of each conversation |
| `blobs` | what the logs refer to: messages, arguments and outputs |
| `snapshots.git` | the files each conversation started from |

The logs are plain text, and are not encrypted. To delete a conversation with
all it holds, press `D` in the [Archive](../tui/screen.md#archive).

## In a script

`--json` gives each event as one line of JSON:

```sh
eft run -p 'What does this repo do?' --json    # as they happen
eft log show conv_01JE7Q --json                # from the log, at any time
```

If you only want the answer, `eft run -p` without `--json` prints just that.

```json
{
  "v": 1,
  "seq": 13,
  "ts": "2026-12-24T21:10:55.561Z",
  "conversation": "conv_1MAMY9150CKRWPP6",
  "kind": "call.declared",
  "call": "2.1.1",
  "by": {"kernel": true},
  "body": {"tool": "shell", "claims": {"reads": [], "writes": ["workspace:*"], "risk": "destructive"}, "args": {"blob": "sha256:1126…", "size": 32}},
  "prev": "sha256:6668…"
}
```

| Field | What it is |
|---|---|
| `v` | the version of the format |
| `seq` | its number, from 1 and without gaps, so you can go on from where you stopped |
| `ts` | when, in UTC |
| `kind` | what happened; it says what is in `body` |
| `call` | the call it is about, if any |
| `by` | who made it: the core, or a plugin by its name and hash |
| `prev` | the hash of the line before it |

Skip a kind or a field that you don't know: new ones may come.

The kinds are [in the API](../api/events.md#body). A text is not in the event,
which has only its hash and its size. `--inline-blobs` puts the first 200 bytes
of each text in:

```sh
eft log show conv_01JE7Q --json --inline-blobs
```

With [jq](https://jqlang.org), the commands the agent wanted to run:

```sh
eft log show conv_01JE7Q --json --inline-blobs --kind call.proposed |
  jq -r 'select(.body.tool == "shell").body.args.text'
```

How many tokens a conversation used:

```sh
eft log show conv_01JE7Q --json --kind model.response,model.answer |
  jq -s 'map(.body.tokens.in + .body.tokens.out) | add'
```
