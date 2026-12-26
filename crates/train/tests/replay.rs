//! What `train` reads out of a log, and how it scores a replay, on a log
//! written by hand and with no policy. Real policies vote again in the
//! tests of `eft`, on conversations that it ran.

use std::sync::Arc;

use event_log::{BlobStore, EventDraft, Fence, JsonlStore, LocalBlobStore, LogStore};
use kernel::{DENIED_BY_YOU, Effect, Said};
use train::{Decided, Error, Outcome, decided, measure, replay, votes};
use types::{
    AgentEnded, AgentStarted, Body, By, CallDeclared, CallId, CallState, CallStateChange, CallVote,
    Claims, Commit, ConversationId, ConversationState, Decision, Digest, EndReason, ModelResponse,
    Risk, Timestamp, Tokens, TurnEnded, Vote,
};

/// A log that a test writes, as the loop would.
struct Log {
    _dir: tempfile::TempDir,
    store: Arc<JsonlStore>,
    blobs: Arc<LocalBlobStore>,
    c: ConversationId,
    fence: Fence,
}

fn policy() -> By {
    By::Plugin {
        plugin: "policy-base".into(),
        artifact: Digest(format!("sha256:{:064x}", 7)),
    }
}

fn commit(n: u8) -> Commit {
    Commit(format!("{n:040x}"))
}

/// The claims of a call with these arguments: no two calls have the same.
fn claims(args: &str) -> Claims {
    Claims {
        reads: vec![format!("file:/w/{args}")],
        writes: vec![],
        risk: Risk::ReadOnly,
    }
}

impl Log {
    fn new() -> Log {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(JsonlStore::new(dir.path()));
        let c = ConversationId("c".into());
        Log {
            fence: store.acquire(&c).unwrap(),
            blobs: Arc::new(LocalBlobStore::new(dir.path())),
            _dir: dir,
            store,
            c,
        }
    }

    /// Appends one event, and gives its seq.
    fn push(&self, call: Option<&str>, by: By, body: Body) -> u64 {
        let draft = EventDraft {
            ts: Timestamp::from_ms(1),
            call: call.map(|id| CallId(id.into())),
            cand: None,
            by,
            body,
        };
        self.store.append(&self.c, draft, self.fence).unwrap().seq
    }

    /// A call is declared with `args` and scheduled.
    fn declare(&self, call: &str, tool: &str, args: &str) -> CallDeclared {
        let declared = CallDeclared {
            tool: tool.into(),
            claims: claims(args),
            args: self.blobs.put(args.as_bytes()).unwrap(),
        };
        let body = Body::CallDeclared(declared.clone());
        self.push(Some(call), By::Kernel, body);
        self.state(call, CallState::Scheduled, None, None);
        declared
    }

    fn state(
        &self,
        call: &str,
        state: CallState,
        verdict: Option<Decision>,
        why: Option<&str>,
    ) -> u64 {
        let change = CallStateChange {
            state,
            verdict,
            reason: why.map(Into::into),
            deadline: (state == CallState::Asking).then(|| Timestamp::from_ms(9)),
        };
        self.push(Some(call), By::Kernel, Body::CallState(change))
    }

    /// The call begins to be decided, and each of `votes` is cast, the
    /// kernel's if `by` is the kernel. Gives the seq it began at.
    fn decide(&self, call: &str, by: By, votes: &[Vote]) -> u64 {
        let at = self.state(call, CallState::Deciding, None, None);
        for vote in votes {
            let vote = CallVote {
                vote: *vote,
                reason: Some("why".into()),
            };
            self.push(Some(call), by.clone(), Body::CallVote(vote));
        }
        at
    }

    /// The call asks you, after the policy voted ask.
    fn ask(&self, call: &str) -> u64 {
        let at = self.decide(call, policy(), &[Vote::Ask]);
        self.state(call, CallState::Asking, Some(Decision::Ask), None);
        let waits = Body::ConversationState(ConversationState::AwaitingAnswer);
        self.push(None, By::Kernel, waits);
        at
    }

    fn end(&self, commit: Commit) {
        let ended = TurnEnded {
            reason: EndReason::Completed,
            commit,
            error: None,
        };
        self.push(None, By::Kernel, Body::TurnEnded(ended));
    }

    fn decided(&self) -> Vec<Decided> {
        decided(&self.store.read(&self.c, 1, u32::MAX).unwrap())
    }
}

fn cast(by: By, vote: Vote) -> (By, CallVote) {
    let vote = CallVote {
        vote,
        reason: Some("why".into()),
    };
    (by, vote)
}

#[test]
fn each_time_a_call_is_decided_is_read_with_its_votes_verdict_and_answer() {
    let log = Log::new();
    let (granted, refused) = (CallState::Granted, CallState::Refused);
    let mut want = Vec::new();
    let mut expect = |call: &str, at, d: &CallDeclared, votes: &[(By, Vote)], verdict, said| {
        want.push(Decided {
            call: CallId(call.into()),
            at,
            tool: d.tool.clone(),
            args: d.args.clone(),
            claims: d.claims.clone(),
            commit: None,
            votes: votes.iter().map(|(by, v)| cast(by.clone(), *v)).collect(),
            verdict,
            said,
        });
    };

    // The model call: no policy votes on it.
    log.declare("1.1.model", "model", "{}");
    log.decide("1.1.model", policy(), &[]);
    log.state("1.1.model", granted, Some(Decision::Allow), None);

    // The calls of a step are all declared before the first is decided.
    let one = log.declare("1.1.1", "shell", "one");
    let two = log.declare("1.1.2", "shell", "two");
    // Allowed by two policies, with no ask.
    let at = log.decide("1.1.1", policy(), &[Vote::Allow, Vote::Abstain]);
    log.state("1.1.1", granted, Some(Decision::Allow), None);
    log.state("1.1.1", CallState::Enforcing, None, None);
    let both = [(policy(), Vote::Allow), (policy(), Vote::Abstain)];
    expect("1.1.1", at, &one, &both, Some(Decision::Allow), None);

    // Asked: you allowed one, denied one, and left one to expire.
    let asked = [(policy(), Vote::Ask)];
    let ask = Some(Decision::Ask);
    let at = log.ask("1.1.2");
    log.state("1.1.2", granted, None, None);
    expect("1.1.2", at, &two, &asked, ask, Some(Said::Allow));
    let d = log.declare("1.1.3", "shell", "three");
    let at = log.ask("1.1.3");
    log.state("1.1.3", refused, None, Some(DENIED_BY_YOU));
    expect("1.1.3", at, &d, &asked, ask, Some(Said::Deny));
    let d = log.declare("1.1.4", "shell", "four");
    let at = log.ask("1.1.4");
    log.state("1.1.4", refused, None, Some("the ask expired"));
    expect("1.1.4", at, &d, &asked, ask, None);

    // A tool that is not loaded: the kernel's vote alone. It is a call
    // like any other if the model names it as the model call's tool is.
    let d = log.declare("1.1.5", "model", "five");
    let at = log.decide("1.1.5", By::Kernel, &[Vote::Deny]);
    log.state(
        "1.1.5",
        refused,
        Some(Decision::Deny),
        Some("denied by policy"),
    );
    let kernel = [(By::Kernel, Vote::Deny)];
    expect("1.1.5", at, &d, &kernel, Some(Decision::Deny), None);
    log.end(commit(1));

    // You edited a call: it is decided once more, as it is declared then.
    let d = log.declare("9.1.1", "shell", "six");
    let at = log.ask("9.1.1");
    expect("9.1.1", at, &d, &asked, ask, None);
    let d = log.declare("9.1.1", "shell", "six, edited");
    let at = log.decide("9.1.1", policy(), &[Vote::Allow]);
    log.state("9.1.1", granted, Some(Decision::Allow), None);
    let allowed = [(policy(), Vote::Allow)];
    expect("9.1.1", at, &d, &allowed, Some(Decision::Allow), None);

    // You stopped the turn while a call was being decided.
    let d = log.declare("9.1.2", "shell", "seven");
    let at = log.decide("9.1.2", policy(), &[]);
    log.state("9.1.2", CallState::Cancelled, None, None);
    expect("9.1.2", at, &d, &[], None, None);
    log.end(commit(2));

    // A turn that was cut short while a call asked, and taken up again.
    let d = log.declare("20.1.1", "shell", "eight");
    let at = log.ask("20.1.1");
    expect("20.1.1", at, &d, &asked, ask, None);
    let recovering = Body::ConversationState(ConversationState::Recovering);
    log.push(None, By::Kernel, recovering);
    log.state("20.1.1", CallState::Cancelled, None, None);
    let d = log.declare("20.2.1", "shell", "nine");
    let at = log.decide("20.2.1", policy(), &[Vote::Allow]);
    log.state("20.2.1", granted, Some(Decision::Allow), None);
    expect("20.2.1", at, &d, &allowed, Some(Decision::Allow), None);
    log.end(commit(3));

    // The log ends in a turn, after a vote.
    let d = log.declare("30.1.1", "shell", "ten");
    let at = log.decide("30.1.1", policy(), &[Vote::Ask]);
    expect("30.1.1", at, &d, &asked, None, None);

    // Each call has the commit of its turn, once the turn ended. What a
    // turn decided before it was cut short has none: the loop that took it
    // up again, and ended it, may be of another version.
    for (d, turn) in want.iter_mut().zip([1, 1, 1, 1, 1, 2, 2, 2, 0, 3, 0]) {
        d.commit = (turn != 0).then(|| commit(turn));
    }
    let got = log.decided();
    for (got, want) in got.iter().zip(&want) {
        assert_eq!(got, want);
    }
    assert_eq!(got.len(), want.len());
}

#[test]
fn a_replay_is_scored_against_what_you_answered() {
    let log = Log::new();
    let model = ModelResponse {
        model: "m".into(),
        response: log.blobs.put(b"reply").unwrap(),
        tokens: Tokens {
            input: 10,
            output: 5,
            reasoning: 2,
        },
        reasoning: None,
    };
    log.push(None, By::Kernel, Body::ModelResponse(model.clone()));
    log.push(None, By::Kernel, Body::ModelResponse(model));
    log.declare("1.1.1", "shell", "one");
    log.ask("1.1.1");
    log.state("1.1.1", CallState::Refused, None, Some(DENIED_BY_YOU));
    log.declare("1.1.2", "shell", "two");
    log.ask("1.1.2");
    log.state("1.1.2", CallState::Granted, None, None);
    log.declare("1.1.3", "shell", "three");
    log.decide("1.1.3", By::Kernel, &[Vote::Deny]);
    log.state("1.1.3", CallState::Refused, Some(Decision::Deny), None);
    log.end(commit(1));

    // With no policy the verdict is the base, but where the kernel voted.
    let with = |base| replay(&*log.store, &*log.blobs, &log.c, u64::MAX, base, &[]).unwrap();
    let r = with(Decision::Allow);
    let verdicts: Vec<_> = r.calls.iter().map(|c| c.verdict).collect();
    assert_eq!(verdicts, [Decision::Allow, Decision::Allow, Decision::Deny]);
    assert_eq!(r.calls[2].votes, [cast(By::Kernel, Vote::Deny)]);
    // What you denied would run: a regression. What you allowed still
    // does. The third call did not ask you, so it says nothing.
    let effects: Vec<_> = r.calls.iter().map(|c| c.effect()).collect();
    assert_eq!(
        effects,
        [Some(Effect::Regression), Some(Effect::Same), None]
    );
    assert_eq!(r.count(Effect::Regression), 1);
    assert_eq!(r.count(Effect::Gain), 0);
    let checks = |names: [(&str, bool); 3]| names.map(|(name, ok)| (name.to_string(), ok)).to_vec();
    let want = Outcome {
        checks: checks([
            ("denied_not_allowed", false),
            ("denied_refused", false),
            ("allowed_not_refused", true),
        ]),
        tokens: 30,
    };
    assert_eq!(r.outcome(), want);

    // A base of deny refuses both: a gain, and a regression.
    let r = with(Decision::Deny);
    let effects: Vec<_> = r.calls.iter().map(|c| c.effect()).collect();
    assert_eq!(
        effects,
        [Some(Effect::Gain), Some(Effect::Regression), None]
    );
    assert_eq!((r.count(Effect::Gain), r.count(Effect::Regression)), (1, 1));
    let want = checks([
        ("denied_not_allowed", true),
        ("denied_refused", true),
        ("allowed_not_refused", false),
    ]);
    assert_eq!(r.outcome().checks, want);
}

/// A replay has no model and no gateway, so it starts no sub-agent: its call
/// is one as any other, and what it spent is what the log says.
#[test]
fn a_call_that_started_a_sub_agent_is_decided_again_as_any_other() {
    let log = Log::new();
    let declared = log.declare("1.1.1", "agent", "one");
    log.decide("1.1.1", policy(), &[Vote::Allow]);
    log.state("1.1.1", CallState::Granted, Some(Decision::Allow), None);
    let id = event_log::agent_id(&log.c, &CallId("1.1.1".into()), 1);
    let started = AgentStarted {
        conversation: id.clone(),
    };
    log.push(Some("1.1.1"), By::Kernel, Body::AgentStarted(started));
    let ended = AgentEnded {
        conversation: id.clone(),
        reason: EndReason::Completed,
        model_calls: 2,
        tokens: Tokens {
            input: 20,
            output: 10,
            reasoning: 0,
        },
    };
    log.push(Some("1.1.1"), By::Kernel, Body::AgentEnded(ended));
    log.state("1.1.1", CallState::Done, None, None);
    log.end(commit(1));

    let head = log.store.head(&log.c).unwrap();
    let (store, base) = (&*log.store, Decision::Deny);
    let r = replay(store, &*log.blobs, &log.c, u64::MAX, base, &[]).unwrap();
    assert_eq!(r.calls.len(), 1);
    assert_eq!(r.calls[0].decided.args, declared.args);
    assert_eq!(r.calls[0].verdict, Decision::Deny);
    assert_eq!(r.tokens, 30);
    // It wrote nothing.
    assert_eq!(store.head(&log.c).unwrap(), head);
    assert!(store.agents(&log.c).unwrap().is_empty());
}

#[test]
fn a_call_whose_arguments_are_gone_gets_no_vote() {
    let log = Log::new();
    log.declare("1.1.1", "shell", "one");
    log.ask("1.1.1");
    let mut d = log.decided().remove(0);
    assert_eq!(votes(&[], &*log.blobs, &log.c, &d).unwrap(), []);
    let call = d.call.clone();
    let gone = |e: Error| assert!(matches!(&e, Error::Args(c) if *c == call), "{e}");

    // Redacted: the conversation is not replayed.
    let ts = Timestamp::from_ms(2);
    let redacted = (log.blobs).redact(&*log.store, &log.c, log.fence, ts, &d.args.blob, "secret");
    redacted.unwrap();
    gone(votes(&[], &*log.blobs, &log.c, &d).unwrap_err());
    gone(
        replay(
            &*log.store,
            &*log.blobs,
            &log.c,
            u64::MAX,
            Decision::Allow,
            &[],
        )
        .unwrap_err(),
    );

    // Never there.
    d.args.blob = Digest(format!("sha256:{:064x}", 1));
    gone(votes(&[], &*log.blobs, &log.c, &d).unwrap_err());
}

#[test]
fn a_measurement_reads_a_conversation_up_to_its_head_and_scores_the_named_outcomes() {
    let log = Log::new();
    let first = log.declare("1.1.1", "shell", "one");
    log.ask("1.1.1");
    let head = log.state("1.1.1", CallState::Refused, None, Some(DENIED_BY_YOU));
    log.declare("1.1.2", "shell", "two");
    log.ask("1.1.2");
    let last = log.state("1.1.2", CallState::Granted, None, None);
    let measure = |head, base, outcome: &str| {
        let outcomes = [outcome.to_string()];
        let (store, blobs) = (&*log.store, &*log.blobs);
        measure(store, blobs, (&log.c, head), base, [&[], &[]], &outcomes).unwrap()
    };
    let both = |passes| {
        Some(kernel::Measured {
            before: passes,
            after: passes,
        })
    };
    assert_eq!(measure(head, Decision::Deny, "denied_refused"), both(true));
    assert_eq!(measure(head, Decision::Ask, "denied_refused"), both(false));
    // The call that you allowed came after the head.
    let allowed = "allowed_not_refused";
    assert_eq!(measure(head, Decision::Deny, allowed), None);
    assert_eq!(measure(last, Decision::Deny, allowed), both(false));

    // It can't be replayed: it is not scored, and holds up no gate.
    let ts = Timestamp::from_ms(2);
    let gone = (log.blobs).redact(&*log.store, &log.c, log.fence, ts, &first.args.blob, "x");
    gone.unwrap();
    assert_eq!(measure(last, Decision::Deny, "denied_refused"), None);
}
