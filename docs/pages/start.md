# Get started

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

Next: [what is on the screen](tui/screen.md), and
[what the agent may do without asking](harness/permissions.md).

## After an update

Install the new eft as above, then bring its plugins into your agent:

```sh
eft bump
```

A plugin that is new in eft comes along but is not turned on. Add it to its list
in `~/.eft/source/eft.toml`, for example `"tool-fetch"` to `tools` or
`"context-agents-md"` to `context`, and commit.
