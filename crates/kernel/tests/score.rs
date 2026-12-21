//! The score of a replayed policy: what counts as a gain and as a
//! regression, and that your answer is read from what a turn logs.

use kernel::{
    Action, Answer, Effect, GateSettings, Proposal, Said, Turn, TurnInput, checks, effect, said,
};
use types::{
    BlobRef, Body, CallId, CallState, CallStateChange, ConversationId, Decision, Digest, Vote,
};

const DECISIONS: [Decision; 3] = [Decision::Deny, Decision::Ask, Decision::Allow];

#[test]
fn what_you_denied_gains_when_it_is_held_tighter() {
    for before in DECISIONS {
        for after in DECISIONS {
            let want = match after.cmp(&before) {
                std::cmp::Ordering::Less => Effect::Gain,
                std::cmp::Ordering::Equal => Effect::Same,
                std::cmp::Ordering::Greater => Effect::Regression,
            };
            assert_eq!(
                effect(Said::Deny, before, after),
                want,
                "{before:?} {after:?}"
            );
        }
    }
}

#[test]
fn what_you_allowed_regresses_only_when_it_is_refused() {
    for before in DECISIONS {
        for after in DECISIONS {
            let want = match (before == Decision::Deny, after == Decision::Deny) {
                (false, true) => Effect::Regression,
                (true, false) => Effect::Gain,
                _ => Effect::Same,
            };
            assert_eq!(
                effect(Said::Allow, before, after),
                want,
                "{before:?} {after:?}"
            );
        }
    }
}

#[test]
fn a_check_is_there_only_for_calls_it_speaks_of() {
    use Decision::{Allow, Ask, Deny};
    assert_eq!(checks(&[]), []);
    assert_eq!(
        checks(&[(Said::Deny, Deny), (Said::Deny, Deny)]),
        [("denied_not_allowed", true), ("denied_refused", true)]
    );
    // One call that still asks: not every one is refused.
    assert_eq!(
        checks(&[(Said::Deny, Deny), (Said::Deny, Ask)]),
        [("denied_not_allowed", true), ("denied_refused", false)]
    );
    assert_eq!(
        checks(&[(Said::Deny, Deny), (Said::Deny, Allow)]),
        [("denied_not_allowed", false), ("denied_refused", false)]
    );
    assert_eq!(
        checks(&[(Said::Allow, Ask), (Said::Allow, Allow)]),
        [("allowed_not_refused", true)]
    );
    assert_eq!(
        checks(&[
            (Said::Allow, Allow),
            (Said::Deny, Deny),
            (Said::Allow, Deny)
        ]),
        [
            ("denied_not_allowed", true),
            ("denied_refused", true),
            ("allowed_not_refused", false)
        ]
    );
}

const ASK_MS: u64 = 1_000;

/// A turn with one call that asks you, and what it logs when `then` is
/// fed to it.
fn asked(then: TurnInput) -> Vec<CallStateChange> {
    let gate = GateSettings {
        base: Decision::Allow,
        ask_ms: ASK_MS,
    };
    let mut turn = Turn::new(ConversationId("c".into()), 1, gate, 0);
    let call = CallId("a".into());
    let proposal = Proposal {
        call: call.clone(),
        tool: "t".into(),
        args: BlobRef {
            blob: Digest(format!("sha256:{:064x}", 1)),
            size: 1,
        },
        claims: None,
    };
    let mut seq = 0;
    let mut logged = Vec::new();
    // Each event is confirmed as durable in the order it was appended.
    let mut feed = |turn: &mut Turn, input: TurnInput| {
        let mut queue = std::collections::VecDeque::from([input]);
        while let Some(input) = queue.pop_front() {
            for action in turn.on(input).unwrap() {
                if let Action::Append { body, .. } = action {
                    if let Body::CallState(change) = body {
                        logged.push(change);
                    }
                    seq += 1;
                    queue.push_back(TurnInput::Durable(seq));
                }
            }
        }
    };
    feed(&mut turn, TurnInput::Propose(vec![proposal]));
    feed(&mut turn, TurnInput::Voted(call, vec![Vote::Ask]));
    feed(&mut turn, then);
    let asking = logged.iter().position(|c| c.state == CallState::Asking);
    logged.split_off(asking.unwrap() + 1)
}

#[test]
fn your_answer_is_read_from_what_a_turn_logs() {
    let call = || CallId("a".into());
    let next = |then| asked(then).remove(0);
    assert_eq!(
        said(&next(TurnInput::Answered(call(), Answer::Allow))),
        Some(Said::Allow)
    );
    assert_eq!(
        said(&next(TurnInput::Answered(call(), Answer::Deny))),
        Some(Said::Deny)
    );
    // No answer: the ask expired, or you stopped the turn.
    let expired = next(TurnInput::Tick { now_ms: ASK_MS });
    assert_eq!(expired.state, CallState::Refused);
    assert_eq!(said(&expired), None);
    let stopped = next(TurnInput::Stop);
    assert_eq!(stopped.state, CallState::Cancelled);
    assert_eq!(said(&stopped), None);
    // An edit is no answer to the call as it was: it is decided again.
    let edit = Answer::Edit {
        args: BlobRef {
            blob: Digest(format!("sha256:{:064x}", 2)),
            size: 1,
        },
        claims: None,
    };
    let edited = next(TurnInput::Answered(call(), edit));
    assert_eq!(edited.state, CallState::Scheduled);
    assert_eq!(said(&edited), None);
}
