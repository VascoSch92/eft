# How it works

A harness is everything around the model: what the model sees, what it may do,
and when it stops. eft splits that in two:

- **Plugins** do the work. They build the context, talk to the model, run the
  tools and vote on each call. You can change them, and so can the agent.
- **The core** makes the decisions. It is the `eft` program itself, and no
  plugin can change it or go around it.

<div class="screen"><pre><code>           plugin         plugin         plugin        plugins         plugin
        ┌──────────┐   ┌──────────┐   ┌──────────┐   ┌──────────┐   ┌──────────┐
 <i class="gill">you</i> ──▶│ context  │─▶ │  model   │─▶ │   tool   │─▶ │ policies │─▶ │   tool   │
        │  built   │   │ replies  │   │ declares │   │   vote   │   │   runs   │
        └──────────┘   └──────────┘   └──────────┘   └──────────┘   └──────────┘
              ▲                                                           │
              └───────────────── again, until it answers ─────────────────┘
 <i class="skin">───────────────────────────────────────────────────────────────────────────────</i>
 <i class="skin">the core</i>   the order · the decision · the budget · the log</code></pre></div>

## Two rules

**The one who knows declares, the core decides, and the gateway enforces.** A
tool says what a call would read and write. That is only a claim, never a
permission. The core decides whether the call runs. Then the gateway, the only
way to files, commands and the network, checks each file the tool touches
against the claim. A tool that lied is stopped there. A
command is the exception: once it runs, eft
[can't hold it to its claim](permissions.md#what-is-not-protected) yet.

**Every check is in the core.** So there is one place to look, nothing can go
around it, and the agent can't edit it.

## What follows from them

- **When in doubt, it is stricter.** A call that doesn't say what it touches
  counts as touching everything. A policy that crashes counts as a no.
- **One more plugin never gives the agent more permission.** The strictest vote
  wins, so a new policy can only refuse more.
- **Everything can be looked at again.** Each decision is in [the log](log.md)
  with what it was based on.
- **Everything can be taken back.** The agent is a git commit, so each change
  is a [version](versions.md).

## Not there yet

eft is young. These parts are designed and not built:

- a sandbox for the commands the agent runs,
- several calls at the same time: today they run one after the other,
- subagents,
- a memory that lasts from one conversation to the next.
