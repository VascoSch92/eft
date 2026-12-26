//! A stop ends a request, and the connection with it. In a file of its own,
//! so in a process of its own: the requests of other tests would drive the
//! client's runtime, and close a connection that this one left open.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use gateway::{
    Gateway, GatewayError, HttpRequest, Live, Piece, Secret, Secrets, UnconfinedBackend,
};
use kernel::{Action, Budget, Grant, Proposal, Turn, TurnInput};
use types::{BlobRef, CallId, Claims, ConversationId, Decision, Digest, Risk};

struct NoSecrets;

impl Secrets for NoSecrets {
    fn resolve(&self, _: &str) -> Option<Secret> {
        None
    }

    fn any_in(&self, _: &[u8]) -> bool {
        false
    }
}

fn claims(reads: &[&str], writes: &[&str]) -> Claims {
    Claims {
        reads: reads.iter().map(|k| k.to_string()).collect(),
        writes: writes.iter().map(|k| k.to_string()).collect(),
        risk: Risk::Destructive,
    }
}

fn no_args() -> BlobRef {
    BlobRef {
        blob: Digest(format!("sha256:{}", "0".repeat(64))),
        size: 0,
    }
}

/// Drives `turn` until `call` runs, appending its events with `append`,
/// which returns each event's seq.
fn run(turn: &mut Turn, p: Proposal, mut append: impl FnMut(Action) -> u64) -> Grant {
    let mut actions = turn.on(TurnInput::Propose(vec![p])).unwrap();
    while !actions.is_empty() {
        let mut next = Vec::new();
        for a in actions {
            let input = match a {
                Action::Append { .. } => TurnInput::Durable(append(a)),
                Action::CollectVotes(id) => TurnInput::Voted(id, vec![]),
                Action::Run(g) => return g,
                Action::AskUser(_) => unreachable!("the base allows"),
            };
            next.extend(turn.on(input).unwrap());
        }
        actions = next;
    }
    unreachable!("the call was never granted")
}

fn limits() -> kernel::GateSettings {
    kernel::GateSettings {
        base: Decision::Allow,
        ask_ms: 1_000,
    }
}

/// A turn running one call with `claims`, and its grant.
fn grant(claims: Claims) -> (Turn, Grant) {
    let mut turn = Turn::new(ConversationId("c".into()), 1, limits(), 0);
    let p = Proposal {
        call: CallId("1".into()),
        tool: "t".into(),
        args: no_args(),
        claims: Some(claims),
    };
    let mut seq = 1;
    let g = run(&mut turn, p, |_| {
        seq += 1;
        seq
    });
    (turn, g)
}

fn get(port: u16, path: &str) -> HttpRequest {
    HttpRequest {
        method: "GET".into(),
        url: format!("http://127.0.0.1:{port}{path}"),
        headers: vec![],
        body: vec![],
    }
}

fn budget(model_calls: u64) -> Budget {
    Budget {
        tokens: u64::MAX,
        cost_micro_usd: u64::MAX,
        model_calls,
        wall_ms: u64::MAX,
    }
}

/// Live until `stopped`.
struct Stopping(Turn, Arc<AtomicBool>);

impl Live for Stopping {
    fn live(&self, g: &Grant) -> bool {
        !self.1.load(Ordering::SeqCst) && self.0.live(g)
    }
}

#[test]
fn a_stop_ends_a_request_and_closes_its_connection() {
    // Before the response, and in the middle of a stream.
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: one\n\n";
    for answer in ["", head] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).unwrap() > 0);
            stream.write_all(answer.as_bytes()).unwrap();
            if answer.is_empty() {
                stop.store(true, Ordering::SeqCst);
            }
            // The end of the connection, or an error if none comes.
            let wait = Some(Duration::from_secs(30));
            stream.set_read_timeout(wait).unwrap();
            stream.read(&mut request)
        });
        let (turn, g) = grant(claims(&["host:127.0.0.1"], &[]));
        let read = |_: Vec<String>| {
            stopped.store(true, Ordering::SeqCst);
            Ok(Piece::default())
        };
        let live = Stopping(turn, stopped.clone());
        let secrets = Box::new(NoSecrets);
        let gw = Gateway::new(Box::new(UnconfinedBackend), secrets).unwrap();
        let r = gw.model(&live, &g, &budget(5), get(port, "/"), None, &read);
        assert!(
            matches!(&r, Err(GatewayError::Failed(why)) if why == "its call is no longer running"),
            "{r:?}"
        );
        assert_eq!(server.join().unwrap().unwrap(), 0);
    }
}
