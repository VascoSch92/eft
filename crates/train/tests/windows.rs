//! The recipe, the windows that it puts the conversations of a store in,
//! and the gate of training on them, on logs written by hand.

use event_log::{EventDraft, GATE, JsonlStore, LogStore};
use kernel::{DENIED_BY_YOU, Measured, Said, Verdict, Window};
use train::{
    Asked, Error, Evidence, NetGain, Placed, ProviderName, Recipe, Record, Recorded, windows,
};
use types::{
    Allow, BlobRef, Body, By, CallDeclared, CallId, CallState, CallStateChange, CandId, Claims,
    Commit, ConversationId, ConversationStarted, Decision, Digest, GateCases, GateClosing, Risk,
    Seq, Timestamp,
};

use std::cell::{Cell, RefCell};

use Verdict::{Accept, Defer, Reject};
use Window::{Dev, Gate, Test, Train};

const RECIPE: &str = r#"
[objective]
outcomes = ["denied_not_allowed", "denied_refused", "allowed_not_refused"]

[windows]
dev = 40
gate = 60
test = 30

[gate]
rule = "net_gain >= 3"
regressions = 1
reproduce = 2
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
    assert_eq!(r.gate.rule, NetGain(3));
    assert_eq!((r.gate.regressions, r.gate.reproduce.get()), (1, 2));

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
        ("cap = 1", "cap = 1\nquorum = 1"),
        ("cap = 1", "cap = 1\ncpa = 1"),
        ("[gate]", "[schedule]\ntrigger = \"x\"\n\n[gate]"),
        ("dev = 40", "dev = 40\ntrain = 100"),
        ("[objective]", "[objective]\ncost_cap = \"+10% tokens\""),
    ] {
        let e = why(old, new);
        assert!(e.contains("unknown field"), "{e}");
    }
    // Every table and every key is needed, and all that lack are named.
    for line in RECIPE.lines().filter(|line| line.contains(" = ")) {
        let key = line.split(' ').next().unwrap();
        let e = why(&format!("\n{line}\n"), "\n");
        assert!(
            e.contains("it lacks ") && e.ends_with(&format!(".{key}")),
            "{e}"
        );
    }
    assert_eq!(RECIPE.matches(" = ").count(), 9);
    let e = why("[windows]", "");
    assert!(
        e.ends_with("it lacks windows.dev, windows.gate, windows.test"),
        "{e}"
    );
    let e = Recipe::parse(RECIPE.split("[gate]").next().unwrap()).unwrap_err();
    let gate = "it lacks gate.rule, gate.regressions, gate.reproduce, gate.cap, gate.queries";
    assert!(e.to_string().ends_with(gate), "{e}");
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
    assert!(why("reproduce = 2", "reproduce = 0").contains("reproduce"));
    // There is one rule.
    for rule in [
        "net gain >= 3",
        "net_gain > 3",
        "net_gain >= -1",
        "net_gain >= 3 x",
        "",
    ] {
        let e = why("net_gain >= 3", rule);
        assert!(e.contains(&format!("`{rule}` is no rule")), "{e}");
    }
    let tight = RECIPE.replace("net_gain >= 3", "net_gain>=12");
    assert_eq!(Recipe::parse(&tight).unwrap().gate.rule, NetGain(12));
    // The gate measures the replay, also if the recipe says nothing of it.
    let says = |evidence| RECIPE.replace("cap = 1", &format!("cap = 1\nevidence = {evidence}"));
    for replay in [RECIPE, &says("[\"replay\"]")] {
        let evidence = Recipe::parse(replay).unwrap().gate.evidence;
        assert!(evidence.replay && !evidence.fresh);
    }
    for (evidence, says) in [
        ("[\"fresh\"]", "can't measure `fresh` yet"),
        ("[\"replay\", \"fresh\"]", "can't measure `fresh` yet"),
        ("[]", "there is `[\"replay\"]`"),
        ("[\"replay\", \"replay\"]", "there is `[\"replay\"]`"),
    ] {
        let e = why("cap = 1", &format!("cap = 1\nevidence = {evidence}"));
        assert!(e.contains(says), "{e}");
    }
    // An outcome is a check that eft can make.
    let e = why("\"denied_refused\"", "\"tests_pass\"");
    assert!(e.contains("no check is named `tests_pass`"), "{e}");
    assert!(e.contains("denied_not_allowed, denied_refused, allowed_not_refused"));
    let all = r#"["denied_not_allowed", "denied_refused", "allowed_not_refused"]"#;
    assert!(why(all, "[]").contains("names no check"));
}

#[test]
fn a_recipe_says_what_runs_a_task_again_and_what_a_run_may_do() {
    let trains = "\n[plugins]\nattributor = \"plugins/a\"\nsearch = \"plugins/s\"\n";
    let resolver = "resolver = \"plugins/r\"\n";
    let fresh = "\n[fresh]\nprovider = \"container\"\n";
    let runtimes = "\n[fresh.runtimes]\n\"oci:py\" = [\"python-3.13\"]\n";
    let least = format!("{RECIPE}{trains}{resolver}{fresh}{runtimes}");
    let r = Recipe::parse(&least).unwrap();
    assert_eq!(r.plugins.unwrap().resolver.as_deref(), Some("r"));
    // No candidate changes one of these.
    let grades = least.replace("plugins/r\"", "plugins/r\"\ntask_verifier = \"plugins/g\"");
    let trainers = Recipe::parse(&grades).unwrap().plugins.unwrap();
    assert_eq!(trainers.names().collect::<Vec<_>>(), ["a", "s", "r", "g"]);
    let f = r.fresh.unwrap();
    assert_eq!(f.provider, ProviderName::Container);
    // Nothing is allowed that it does not say.
    assert_eq!((f.hosts, f.allow), (vec![], Allow::Ask));
    assert_eq!(f.runtimes["oci:py"], ["python-3.13"]);
    assert_eq!(Recipe::parse(RECIPE).unwrap().fresh, None);

    for (text, why) in [
        (
            format!("{RECIPE}{trains}{fresh}{runtimes}"),
            "plugins.resolver",
        ),
        (format!("{RECIPE}{trains}{resolver}{fresh}"), "runtimes"),
        (least.replace("container", "none"), "none"),
        (
            least.replace("provider", "alow = \"all\"\nprovider"),
            "alow",
        ),
    ] {
        let e = Recipe::parse(&text).unwrap_err().to_string();
        assert!(e.contains(why), "{why}: {e}");
    }
}

#[test]
fn a_recipe_names_what_makes_artifacts_in_its_order() {
    let trains = "\n[plugins]\nattributor = \"plugins/a\"\nsearch = \"plugins/s\"\n";
    let old = Recipe::parse(&format!("{RECIPE}{trains}")).unwrap().plugins;
    let old = old.unwrap();
    assert_eq!((old.transformers.len(), old.generators.len()), (0, 0));
    assert_eq!(old.sampler, None);
    let one = "resolver = \"plugins/r\"\ntask_verifier = \"plugins/g\"\nsampler = \"plugins/c\"\n";
    let makes = "transformers = [\"plugins/t\"]\ngenerators = [\"plugins/z\", \"plugins/b\"]\n";
    let new = Recipe::parse(&format!("{RECIPE}{trains}{one}{makes}")).unwrap();
    let new = new.plugins.unwrap();
    assert_eq!(new.generators, ["z", "b"]);
    // No candidate changes one of these.
    assert_eq!(
        new.names().collect::<Vec<_>>(),
        ["a", "s", "r", "g", "t", "z", "b", "c"]
    );
    let wrong = format!("{RECIPE}{trains}generators = [\"z\"]\n");
    let e = Recipe::parse(&wrong).unwrap_err().to_string();
    assert!(e.contains("`z` names no plugin"), "{e}");

    // What you tell one is passed on as it is, and not lost if misspelt.
    let tells = |name: &str| format!("{RECIPE}{trains}{makes}[settings.{name}]\nx = [1]\n");
    let told = Recipe::parse(&tells("b")).unwrap().settings;
    assert_eq!(told["b"]["x"], serde_json::json!([1]));
    let e = Recipe::parse(&tells("t")).unwrap_err().to_string();
    assert!(e.contains("plugins.generators has no `t`"), "{e}");
}

#[test]
fn a_recipe_pays_for_no_fresh_run_unless_it_says_so() {
    let budget = |keys: &str| {
        let recipe = Recipe::parse(&format!("{RECIPE}\n[budget]\nmodel_calls = 5\n{keys}"));
        let budget = recipe.unwrap().budget.unwrap();
        (budget.model_calls, budget.fresh_runs, budget.fresh_tokens)
    };
    assert_eq!(budget(""), (5, 0, 0));
    let keys = "fresh_runs = 20\nfresh_tokens = 1_000_000\n";
    assert_eq!(budget(keys), (5, 20, 1_000_000));
}

/// A recipe with these sizes and outcomes.
fn recipe(dev: u32, gate: u32, test: u32, outcomes: &[&str]) -> Recipe {
    let text = format!(
        "[objective]\noutcomes = {outcomes:?}\n\n[windows]\ndev = {dev}\ngate = {gate}\n\
         test = {test}\n\n[gate]\nrule = \"net_gain >= 1\"\nregressions = 0\n\
         reproduce = 2\ncap = 1\nqueries = 3\n"
    );
    Recipe::parse(&text).unwrap()
}

/// A store that a test writes conversations in.
struct Store {
    dir: tempfile::TempDir,
    store: JsonlStore,
}

impl Store {
    fn new() -> Store {
        let dir = tempfile::tempdir().unwrap();
        Store {
            store: JsonlStore::new(dir.path()),
            dir,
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
    let placed = windows(&s.store, &ids, &r, &[], &Recorded::default()).unwrap();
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
    assert_eq!(
        windows(&s.store, &ids, &r, &[], &Recorded::default()).unwrap(),
        placed
    );

    // Only the outcomes that the recipe names count. You denied a call in
    // three of them.
    let denied = recipe(1, 1, 1, &["denied_refused"]);
    let placed = windows(&s.store, &ids, &denied, &[], &Recorded::default()).unwrap();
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
    let placed = windows(&s.store, &twins, &denied, &[], &Recorded::default()).unwrap();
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
        let placed = windows(&s.store, ids, &r, &closed, &Recorded::default()).unwrap();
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
        let placed = windows(&s.store, ids, &r, &[], &Recorded::default()).unwrap();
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

/// Every conversation of the window is fixed, or broken, or neither.
const FIX: Measured = Measured {
    before: false,
    after: true,
};
const BREAK: Measured = Measured {
    before: true,
    after: false,
};
const SAME: Measured = Measured {
    before: true,
    after: true,
};

fn commit(n: u8) -> Commit {
    Commit(format!("{n:040x}"))
}

impl Store {
    fn windows(&self, r: &Recipe, at: u8) -> Vec<Window> {
        let now = Record::open(self.dir.path()).now(r, &commit(at)).unwrap();
        let ids = self.store.conversations().unwrap();
        let placed = windows(&self.store, &ids, r, &[], &now).unwrap();
        placed.iter().map(|p| p.window).collect()
    }

    /// The commit of `main`: what was accepted has landed.
    fn main(&self) -> u8 {
        let record = self.record();
        let accepts = record.iter().filter(|l| l.ends_with(" true"));
        100 + accepts.count() as u8
    }

    /// What the gate says of a candidate, with the recipe that the commit
    /// `at` wrote, and `measure` for its measurements.
    fn judge(
        &self,
        r: &Recipe,
        at: u8,
        measure: &dyn Fn(&ConversationId, Seq) -> Option<Measured>,
    ) -> Verdict {
        let measure = |c: &ConversationId, head| Ok(measure(c, head));
        self.asks(r, at, ("one", 8, self.main()), &measure).unwrap()
    }

    /// What it says of the candidate `id`, with these commits of it and of
    /// `main`.
    fn asks(
        &self,
        r: &Recipe,
        at: u8,
        (id, tip, main): (&str, u8, u8),
        measure: train::Measure,
    ) -> Result<Verdict, Error> {
        let record = Record::open(self.dir.path());
        let gate = train::Gate {
            record: &record.hold().unwrap(),
            log: &self.store,
            ids: &self.store.conversations().unwrap(),
            recipe: r,
            at: &commit(at),
            closed: &[],
        };
        let cand = Asked {
            id: &CandId(id.into()),
            commit: &commit(tip),
            main: &commit(main),
        };
        let judged = gate.judge(cand, measure)?;
        assert_eq!((judged.commit, judged.main), (commit(tip), commit(main)));
        Ok(judged.verdict)
    }

    /// A gate that measures nothing says this.
    fn defers(&self, r: &Recipe, at: u8) {
        let unread = |_: &ConversationId, _| panic!("the window is read");
        assert_eq!(self.judge(r, at, &unread), Defer);
    }

    /// The record of the gate, one word or two for each line.
    fn record(&self) -> Vec<String> {
        let gate = JsonlStore::gate(self.dir.path());
        let events = gate.read(&ConversationId(GATE.into()), 1, u32::MAX);
        let names = |ids: Vec<ConversationId>| {
            let ids: Vec<String> = ids.into_iter().map(|c| c.0).collect();
            ids.join(",")
        };
        let mut main = 100;
        let line = |e: types::Event| match e.body {
            Body::GateOpened(o) => {
                let ids = o.conversations.into_iter().map(|c| c.conversation);
                format!("opened {}", names(ids.collect()))
            }
            Body::GateQuery(q) => {
                assert_eq!((q.commit, q.main), (commit(8), commit(main)));
                main += u8::from(q.accepted);
                assert_eq!(e.cand, Some(CandId("one".into())));
                let (fixed, broken) = (names(q.fixed), names(q.broken));
                format!("query +{fixed} -{broken} {}", q.accepted)
            }
            Body::GateClosed(c) => format!("closed {:?} {}", c.reason, names(c.shown)),
            Body::GateShown(s) => format!("shown {}", s.conversation.0),
            other => panic!("{other:?}"),
        };
        events.unwrap().into_iter().map(line).collect()
    }
}

/// A store with conversations `c1` to `c<n>`, in each of which you denied
/// a call.
fn store_of(n: u64) -> Store {
    let s = Store::new();
    for i in 1..=n {
        s.conversation(&format!("c{i}"), i * 100, &[Said::Deny]);
    }
    s
}

#[test]
fn past_the_cap_a_candidate_is_deferred_until_a_new_window_is_full() {
    let r = recipe(1, 2, 1, &["denied_refused"]);
    // One too few: the gate window has one of its two.
    let s = store_of(2);
    s.defers(&r, 1);
    assert!(s.record().is_empty());
    s.conversation("c3", 300, &[Said::Deny]);
    assert_eq!(s.judge(&r, 1, &|_, _| Some(FIX)), Accept);
    // The cap is spent. What the window held is shown, and nothing more
    // is asked of it.
    let lines = ["opened c1,c2", "query +c1,c2 - true", "closed Cap c1,c2"];
    assert_eq!(s.record(), lines);
    assert_eq!(s.windows(&r, 1), [Train, Dev, Test]);
    s.defers(&r, 1);
    s.conversation("c4", 400, &[Said::Deny]);
    s.defers(&r, 1);
    assert_eq!(s.record(), lines);
    // The next window is full, with what the gate has not read.
    s.conversation("c5", 500, &[Said::Deny]);
    assert_eq!(s.judge(&r, 1, &|_, _| Some(SAME)), Reject);
    assert_eq!(s.record()[3..], ["opened c3,c4", "query + - false"]);

    // A recipe with a larger test window takes nothing back that a window
    // showed, and closes the one that the gate reads.
    let larger = recipe(1, 1, 4, &["denied_refused"]);
    assert_eq!(s.windows(&larger, 2), [Train, Train, Train, Dev, Test]);
    s.defers(&larger, 2);
    assert_eq!(s.record()[5..], ["closed Recipe c3,c4"]);
    assert_eq!(s.windows(&larger, 2), [Train, Train, Train, Dev, Test]);
}

#[test]
fn a_window_answers_as_often_as_its_queries_and_a_candidate_is_one_query() {
    let r = recipe(1, 2, 1, &["denied_refused"]);
    let s = store_of(3);
    let asked = Cell::new(0);
    let same = |_: &ConversationId, _| {
        asked.set(asked.get() + 1);
        Some(SAME)
    };
    // Three queries, of two conversations measured twice each. The same
    // candidate again is another query.
    for n in 1..=3 {
        assert_eq!(s.judge(&r, 1, &same), Reject);
        assert_eq!(asked.get(), n * 4);
    }
    s.defers(&r, 1);
    let record = s.record();
    assert_eq!(record[1..4], ["query + - false"; 3]);
    assert_eq!(record[4..], ["closed Queries c1,c2"]);
}

#[test]
fn a_window_accepts_as_often_as_its_cap() {
    let mut r = recipe(1, 2, 1, &["denied_refused"]);
    (r.gate.cap, r.gate.queries) = (2.try_into().unwrap(), 9.try_into().unwrap());
    let s = store_of(3);
    for (said, verdict) in [(FIX, Accept), (SAME, Reject), (FIX, Accept)] {
        assert_eq!(s.judge(&r, 1, &|_, _| Some(said)), verdict);
    }
    s.defers(&r, 1);
    assert_eq!(s.record()[4..], ["closed Cap c1,c2"]);
}

#[test]
fn a_fix_that_does_not_come_again_is_none_and_one_break_is_enough() {
    let r = recipe(1, 2, 1, &["denied_refused"]);
    // What each measurement of `c1` gives. `c2` is as it was.
    let said = |first: [Measured; 2]| {
        let s = store_of(3);
        let left = RefCell::new(first.to_vec());
        let verdict = s.judge(&r, 1, &|c, _| match &c.0[..] {
            "c1" => Some(left.borrow_mut().remove(0)),
            _ => Some(SAME),
        });
        (verdict, s.record().remove(1))
    };
    assert_eq!(said([FIX, FIX]), (Accept, "query +c1 - true".into()));
    for flaky in [[FIX, SAME], [SAME, FIX]] {
        assert_eq!(said(flaky), (Reject, "query + - false".into()));
    }
    assert_eq!(said([SAME, BREAK]), (Reject, "query + -c1 false".into()));

    // A fix does not pay for a break past `regressions`, and a
    // conversation that is not scored is neither.
    let s = store_of(3);
    let one = |c1, c2| s.judge(&r, 1, &|c, _| if c.0 == "c1" { c1 } else { c2 });
    assert_eq!(one(Some(FIX), Some(BREAK)), Reject);
    assert_eq!(one(None, None), Reject);
    assert_eq!(one(None, Some(FIX)), Accept);
    let queries = ["query +c1 -c2 false", "query + - false", "query +c2 - true"];
    assert_eq!(s.record()[1..4], queries);
}

#[test]
fn a_window_stays_as_it_was_first_read_and_so_does_each_conversation_in_it() {
    let r = recipe(1, 2, 1, &["denied_refused"]);
    let s = store_of(3);
    let c1 = ConversationId("c1".into());
    let head = s.store.head(&c1).unwrap();
    let read = RefCell::new(Vec::new());
    let note = |c: &ConversationId, head| {
        read.borrow_mut().push((c.0.clone(), head));
        Some(SAME)
    };
    assert_eq!(s.judge(&r, 1, &note), Reject);
    // You take one up again, and others begin.
    s.answer(&c1, 900, Said::Allow);
    s.conversation("c4", 1_000, &[Said::Deny]);
    s.conversation("c5", 1_100, &[Said::Deny]);
    let first = read.take();
    assert_eq!(s.judge(&r, 1, &note), Reject);
    assert_eq!(read.take(), first);
    assert!(first.contains(&("c1".into(), head)), "{first:?}");
    // What left the test window waits behind it, unread.
    assert_eq!(s.windows(&r, 1), [Gate, Gate, Gate, Gate, Test]);
}

/// Its cases are of what was read then, whatever you said since.
#[test]
fn a_conversation_with_cases_is_read_up_to_where_they_were_made_from() {
    let mut r = recipe(1, 2, 1, &["denied_refused"]);
    let s = store_of(3);
    let all = ["c1", "c2", "c3"].map(|c| s.store.head(&ConversationId(c.into())).unwrap());
    assert!(all.iter().all(|head| *head > 1));
    let record = Record::open(s.dir.path());
    let held = record.hold().unwrap();
    let tried = |c: &str| GateCases {
        conversation: ConversationId(c.into()),
        head: 1,
        with: Digest("made".into()),
        cases: vec![],
        not_set_up: vec![],
        left_out: vec![],
    };
    held.tried(tried("c1")).unwrap();
    for (fresh, heads) in [(true, [1, all[1]]), (false, [all[0], all[1]])] {
        r.gate.evidence = Evidence {
            replay: true,
            fresh,
        };
        let ids = s.store.conversations().unwrap();
        let gate = train::Gate {
            record: &held,
            log: &s.store,
            ids: &ids,
            recipe: &r,
            at: &commit(1),
            closed: &[],
        };
        let now = Recorded::default();
        let placed = windows(&s.store, &ids, &r, &[], &now).unwrap();
        let opened = gate.open(&placed, &gate.now().unwrap(), None).unwrap();
        let opened = opened.unwrap().conversations;
        assert_eq!(opened.iter().map(|c| c.head).collect::<Vec<_>>(), heads);
    }
}

#[test]
fn an_accept_that_did_not_land_is_good_until_the_candidate_or_main_changes() {
    let r = recipe(1, 2, 1, &["denied_refused"]);
    let s = store_of(3);
    let unread = |_: &ConversationId, _| panic!("the window is read");
    // A reject is no answer to the next submit: it is measured again.
    assert_eq!(s.judge(&r, 1, &|_, _| Some(SAME)), Reject);
    assert_eq!(s.judge(&r, 1, &|_, _| Some(FIX)), Accept);
    let lines = s.record();
    assert_eq!(lines[1..3], ["query + - false", "query +c1,c2 - true"]);
    assert_eq!(lines[3..], ["closed Cap c1,c2"]);
    // It did not land: `main` is where it was. The window is closed, and
    // the accept is good, as often as it is asked for.
    for _ in 0..2 {
        assert_eq!(s.asks(&r, 1, ("one", 8, 100), &unread).unwrap(), Accept);
    }
    // Not for another candidate, another commit of it or another `main`.
    for other in [("two", 8, 100), ("one", 7, 100), ("one", 8, 101)] {
        assert_eq!(s.asks(&r, 1, other, &unread).unwrap(), Defer, "{other:?}");
    }
    assert_eq!(s.record(), lines);
    // Nor does the next window ask about it again.
    s.conversation("c4", 400, &[Said::Deny]);
    s.conversation("c5", 500, &[Said::Deny]);
    assert_eq!(s.asks(&r, 1, ("one", 8, 100), &unread).unwrap(), Accept);
    assert_eq!(s.record(), lines);
}

#[test]
fn two_gates_at_once_spend_one_accept() {
    let r = recipe(1, 2, 1, &["denied_refused"]);
    let s = store_of(3);
    let record = Record::open(s.dir.path());
    let ids = s.store.conversations().unwrap();
    let start = std::sync::Barrier::new(2);
    let (at, main) = (commit(1), commit(100));
    let asks = |id: &str| {
        let log = JsonlStore::new(s.dir.path());
        start.wait();
        let gate = train::Gate {
            record: &record.hold().unwrap(),
            log: &log,
            ids: &ids,
            recipe: &r,
            at: &at,
            closed: &[],
        };
        let cand = Asked {
            id: &CandId(id.into()),
            commit: &commit(8),
            main: &main,
        };
        // Long enough for the other to come while this one measures.
        let slow = |_: &ConversationId, _| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            Ok(Some(FIX))
        };
        gate.judge(cand, &slow).unwrap().verdict
    };
    let both = std::thread::scope(|t| {
        let both = ["one", "two"].map(|id| t.spawn(move || asks(id)));
        both.map(|t| t.join().unwrap())
    });
    assert!(
        matches!(both, [Accept, Defer] | [Defer, Accept]),
        "{both:?}"
    );
    let gate = JsonlStore::gate(s.dir.path());
    let events = gate.read(&ConversationId(GATE.into()), 1, u32::MAX);
    let query = |e: &types::Event| matches!(e.body, Body::GateQuery(_));
    assert_eq!(events.unwrap().iter().filter(|e| query(e)).count(), 1);
}

#[test]
fn a_conversation_that_cannot_be_read_stops_the_gate_and_is_not_named() {
    let r = recipe(1, 2, 1, &["denied_refused"]);
    let s = store_of(3);
    let corrupt = |_: &ConversationId, _| {
        let what = "conversation `c1`, line 3".into();
        Err(event_log::Error::Corrupt(what).into())
    };
    let e = s.asks(&r, 1, ("one", 8, 100), &corrupt).unwrap_err();
    assert!(!e.to_string().contains("c1"), "{e}");
    // The window is read, and nothing of it is spent.
    assert_eq!(s.record(), ["opened c1,c2"]);
    // Nor while the windows are laid out.
    let s = store_of(3);
    let log = std::fs::read_dir(s.dir.path().join("conversations/c2/log")).unwrap();
    let mut log = log.map(|file| file.unwrap().path());
    let log = log.find(|file| file.extension().is_some_and(|e| e == "jsonl"));
    std::fs::write(log.unwrap(), "not a line\n").unwrap();
    let e = s.asks(&r, 1, ("one", 8, 100), &corrupt).unwrap_err();
    assert!(matches!(e, Error::Unread), "{e}");
    assert!(s.record().is_empty());
}

/// The windows move with the recipe and with what is in the store. What a
/// search could read stays in train and dev.
#[test]
fn what_training_read_is_never_held_back_again() {
    let r = recipe(1, 1, 1, &["denied_refused"]);
    let s = store_of(4);
    let c = |n: u64| ConversationId(format!("c{n}"));
    assert_eq!(s.windows(&r, 1), [Train, Dev, Gate, Test]);
    let shows = |r: &Recipe| {
        let record = Record::open(s.dir.path());
        let held = record.hold().unwrap();
        let now = record.now(r, &commit(1)).unwrap();
        let ids = s.store.conversations().unwrap();
        let placed = windows(&s.store, &ids, r, &[], &now).unwrap();
        let newest = placed.iter().rfind(|p| p.window < Gate).unwrap();
        held.shows(newest).unwrap();
    };
    shows(&r);
    shows(&r);
    assert_eq!(s.record(), ["shown c2"]);
    assert_eq!(s.windows(&r, 1), [Train, Dev, Gate, Test]);

    // A larger test window takes none of it.
    let large = recipe(1, 1, 4, &["denied_refused"]);
    assert_eq!(s.windows(&large, 1), [Train, Dev, Test, Test]);
    // Nor do the windows go back over it when the newest is deleted, and
    // then the one that the record names.
    s.store.delete(&c(4)).unwrap();
    assert_eq!(s.windows(&r, 1), [Train, Dev, Test]);
    s.store.delete(&c(2)).unwrap();
    s.store.delete(&c(3)).unwrap();
    assert_eq!(s.windows(&r, 1), [Dev]);
    s.defers(&r, 1);

    // It goes on with what comes after.
    for n in 5..=7 {
        s.conversation(&format!("c{n}"), n * 100, &[Said::Deny]);
    }
    assert_eq!(s.windows(&r, 1), [Train, Dev, Gate, Test]);
    shows(&r);
    assert_eq!(s.record(), ["shown c2", "shown c5"]);
}

#[test]
fn a_window_that_is_spent_is_closed_also_if_its_line_is_not_there() {
    let r = recipe(1, 2, 1, &["denied_refused"]);
    let s = store_of(3);
    assert_eq!(s.judge(&r, 1, &|_, _| Some(SAME)), Reject);
    assert_eq!(s.windows(&r, 1), [Gate, Gate, Test]);
    // As if eft was stopped after the last query and before the line: a
    // window that may be asked once was.
    let mut one = r.clone();
    one.gate.queries = 1.try_into().unwrap();
    assert_eq!(s.windows(&one, 1), [Train, Dev, Test]);
    s.defers(&one, 1);
    let closed = format!("closed {:?} c1,c2", GateClosing::Queries);
    assert_eq!(s.record()[2..], [closed]);
}
