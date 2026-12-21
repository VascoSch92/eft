//! What `train` reads out of a log, and how it scores a replay, on a log
//! written by hand and with no policy. Real policies vote again in the
//! tests of `eft`, on conversations that it ran.

use std::sync::Arc;

use event_log::{BlobStore, EventDraft, Fence, JsonlStore, LocalBlobStore, LogStore};
use kernel::{DENIED_BY_YOU, Effect, Said};
use train::{Decided, Error, Outcome, decided, replay, votes};
use types::{
    BlobRef, Body, By, CallDeclared, CallId, CallState, CallStateChange, CallVote, Claims, Commit,
    ConversationId, ConversationState, Decision, Digest, EndReason, ModelResponse, Risk, Timestamp,
    Tokens, TurnEnded, Vote,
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

fn claims() -> Claims {
    Claims {
        reads: vec!["file:/w/a".into()],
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
    fn declare(&self, call: &str, tool: &str, args: &str) -> BlobRef {
        let args = self.blobs.put(args.as_bytes()).unwrap();
        let declared = CallDeclared {
            tool: tool.into(),
            claims: claims(),
            args: args.clone(),
        };
        self.push(Some(call), By::Kernel, Body::CallDeclared(declared));
        self.state(call, CallState::Scheduled, None, None);
        args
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
    let mut expect = |call: &str, at, args: &BlobRef, votes: &[(By, Vote)], verdict, said| {
        want.push(Decided {
            call: CallId(call.into()),
            at,
            tool: "shell".into(),
            args: args.clone(),
            claims: claims(),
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

    // Allowed by two policies, with no ask.
    let args = log.declare("1.1.1", "shell", "one");
    let at = log.decide("1.1.1", policy(), &[Vote::Allow, Vote::Abstain]);
    log.state("1.1.1", granted, Some(Decision::Allow), None);
    log.state("1.1.1", CallState::Enforcing, None, None);
    let both = [(policy(), Vote::Allow), (policy(), Vote::Abstain)];
    expect("1.1.1", at, &args, &both, Some(Decision::Allow), None);

    // Asked: you allowed one, denied one, and left one to expire.
    let asked = [(policy(), Vote::Ask)];
    let ask = Some(Decision::Ask);
    let args = log.declare("1.1.2", "shell", "two");
    let at = log.ask("1.1.2");
    log.state("1.1.2", granted, None, None);
    expect("1.1.2", at, &args, &asked, ask, Some(Said::Allow));
    let args = log.declare("1.1.3", "shell", "three");
    let at = log.ask("1.1.3");
    log.state("1.1.3", refused, None, Some(DENIED_BY_YOU));
    expect("1.1.3", at, &args, &asked, ask, Some(Said::Deny));
    let args = log.declare("1.1.4", "shell", "four");
    let at = log.ask("1.1.4");
    log.state("1.1.4", refused, None, Some("the ask expired"));
    expect("1.1.4", at, &args, &asked, ask, None);

    // A tool that is not loaded: the kernel's vote alone.
    let args = log.declare("1.1.5", "shell", "five");
    let at = log.decide("1.1.5", By::Kernel, &[Vote::Deny]);
    log.state(
        "1.1.5",
        refused,
        Some(Decision::Deny),
        Some("denied by policy"),
    );
    let kernel = [(By::Kernel, Vote::Deny)];
    expect("1.1.5", at, &args, &kernel, Some(Decision::Deny), None);
    log.end(commit(1));

    // You edited a call: it is decided once more, with its new arguments.
    let args = log.declare("9.1.1", "shell", "six");
    let at = log.ask("9.1.1");
    expect("9.1.1", at, &args, &asked, ask, None);
    let args = log.declare("9.1.1", "shell", "six, edited");
    let at = log.decide("9.1.1", policy(), &[Vote::Allow]);
    log.state("9.1.1", granted, Some(Decision::Allow), None);
    let allowed = [(policy(), Vote::Allow)];
    expect("9.1.1", at, &args, &allowed, Some(Decision::Allow), None);

    // You stopped the turn while a call was being decided.
    let args = log.declare("9.1.2", "shell", "seven");
    let at = log.decide("9.1.2", policy(), &[]);
    log.state("9.1.2", CallState::Cancelled, None, None);
    expect("9.1.2", at, &args, &[], None, None);
    log.end(commit(2));

    // The log ends in a turn, after a vote.
    let args = log.declare("20.1.1", "shell", "eight");
    let at = log.decide("20.1.1", policy(), &[Vote::Ask]);
    expect("20.1.1", at, &args, &asked, None, None);

    // Each call has the commit of its turn, once the turn ended.
    for (d, turn) in want.iter_mut().zip([1, 1, 1, 1, 1, 2, 2, 2, 0]) {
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
    let with = |base| replay(&*log.store, &*log.blobs, &log.c, base, &[]).unwrap();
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

#[test]
fn a_call_whose_arguments_are_gone_gets_no_vote() {
    let log = Log::new();
    log.declare("1.1.1", "shell", "one");
    log.ask("1.1.1");
    let mut d = log.decided().remove(0);
    assert_eq!(votes(&[], &*log.blobs, &log.c, &d).unwrap(), []);
    d.args.blob = Digest(format!("sha256:{:064x}", 1));
    let e = votes(&[], &*log.blobs, &log.c, &d).unwrap_err();
    assert!(matches!(&e, Error::Args(call) if *call == d.call), "{e}");
}
