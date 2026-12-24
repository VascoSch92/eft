# Chat

You chat in a box at the bottom of the terminal, either from the screen of
`eft` or with `eft run`. Type `/` to see the commands, or `/help` for all the
keys.

## Commands

| Command | What it does |
|---|---|
| `/permissions` | choose what runs without asking: `ask`, `edits` or `all` |
| `/rename The date parser` | name this conversation |
| `/clear` | start a new conversation in the same folder |
| `/help` | show the keys |
| `/exit` | leave eft |

## Keys

| Key | What it does |
|---|---|
| `Enter` | send the message |
| `Ctrl-J` | start a new line |
| `↑` `↓` | go through the messages you sent |
| `Ctrl-C` | stop the turn; a second one leaves at once |
| `Ctrl-O` | open or close the last tool calls |
| `PgUp` `PgDn` | scroll, as the mouse wheel does |
| `←` on an empty box | go back to the screen, if you came from there |
| `Ctrl-D` on an empty box | leave the chat |

A click on a line of tool calls opens or closes it. A drag selects text and
copies it.

## While it works

The seconds are counted just above the box. You can keep typing: what you send
waits, and is sent when the turn ends.

A turn also ends when it has spent its [budget](settings.md#limits-of-a-turn).

## When it asks

Before some calls, the box becomes a question that shows what would happen: the
command, or the lines that change. `y` is yes, and `n` or `Esc` is no. The
choice between them says yes to more than this one call. See
[Permissions and secrets](../harness/permissions.md).

## Go on later

Every conversation is kept. Open it from the screen, or by its id:

```sh
eft list
eft run --resume conv_01JE7Q
```

It goes on in the folder it started in.

## In a script

`-p` sends one message, prints the answer and exits:

```sh
eft run -p 'What does this repo do?'
```

It exits with `0` if the turn completed, `1` if it failed or ran out of
budget, and `3` if you stopped it.

Without a terminal nobody can answer a question: the turn waits until its time
is up, 5 minutes if you did not change it, and then the call is refused. So say
in advance what is fine, with `--allow edits` or `--allow all`.

`--json` prints [each event](../harness/log.md#in-a-script) as a line of JSON.
