//! `eft list`, run as the real binary on logs written by the real
//! `JsonlStore` in a temp dir.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use event_log::{EventDraft, JsonlStore, LogStore};
use serde_json::{Value, json};
use tempfile::TempDir;
use types::{Body, By, ConversationId, ConversationStarted, ConversationState, EndReason};

/// Appends `bodies` to the log of `id`, one a minute from `hour`:00.
fn log(store: &JsonlStore, id: &str, hour: u32, bodies: Vec<Body>) {
    let conv = ConversationId(id.into());
    let fence = store.acquire(&conv).unwrap();
    for (minute, body) in bodies.into_iter().enumerate() {
        let draft = EventDraft {
            ts: format!("2026-12-03T{hour:02}:{minute:02}:00.000Z")
                .parse()
                .unwrap(),
            call: None,
            cand: None,
            by: By::Kernel,
            body,
        };
        store.append(&conv, draft, fence).unwrap();
    }
    store.release(&conv, fence).unwrap();
}

fn started(workspace: &str) -> Body {
    Body::ConversationStarted(ConversationStarted {
        workspace: workspace.into(),
    })
}

fn state(state: ConversationState) -> Body {
    Body::ConversationState(state)
}

/// Four conversations: one whose turn failed, one that runs, one that
/// waits for an answer, and one that was only started.
fn build() -> TempDir {
    let dir = TempDir::new().unwrap();
    let store = JsonlStore::new(dir.path());
    let ended = state(ConversationState::Ended {
        reason: EndReason::Failed,
    });
    let running = |step| state(ConversationState::Running { step });
    log(
        &store,
        "conv_ended",
        9,
        vec![started("/w/one"), running(1), ended],
    );
    log(
        &store,
        "conv_running",
        11,
        vec![started("/w/two"), running(1), running(2)],
    );
    log(
        &store,
        "conv_asking",
        10,
        vec![
            started("/w/three"),
            running(1),
            state(ConversationState::AwaitingAnswer),
        ],
    );
    log(&store, "conv_new", 8, vec![started("/w/four")]);
    dir
}

fn eft(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.args(args).arg("--store").arg(root);
    cmd
}

fn run(root: &Path, args: &[&str]) -> Output {
    eft(root, args).output().unwrap()
}

fn stdout(out: &Output) -> Vec<String> {
    String::from_utf8(out.stdout.clone())
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn list_prints_one_line_per_conversation_the_latest_first() {
    let dir = build();
    let out = run(dir.path(), &["list"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty());
    let rows: Vec<Vec<String>> = stdout(&out)
        .iter()
        .map(|l| l.split("  ").map(|c| c.trim().to_owned()).collect())
        .map(|cells: Vec<String>| cells.into_iter().filter(|c| !c.is_empty()).collect())
        .collect();
    assert_eq!(
        rows,
        [
            [
                "conv_running",
                "running, step 2",
                "2026-12-03T11:02:00.000Z",
                "/w/two"
            ],
            [
                "conv_asking",
                "waiting for your answer",
                "2026-12-03T10:02:00.000Z",
                "/w/three"
            ],
            ["conv_ended", "idle", "2026-12-03T09:02:00.000Z", "/w/one"],
            ["conv_new", "idle", "2026-12-03T08:00:00.000Z", "/w/four"],
        ]
    );
    // The columns line up.
    let lines = stdout(&out);
    let at = |l: &String| l.find("2026-").unwrap();
    assert!(lines.iter().all(|l| at(l) == at(&lines[0])), "{lines:?}");
}

#[test]
fn list_json_prints_one_object_per_conversation() {
    let dir = build();
    let out = run(dir.path(), &["list", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let lines: Vec<Value> = stdout(&out)
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        lines,
        [
            json!({"id": "conv_running", "state": {"state": "Running", "step": 2},
                "last_activity": "2026-12-03T11:02:00.000Z", "workspace": "/w/two"}),
            json!({"id": "conv_asking", "state": {"state": "AwaitingAnswer"},
                "last_activity": "2026-12-03T10:02:00.000Z", "workspace": "/w/three"}),
            json!({"id": "conv_ended", "state": {"state": "Ended", "reason": "Failed"},
                "last_activity": "2026-12-03T09:02:00.000Z", "workspace": "/w/one"}),
            json!({"id": "conv_new", "state": {"state": "Idle"},
                "last_activity": "2026-12-03T08:00:00.000Z", "workspace": "/w/four"}),
        ]
    );
}

#[test]
fn a_store_with_no_conversation_lists_nothing() {
    let dir = TempDir::new().unwrap();
    let list = |args: &[&str]| {
        let out = run(dir.path(), args);
        assert_eq!(out.status.code(), Some(0));
        assert!(out.stdout.is_empty() && out.stderr.is_empty());
    };
    list(&["list"]);
    // A conversation that has no event yet is not listed either.
    let store = JsonlStore::new(dir.path());
    store.acquire(&ConversationId("conv_empty".into())).unwrap();
    list(&["list"]);
    list(&["list", "--json"]);
}

#[test]
fn a_store_that_is_not_there_is_an_error() {
    let dir = TempDir::new().unwrap();
    let out = run(&dir.path().join("typo"), &["list"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.starts_with("eft: there is no store at "), "{err}");
}

#[test]
fn a_state_far_from_the_end_of_a_long_log_is_found() {
    let dir = TempDir::new().unwrap();
    // In segments of a few events each.
    let store = JsonlStore::new(dir.path()).with_segment_bytes(4096);
    let filler = |n: usize| (0..n).map(|_| started("/w")).collect::<Vec<_>>();
    // More events than one read takes, and only the second is a state.
    let mut first = vec![started("/w"), state(ConversationState::Running { step: 7 })];
    first.extend(filler(58));
    log(&store, "conv_long", 0, first);
    for hour in 1..5 {
        log(&store, "conv_long", hour, filler(60));
    }
    let out = run(dir.path(), &["list", "--json"]);
    let line: Value = serde_json::from_str(&stdout(&out)[0]).unwrap();
    assert_eq!(line["state"], json!({"state": "Running", "step": 7}));
    assert_eq!(line["last_activity"], "2026-12-03T04:59:00.000Z");
}

#[test]
fn a_log_that_cannot_be_read_is_named_and_the_others_are_listed() {
    let dir = build();
    let segment = dir
        .path()
        .join("conversations/conv_asking/log/00000000000000000001.jsonl");
    fs::write(&segment, "not json\n").unwrap();
    let out = run(dir.path(), &["list"]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8(out.stderr.clone()).unwrap();
    assert!(err.starts_with("eft: conv_asking: "), "{err}");
    let ids: Vec<String> = stdout(&out)
        .iter()
        .map(|l| l.split(' ').next().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ["conv_running", "conv_ended", "conv_new"]);
}

#[test]
fn a_tie_is_listed_by_id_and_a_line_cut_short_is_not_read() {
    let dir = TempDir::new().unwrap();
    let store = JsonlStore::new(dir.path());
    for id in ["conv_b", "conv_a"] {
        log(&store, id, 7, vec![started("/w")]);
    }
    // What a crash in the middle of an append leaves.
    let segment = dir
        .path()
        .join("conversations/conv_a/log/00000000000000000001.jsonl");
    let mut file = fs::OpenOptions::new().append(true).open(segment).unwrap();
    file.write_all(br#"{"v":1,"seq":2,"ts":"2026-12-03T23:0"#)
        .unwrap();

    let out = run(dir.path(), &["list"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty());
    let lines = stdout(&out);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("conv_a  idle  2026-12-03T07:00:00.000Z"));
    assert!(lines[1].starts_with("conv_b  idle  2026-12-03T07:00:00.000Z"));
}

#[test]
fn a_workspace_cannot_move_the_cursor_or_break_its_line() {
    let dir = TempDir::new().unwrap();
    let store = JsonlStore::new(dir.path());
    // An escape sequence, a new line, and a turn of the text's direction.
    log(&store, "conv_a", 1, vec![started("/w/\x1b[2J\n\u{202e}x")]);
    let lines = stdout(&run(dir.path(), &["list"]));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].ends_with(r"  /w/\u{1b}[2J\n\u{202e}x"),
        "{lines:?}"
    );
}

#[test]
fn a_closed_pipe_ends_list_quietly() {
    let dir = TempDir::new().unwrap();
    let store = JsonlStore::new(dir.path());
    // More output than a pipe holds.
    let workspace = format!("/w/{}", "x".repeat(64_000));
    for n in 0..4 {
        log(&store, &format!("conv_{n}"), 1, vec![started(&workspace)]);
    }
    let mut child = eft(dir.path(), &["list"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    lines.read_line(&mut first).unwrap();
    drop(lines);
    let out = child.wait_with_output().unwrap();
    assert!(first.starts_with("conv_"));
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty());
}
