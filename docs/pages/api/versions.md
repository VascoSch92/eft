# Change the agent

What `eft cand`, `eft bump` and `eft train` do, as functions of the crate. Each
takes the path of the source:

| Function | What it does |
|---|---|
| `submit(source, id)` | checks a candidate, and lands it if it passes |
| `review(source, id)` | a candidate that waits for your yes, with its `diff` |
| `answer(source, review, yes)` | your answer to it |
| `bump(source)` | takes what this eft ships into the agent |
| `train(source, secrets, unconfined)` | one step of [training](../harness/learning.md) |
| `ledger(source)` | what happened to each candidate |

One more takes the store: `delete(store, id)` deletes a conversation for good,
with all its texts and files.

What a candidate is, and what it must pass, is in
[Versions](../harness/versions.md).
