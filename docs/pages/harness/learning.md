# Learning

The agent can change itself from how you answer its questions. Today it learns
one thing: **to refuse what you keep denying**, so you are not asked again.

If you denied `git push --force` a few times, it writes a policy that refuses
it, tests that policy on your past conversations, and keeps it only if it is
better.

## Turn it on

It is off until you write `~/.eft/source/train.toml`:

```toml
[objective]
outcomes = ["denied_refused", "allowed_not_refused"]

[windows]                 # how many conversations are kept for each test
dev = 1
gate = 1
test = 1

[gate]                    # when a change is good enough
rule = "net_gain >= 1"    # it fixes at least one more than it breaks
regressions = 0           # and breaks none
reproduce = 2             # each is measured twice
cap = 1                   # accept at most one change per window
queries = 5               # and try at most five

[plugins]
attributor = "plugins/attrib-trace"
search = "plugins/search-policy"

[budget]
model_calls = 3
```

These numbers are small, to try it out. With more conversations in each window,
a change has to prove more. Commit the file, and train:

```sh
cd ~/.eft/source
git add train.toml
git commit -m "Let the agent learn"
eft train --once
```

It says what it tried, and what became the new version. If there are not enough
conversations yet, it says how many it needs. Only those where you were asked
something count.

If your agent is older than this feature, run `eft bump` first.

## Why you can trust it

- **It can only get stricter.** What it learns is a policy, and a policy can
  refuse a call but never allow one.
- **It doesn't mark its own homework.** Your conversations are split by time.
  It learns from the older ones and is tested on newer ones it never sees. All
  it hears back from that test is yes or no, so it can't learn the test.
- **It can't change the rules.** `train.toml` and the checks are yours: a
  candidate that touches them is refused.
- **You can undo it.** What it learned is a [version](versions.md), and
  `eft rollback` takes it back.

What the agent wrote is built in a sandbox, which eft has only on macOS.
Elsewhere, `eft train` refuses unless you add `--unconfined`.
