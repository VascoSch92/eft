//! `eft log show`, `verify` and `tail`, run as the real binary on logs
//! written by the real `JsonlStore` in a temp dir.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use log::{BlobStore, EventDraft, Fence, JsonlStore, LocalBlobStore, LogStore};
use serde_json::Value;
use tempfile::TempDir;
use types::{
    BlobRef, Body, By, CallId, CallProposed, CallResult, CallState, ConversationId,
    ConversationState, Digest, Input, ModelResponse, Redacted, Retention, Tokens,
};

const CONV: &str = "conv_01JE7Q";

fn conv() -> ConversationId {
    ConversationId(CONV.into())
}

fn draft(call: Option<&str>, body: Body) -> EventDraft {
    EventDraft {
        ts: "2026-12-03T10:15:02.123Z".into(),
        call: call.map(|c| CallId(c.into())),
        cand: None,
        by: By::Kernel,
        body,
    }
}

fn running(step: u32) -> EventDraft {
    draft(
        None,
        Body::ConversationState(ConversationState::Running { step }),
    )
}

/// A log of seven events, with a text, a long, a binary, a redacted and a missing blob:
///
/// 1 conversation.state, 2 input.user "hello world", 3 call.proposed (500
/// bytes), 4 call.result (not UTF-8), 5 model.response (redacted at 6),
/// 7 input.user (never stored).
fn build() -> (TempDir, JsonlStore, Fence) {
    let dir = TempDir::new().unwrap();
    let store = JsonlStore::new(dir.path());
    let blobs = LocalBlobStore::new(dir.path());
    let fence = store.acquire(&conv()).unwrap();
    let append = |call, body| store.append(&conv(), draft(call, body), fence).unwrap();

    store.append(&conv(), running(0), fence).unwrap();
    let message = blobs.put(b"hello world").unwrap();
    append(None, Body::InputUser(Input { message }));
    let args = blobs.put("a".repeat(500).as_bytes()).unwrap();
    append(
        Some("call_1"),
        Body::CallProposed(CallProposed {
            tool: "fs.read".into(),
            args,
        }),
    );
    let output = blobs.put(&[0xff, 0xfe, 0x00]).unwrap();
    append(
        Some("call_1"),
        Body::CallResult(CallResult {
            state: CallState::Done,
            output,
            retention: Retention::Pinned,
        }),
    );
    let response = blobs.put(b"the api key is hunter2").unwrap();
    append(
        None,
        Body::ModelResponse(ModelResponse {
            model: "m".into(),
            response: response.clone(),
            tokens: Tokens {
                input: 1,
                output: 2,
            },
        }),
    );
    blobs
        .redact(
            &store,
            &conv(),
            fence,
            "2026-12-03T10:15:02.123Z".into(),
            &response.blob,
            "leaked a key",
        )
        .unwrap();
    let never_stored = BlobRef {
        blob: Digest(format!("sha256:{}", "0".repeat(64))),
        size: 3,
    };
    append(
        None,
        Body::InputUser(Input {
            message: never_stored,
        }),
    );
    (dir, store, fence)
}

fn segment(root: &Path) -> PathBuf {
    root.join("conversations")
        .join(CONV)
        .join("log/00000000000000000001.jsonl")
}

fn eft(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_eft"));
    cmd.arg("--root").arg(root).args(args);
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

fn json_lines(out: &Output) -> Vec<Value> {
    stdout(out)
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn show_prints_one_line_per_event() {
    let (dir, _store, _) = build();
    let out = run(dir.path(), &["log", "show", CONV]);
    assert_eq!(out.status.code(), Some(0));
    let lines = stdout(&out);
    assert_eq!(lines.len(), 7);
    let kinds = [
        "conversation.state",
        "input.user",
        "call.proposed",
        "call.result",
        "model.response",
        "redacted",
        "input.user",
    ];
    for (i, (line, kind)) in lines.iter().zip(kinds).enumerate() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(fields[0], (i + 1).to_string(), "{line}");
        assert_eq!(fields[1], "2026-12-03T10:15:02.123Z", "{line}");
        assert_eq!(fields[2], kind, "{line}");
    }
    assert!(lines[2].contains("call=call_1"), "{}", lines[2]);
    assert!(!lines[1].contains("call="), "{}", lines[1]);
    // Without --inline-blobs, bodies hold refs, not text.
    assert!(lines[1].contains(r#""blob":"sha256:"#), "{}", lines[1]);
    assert!(!lines[1].contains("hello world"));
}

#[test]
fn show_filters_by_kind() {
    let (dir, _store, _) = build();
    let only = |args: &[&str]| {
        let out = run(dir.path(), &[&["log", "show", CONV], args].concat());
        assert_eq!(out.status.code(), Some(0));
        stdout(&out)
            .iter()
            .map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                format!("{} {}", f[0], f[2])
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        only(&["--kind", "input.user"]),
        ["2 input.user", "7 input.user"]
    );
    let both = ["2 input.user", "4 call.result", "7 input.user"];
    assert_eq!(only(&["--kind", "input.user,call.result"]), both);
    assert_eq!(
        only(&["--kind", "input.user", "--kind", "call.result"]),
        both
    );
    assert!(only(&["--kind", "no.such.kind"]).is_empty());
}

#[test]
fn show_json_prints_the_events_as_stored() {
    let (dir, _store, _) = build();
    let out = run(dir.path(), &["log", "show", CONV, "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let stored = fs::read_to_string(segment(dir.path())).unwrap();
    assert_eq!(String::from_utf8(out.stdout).unwrap(), stored);

    let out = run(
        dir.path(),
        &["log", "show", CONV, "--json", "--kind", "call.result"],
    );
    let events = json_lines(&out);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["seq"], 4);
    assert_eq!(events[0]["call"], "call_1");
}

#[test]
fn show_inline_blobs_puts_the_text_in() {
    let (dir, _store, _) = build();
    let out = run(dir.path(), &["log", "show", CONV, "--inline-blobs"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let lines = stdout(&out);
    assert_eq!(lines.len(), 7);
    assert!(
        lines[1].contains(r#"{"message":"hello world"}"#),
        "{}",
        lines[1]
    );
    let cut = format!("\"{}…[300 more bytes]\"", "a".repeat(200));
    assert!(lines[2].contains(&cut), "{}", lines[2]);
    assert!(lines[3].contains("[3 bytes, not UTF-8]"), "{}", lines[3]);
    assert!(
        lines[4].contains("[redacted: leaked a key]"),
        "{}",
        lines[4]
    );
    assert!(lines[6].contains("[missing]"), "{}", lines[6]);
    assert!(!out.stdout.windows(7).any(|w| w == b"hunter2"));

    let out = run(
        dir.path(),
        &["log", "show", CONV, "--inline-blobs", "--json"],
    );
    assert_eq!(out.status.code(), Some(0));
    let events = json_lines(&out);
    let message = &events[1]["body"]["message"];
    assert_eq!(message["text"], "hello world");
    assert_eq!(message["size"], 11);
    assert!(message["blob"].as_str().unwrap().starts_with("sha256:"));
    assert_eq!(events[1]["kind"], "input.user");
    assert_eq!(events[2]["call"], "call_1");
    assert_eq!(events[3]["body"]["output"]["binary"], true);
    assert_eq!(events[4]["body"]["response"]["redacted"], "leaked a key");
    assert_eq!(events[6]["body"]["message"]["missing"], true);
}

#[test]
fn show_inline_blobs_trusts_redacted_events_over_the_blob_store() {
    // A crash between the `redacted` line and the blob's deletion leaves the bytes.
    let (dir, store, fence) = build();
    let blobs = LocalBlobStore::new(dir.path());
    let message = blobs.put(b"still on disk").unwrap();
    store
        .append(
            &conv(),
            draft(
                None,
                Body::InputUser(Input {
                    message: message.clone(),
                }),
            ),
            fence,
        )
        .unwrap();
    let redacted = Redacted {
        blob: message.blob,
        reason: "a crash came first".into(),
    };
    store
        .append(&conv(), draft(None, Body::Redacted(redacted)), fence)
        .unwrap();

    let out = run(
        dir.path(),
        &[
            "log",
            "show",
            CONV,
            "--inline-blobs",
            "--kind",
            "input.user",
        ],
    );
    let lines = stdout(&out);
    assert!(
        lines[2].contains("[redacted: a crash came first]"),
        "{}",
        lines[2]
    );
    assert!(!lines[2].contains("still on disk"));
}

#[test]
fn verify_an_intact_log() {
    let (dir, _store, _) = build();
    let out = run(dir.path(), &["log", "verify", CONV]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), ["intact: 7 events, the head file matches"]);

    let out = run(dir.path(), &["log", "verify", CONV, "--json"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        json_lines(&out),
        [serde_json::json!({"intact": true, "head": 7})]
    );
}

/// Build the log, change its lines with `edit`, and verify it: the human
/// line and the JSON verdict.
fn verify_tampered(edit: impl FnOnce(&mut Vec<String>)) -> (String, Value) {
    let (dir, store, _) = build();
    drop(store);
    let path = segment(dir.path());
    let text = fs::read_to_string(&path).unwrap();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    edit(&mut lines);
    fs::write(&path, lines.join("\n") + "\n").unwrap();

    let out = run(dir.path(), &["log", "verify", CONV]);
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let human = stdout(&out).join("\n");
    let out = run(dir.path(), &["log", "verify", CONV, "--json"]);
    assert_eq!(out.status.code(), Some(4), "{out:?}");
    let verdict = json_lines(&out).remove(0);
    assert_eq!(verdict["intact"], false);
    (human, verdict)
}

#[test]
fn verify_names_the_seq_of_an_edited_line() {
    let (human, verdict) = verify_tampered(|lines| {
        lines[2] = lines[2].replace("fs.read", "fs.wipe");
    });
    assert!(
        human.starts_with("broken at seq 3: the line was changed"),
        "{human}"
    );
    assert_eq!(verdict["seq"], 3);
    assert_eq!(verdict["problem"], "edited");
}

#[test]
fn verify_names_the_seq_of_an_edited_last_line() {
    // No later line records its hash; the head file does.
    let (human, verdict) = verify_tampered(|lines| {
        lines[6] = lines[6].replace(r#""size":3"#, r#""size":4"#);
    });
    assert!(
        human.starts_with("broken at seq 7: the line was changed"),
        "{human}"
    );
    assert_eq!(verdict["seq"], 7);
    assert_eq!(verdict["problem"], "edited");
}

#[test]
fn verify_names_the_seq_of_a_deleted_line() {
    let (human, verdict) = verify_tampered(|lines| {
        lines.remove(3);
    });
    assert!(
        human.starts_with("broken at seq 4: found seq 5 here"),
        "{human}"
    );
    assert_eq!(verdict["seq"], 4);
    assert_eq!(verdict["problem"], "wrong_seq");
    assert_eq!(verdict["found"], 5);
}

#[test]
fn verify_names_the_seq_of_reordered_lines() {
    let (human, verdict) = verify_tampered(|lines| lines.swap(2, 3));
    assert!(
        human.starts_with("broken at seq 3: found seq 4 here"),
        "{human}"
    );
    assert_eq!(verdict["seq"], 3);
    assert_eq!(verdict["problem"], "wrong_seq");
    assert_eq!(verdict["found"], 4);
}

#[test]
fn verify_names_the_seq_of_lines_cut_off_the_end() {
    let (human, verdict) = verify_tampered(|lines| {
        lines.pop();
    });
    assert!(
        human.starts_with("broken at seq 7: the head file names"),
        "{human}"
    );
    assert_eq!(verdict["seq"], 7);
    assert_eq!(verdict["problem"], "missing");
}

#[test]
fn a_conversation_that_does_not_exist_is_an_error() {
    let (dir, _store, _) = build();
    for cmd in ["show", "verify", "tail"] {
        let out = run(dir.path(), &["log", cmd, "conv_nope"]);
        assert_eq!(out.status.code(), Some(1), "{cmd}");
        assert!(out.stdout.is_empty(), "{cmd}");
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains("no conversation `conv_nope`"), "{cmd}: {err}");
    }
}

#[test]
fn tail_prints_the_log_then_follows_it() {
    let (dir, store, fence) = build();
    let mut child = eft(dir.path(), &["log", "tail", CONV])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = BufReader::new(child.stdout.take().unwrap());
    thread::spawn(move || {
        for line in reader.lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let next_seq = || {
        let line = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("tail printed a line");
        line.split_whitespace()
            .next()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    for seq in 1..=7 {
        assert_eq!(next_seq(), seq);
    }
    for step in 1..=2 {
        store.append(&conv(), running(step), fence).unwrap();
    }
    assert_eq!(next_seq(), 8);
    assert_eq!(next_seq(), 9);
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn help_and_version() {
    let dir = TempDir::new().unwrap();
    let out = run(dir.path(), &["--version"]);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        format!("eft {}", env!("CARGO_PKG_VERSION"))
    );
    let out = run(dir.path(), &["log", "--help"]);
    let help = String::from_utf8(out.stdout).unwrap();
    assert!(
        help.contains("4  eft log verify found the log broken"),
        "{help}"
    );
    assert_eq!(run(dir.path(), &["log", "show"]).status.code(), Some(2));
}
