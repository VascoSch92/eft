//! `eft log show`, `verify` and `tail`, run as the real binary on logs
//! written by the real `JsonlStore` in a temp dir.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use event_log::{BlobStore, EventDraft, Fence, JsonlStore, LocalBlobStore, LogStore, line_digest};
use serde_json::Value;
use tempfile::TempDir;
use types::{
    BlobRef, Body, By, CallId, CallProposed, CallResult, CallState, ConversationId,
    ConversationState, Digest, InputBody, ModelResponse, Redacted, Retention, Tokens,
};

const CONV: &str = "conv_01JE7Q";

fn conv() -> ConversationId {
    ConversationId(CONV.into())
}

fn draft(call: Option<&str>, body: Body) -> EventDraft {
    EventDraft {
        ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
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
    append(None, Body::InputUser(InputBody { message }));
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
                reasoning: 0,
            },
            reasoning: None,
        }),
    );
    blobs
        .redact(
            &store,
            &conv(),
            fence,
            "2026-12-03T10:15:02.123Z".parse().unwrap(),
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
        Body::InputUser(InputBody {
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
fn show_warns_about_a_kind_it_does_not_know() {
    let (dir, _store, _) = build();
    let out = run(
        dir.path(),
        &["log", "show", CONV, "--kind", "input.user,inptu.user"],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out).len(), 2);
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        err,
        "eft: `inptu.user` is not a kind this version of eft knows\n"
    );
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
                Body::InputUser(InputBody {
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
        [serde_json::json!({"intact": true, "head": 7, "anchored": 7})]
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
fn tail_waits_for_the_head_file_to_name_a_line() {
    let (dir, _store, _) = build();
    // Line 8 is in the file, but its append has not acknowledged it yet:
    // a failed fsync could still take it back.
    let path = segment(dir.path());
    let text = fs::read_to_string(&path).unwrap();
    let mut event: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    event["seq"] = 8.into();
    event["prev"] = line_digest(text.lines().last().unwrap().as_bytes())
        .0
        .into();
    let line = event.to_string();
    fs::write(&path, format!("{text}{line}\n")).unwrap();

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
    let seq = |line: String| line.split_whitespace().next().unwrap().to_owned();
    for want in 1..=7 {
        let line = rx.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(seq(line), want.to_string());
    }
    let early = rx.recv_timeout(Duration::from_secs(1));
    assert!(
        early.is_err(),
        "tail printed an unacknowledged line: {early:?}"
    );

    // The append succeeds: it writes the head file.
    let head = serde_json::json!({"seq": 8, "hash": line_digest(line.as_bytes()).0});
    let head_path = dir.path().join("conversations").join(CONV).join("head");
    fs::write(head_path, format!("{head}\n")).unwrap();
    let line = rx.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(seq(line), "8");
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

#[test]
fn the_commands_that_use_no_store_flag_refuse_it() {
    for args in [["run", "--store", "x"], ["secret", "--store", "x"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_eft"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains("unexpected argument '--store'"), "{err}");
    }
}

fn head_file(root: &Path) -> PathBuf {
    root.join("conversations").join(CONV).join("head")
}

/// Appends a line written by hand after the last one, chained to it, and
/// moves the head file to it. Returns the line.
fn append_by_hand(root: &Path, kind: &str, call: &str, body: &str) -> String {
    let path = segment(root);
    let text = fs::read_to_string(&path).unwrap();
    let last = text.lines().last().unwrap();
    let seq = text.lines().count() + 1;
    let line = format!(
        r#"{{"v":1,"seq":{seq},"ts":"2026-12-03T10:15:02.123Z","conversation":"{CONV}","kind":{},"call":{},"by":{{"kernel":true}},"body":{body},"prev":"{}"}}"#,
        serde_json::to_string(kind).unwrap(),
        serde_json::to_string(call).unwrap(),
        line_digest(last.as_bytes()).0
    );
    fs::write(&path, format!("{text}{line}\n")).unwrap();
    let head = serde_json::json!({"seq": seq, "hash": line_digest(line.as_bytes()).0});
    fs::write(head_file(root), format!("{head}\n")).unwrap();
    line
}

#[test]
fn show_json_prints_a_line_byte_for_byte_and_text_escapes_control_characters() {
    let (dir, store, _) = build();
    drop(store);
    // A kind this version doesn't know, numbers serde would rewrite, and
    // escape sequences in the kind and the call.
    let line = append_by_hand(
        dir.path(),
        "x.custom\u{1b}[31m",
        "c\u{1b}[2J",
        r#"{"z":1.50,"a":1e3}"#,
    );
    let out = run(dir.path(), &["log", "show", CONV, "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out).last().unwrap(), &line);

    let out = run(dir.path(), &["log", "show", CONV]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains('\u{1b}'), "{text}");
    assert!(text.contains(r"x.custom\u{1b}[31m"), "{text}");
    assert!(text.contains(r"call=c\u{1b}[2J"), "{text}");
}

#[test]
fn verify_says_when_the_head_file_anchors_fewer_lines() {
    let (dir, store, fence) = build();
    let at_7 = fs::read(head_file(dir.path())).unwrap();
    store.append(&conv(), running(9), fence).unwrap();
    // As after a crash between an append and its head write, or a line
    // added by hand.
    fs::write(head_file(dir.path()), at_7).unwrap();

    let out = run(dir.path(), &["log", "verify", CONV]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        stdout(&out),
        [
            "intact: 8 events, but the head file only anchors up to seq 7: \
          the last 1 chain correctly and nothing vouches for them"
        ]
    );
    let out = run(dir.path(), &["log", "verify", CONV, "--json"]);
    assert_eq!(
        json_lines(&out),
        [serde_json::json!({"intact": true, "head": 8, "anchored": 7})]
    );
}

#[test]
fn verify_exits_4_on_a_broken_log_even_when_stdout_is_closed() {
    let (dir, store, _) = build();
    drop(store);
    let path = segment(dir.path());
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replacen("fs.read", "fs.wipe", 1)).unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = eft(dir.path(), &["log", "verify", CONV])
        .stdout(writer)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(4));
}

#[test]
fn show_inline_blobs_flags_a_blob_that_does_not_match_its_digest() {
    let (dir, store, _) = build();
    drop(store);
    let blobs = LocalBlobStore::new(dir.path());
    let path = blobs.path(&line_digest(b"hello world")).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&path, perms).unwrap();
    fs::write(&path, b"hello WORLD").unwrap();

    let out = run(dir.path(), &["log", "show", CONV, "--inline-blobs"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(
        stdout(&out)[1].contains("[does not match its digest]"),
        "{out:?}"
    );
    let out = run(
        dir.path(),
        &["log", "show", CONV, "--inline-blobs", "--json"],
    );
    assert_eq!(json_lines(&out)[1]["body"]["message"]["corrupt"], true);
}

#[test]
fn show_prints_the_lines_before_one_it_cannot_read_and_names_its_seq() {
    let (dir, store, _) = build();
    drop(store);
    let path = segment(dir.path());
    let text = fs::read_to_string(&path).unwrap();
    let third = text.lines().nth(2).unwrap();
    fs::write(&path, text.replacen(third, "not json", 1)).unwrap();

    let out = run(dir.path(), &["log", "show", CONV]);
    assert_eq!(out.status.code(), Some(1));
    let seqs: Vec<String> = stdout(&out)
        .iter()
        .map(|l| l.split_whitespace().next().unwrap().to_owned())
        .collect();
    assert_eq!(seqs, ["1", "2"]);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("seq 3 can't be read"), "{err}");
}

#[test]
fn show_prints_the_lines_before_a_bad_last_line() {
    let (dir, store, _) = build();
    drop(store);
    let path = segment(dir.path());
    let text = fs::read_to_string(&path).unwrap();
    let last = text.lines().last().unwrap();
    fs::write(&path, text.replacen(last, "not json", 1)).unwrap();

    let out = run(dir.path(), &["log", "show", CONV]);
    assert_eq!(out.status.code(), Some(1));
    let seqs: Vec<String> = stdout(&out)
        .iter()
        .map(|l| l.split_whitespace().next().unwrap().to_owned())
        .collect();
    assert_eq!(seqs, ["1", "2", "3", "4", "5", "6"]);
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("seq 7 can't be read"), "{err}");

    let out = run(dir.path(), &["log", "verify", CONV, "--json"]);
    assert_eq!(out.status.code(), Some(4));
    let verdict = &json_lines(&out)[0];
    assert_eq!(verdict["seq"], 7);
    assert_eq!(verdict["problem"], "unreadable");
}

#[test]
fn tail_stops_when_its_reader_goes_away_while_the_log_is_idle() {
    let (dir, _store, _) = build();
    let mut child = eft(dir.path(), &["log", "tail", CONV])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Read every line it prints, so it is idle when the pipe closes.
    let mut out = BufReader::new(child.stdout.take().unwrap());
    for _ in 0..7 {
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
    }
    drop(out);
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(5) {
            child.kill().unwrap();
            panic!("tail kept running with no reader");
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(child.wait().unwrap().code(), Some(0));
}
