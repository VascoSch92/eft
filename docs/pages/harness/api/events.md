# Events

All that happens in a conversation is an event. `subscribe(1)` gives them all,
and then each new one:

```rust
use event_log::SubscriptionItem;

let mut events = chat.subscribe(1)?;
while let Some(item) = events.next().await {
    if let SubscriptionItem::Event(event) = item? {
        println!("{} {}", event.seq, event.body.kind());
    }
}
```

It works with any async runtime. Without one, use `poll_next`, as the
[example](index.md#an-example) does. The other item, `Lagged`, says that you
fell behind; nothing is lost, and it goes on from the log.

## `Event`

| Field | What it is |
|---|---|
| `seq` | its number, from 1 and without gaps; to go on later, subscribe from the last one plus 1 |
| `ts` | when |
| `call` | the call it is about, if any |
| `by` | who made it: the core, or a plugin |
| `body` | what happened |

## `Body`

| `Body::` | In the log | What happened |
|---|---|---|
| `ConversationStarted` | `conversation.started` | the conversation began, in this folder |
| `ConversationState` | `conversation.state` | it runs, waits for your answer or ended |
| `InputUser` | `input.user` | you sent a message |
| `InputAllow` | `input.allow` | you changed what runs without asking |
| `ContextFiles` | `context.files` | eft read files for the context, such as `AGENTS.md` |
| `ModelResponse` | `model.response` | the model replied; `tokens` says what it cost |
| `ModelRequest` | `model.request` | a tool asked the model something, such as `fetch` about a page |
| `ModelAnswer` | `model.answer` | the model answered that tool; it has `tokens` too |
| `ModelRetry` | `model.retry` | the model's server failed, and is asked again |
| `CallProposed` | `call.proposed` | the model asked for a call |
| `CallDeclared` | `call.declared` | the tool said what the call touches |
| `CallVote` | `call.vote` | a policy voted |
| `CallState` | `call.state` | the call moved on, for example to `Asking` or `Refused` |
| `CallResult` | `call.result` | the call ended, with its output |
| `TurnEnded` | `turn.ended` | the turn ended: `Completed`, `BudgetExhausted`, `StoppedByYou` or `Failed` |

The agent's own request to the model is a call too, whose tool is `model`. The
schema of each kind, with a few rarer ones, is in
[`schema/events/`](https://github.com/VascoSch92/eft/tree/main/schema/events).

Keep a `_ =>` arm in your `match`: new kinds may come.

## Texts

A text, such as a message or an output, is not in the event. The event has a
reference to it, and `blob` reads it:

```rust
use event_log::Content;
use types::Body;

if let Body::CallResult(result) = &event.body {
    if let Content::Present(bytes) = chat.blob(&result.output)? {
        println!("{}", String::from_utf8_lossy(&bytes));
    }
}
```

The text of a `ModelResponse` is JSON, with the reply in `content`.
