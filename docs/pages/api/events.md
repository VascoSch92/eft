# Events

All that happens in a conversation is an event, one line of JSON. You get them
in two ways:

```sh
eft run -p 'What does this repo do?' --json    # as they happen
eft log show conv_01JE7Q --json                # from the log, at any time
```

If you only want the answer, `eft run -p` without `--json` prints just that.

## One event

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

## The kinds

| Kind | What happened |
|---|---|
| `conversation.started` | the conversation began, in this folder |
| `conversation.state` | it runs, waits for your answer or ended |
| `input.user` | you sent a message |
| `input.allow` | you changed what runs without asking |
| `model.response` | the model replied; `tokens` says what it cost |
| `model.request` | a tool asked the model something, such as `fetch` about a page |
| `model.answer` | the model answered that tool; it has `tokens` too |
| `model.retry` | the model's server failed, and is asked again |
| `call.proposed` | the model asked for a call |
| `call.declared` | the tool said what the call touches |
| `call.vote` | a policy voted |
| `call.state` | the call moved on, for example to `Asking` or `Refused` |
| `call.result` | the call ended, with its output |
| `turn.ended` | the turn ended: `Completed`, `BudgetExhausted`, `StoppedByYou` or `Failed` |

The agent's own request to the model is a call too, whose tool is `model`. The schema of each
kind, with a few rarer ones, is in
[`schema/events/`](https://github.com/VascoSch92/eft/tree/main/schema/events).

## Texts

A text, such as a message or an output, is not in the event. The event has its
hash and its size, and the text is a **blob** beside the log. `--inline-blobs`
puts the first 200 bytes of each text in:

```sh
eft log show conv_01JE7Q --json --inline-blobs
```

## Examples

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
