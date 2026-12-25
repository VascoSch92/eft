# Permissions and secrets

## How a call is decided

1. **The tool declares** what the call would read and write.
2. **Each policy votes:** yes, ask or no. The strictest vote wins.
3. **You answer**, if the result is *ask*.
4. **The gateway checks** what the tool really does. If it reads or writes a
   file it did not declare, that is refused. A command is the exception: see
   [below](#what-is-not-protected).

## What it asks about

With the policy that eft ships, the agent may do this without asking:

- call a tool that touches nothing,
- read files and folders inside the folder of the conversation.

eft itself reads the `AGENTS.md` of that folder, without a question.

It asks you about everything else: each change to a file, each command, each
web page, and each read outside that folder. It also asks before it reads a file
that often holds secrets, such as `.env`, `.ssh` or `*.pem`, wherever it is.

A question waits 5 minutes for you. With no answer, the call is refused. You
can change that time in the [settings](../tui/settings.md).

## Ask less

Each conversation has its own level. A new one starts with that of the
[settings](../tui/settings.md#questions). Change it with `/permissions` in the
chat, or start with `eft run --allow`:

| Level | What runs without asking |
|---|---|
| `ask` | only what the policy allows; this is the default |
| `edits` | also reading and writing files in the folder, but not those that often hold secrets |
| `all` | every call |

A conversation keeps its level when you go on with it later. No level
overrides a policy that says no: that call stays refused.

## What is not protected

!!! warning "Commands are not in a sandbox yet"

    A command you allow runs as you. It can read and change anything you can,
    in any folder, and that includes `~/.eft/secrets.toml` with your keys. Read
    a command before you say yes, and use `all` only where that is fine.

What the agent reads is sent to your model's provider. A web page is read by the
model apart from the conversation, and the agent gets only the answer to its
question. That answer can still repeat what a bad page says.

## Secrets

Your keys are in `~/.eft/secrets.toml`, as plain text that only your user can
read. eft refuses to use the file if others can.

```sh
eft secret set openai     # asks for the value, and does not show it
eft secret list           # the names, never the values
eft secret rm openai
```

`eft.toml` holds only the *name* of a secret, so your keys are never in the
agent's git history.

The agent can also run a command with one of your secrets, which it names and
never sees. The question shows the command, but not yet that it gets a secret.

## A policy of your own

A [plugin](plugins.md#write-a-plugin) can add a policy of your own. Since
the strictest vote wins, one more policy can only make the agent more careful.
A policy that crashes counts as a no.
