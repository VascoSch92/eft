//! The recipe, and the windows that it puts the conversations of a store
//! in, on logs written by hand.

use event_log::{EventDraft, JsonlStore, LogStore};
use kernel::{DENIED_BY_YOU, Said, Window};
use train::{Error, Placed, Recipe, windows};
use types::{
    BlobRef, Body, By, CallDeclared, CallId, CallState, CallStateChange, Claims, ConversationId,
    ConversationStarted, Decision, Digest, Risk, Timestamp,
};

use Window::{Dev, Gate, Test, Train};

const RECIPE: &str = r#"
[objective]
outcomes = ["denied_not_allowed", "denied_refused", "allowed_not_refused"]

[windows]
dev = 40
gate = 60
test = 30

[gate]
cap = 1
queries = 30
"#;

#[test]
fn the_recipe_is_read_whole_or_not_at_all() {
    let r = Recipe::parse(RECIPE).unwrap();
    assert_eq!(r.objective.outcomes, kernel::CHECKS);
    let sizes = [r.windows.dev, r.windows.gate, r.windows.test].map(|n| n.get());
    assert_eq!(sizes, [40, 60, 30]);
    assert_eq!((r.gate.cap.get(), r.gate.queries.get()), (1, 30));

    // What is wrong with a recipe that differs from it by `new` for `old`.
    let why = |old: &str, new: &str| {
        assert!(RECIPE.contains(old), "{old}");
        let e = Recipe::parse(&RECIPE.replace(old, new)).unwrap_err();
        assert!(matches!(e, Error::Recipe(_)), "{e}");
        e.to_string()
    };
    // A key that eft does not read is an error, and so is one spelt wrong:
    // no limit is passed over in silence.
    for (old, new) in [
        ("cap = 1", "cap = 1\nregressions = 1"),
        ("cap = 1", "cpa = 1"),
        ("[gate]", "[schedule]\ntrigger = \"x\"\n\n[gate]"),
        ("dev = 40", "dev = 40\ntrain = 100"),
        ("[objective]", "[objective]\ncost_cap = \"+10% tokens\""),
    ] {
        let e = why(old, new);
        assert!(
            e.contains("unknown field") || e.contains("missing field"),
            "{e}"
        );
    }
    // Every table and every key is needed.
    for old in ["dev = 40", "queries = 30", "[windows]"] {
        let e = why(old, "");
        assert!(
            e.contains("missing field") || e.contains("unknown field"),
            "{e}"
        );
    }
    // A size is a whole number, of 1 at least.
    for new in [
        "test = 0",
        "test = -1",
        "test = \"newest 30, sealed\"",
        "test = 1.5",
    ] {
        assert!(why("test = 30", new).contains("test"), "{new}");
    }
    assert!(why("cap = 1", "cap = 0").contains("cap"));
    // An outcome is a check that eft can make.
    let e = why("\"denied_refused\"", "\"tests_pass\"");
    assert!(e.contains("no check is named `tests_pass`"), "{e}");
    assert!(e.contains("denied_not_allowed, denied_refused, allowed_not_refused"));
    let all = r#"["denied_not_allowed", "denied_refused", "allowed_not_refused"]"#;
    assert!(why(all, "[]").contains("names no check"));
}

/// A recipe with these sizes and outcomes.
fn recipe(dev: u32, gate: u32, test: u32, outcomes: &[&str]) -> Recipe {
    let text = format!(
        "[objective]\noutcomes = {outcomes:?}\n\n[windows]\ndev = {dev}\ngate = {gate}\n\
         test = {test}\n\n[gate]\ncap = 1\nqueries = 1\n"
    );
    Recipe::parse(&text).unwrap()
}

/// A store that a test writes conversations in.
struct Store {
    _dir: tempfile::TempDir,
    store: JsonlStore,
}

impl Store {
    fn new() -> Store {
        let dir = tempfile::tempdir().unwrap();
        Store {
            store: JsonlStore::new(dir.path()),
            _dir: dir,
        }
    }

    fn push(&self, c: &ConversationId, at: u64, call: Option<&str>, body: Body) {
        let draft = EventDraft {
            ts: Timestamp::from_ms(at),
            call: call.map(|id| CallId(id.into())),
            cand: None,
            by: By::Kernel,
            body,
        };
        let fence = self.store.acquire(c).unwrap();
        self.store.append(c, draft, fence).unwrap();
        self.store.release(c, fence).unwrap();
    }

    /// Conversation `id` begins at `at`.
    fn begin(&self, id: &str, at: u64) -> ConversationId {
        let c = ConversationId(id.into());
        let started = ConversationStarted {
            workspace: "/w".into(),
            snapshot: None,
        };
        self.push(&c, at, None, Body::ConversationStarted(started));
        c
    }

    /// A call of `c` asks you at `at`, and you answer.
    fn answer(&self, c: &ConversationId, at: u64, said: Said) {
        let call = format!("{at}.1.1");
        let state = |state, verdict, why: Option<&str>| {
            let change = CallStateChange {
                state,
                verdict,
                reason: why.map(Into::into),
                deadline: (state == CallState::Asking).then(|| Timestamp::from_ms(at + 9)),
            };
            self.push(c, at, Some(&call), Body::CallState(change));
        };
        let declared = CallDeclared {
            tool: "shell".into(),
            claims: Claims {
                reads: vec![],
                writes: vec![],
                risk: Risk::ReadOnly,
            },
            args: BlobRef {
                blob: Digest(format!("sha256:{:064x}", 1)),
                size: 1,
            },
        };
        self.push(c, at, Some(&call), Body::CallDeclared(declared));
        state(CallState::Deciding, None, None);
        state(CallState::Asking, Some(Decision::Ask), None);
        match said {
            Said::Allow => state(CallState::Granted, None, None),
            Said::Deny => state(CallState::Refused, None, Some(DENIED_BY_YOU)),
        }
    }

    /// A conversation that begins at `at`, in which you answer each of
    /// `said`.
    fn conversation(&self, id: &str, at: u64, said: &[Said]) -> ConversationId {
        let c = self.begin(id, at);
        for (i, said) in said.iter().enumerate() {
            self.answer(&c, at + 1 + i as u64, *said);
        }
        c
    }
}

/// The id, whether it counts, and the window of each.
fn brief(placed: &[Placed]) -> Vec<(&str, bool, Window)> {
    let ids = placed.iter().map(|p| p.id.0.as_str());
    let rest = placed.iter().map(|p| (p.counts, p.window));
    ids.zip(rest)
        .map(|(id, (counts, w))| (id, counts, w))
        .collect()
}

#[test]
fn every_conversation_is_in_one_window_by_the_time_it_began() {
    let s = Store::new();
    let (yes, no) = (Said::Allow, Said::Deny);
    // The ids are not in the order of time.
    let mut ids = vec![
        s.conversation("m", 100, &[yes]),
        s.conversation("c", 200, &[no]),
        // You were asked nothing: it has no outcome.
        s.conversation("x", 300, &[]),
        s.conversation("a", 400, &[yes, no]),
        s.conversation("k", 500, &[no]),
        s.conversation("b", 600, &[yes]),
        s.conversation("z", 700, &[]),
    ];
    // A conversation with no event, and one that the store does not have.
    let empty = ConversationId("empty".into());
    let fence = s.store.acquire(&empty).unwrap();
    s.store.release(&empty, fence).unwrap();
    ids.extend([empty, ConversationId("none".into())]);

    let r = recipe(1, 2, 1, &kernel::CHECKS);
    let placed = windows(&s.store, &ids, &r, &[]).unwrap();
    let want = [
        ("m", true, Train),
        ("c", true, Dev),
        ("x", false, Dev),
        ("a", true, Gate),
        ("k", true, Gate),
        ("b", true, Test),
        ("z", false, Test),
    ];
    assert_eq!(brief(&placed), want);

    // The same store gives the same windows, in whatever order it is read.
    ids.reverse();
    assert_eq!(windows(&s.store, &ids, &r, &[]).unwrap(), placed);

    // Only the outcomes that the recipe names count. You denied a call in
    // three of them.
    let denied = recipe(1, 1, 1, &["denied_refused"]);
    let placed = windows(&s.store, &ids, &denied, &[]).unwrap();
    let want = [
        ("m", false, Train),
        ("c", true, Dev),
        ("x", false, Dev),
        ("a", true, Gate),
        ("k", true, Test),
        ("b", false, Test),
        ("z", false, Test),
    ];
    assert_eq!(brief(&placed), want);

    // Two that began in the same millisecond are in the order of their ids.
    let s = Store::new();
    let twins = [
        s.conversation("b", 100, &[yes]),
        s.conversation("a", 100, &[yes]),
    ];
    let placed = windows(&s.store, &twins, &denied, &[]).unwrap();
    assert_eq!(brief(&placed), [("a", false, Test), ("b", false, Test)]);
}

#[test]
fn a_gate_window_that_closed_is_shown_and_the_next_holds_what_came_after() {
    let s = Store::new();
    let begin = |n: u64| s.conversation(&format!("c{n}"), n * 100, &[Said::Allow]);
    let mut ids: Vec<_> = (1..=5).map(begin).collect();
    let r = recipe(1, 2, 1, &kernel::CHECKS);
    let of = |ids: &[ConversationId], closed: &[u64]| {
        let closed: Vec<_> = closed.iter().map(|ms| Timestamp::from_ms(*ms)).collect();
        let placed = windows(&s.store, ids, &r, &closed).unwrap();
        placed.iter().map(|p| p.window).collect::<Vec<_>>()
    };
    assert_eq!(of(&ids, &[]), [Train, Dev, Gate, Gate, Test]);
    // It closes when there are five: what it held goes to dev and train.
    // A time before any conversation closes on nothing.
    assert_eq!(of(&ids, &[550]), [Train, Train, Train, Dev, Test]);
    assert_eq!(of(&ids, &[500]), [Train, Train, Train, Dev, Test]);
    assert_eq!(of(&ids, &[50]), [Train, Dev, Gate, Gate, Test]);
    // It closed when there were four: the fourth was in the test window
    // then, and is in the gate window now.
    assert_eq!(of(&ids, &[450]), [Train, Train, Dev, Gate, Test]);

    // One more begins. The next gate window holds what left the test
    // window since, and nothing of the one that closed.
    ids.push(begin(6));
    assert_eq!(of(&ids, &[550]), [Train, Train, Train, Dev, Gate, Test]);
    assert_eq!(of(&ids, &[]), [Train, Train, Dev, Gate, Gate, Test]);
    // The latest closing counts, in whatever order they are given.
    assert_eq!(of(&ids, &[50, 550, 300]), of(&ids, &[550]));
    // Once it is full again, it is the window that it would have been.
    ids.push(begin(7));
    let full = [Train, Train, Train, Dev, Gate, Gate, Test];
    assert_eq!(of(&ids, &[550]), full);
    assert_eq!(of(&ids, &[]), full);
}

#[test]
fn a_conversation_that_you_take_up_again_stays_where_it_began() {
    let s = Store::new();
    let old = s.conversation("old", 100, &[]);
    let ids: Vec<_> = [200, 300, 400]
        .iter()
        .map(|at| s.conversation(&format!("c{at}"), *at, &[Said::Allow]))
        .chain([old.clone()])
        .collect();
    let r = recipe(1, 1, 1, &kernel::CHECKS);
    let brief = |ids: &[ConversationId]| {
        let placed = windows(&s.store, ids, &r, &[]).unwrap();
        let brief = |p: &Placed| (p.id.0.clone(), p.counts, p.window);
        placed.iter().map(brief).collect::<Vec<_>>()
    };
    let before = brief(&ids);
    assert_eq!(before[0], ("old".to_string(), false, Train));
    // You answer in it after every other began. It is still the oldest,
    // and not in the test window. It has an outcome now.
    s.answer(&old, 900, Said::Deny);
    let after = brief(&ids);
    assert_eq!(after[0], ("old".to_string(), true, Train));
    assert_eq!(after[1..], before[1..]);
}
