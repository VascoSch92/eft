---
title: Start
---

![The eft axolotl](assets/logo.svg){ .face }

# eft

eft is a personal agent that works in your terminal. You talk to it, it reads
and changes files and runs commands, and it asks you before it does something
that could matter.

Two things make it different:

- **The agent is a git repository.** Its settings and its plugins are in
  `~/.eft/source`, and each commit is a version you can go back to.
- **Everything is logged.** Each message, tool call and answer is in a log
  that you can read, check and go on from.

## Install

There is no release yet: you build it from its source. You need
[git](https://git-scm.com) and [rustup](https://rustup.rs), which installs
the right Rust by itself.

```sh
git clone https://github.com/VascoSch92/eft
cd eft
plugins/build.sh
cargo install --path crates/eft --locked
```

Build the plugins first, as above: eft carries them inside it.

## Make your agent

### With OpenAI

```sh
eft init
eft secret set openai
```

`eft secret set` asks for your API key and does not show it. To use another
model of theirs, add `--model NAME` to `eft init`.

### With another provider

Any server that speaks OpenAI's chat completions works. Give its full URL:

```sh
eft init --model NAME --url https://example.com/v1/chat/completions
eft secret set openai
```

The key's secret is called `openai` here too. That is only a name.

### With a model on your machine

```sh
eft init --model llama3.2 --url http://localhost:11434/v1/chat/completions
```

It needs no key.

## Start a conversation

```sh
cd ~/code/app
eft
```

Type what you want and press `Enter`. To skip the screen and go straight to
the chat, use `eft run`:

```sh
eft run 'Why does the build fail?'
```

Next: [what is on the screen](screen.md), and
[what the agent may do without asking](permissions.md).

## After an update

Install the new eft as above, then bring its plugins into your agent:

```sh
eft bump
```
