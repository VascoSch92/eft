//! The component host against the issue's "done when": a plugin loads only
//! with its world's imports and exports, and a loop, a timeout or too much
//! memory is a crash, which is a failed vote for a Policy (I2, I3, A2, W1).

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use event_log::{EventDraft, Fence, JsonlStore, LocalBlobStore, LogStore};
use gateway::{Gateway, Secret, Secrets, UnconfinedBackend};
use host::{
    Crash, CrashKind, Grant, Host, Limits, LoadError, ModelRequest, SideModel, Tool, ToolOutput,
};
use kernel::{Action, Proposal, Turn, TurnInput};
use types::{
    BlobRef, Body, By, CallId, Claims, ConversationId, ConversationState, Decision, Digest,
    Retention, Risk, Vote,
};
use wit_component::{ComponentEncoder, StringEncoding};
use wit_parser::Resolve;

/// Worlds for the test plugins: the real ones, and ones with an import or
/// export too many.
const WORLDS: &str = r#"
package test:fixtures;

world projection { include harness:api/projection@0.1.0; }
world policy { include harness:api/policy@0.1.0; }
world tool { include harness:api/tool@0.1.0; }
world model-adapter { include harness:api/model-adapter@0.1.0; }
world validator { include harness:api/validator@0.1.0; }
world validator-with-log {
    include harness:api/validator@0.1.0;
    import harness:api/log-read@0.1.0;
}

world transformer-with-model {
    include harness:api/transformer@0.1.0;
    import harness:api/proposer-model@0.1.0;
}
world generator-with-index {
    include harness:api/generator@0.1.0;
    import harness:api/artifact-index@0.1.0;
}
world sampler-with-model {
    include harness:api/sampler@0.1.0;
    import harness:api/proposer-model@0.1.0;
}
world sampler-with-examples {
    include harness:api/sampler@0.1.0;
    import harness:api/examples@0.1.0;
}

world projection-with-gateway {
    include harness:api/projection@0.1.0;
    import harness:api/gateway@0.1.0;
}
world projection-with-filesystem {
    include harness:api/projection@0.1.0;
    import wasi:filesystem/types@0.2.0;
}
world projection-with-extra-export {
    include harness:api/projection@0.1.0;
    export extra: func();
}
world tool-with-clock {
    include harness:api/tool@0.1.0;
    import wasi:clocks/wall-clock@0.2.0;
}
world model-adapter-with-log {
    include harness:api/model-adapter@0.1.0;
    import harness:api/log-read@0.1.0;
}
"#;

/// Stand-ins for WASI interfaces: only the import names matter here.
const WASI: [&str; 2] = [
    "package wasi:filesystem@0.2.0; interface types { open: func(path: string) -> u32; }",
    "package wasi:clocks@0.2.0; interface wall-clock { now: func() -> u64; }",
];

/// Memory and a bump allocator, for the canonical ABI.
const PRELUDE: &str = r#"
(memory (export "memory") 1)
(global $bump (mut i32) (i32.const 4096))
(func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
  (local $p i32)
  (local.set $p (global.get $bump))
  (global.set $bump
    (i32.and (i32.add (i32.add (global.get $bump) (local.get 3)) (i32.const 7)) (i32.const -8)))
  (local.get $p))
"#;

const LOOP: &str = "(loop $l (br $l)) unreachable";

/// Wraps a core module, written in WAT before the prelude, as a component
/// of `world`.
fn component(world: &str, body: &str) -> Vec<u8> {
    component_with(world, body, PRELUDE)
}

fn component_with(world: &str, body: &str, prelude: &str) -> Vec<u8> {
    let mut resolve = Resolve::default();
    resolve
        .push_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../wit"))
        .unwrap();
    for wit in WASI {
        resolve.push_str("wasi.wit", wit).unwrap();
    }
    let pkg = resolve.push_str("worlds.wit", WORLDS).unwrap();
    let world = resolve.select_world(&[pkg], Some(world)).unwrap();
    let mut module = wat::parse_str(format!("(module {body} {prelude})")).unwrap();
    wit_component::embed_component_metadata(
        &mut module,
        &resolve,
        world,
        StringEncoding::UTF8,
        false,
    )
    .unwrap();
    ComponentEncoder::default()
        .module(&module)
        .unwrap()
        .validate(true)
        .encode()
        .unwrap()
}

/// A projection whose view is `n` x's: `n` is what `count` leaves on the stack.
fn projection_of(imports: &str, count: &str) -> String {
    format!(
        r#"{imports}
        (data (i32.const 64) "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx")
        (func (export "files") (result i32) (i32.const 0))
        (func (export "view") (param i64 i32) (result i32)
          (i32.store (i32.const 8) (i32.const 64))
          (i32.store (i32.const 12) {count})
          (i32.const 8))"#
    )
}

/// A projection whose view has one x per event it can see.
fn projection_reading_head() -> Vec<u8> {
    let head = r#"(import "harness:api/log-read@0.1.0" "head" (func $head (result i64)))"#;
    component(
        "projection",
        &projection_of(head, "(i32.wrap_i64 (call $head))"),
    )
}

fn looping_projection() -> Vec<u8> {
    let body = format!(
        r#"(func (export "files") (result i32) (i32.const 0))
        (func (export "view") (param i64 i32) (result i32) {LOOP})"#
    );
    component("projection", &body)
}

/// Votes allow with reason "ok", or loops.
fn policy(looping: bool) -> Vec<u8> {
    let run = if looping { LOOP } else { "(i32.const 32)" };
    let body = format!(
        r#"(data (i32.const 32) "\00\00\00\00\02\00\00\00\40\00\00\00\02\00\00\00")
        (data (i32.const 64) "ok")
        (func (export "vote-on")
          (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32) {run})"#
    );
    component("policy", &body)
}

/// A validator of `world` that runs `run`, which leaves a verdict: the one
/// at 32 is a pass, and the one at 48 refuses with "no".
fn validator(world: &str, run: &str) -> Vec<u8> {
    let import = match world {
        "validator" => "",
        _ => r#"(import "harness:api/log-read@0.1.0" "head" (func (result i64)))"#,
    };
    let body = format!(
        r#"{import}
        (data (i32.const 48) "\01\00\00\00\40\00\00\00\02\00\00\00")
        (data (i32.const 64) "no")
        (func (export "harness:api/check@0.1.0#check")
          (param i32 i32 i32 i32) (result i32) {run})"#
    );
    component(world, &body)
}

/// A tool named `t` that claims to read `file:/a` and returns "done", or
/// loops in `declare` and `invoke`.
fn tool(world: &str, looping: bool) -> Vec<u8> {
    let (declare, invoke) = if looping {
        (LOOP, LOOP)
    } else {
        (
            "(i32.const 160)",
            "(call $drop (local.get 2)) (i32.const 192)",
        )
    };
    let import = if world == "tool-with-clock" {
        r#"(import "wasi:clocks/wall-clock@0.2.0" "now" (func (result i64)))"#
    } else {
        ""
    };
    // A borrowed grant must be dropped before `invoke` returns.
    let body = format!(
        r#"(import "harness:api/types@0.1.0" "[resource-drop]grant" (func $drop (param i32)))
        {import}
        (data (i32.const 128) "\00\01\00\00\01\00\00\00\01\01\00\00\01\00\00\00\02\01\00\00\02\00\00\00")
        (data (i32.const 256) "td{{}}")
        (data (i32.const 160) "\2c\01\00\00\01\00\00\00\00\00\00\00\00\00\00\00\00")
        (data (i32.const 300) "\40\01\00\00\07\00\00\00")
        (data (i32.const 320) "file:/a")
        (data (i32.const 192) "\00\00\00\00\50\01\00\00\04\00\00\00\00")
        (data (i32.const 336) "done")
        (func (export "spec") (result i32) (i32.const 128))
        (func (export "declare") (param i32 i32) (result i32) {declare})
        (func (export "invoke") (param i32 i32 i32) (result i32) {invoke})"#
    );
    component(world, &body)
}

/// Encodes every request as `POST u`, and refuses every response; or loops.
fn model_adapter(world: &str, looping: bool) -> Vec<u8> {
    let encode = if looping { LOOP } else { "(i32.const 32)" };
    let import = if world == "model-adapter-with-log" {
        r#"(import "harness:api/log-read@0.1.0" "head" (func (result i64)))"#
    } else {
        ""
    };
    let body = format!(
        r#"{import}
        (data (i32.const 32) "\00\00\00\00\80\00\00\00\04\00\00\00\84\00\00\00\01\00\00\00")
        (data (i32.const 128) "POSTu")
        (data (i32.const 64) "\01\00\00\00\a0\00\00\00\02\00\00\00")
        (data (i32.const 160) "no")
        (func (export "encode") (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32) {encode})
        (func (export "decode") (param i32 i32 i32 i32 i32) (result i32) (i32.const 64))
        (func (export "piece") (param i32 i32) (result i32) (i32.const 64))"#
    );
    component(world, &body)
}

const MIB: usize = 1 << 20;

/// A host over an empty log in a fresh directory.
fn host(fuel: u64, time_ms: u64) -> (tempfile::TempDir, Arc<JsonlStore>, Host) {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(JsonlStore::new(dir.path()));
    let blobs = Arc::new(LocalBlobStore::new(dir.path()));
    let host = Host::new(store.clone(), blobs, limits(fuel, time_ms)).unwrap();
    (dir, store, host)
}

fn limits(fuel: u64, time_ms: u64) -> Limits {
    Limits {
        fuel,
        time_ms,
        memory_bytes: 4 * MIB,
    }
}

/// Appends `n` events to conversation `c`, at seqs 1 to `n`.
fn append(store: &JsonlStore, c: &ConversationId, n: usize) {
    let fence = store.acquire(c).unwrap();
    for _ in 0..n {
        let draft = EventDraft {
            ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
            call: None,
            cand: None,
            by: By::Kernel,
            body: Body::ConversationState(ConversationState::Idle),
        };
        store.append(c, draft, fence).unwrap();
    }
}

/// Out of fuel long before the time limit.
fn fuel_bound() -> (tempfile::TempDir, Arc<JsonlStore>, Host) {
    host(10_000_000, 20_000)
}

/// Out of time; the fuel would last about ten seconds.
fn time_bound() -> (tempfile::TempDir, Arc<JsonlStore>, Host) {
    host(10_000_000_000, 200)
}

fn conv() -> ConversationId {
    ConversationId("c".into())
}

fn claims() -> Claims {
    Claims {
        reads: vec!["file:/a".into()],
        writes: vec![],
        risk: Risk::ReadOnly,
    }
}

fn request() -> ModelRequest {
    ModelRequest {
        model: "m".into(),
        messages: "[]".into(),
        tools: "[]".into(),
        max_tokens: 1,
        effort: None,
        streaming: false,
    }
}

/// A grant for one call with `claims`, minted by a real turn, and the turn,
/// where the call is running.
fn grant(claims: Claims) -> (Turn, Grant) {
    let limits = kernel::GateSettings {
        base: Decision::Allow,
        ask_ms: 1_000,
    };
    let mut turn = Turn::new(conv(), 1, limits, 0);
    let call = CallId("1".into());
    let args = BlobRef {
        blob: Digest(format!("sha256:{}", "0".repeat(64))),
        size: 0,
    };
    let mut actions = turn
        .on(TurnInput::Propose(vec![Proposal {
            call: call.clone(),
            tool: "t".into(),
            args,
            claims: Some(claims),
        }]))
        .unwrap();
    let mut seq = 1;
    while !actions.is_empty() {
        let mut next = Vec::new();
        for a in actions {
            let input = match a {
                Action::Append { .. } => {
                    seq += 1;
                    TurnInput::Durable(seq)
                }
                Action::CollectVotes(id) => TurnInput::Voted(id, vec![]),
                Action::Run(g) => return (turn, g),
                Action::AskUser(_) => unreachable!("the base allows"),
            };
            next.extend(turn.on(input).unwrap());
        }
        actions = next;
    }
    unreachable!("the call was never granted")
}

struct NoSecrets;

impl Secrets for NoSecrets {
    fn resolve(&self, _name: &str) -> Option<Secret> {
        None
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

struct NoModel;

impl SideModel for NoModel {
    fn ask(&self, _g: &Grant, _instructions: &str, _text: &str) -> Result<String, String> {
        unreachable!("the tool asks no model")
    }
}

/// Invokes `t` with `args`, on a fresh grant for `claims`.
fn invoke(t: &Tool, args: &str, claims: Claims) -> Result<Result<ToolOutput, String>, Crash> {
    let gateway = Arc::new(Gateway::new(Box::new(UnconfinedBackend), Box::new(NoSecrets)).unwrap());
    let (turn, g) = grant(claims);
    let live = Arc::new(Mutex::new(turn));
    t.invoke(&conv(), args, &gateway, live, Arc::new(NoModel), g)
}

#[test]
fn a_projection_does_not_load_as_a_messages_builder() {
    let (_d, _s, host) = host(10_000_000, 1_000);
    match host.messages(&projection_reading_head()) {
        Err(LoadError::Export(name)) => assert_eq!(name, "files"),
        other => panic!("{:?}", other.err()),
    }
}

#[test]
fn a_projection_importing_the_gateway_fails_to_load() {
    let (_d, _s, host) = fuel_bound();
    let wasm = component(
        "projection-with-gateway",
        &projection_of(
            r#"(import "harness:api/gateway@0.1.0" "read-file" (func (param i32 i32 i32 i32)))"#,
            "(i32.const 1)",
        ),
    );
    match host.projection(&wasm) {
        Err(LoadError::Import(name)) => assert_eq!(name, "harness:api/gateway@0.1.0"),
        other => panic!("loaded or wrong error: {:?}", other.err()),
    }
}

/// It names `n` files, each the empty path.
#[test]
fn a_projection_that_asks_for_too_many_files_fails_to_load() {
    let (_dir, _, host) = host(10_000_000, 1_000);
    let asks = |n: usize| {
        let body = format!(
            r#"(func (export "files") (result i32)
              (i32.store (i32.const 8) (i32.const 1024))
              (i32.store (i32.const 12) (i32.const {n}))
              (i32.const 8))
            (func (export "view") (param i64 i32) (result i32) (i32.const 0))"#
        );
        host.projection(&component("projection", &body))
    };
    assert_eq!(asks(16).unwrap().files(), vec![String::new(); 16]);
    assert!(matches!(asks(17), Err(LoadError::Files(17))));
}

#[test]
fn a_projection_importing_the_filesystem_fails_to_load() {
    let (_d, _s, host) = fuel_bound();
    let wasm = component(
        "projection-with-filesystem",
        &projection_of(
            r#"(import "wasi:filesystem/types@0.2.0" "open" (func (param i32 i32) (result i32)))"#,
            "(i32.const 1)",
        ),
    );
    match host.projection(&wasm) {
        Err(LoadError::Import(name)) => assert_eq!(name, "wasi:filesystem/types@0.2.0"),
        other => panic!("loaded or wrong error: {:?}", other.err()),
    }
}

#[test]
fn a_tool_importing_wasi_fails_to_load() {
    let (_d, _s, host) = fuel_bound();
    match host.tool(&tool("tool-with-clock", false)) {
        Err(LoadError::Import(name)) => assert_eq!(name, "wasi:clocks/wall-clock@0.2.0"),
        other => panic!("loaded or wrong error: {:?}", other.err()),
    }
}

#[test]
fn a_model_adapter_importing_the_log_fails_to_load() {
    let (_d, _s, host) = fuel_bound();
    // `log-read` brings `types` with it; either name is refused.
    match host.model_adapter(&model_adapter("model-adapter-with-log", false)) {
        Err(LoadError::Import(name)) => assert!(
            ["harness:api/types@0.1.0", "harness:api/log-read@0.1.0"].contains(&&*name),
            "{name}"
        ),
        other => panic!("loaded or wrong error: {:?}", other.err()),
    }
}

#[test]
fn a_plugin_of_tasks_imports_what_its_world_has_and_no_more() {
    let (_d, _s, host) = fuel_bound();
    let refused = |e: Option<LoadError>, import: &str| match e {
        Some(LoadError::Import(name)) => {
            // It brings types with it that the world has not either.
            let known = [import, "harness:api/train-data@0.1.0"];
            assert!(known.contains(&&*name), "{name}");
        }
        other => panic!("loaded or wrong error: {other:?}"),
    };
    let transformer = component(
        "transformer-with-model",
        r#"(import "harness:api/proposer-model@0.1.0" "complete" (func (param i32 i32 i32 i32)))
        (func (export "transform") (param i32 i32 i32 i64) (result i32) (i32.const 32))"#,
    );
    let model = "harness:api/proposer-model@0.1.0";
    refused(host.transformer(&transformer).err(), model);
    let generator = component(
        "generator-with-index",
        r#"(import "harness:api/artifact-index@0.1.0" "find" (func (param i32 i32 i32)))
        (func (export "kinds") (result i32) (i32.const 32))
        (func (export "generate") (param i32 i32 i64) (result i32) (i32.const 32))"#,
    );
    let index = "harness:api/artifact-index@0.1.0";
    refused(host.generator(&generator).err(), index);
    // A sampler asks no model either, and starts no run.
    let sample = r#"(func (export "sample") (param i32 i32 i64) (result i32) (i32.const 32))"#;
    let asks =
        r#"(import "harness:api/proposer-model@0.1.0" "complete" (func (param i32 i32 i32 i32)))"#;
    let sampler = component("sampler-with-model", &format!("{asks}{sample}"));
    refused(host.sampler(&sampler).err(), model);
    let runs = r#"(import "harness:api/examples@0.1.0" "sample" (func (param i32 i32 i64 i32)))"#;
    let sampler = component("sampler-with-examples", &format!("{runs}{sample}"));
    refused(host.sampler(&sampler).err(), "harness:api/examples@0.1.0");
}

#[test]
fn an_export_outside_the_world_fails_to_load() {
    let (_d, _s, host) = fuel_bound();
    let body = format!(
        r#"{} (func (export "extra"))"#,
        projection_of("", "(i32.const 1)")
    );
    let wasm = component("projection-with-extra-export", &body);
    match host.projection(&wasm) {
        Err(LoadError::Export(name)) => assert_eq!(name, "extra"),
        other => panic!("loaded or wrong error: {:?}", other.err()),
    }
}

#[test]
fn a_plugin_of_another_kind_fails_to_load() {
    let (_d, _s, host) = fuel_bound();
    assert!(host.policy(&looping_projection()).is_err());
    assert!(host.projection(&policy(false)).is_err());
    assert!(host.model_adapter(&tool("tool", false)).is_err());
    assert!(host.tool(&model_adapter("model-adapter", false)).is_err());
    // Nor does what checks a candidate grade a task.
    let checks = validator("validator", "(i32.const 32)");
    assert!(host.task_verifier(&checks).is_err());
}

#[test]
fn plugins_of_each_kind_load_and_run() {
    let (_d, _s, host) = fuel_bound();
    let c = conv();

    let p = host.projection(&projection_reading_head()).unwrap();
    assert_eq!(p.view(&c, 0, 100).unwrap(), "");

    let v =
        host.policy(&policy(false))
            .unwrap()
            .vote(&c, 0, &CallId("1".into()), "t", "{}", &claims());
    assert_eq!((v.vote, v.reason.as_deref()), (Vote::Allow, Some("ok")));

    let t = host.tool(&tool("tool", false)).unwrap();
    assert_eq!(
        (
            &*t.spec().name,
            &*t.spec().description,
            &*t.spec().parameters
        ),
        ("t", "d", "{}")
    );
    assert_eq!(t.declare(&c, "{}").unwrap(), claims());
    let out = ToolOutput {
        content: "done".into(),
        retention: Retention::Pinned,
    };
    assert_eq!(invoke(&t, "{}", claims()), Ok(Ok(out)));

    let a = host
        .model_adapter(&model_adapter("model-adapter", false))
        .unwrap();
    let req = a.encode(&request()).unwrap().unwrap();
    assert_eq!((&*req.method, &*req.url), ("POST", "u"));
    let resp = host::HttpResponse {
        status: 200,
        headers: vec![],
        body: vec![],
    };
    // An error the adapter returns is its answer, not a crash.
    assert_eq!(a.decode(&resp).unwrap().unwrap_err(), "no");
    assert_eq!(a.piece(&["an event".into()]).unwrap().unwrap_err(), "no");
}

#[test]
fn a_projection_sees_no_event_after_its_seq() {
    let (_d, store, host) = fuel_bound();
    let c = conv();
    append(&store, &c, 3);
    let p = host.projection(&projection_reading_head()).unwrap();
    assert_eq!(p.view(&c, 2, 100).unwrap(), "xx");
    assert_eq!(p.view(&c, 9, 100).unwrap(), "xxx");

    // `read` from 1 returns the events up to `at`, and none after.
    let read = r#"(import "harness:api/log-read@0.1.0" "read" (func $read (param i64 i32 i32)))"#;
    let count =
        "(call $read (i64.const 1) (i32.const 100) (i32.const 512)) (i32.load (i32.const 516))";
    let p = host
        .projection(&component("projection", &projection_of(read, count)))
        .unwrap();
    assert_eq!(p.view(&c, 2, 100).unwrap(), "xx");
    assert_eq!(p.view(&c, 0, 100).unwrap(), "");
    assert_eq!(p.view(&c, 9, 100).unwrap(), "xxx");
}

/// A policy whose decision is the head of the log that it sees: deny at 0,
/// ask at 1, allow at 2.
fn policy_voting_its_head() -> Vec<u8> {
    let body = r#"(import "harness:api/log-read@0.1.0" "head" (func $head (result i64)))
        (data (i32.const 32) "\00\00\00\00\00\00\00\00\40\00\00\00\02\00\00\00")
        (data (i32.const 64) "ok")
        (func (export "vote-on")
          (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)
          (i32.store8 (i32.const 36) (i32.wrap_i64 (call $head)))
          (i32.const 32))"#;
    component("policy", body)
}

#[test]
fn a_policy_votes_on_the_log_as_it_was_at_its_seq() {
    let (_d, store, host) = fuel_bound();
    let c = conv();
    append(&store, &c, 2);
    let p = host.policy(&policy_voting_its_head()).unwrap();
    let vote = |at| {
        p.vote(&c, at, &CallId("1".into()), "t", "{}", &claims())
            .vote
    };
    assert_eq!(vote(0), Vote::Deny);
    assert_eq!(vote(1), Vote::Ask);
    assert_eq!(vote(2), Vote::Allow);
    // No further than the log goes.
    assert_eq!(vote(9), Vote::Allow);
}

#[test]
fn every_call_gets_a_fresh_instance() {
    let (_d, _s, host) = fuel_bound();
    let count = r#"(global.set $n (i32.add (global.get $n) (i32.const 1))) (global.get $n)"#;
    let wasm = component(
        "projection",
        &projection_of("(global $n (mut i32) (i32.const 0))", count),
    );
    let p = host.projection(&wasm).unwrap();
    for _ in 0..3 {
        assert_eq!(p.view(&conv(), 0, 100).unwrap(), "x");
    }
}

#[test]
fn a_looping_policy_runs_out_of_fuel_and_counts_as_deny() {
    let (_d, _s, host) = fuel_bound();
    let v = host.policy(&policy(true)).unwrap().vote(
        &conv(),
        0,
        &CallId("1".into()),
        "t",
        "{}",
        &claims(),
    );
    assert_eq!(v.vote, Vote::Failed);
    let reason = v.reason.as_deref().unwrap();
    assert!(
        reason.starts_with(&CrashKind::OutOfFuel.to_string()),
        "{v:?}"
    );
    assert_eq!(kernel::decide(Decision::Allow, &[v.vote]), Decision::Deny);
}

#[test]
fn a_looping_policy_runs_out_of_time_and_counts_as_deny() {
    let (_d, _s, host) = time_bound();
    let v = host.policy(&policy(true)).unwrap().vote(
        &conv(),
        0,
        &CallId("1".into()),
        "t",
        "{}",
        &claims(),
    );
    assert_eq!(v.vote, Vote::Failed);
    let reason = v.reason.as_deref().unwrap();
    assert!(reason.starts_with(&CrashKind::Timeout.to_string()), "{v:?}");
    assert_eq!(kernel::decide(Decision::Allow, &[v.vote]), Decision::Deny);
}

/// A loop in every other kind is a crash, by fuel or by time.
#[test]
fn a_loop_in_any_other_kind_is_a_crash() {
    for (setup, kind) in [
        (fuel_bound as fn() -> _, CrashKind::OutOfFuel),
        (time_bound, CrashKind::Timeout),
    ] {
        let (_d, _s, host) = setup();
        let c = conv();

        let p = host.projection(&looping_projection()).unwrap();
        assert_eq!(p.view(&c, 0, 100).unwrap_err().kind, kind);

        let t = host.tool(&tool("tool", true)).unwrap();
        assert_eq!(t.declare(&c, "{}").unwrap_err().kind, kind);
        assert_eq!(invoke(&t, "{}", claims()).unwrap_err().kind, kind);

        let a = host
            .model_adapter(&model_adapter("model-adapter", true))
            .unwrap();
        assert_eq!(a.encode(&request()).unwrap_err().kind, kind);
    }
}

#[test]
fn a_plugin_over_its_memory_limit_crashes_and_the_host_goes_on() {
    let (_d, _s, host) = time_bound();
    let grow = r#"(func (export "files") (result i32) (i32.const 0))
        (func (export "view") (param i64 i32) (result i32)
          (loop $l (drop (memory.grow (i32.const 16))) (br $l)) unreachable)"#;
    let hog = host.projection(&component("projection", grow)).unwrap();
    let crash = hog.view(&conv(), 0, 100).unwrap_err();
    // One page, then 16 at a time: the first growth past 4 MiB traps.
    let at_limit = format!("growing memory to {} bytes", 4 * MIB + 65_536);
    assert_eq!(crash.kind, CrashKind::Memory);
    assert!(crash.msg.contains(&at_limit), "{crash:?}");

    let ok = host.projection(&projection_reading_head()).unwrap();
    assert_eq!(ok.view(&conv(), 0, 100).unwrap(), "");
}

/// A tool that writes "hi" to the path in its arguments, through the
/// gateway, and fails with "refused" if the gateway refuses.
fn writing_tool() -> Vec<u8> {
    let body = r#"(import "harness:api/types@0.1.0" "[resource-drop]grant" (func $drop (param i32)))
        (import "harness:api/gateway@0.1.0" "write-file"
          (func $write (param i32 i32 i32 i32 i32 i32 i64 i32)))
        (data (i32.const 128) "\00\01\00\00\01\00\00\00\01\01\00\00\01\00\00\00\02\01\00\00\02\00\00\00")
        (data (i32.const 256) "td{}")
        (data (i32.const 160) "\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00\02")
        (data (i32.const 192) "\00\00\00\00\50\01\00\00\04\00\00\00\00")
        (data (i32.const 336) "done")
        (data (i32.const 224) "\01\00\00\00\60\01\00\00\07\00\00\00")
        (data (i32.const 352) "refused")
        (data (i32.const 400) "hi")
        (func (export "spec") (result i32) (i32.const 128))
        (func (export "declare") (param i32 i32) (result i32) (i32.const 160))
        (func (export "invoke") (param i32 i32 i32) (result i32)
          (call $write (local.get 2) (local.get 0) (local.get 1)
            (i32.const 400) (i32.const 2) (i32.const 0) (i64.const 0) (i32.const 512))
          (call $drop (local.get 2))
          (if (result i32) (i32.load8_u (i32.const 512))
            (then (i32.const 224))
            (else (i32.const 192))))"#;
    component("tool", body)
}

#[test]
fn a_tool_writes_through_the_gateway_within_its_claims() {
    let (_d, _s, host) = fuel_bound();
    let t = host.tool(&writing_tool()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dir = fs::canonicalize(dir.path()).unwrap();
    let (a, b) = (dir.join("a"), dir.join("b"));
    let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
    let claims = Claims {
        reads: vec![],
        writes: vec![format!("file:{a}")],
        risk: Risk::Reversible,
    };

    let out = invoke(&t, a, claims.clone()).unwrap().unwrap();
    assert_eq!(out.content, "done");
    assert_eq!(fs::read(a).unwrap(), b"hi");

    assert_eq!(invoke(&t, b, claims), Ok(Err("refused".into())));
    assert!(!fs::exists(b).unwrap());
}

/// A tool that posts "hi" to the URL in its arguments, through the gateway,
/// and returns the response's body, or fails with "refused".
fn fetching_tool() -> Vec<u8> {
    let body = r#"(import "harness:api/types@0.1.0" "[resource-drop]grant" (func $drop (param i32)))
        (import "harness:api/gateway@0.1.0" "fetch"
          (func $fetch (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32)))
        (data (i32.const 128) "\00\01\00\00\01\00\00\00\01\01\00\00\01\00\00\00\02\01\00\00\02\00\00\00")
        (data (i32.const 256) "td{}")
        (data (i32.const 160) "\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00\00\02")
        (data (i32.const 224) "\01\00\00\00\60\01\00\00\07\00\00\00")
        (data (i32.const 352) "refused")
        (data (i32.const 400) "POSThix-testyes")
        (data (i32.const 432) "\96\01\00\00\06\00\00\00\9c\01\00\00\03\00\00\00")
        (func (export "spec") (result i32) (i32.const 128))
        (func (export "declare") (param i32 i32) (result i32) (i32.const 160))
        (func (export "invoke") (param i32 i32 i32) (result i32)
          (call $fetch (local.get 2)
            (i32.const 400) (i32.const 4) (local.get 0) (local.get 1)
            (i32.const 432) (i32.const 1) (i32.const 404) (i32.const 2)
            (i32.const 512))
          (call $drop (local.get 2))
          (if (i32.load8_u (i32.const 512)) (then (return (i32.const 224))))
          (i32.store (i32.const 196) (i32.load (i32.const 532)))
          (i32.store (i32.const 200) (i32.load (i32.const 536)))
          (i32.const 192))"#;
    component("tool", body)
}

#[test]
fn a_tool_fetches_through_the_gateway_within_its_claims() {
    let (_d, _s, host) = fuel_bound();
    let t = host.tool(&fetching_tool()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/a", listener.local_addr().unwrap());
    let claims = |name: &str| Claims {
        reads: vec![format!("host:{name}")],
        writes: vec![],
        risk: Risk::ReadOnly,
    };
    // It runs before the refused call, so a call that gets through is
    // answered, not left waiting.
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let wait = Some(Duration::from_secs(10));
        stream.set_read_timeout(wait).unwrap();
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\nhi") {
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\npong")
            .unwrap();
        String::from_utf8(request).unwrap()
    });

    let refused = invoke(&t, &url, claims("example.com"));
    assert_eq!(refused, Ok(Err("refused".into())));
    let out = invoke(&t, &url, claims("127.0.0.1")).unwrap().unwrap();
    assert_eq!(out.content, "pong");
    let request = server.join().unwrap();
    assert!(request.starts_with("POST /a HTTP/1.1\r\n"), "{request}");
    assert!(request.contains("\r\nx-test: yes\r\n"), "{request}");
}

#[test]
fn more_memories_or_a_large_table_count_against_one_memory_limit() {
    let (_d, _s, host) = time_bound();
    // Two more memories of just under 4 MiB each: each fits the limit,
    // all of them together don't.
    let memories = component(
        "projection",
        &projection_of("(memory 63) (memory 63)", "(i32.const 1)"),
    );
    let Err(LoadError::Crash(crash)) = host.projection(&memories) else {
        panic!("it loaded");
    };
    assert_eq!(crash.kind, CrashKind::Memory);
    assert!(crash.msg.contains("growing memory"), "{crash:?}");

    // 100M table elements are 800 MB.
    let grow = "(drop (table.grow 0 (ref.null func) (i32.const 100000000))) (i32.const 1)";
    let table = component("projection", &projection_of("(table 0 funcref)", grow));
    let crash = host
        .projection(&table)
        .unwrap()
        .view(&conv(), 0, 100)
        .unwrap_err();
    assert_eq!(crash.kind, CrashKind::Memory);
    assert!(crash.msg.contains("growing tables"), "{crash:?}");
}

/// A log whose `head` takes 300 ms.
struct SlowLog(JsonlStore);

impl LogStore for SlowLog {
    fn acquire(&self, c: &ConversationId) -> event_log::Result<Fence> {
        self.0.acquire(c)
    }
    fn release(&self, c: &ConversationId, fence: Fence) -> event_log::Result<()> {
        self.0.release(c, fence)
    }
    fn append(
        &self,
        c: &ConversationId,
        ev: EventDraft,
        fence: Fence,
    ) -> event_log::Result<types::Event> {
        self.0.append(c, ev, fence)
    }
    fn read(
        &self,
        c: &ConversationId,
        start: u64,
        limit: u32,
    ) -> event_log::Result<Vec<types::Event>> {
        thread::sleep(Duration::from_millis(300));
        self.0.read(c, start, limit)
    }
    fn head(&self, c: &ConversationId) -> event_log::Result<u64> {
        thread::sleep(Duration::from_millis(300));
        self.0.head(c)
    }
}

#[test]
fn time_in_host_calls_does_not_count_against_the_time_limit() {
    let dir = tempfile::tempdir().unwrap();
    let slow = Arc::new(SlowLog(JsonlStore::new(dir.path())));
    let blobs = Arc::new(LocalBlobStore::new(dir.path()));
    let host = Host::new(slow, blobs, limits(10_000_000_000, 100)).unwrap();
    // The projection's own code is quick: one `head` call, which takes
    // 300 ms, then a short loop, where the time limit is checked.
    let imports = r#"(import "harness:api/log-read@0.1.0" "head" (func $head (result i64)))
        (global $i (mut i32) (i32.const 0))"#;
    let count = "(drop (call $head))
        (loop $l
          (global.set $i (i32.add (global.get $i) (i32.const 1)))
          (br_if $l (i32.lt_u (global.get $i) (i32.const 1000))))
        (i32.const 0)";
    let p = host
        .projection(&component("projection", &projection_of(imports, count)))
        .unwrap();
    assert_eq!(p.view(&conv(), 0, 100).unwrap(), "");
}

/// What a host call returns goes into the plugin's memory, so the plugin's
/// allocator runs before the call is over.
#[test]
fn time_in_a_host_call_that_returns_a_list_does_not_count_either() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlStore::new(dir.path());
    append(&store, &conv(), 1);
    let blobs = Arc::new(LocalBlobStore::new(dir.path()));
    let host = Host::new(Arc::new(SlowLog(store)), blobs, limits(10_000_000_000, 100)).unwrap();
    let read = r#"(import "harness:api/log-read@0.1.0" "read"
        (func $read (param i64 i32 i32)))"#;
    // How many events it got, and then a loop: its own time still counts.
    let count = |after: &str| {
        format!(
            "(call $read (i64.const 1) (i32.const 1) (i32.const 128)) {after} (i32.load (i32.const 132))"
        )
    };
    let load = |after| {
        let body = projection_of(read, &count(after));
        host.projection(&component("projection", &body)).unwrap()
    };
    assert_eq!(load("").view(&conv(), 1, 100).unwrap(), "x");
    let e = load("(loop $l (br $l))").view(&conv(), 1, 100).unwrap_err();
    assert_eq!(e.kind, CrashKind::Timeout);
    // So does that of an allocator that does not end.
    let looping = PRELUDE.replace("(local $p i32)", "(local $p i32) (loop $l (br $l))");
    let body = projection_of(read, &count(""));
    let p = host.projection(&component_with("projection", &body, &looping));
    let e = p.unwrap().view(&conv(), 1, 100).unwrap_err();
    assert_eq!(e.kind, CrashKind::Timeout);
}

#[test]
fn a_plugin_runs_within_its_own_limits() {
    let (_d, _s, host) = fuel_bound();
    let p = host
        .projection(&looping_projection())
        .unwrap()
        .with_limits(limits(10_000_000_000, 50));
    assert_eq!(
        p.view(&conv(), 0, 100).unwrap_err().kind,
        CrashKind::Timeout
    );
}

#[test]
fn a_validator_answers_and_one_that_does_not_is_a_crash() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(JsonlStore::new(tmp.path()));
    let blobs = Arc::new(LocalBlobStore::new(tmp.path()));
    let limits = Limits {
        fuel: u64::MAX,
        time_ms: 200,
        memory_bytes: 1 << 20,
    };
    let host = Host::new(store, blobs, limits).unwrap();
    let check = |run: &str| {
        let loaded = host.validator(&validator("validator", run)).unwrap();
        loaded.check("{}")
    };
    assert_eq!(check("(i32.const 32)").unwrap(), Ok(()));
    assert_eq!(check("(i32.const 48)").unwrap(), Err("no".to_string()));
    // C2: the time is the host's, and past it there is no verdict.
    assert_eq!(check(LOOP).unwrap_err().kind, CrashKind::Timeout);
    assert_eq!(check("unreachable").unwrap_err().kind, CrashKind::Trap);
    // It sees what the kernel sends it, and nothing else.
    let e = host.validator(&validator("validator-with-log", "(i32.const 32)"));
    assert!(matches!(e, Err(LoadError::Import(_))));
}
