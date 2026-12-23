//! The windows of training of the agent at a source: by the recipe that
//! `main` has, over the conversations of its store. A change of the recipe
//! closes the gate window.

use std::fs;
use std::path::Path;
use std::process::Command;

use event_log::{EventDraft, JsonlStore, LogStore};
use harness::{Error, windows};
use kernel::Window::{self, Dev, Gate, Test, Train};
use types::{
    BlobRef, Body, By, CallDeclared, CallId, CallState, CallStateChange, Claims, ConversationId,
    ConversationStarted, Decision, Digest, Risk, Timestamp,
};

const MANIFEST: &str = "store = \"../store\"\n\n[plugins]\nmessages = \"context-basic\"\n\
    models = [\"model-http\"]\n\n[model]\nadapter = \"model-http\"\nname = \"m\"\n\
    max_tokens = 1\ncontext_tokens = 1000\n\n[budget]\nmodel_calls = 1\n";

/// A recipe with windows of one, two and one, and this many queries.
fn recipe(queries: u32) -> String {
    format!(
        "[objective]\noutcomes = [\"allowed_not_refused\"]\n\n[windows]\ndev = 1\ngate = 2\n\
         test = 1\n\n[gate]\nrule = \"net_gain >= 1\"\nregressions = 0\nreproduce = 2\ncap = 1\n\
         queries = {queries}\n"
    )
}

fn git(source: &Path, at: u64, args: &[&str]) {
    let date = format!("@{at} +0000");
    let out = Command::new("git")
        .arg("-C")
        .arg(source)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"])
        .arg("commit.gpgsign=false")
        .args(args)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// Commits everything in `source`, at `at` seconds since 1970.
fn commit(source: &Path, at: u64) {
    git(source, at, &["add", "-A"]);
    git(source, at, &["commit", "-q", "-m", "at"]);
}

/// A conversation that begins half a second after `at` seconds, in which a
/// call asks you and you allow it.
fn conversation(store: &JsonlStore, at: u64) {
    let c = ConversationId(format!("c{at}"));
    let call = CallId("1.1.1".into());
    let fence = store.acquire(&c).unwrap();
    let state = |state, verdict| {
        Body::CallState(CallStateChange {
            state,
            verdict,
            reason: None,
            deadline: (state == CallState::Asking).then_some(Timestamp::MAX),
        })
    };
    let started = ConversationStarted {
        workspace: "/w".into(),
        snapshot: None,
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
    let events = [
        (None, Body::ConversationStarted(started)),
        (Some(&call), Body::CallDeclared(declared)),
        (Some(&call), state(CallState::Deciding, None)),
        (Some(&call), state(CallState::Asking, Some(Decision::Ask))),
        (Some(&call), state(CallState::Granted, None)),
    ];
    for (call, body) in events {
        let draft = EventDraft {
            ts: Timestamp::from_ms(at * 1000 + 500),
            call: call.cloned(),
            cand: None,
            by: By::Kernel,
            body,
        };
        store.append(&c, draft, fence).unwrap();
    }
    store.release(&c, fence).unwrap();
}

#[test]
fn a_commit_that_changes_the_recipe_opens_a_new_gate_window() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    fs::create_dir_all(&source).unwrap();
    git(&source, 0, &["init", "-q", "-b", "main"]);
    let store = JsonlStore::new(tmp.path().join("store"));
    for at in [100, 200, 300, 400, 500, 600] {
        conversation(&store, at);
    }
    let placed = || -> Vec<(String, Window)> {
        let placed = windows(&source).unwrap();
        assert!(placed.iter().all(|p| p.counts));
        placed.into_iter().map(|p| (p.id.0, p.window)).collect()
    };
    let named = |windows: &[Window]| -> Vec<(String, Window)> {
        let ids = [
            "c100", "c200", "c300", "c400", "c500", "c600", "c2000", "c3000",
        ];
        let ids = ids.iter().map(|id| id.to_string());
        ids.zip(windows.iter().copied()).collect()
    };

    // A source with no recipe has no windows. Its store is another one yet.
    let other = MANIFEST.replace("../store", "../other");
    fs::write(source.join("eft.toml"), other).unwrap();
    commit(&source, 700);
    let e = windows(&source).err().unwrap();
    assert!(
        matches!(&e, Error::Source(why) if why.contains("has no train.toml")),
        "{e}"
    );

    // You write the recipe after six conversations. The commit that
    // writes it closes no gate window: nothing was held back before it.
    fs::write(source.join("eft.toml"), MANIFEST).unwrap();
    fs::write(source.join("train.toml"), recipe(30)).unwrap();
    commit(&source, 1_000);
    let open = named(&[Train, Train, Dev, Gate, Gate, Test]);
    assert_eq!(placed(), open);
    // The same store gives the same windows.
    assert_eq!(placed(), open);

    // A commit that leaves the recipe as it is closes none either, and a
    // change to it counts only once it is committed.
    fs::write(source.join("eft.toml"), MANIFEST.replace("\"m\"", "\"n\"")).unwrap();
    commit(&source, 1_500);
    fs::write(source.join("train.toml"), recipe(20)).unwrap();
    assert_eq!(placed(), open);

    // A conversation begins, and you commit the change in the same second.
    conversation(&store, 2_000);
    let seven = [Train, Train, Train, Dev, Gate, Gate, Test];
    assert_eq!(placed(), named(&seven));
    // The commit closes the gate window: what it held is shown to the
    // search. The conversation of that second was there, in the test
    // window, which is as it was.
    commit(&source, 2_000);
    let closed = [Train, Train, Train, Train, Train, Dev, Test];
    assert_eq!(placed(), named(&closed));

    // The new gate window holds what leaves the test window from then on.
    conversation(&store, 3_000);
    let next = [Train, Train, Train, Train, Train, Dev, Gate, Test];
    assert_eq!(placed(), named(&next));

    // An earlier version runs, which had no recipe and another store. The
    // windows are still those of main.
    git(&source, 0, &["checkout", "-q", "--detach", "HEAD~3"]);
    assert_eq!(placed(), named(&next));
    git(&source, 0, &["checkout", "-q", "main"]);

    // A recipe that is not valid gives no windows.
    let unknown = recipe(20).replace("net_gain >= 1", "net_gain > 1");
    fs::write(source.join("train.toml"), unknown).unwrap();
    commit(&source, 4_000);
    let e = windows(&source).err().unwrap();
    assert!(matches!(e, Error::Recipe(_)), "{e}");
    let e = e.to_string();
    assert!(e.starts_with("train.toml: ") && e.contains("rule"), "{e}");
}
