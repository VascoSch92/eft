//! Sends one message to your agent and prints its answer. Each call that asks
//! is refused, since nobody is there to say yes:
//!
//!     cargo run -p harness --example chat -- 'What does this repo do?'

use std::error::Error;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::{env, thread, time::Duration};

use event_log::{Content, SubscriptionItem};
use harness::{ConversationSpec, FileSecrets, Harness, UserAnswer};
use types::{Body, CallState};

fn main() -> Result<(), Box<dyn Error>> {
    let message = env::args().nth(1).ok_or("say what to send")?;

    // The version that runs now, of the agent in ~/.eft/source.
    let source = harness::default_source().ok_or("HOME is not set")?;
    let secrets = harness::default_secrets().ok_or("HOME is not set")?;
    let secrets = Arc::new(FileSecrets::open(&secrets)?);
    let agent = Harness::load(&source, None, secrets)?;

    // A conversation in this folder, and every event of it from the first.
    let chat = agent.start(ConversationSpec::new(env::current_dir()?))?;
    let mut events = chat.subscribe(1)?;
    chat.send(&message)?;

    let mut answer = None;
    loop {
        // In async code, this is `events.next().await`.
        let event = match events.poll_next(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(Some(Ok(SubscriptionItem::Event(event)))) => event,
            Poll::Ready(Some(Ok(SubscriptionItem::Lagged { .. }))) => continue,
            Poll::Ready(Some(Err(e))) => return Err(e.into()),
            Poll::Ready(None) => break,
            Poll::Pending => {
                if let Some(e) = chat.failure() {
                    return Err(e.into());
                }
                thread::sleep(Duration::from_millis(20));
                continue;
            }
        };
        match (event.body, event.call) {
            (Body::CallState(call), Some(id)) if call.state == CallState::Asking => {
                chat.answer(&id, UserAnswer::Deny)?;
            }
            (Body::ModelResponse(reply), _) => answer = Some(reply.response),
            (Body::TurnEnded(turn), _) => {
                println!("{:?}", turn.reason);
                break;
            }
            _ => {}
        }
    }
    // An event refers to a text by its hash. A reply is JSON: its text and its
    // calls.
    if let Some(Content::Present(reply)) = answer.map(|a| chat.blob(&a)).transpose()? {
        let reply: serde_json::Value = serde_json::from_slice(&reply)?;
        println!("{}", reply["content"].as_str().unwrap_or_default());
    }
    Ok(())
}
