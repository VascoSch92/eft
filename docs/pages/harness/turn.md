# A turn

A **turn** starts with your message and ends with the agent's answer. It has
one or more **steps**, and each step is one request to the model with the calls
that the model asks for.

## Each step

1. **Budget.** The core checks what the turn has spent. If it is over, the turn
   ends here.
2. **Context.** Plugins build what the model sees, from the log. The `AGENTS.md`
   of the folder is part of it, as it was when the conversation began. When the
   conversation is too long, the oldest parts are left out, and one line says
   so.
3. **Model.** The request goes out, and the reply is shown as it is written.
4. **Calls.** For each call in the reply, the tool declares what it would read
   and write, the policies vote, and the core decides.
5. **Run.** What is allowed runs, one call after the other, and each result is
   logged.
6. **Again?** If there were calls, the next step starts, with their results. If
   not, the reply is the answer and the turn ends.

## The life of a call

| State | What it means |
|---|---|
| proposed | the model asked for it |
| declared | the tool said what it touches |
| deciding | the policies vote |
| asking | it waits for your answer, until a deadline |
| granted, running | it was allowed, and goes through the gateway |

It always ends in one of four ways, and the log says which:

| End | Why |
|---|---|
| done | it ran |
| refused | a policy said no, you said no, or nobody answered in time |
| failed | it touched something it had not declared, or went wrong |
| cancelled | you stopped the turn |

The model is told about each end, so it can try something else.

## How a turn ends

- The agent **answers**.
- The **budget** is spent: requests, tokens or time. You set
  [the limits](../tui/settings.md#limits-of-a-turn).
- **You stop it** with `Ctrl-C`. That reaches the call that runs too.
- It **fails**, for example because the model's server doesn't answer. eft
  first tries again a few times, for about half a minute.

If eft itself is killed, nothing is lost: when you go on with the conversation,
it closes what was left open and finishes the turn.
