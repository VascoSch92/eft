//! Round trips for every kind, checked against `schema/events/`, and the
//! reader rules of F5: unknown fields are ignored, unknown kinds are kept.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::{Value, json};
use types::*;

fn schema_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../schema/events")
}

fn digest(c: char) -> Digest {
    Digest(format!("sha256:{}", c.to_string().repeat(64)))
}

fn blob(c: char, size: u64) -> BlobRef {
    BlobRef {
        blob: digest(c),
        size,
    }
}

/// A `model.response` logged before reasoning was recorded has neither
/// field.
#[test]
fn a_model_response_without_reasoning_still_reads() {
    let new = ModelResponse {
        model: "m".into(),
        response: blob('d', 1),
        tokens: Tokens {
            input: 1,
            output: 2,
            reasoning: 0,
        },
        reasoning: None,
    };
    let mut old = serde_json::to_value(&new).unwrap();
    old["tokens"].as_object_mut().unwrap().remove("reasoning");
    assert_eq!(
        old,
        serde_json::json!({"model": "m", "response": new.response,
                                       "tokens": {"in": 1, "out": 2}})
    );
    assert_eq!(serde_json::from_value::<ModelResponse>(old).unwrap(), new);
}

/// Logs from before snapshots have none, and one that failed says why.
#[test]
fn a_started_conversation_reads_with_no_snapshot_and_with_one_that_failed() {
    let read = |body| serde_json::from_value::<ConversationStarted>(body).unwrap();
    assert_eq!(read(json!({"workspace": "/w"})).snapshot, None);
    let failed = read(json!({"workspace": "/w", "snapshot": {"error": "too big", "new": 1}}));
    let expected = Snapshot {
        error: Some("too big".into()),
        ..Snapshot::default()
    };
    assert_eq!(failed.snapshot, Some(expected));
}

fn plugin(name: &str) -> By {
    By::Plugin {
        plugin: name.into(),
        artifact: digest('9'),
    }
}

fn event(seq: Seq, call: Option<&str>, by: By, body: Body) -> Event {
    Event {
        v: ENVELOPE_VERSION,
        seq,
        ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
        conversation: ConversationId("conv_01JE7Q".into()),
        call: call.map(|c| CallId(c.into())),
        cand: None,
        by,
        body,
        prev: (seq > 1).then(|| digest('7')),
    }
}

/// One event per known kind.
fn examples() -> Vec<Event> {
    let c = Some("c_17");
    vec![
        event(
            1,
            None,
            By::Kernel,
            Body::ConversationState(ConversationState::Running { step: 0 }),
        ),
        event(
            2,
            None,
            plugin("source-cli"),
            Body::InputUser(InputBody {
                message: blob('a', 42),
            }),
        ),
        event(
            3,
            None,
            plugin("source-cli"),
            Body::InputSteer(InputBody {
                message: blob('b', 17),
            }),
        ),
        event(
            4,
            None,
            plugin("model-http"),
            Body::ModelRequest(ModelRequest {
                model: "claude-opus".into(),
                request: blob('c', 9001),
            }),
        ),
        event(
            5,
            None,
            plugin("model-http"),
            Body::ModelResponse(ModelResponse {
                model: "claude-opus".into(),
                response: blob('d', 5120),
                tokens: Tokens {
                    input: 3812,
                    output: 402,
                    reasoning: 96,
                },
                reasoning: Some(blob('9', 310)),
            }),
        ),
        event(
            6,
            c,
            plugin("model-http"),
            Body::CallProposed(CallProposed {
                tool: "write_file".into(),
                args: blob('e', 812),
            }),
        ),
        event(
            7,
            c,
            plugin("tool-fs"),
            Body::CallDeclared(CallDeclared {
                tool: "write_file".into(),
                claims: Claims {
                    reads: vec![],
                    writes: vec!["file:/repo/a.py".into()],
                    risk: Risk::Reversible,
                },
                args: blob('e', 812),
            }),
        ),
        event(
            8,
            c,
            plugin("policy-base"),
            Body::CallVote(CallVote {
                vote: Vote::Allow,
                reason: Some("inside workspace".into()),
            }),
        ),
        event(
            9,
            c,
            By::Kernel,
            Body::CallState(CallStateChange {
                state: CallState::Granted,
                verdict: Some(Decision::Allow),
                reason: None,
                deadline: None,
            }),
        ),
        event(
            10,
            c,
            plugin("tool-fs"),
            Body::CallResult(CallResult {
                state: CallState::Done,
                output: blob('f', 64),
                retention: Retention::Refetchable,
            }),
        ),
        event(
            11,
            None,
            By::Kernel,
            Body::TurnEnded(TurnEnded {
                reason: EndReason::Completed,
                commit: Commit("0123456789abcdef0123456789abcdef01234567".into()),
                error: None,
            }),
        ),
        event(
            12,
            None,
            By::Kernel,
            Body::Redacted(Redacted {
                blob: digest('a'),
                reason: "contains a name".into(),
            }),
        ),
        event(
            13,
            None,
            By::Kernel,
            Body::ConversationStarted(ConversationStarted {
                workspace: "/home/me/repo".into(),
                snapshot: Some(Snapshot {
                    commit: Some(Commit("5".repeat(40))),
                    left_out: 2,
                    error: None,
                }),
            }),
        ),
        event(
            14,
            None,
            By::Kernel,
            Body::ContextFiles(ContextFiles {
                files: vec![
                    ContextFile {
                        path: "AGENTS.md".into(),
                        real: None,
                        content: Some(blob('e', 65_536)),
                        left_out: 12,
                        error: None,
                    },
                    ContextFile {
                        path: ".env".into(),
                        real: None,
                        content: None,
                        left_out: 0,
                        error: Some("it often holds secrets".into()),
                    },
                    ContextFile {
                        path: "~/.agents/skills/pdf/SKILL.md".into(),
                        real: Some("/home/me/.agents/skills/pdf/SKILL.md".into()),
                        content: Some(blob('f', 300)),
                        left_out: 0,
                        error: None,
                    },
                ],
                patterns: vec!["~/.agents/skills/*/SKILL.md".into()],
            }),
        ),
        event(
            21,
            None,
            By::Kernel,
            Body::InputAllow(InputAllow {
                allow: Allow::Edits,
            }),
        ),
        Event {
            cand: Some(CandId("3f9a1c2e".into())),
            ..event(
                22,
                None,
                By::Kernel,
                Body::CandidateState(CandStateChange {
                    state: CandState::Rejected,
                    commit: Some(Commit("6".repeat(40))),
                    main: Some(Commit("5".repeat(40))),
                    reason: Some("plugin `mine` was not built".into()),
                    deadline: Some(Timestamp::from_ms(1_790_000_000_000)),
                }),
            )
        },
        event(
            23,
            None,
            By::Kernel,
            Body::GateOpened(GateOpened {
                recipe: Commit("4".repeat(40)),
                conversations: vec![GateHead {
                    conversation: ConversationId("conv_01JE7Q".into()),
                    head: 41,
                    cases: vec![gate_case()],
                }],
                inputs: Some(GateInputs {
                    settings: digest('a'),
                    grader: digest('b'),
                }),
            }),
        ),
        event(
            23,
            None,
            By::Kernel,
            Body::GateCases(GateCases {
                conversation: ConversationId("conv_01JE7Q".into()),
                head: 41,
                with: digest('c'),
                cases: vec![gate_case()],
                not_set_up: vec![GateNotSetUp {
                    task: digest('d'),
                    environment: digest('e'),
                    verifier: digest('f'),
                }],
                left_out: vec![GateLeftOut {
                    why: NoCase::Failed,
                    plugin: Some("task-original".into()),
                }],
            }),
        ),
        Event {
            cand: Some(CandId("3f9a1c2e".into())),
            ..event(
                24,
                None,
                By::Kernel,
                Body::GateQuery(GateQuery {
                    commit: Commit("6".repeat(40)),
                    main: Commit("5".repeat(40)),
                    fixed: vec![ConversationId("conv_01JE7Q".into())],
                    broken: vec![],
                    accepted: true,
                }),
            )
        },
        event(
            25,
            None,
            By::Kernel,
            Body::GateClosed(GateClosed {
                reason: GateClosing::Cap,
                shown: vec![ConversationId("conv_01JE7Q".into())],
            }),
        ),
        event(
            26,
            c,
            By::Kernel,
            Body::AgentEnded(AgentEnded {
                conversation: ConversationId("conv_01JE7Q.agent-5.1.2-1".into()),
                reason: EndReason::Completed,
                model_calls: 7,
                tokens: Tokens {
                    input: 40_000,
                    output: 900,
                    reasoning: 300,
                },
            }),
        ),
        event(
            25,
            c,
            By::Kernel,
            Body::AgentStarted(AgentStarted {
                conversation: ConversationId("conv_01JE7Q.agent-5.1.2-1".into()),
            }),
        ),
        event(
            26,
            c,
            plugin("model-http"),
            Body::ModelAnswer(ModelResponse {
                model: "claude-opus".into(),
                response: blob('d', 310),
                tokens: Tokens {
                    input: 25_000,
                    output: 120,
                    reasoning: 0,
                },
                reasoning: None,
            }),
        ),
        event(
            26,
            None,
            By::Kernel,
            Body::ModelRetry(ModelRetry {
                status: Some(429),
                wait_ms: 8000,
                tokens: None,
            }),
        ),
        event(
            27,
            None,
            By::Kernel,
            Body::GateShown(GateShown {
                began: Timestamp::from_ms(1_764_842_400_000),
                conversation: ConversationId("conv_01JE7Q".into()),
            }),
        ),
        event(
            27,
            None,
            plugin("task-original"),
            Body::ArtifactMade(ArtifactMade {
                family: Family::Conversation {
                    conversation: ConversationId("conv_01JE7Q".into()),
                    began: Timestamp::from_ms(1_764_842_400_000),
                },
                artifacts: vec![Made {
                    artifact: ArtifactRef {
                        kind: ArtifactKind::Task,
                        digest: digest('c'),
                    },
                    content: digest('d'),
                }],
            }),
        ),
        event(
            28,
            None,
            By::Kernel,
            Body::ArtifactRevoked(ArtifactRevoked {
                conversation: ConversationId("conv_01JE7Q".into()),
            }),
        ),
        event(
            29,
            None,
            By::Kernel,
            Body::RunStarted(RunStarted {
                task: digest('2'),
                environment: digest('3'),
                plan: blob('5', 412),
                commit: Commit("6".repeat(40)),
                allow: Allow::All,
            }),
        ),
        event(
            30,
            None,
            By::Kernel,
            Body::RunEnded(RunEnded {
                end: RunEnd::Limit,
                tokens: 4214,
                wall_ms: 900_012,
            }),
        ),
    ]
}

fn gate_case() -> GateCase {
    GateCase {
        task: digest('1'),
        environment: digest('2'),
        verifier: digest('3'),
        plan: json!({"runtime": "oci:x"}),
    }
}

fn validator(kind: &str) -> jsonschema::Validator {
    let path = schema_dir()
        .join(format!("{kind}.json"))
        .canonicalize()
        .unwrap();
    let schema: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    jsonschema::options()
        .with_base_uri(format!("file://{}", path.display()))
        .build(&schema)
        .unwrap_or_else(|e| panic!("{kind}: {e}"))
}

fn assert_valid(kind: &str, line: &Value) {
    let errors: Vec<String> = validator(kind)
        .iter_errors(line)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{kind}: {line}\n{errors:#?}");
}

#[test]
fn every_kind_round_trips_and_matches_its_schema() {
    let examples = examples();
    let covered: BTreeSet<&str> = examples.iter().map(Event::kind).collect();
    let known: BTreeSet<&str> = Body::KINDS.iter().copied().collect();
    assert_eq!(covered, known, "one example per known kind");

    for ev in &examples {
        let line = serde_json::to_string(ev).unwrap();
        assert!(!line.contains('\n'));
        assert_valid(ev.kind(), &serde_json::from_str(&line).unwrap());
        let back: Event = serde_json::from_str(&line).unwrap();
        assert_eq!(&back, ev, "{line}");
    }
}

/// What you added has no conversation, and a window that you gave it.
#[test]
fn a_family_that_you_added_reads_as_one() {
    let family = Family::Added {
        added: digest('c'),
        window: Window::Gate,
    };
    let made = examples().into_iter().find(|e| e.kind() == "artifact.made");
    let mut line = serde_json::to_value(made.unwrap()).unwrap();
    line["body"]["family"] = json!({"added": digest('c'), "window": "gate"});
    assert_valid("artifact.made", &line);
    let ev: Event = serde_json::from_value(line.clone()).unwrap();
    assert!(matches!(&ev.body, Body::ArtifactMade(m) if m.family == family));
    assert_eq!(serde_json::to_value(&ev).unwrap(), line);
}

#[test]
fn every_known_kind_has_a_schema_and_no_more() {
    let files: BTreeSet<String> = std::fs::read_dir(schema_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|f| f != "envelope.json")
        .collect();
    let expected: BTreeSet<String> = Body::KINDS.iter().map(|k| format!("{k}.json")).collect();
    assert_eq!(files, expected);
}

#[test]
fn fields_are_written_in_doc_order() {
    let line = serde_json::to_string(&examples()[6]).unwrap();
    let e = "e".repeat(64);
    let n = "9".repeat(64);
    let p = "7".repeat(64);
    assert_eq!(
        line,
        format!(
            r#"{{"v":1,"seq":7,"ts":"2026-12-03T10:15:02.123Z","conversation":"conv_01JE7Q","kind":"call.declared","call":"c_17","by":{{"plugin":"tool-fs","artifact":"sha256:{n}"}},"body":{{"tool":"write_file","claims":{{"reads":[],"writes":["file:/repo/a.py"],"risk":"reversible"}},"args":{{"blob":"sha256:{e}","size":812}}}},"prev":"sha256:{p}"}}"#
        )
    );
}

/// Lines as the log already holds them, one with a `deadline`.
const STORED: [&str; 3] = [
    r#"{"v":1,"seq":1,"ts":"2026-12-03T10:15:00.000Z","conversation":"conv_01JE7Q","kind":"conversation.state","by":{"kernel":true},"body":{"state":"Running","step":0}}"#,
    r#"{"v":1,"seq":7,"ts":"2026-12-03T10:15:02.123Z","conversation":"conv_01JE7Q","kind":"call.declared","call":"c_17","by":{"plugin":"tool-fs","artifact":"sha256:9999999999999999999999999999999999999999999999999999999999999999"},"body":{"tool":"write_file","claims":{"reads":[],"writes":["file:/repo/a.py"],"risk":"reversible"},"args":{"blob":"sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","size":812}},"prev":"sha256:7777777777777777777777777777777777777777777777777777777777777777"}"#,
    r#"{"v":1,"seq":9,"ts":"2026-12-03T10:15:02.987Z","conversation":"conv_01JE7Q","kind":"call.state","call":"c_17","by":{"kernel":true},"body":{"state":"Asking","verdict":"ask","deadline":"2026-12-03T10:20:02.987Z"},"prev":"sha256:7777777777777777777777777777777777777777777777777777777777777777"}"#,
];

#[test]
fn stored_lines_are_written_back_byte_for_byte() {
    for line in STORED {
        let ev: Event = serde_json::from_str(line).unwrap();
        assert_valid(ev.kind(), &serde_json::from_str(line).unwrap());
        assert_eq!(serde_json::to_string(&ev).unwrap(), line);
    }
}

#[test]
fn unknown_fields_are_ignored() {
    let mut line = serde_json::to_value(&examples()[7]).unwrap();
    line["shard"] = json!("eu-1");
    line["by"]["signature"] = json!("…");
    line["body"]["weight"] = json!(0.5);
    assert_valid("call.vote", &line);
    let ev: Event = serde_json::from_value(line).unwrap();
    assert_eq!(ev, examples()[7]);
}

#[test]
fn unknown_kind_is_kept_opaque() {
    let line = json!({
        "v": 1,
        "seq": 30,
        "ts": "2026-12-03T10:16:00.000Z",
        "conversation": "conv_01JE7Q",
        "kind": "candidate.verdict",
        "cand": "k_3",
        "by": {"kernel": true},
        "body": {"accepted": true, "parent": "0123456"},
        "prev": digest('7'),
    });
    assert_valid("envelope", &line);
    let ev: Event = serde_json::from_value(line.clone()).unwrap();
    assert_eq!(ev.kind(), "candidate.verdict");
    assert_eq!(ev.cand, Some(CandId("k_3".into())));
    assert!(matches!(&ev.body, Body::Unknown { body, .. } if body["accepted"] == true));
    assert_eq!(serde_json::to_value(&ev).unwrap(), line);
}

#[test]
fn invalid_lines_are_rejected() {
    let base = serde_json::to_value(&examples()[6]).unwrap();

    // Payloads are blob references, never inline content (F1).
    let mut inline = base.clone();
    inline["body"]["args"] = json!({"path": "a.py", "text": "print(1)"});
    assert!(serde_json::from_value::<Event>(inline.clone()).is_err());
    assert!(!validator("call.declared").is_valid(&inline));

    // `by` is the kernel or a plugin, not both.
    let mut both = base.clone();
    both["by"]["kernel"] = json!(true);
    assert!(serde_json::from_value::<Event>(both.clone()).is_err());
    assert!(!validator("call.declared").is_valid(&both));

    // A time is read only in the form the log writes it.
    for ts in ["2026-02-31T00:00:00.000Z", "2026-12-03T10:15:02Z"] {
        let mut bad_ts = base.clone();
        bad_ts["ts"] = json!(ts);
        let err = serde_json::from_value::<Event>(bad_ts).unwrap_err();
        assert!(err.to_string().contains(ts), "{err}");
    }
    let mut bad_deadline = serde_json::to_value(&examples()[8]).unwrap();
    bad_deadline["body"]["deadline"] = json!("2026-12-03T10:15:02.123+00:00");
    assert!(serde_json::from_value::<Event>(bad_deadline).is_err());

    // A known kind with a body that does not fit is an error, not an unknown kind.
    let mut wrong = base;
    wrong["body"] = json!({"vote": "allow"});
    let err = serde_json::from_value::<Event>(wrong).unwrap_err();
    assert!(err.to_string().contains("call.declared"), "{err}");
}

#[test]
fn only_done_refused_failed_and_cancelled_are_final() {
    use CallState::*;
    let states = [
        Scheduled, Deciding, Asking, Granted, Enforcing, Done, Refused, Failed, Cancelled,
    ];
    let finals: Vec<CallState> = states.into_iter().filter(|s| s.is_final()).collect();
    assert_eq!(finals, [Done, Refused, Failed, Cancelled]);
}
