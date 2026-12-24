# API

There are three ways to use eft from code. Take the first one that is enough:

| You want to | Use |
|---|---|
| run the agent from a script, or read what it did | [Events](events.md): the command line, with JSON |
| give the agent something new, or a rule | [Plugins](plugins.md): a small Rust crate |
| put the agent inside your own program | [Rust](rust.md): the `harness` crate |

There is no server and no HTTP API: all of it runs on your machine.

!!! note "This is version 0.1"

    The plugin and Rust APIs may still change with any new eft. The events only
    grow: new kinds and fields may come, and those that are there stay.
