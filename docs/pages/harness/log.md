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
