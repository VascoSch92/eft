# Versions

Your agent is the git repository `~/.eft/source`: `eft.toml` with its settings,
and the source of its plugins. **One commit is one version**, so you always
know what ran, and can run it again. The card **Versions** on the
[screen](../tui/screen.md) draws them as branches.

## Go back

```sh
eft rollback h/2026-12-21.1    # a version, by its tag or commit
eft rollback main              # the latest again
```

Nothing is lost: `main` keeps every commit. An open chat takes the version from
its next turn.

## Candidates

A change to the plugins does not go straight to `main`. It starts as a
**candidate**, a branch with a folder of its own, and has to pass the **gate**:

```sh
eft cand new               # make one, and say where it is
eft cand submit 3f9a1c2e   # check it, and make it the agent if it passes
eft cand list              # those there are
eft cand show 3f9a1c2e     # what happened to it
eft cand drop 3f9a1c2e     # remove it
```

The gate checks that the candidate:

- changes only plugins that eft does not ship, and in `eft.toml` only which
  plugins are used. The model, its key and the budget are yours,
- takes no policy out and changes none,
- builds, loads and can start.

A candidate that changes a `gated` plugin also needs your yes: `eft cand review`
shows what it changes and asks. With no answer in a week it is rejected. If the
agent [learns](learning.md), a candidate must also do better than the version
it replaces.

The gate is for changes that the agent makes, or that you want checked. The
repository is yours: you can also commit to `main` yourself, and the
[settings](../tui/settings.md) do just that.

## A new eft

`eft bump` brings what a new eft ships into your agent, as one commit. If a
plugin of yours no longer works with it, it is turned off, and eft says which.
