---
title: What eft is
---

![The eft axolotl](assets/logo.svg){ .face }

# eft

eft is a personal agent that works in your terminal. You talk to it, it reads
and changes files, runs commands and reads web pages, and it asks you before it
does something that could matter.

What makes it different:

- **Every part is a plugin.** What the model sees, the tools and the rules are
  small plugins you can read and change. The core that decides is not.
- **The agent is a git repository.** Its settings and its plugins are in
  `~/.eft/source`, and each commit is a version you can go back to.
- **Everything is logged.** Each message, tool call and answer is in a log
  that you can read, check and go on from.
- **It learns from you.** It can turn what you keep denying into a rule, test
  it, and keep it only if it is better.

Next: [get started](start.md).
