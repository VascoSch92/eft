//! The "Done when" of the blob store and redaction, on a real file system.

use std::fs;
use std::path::{Path, PathBuf};

use event_log::{
    BlobStore, Content, Error, EventDraft, Integrity, JsonlStore, LocalBlobStore, LogStore,
    redactions,
};
use tempfile::TempDir;
use types::{
    BlobRef, Body, By, ConversationId, Digest, InputBody, ModelResponse, Redacted, Seq, Tokens,
};

const TS: &str = "2026-12-03T10:15:02.123Z";

fn conv() -> ConversationId {
    ConversationId("conv_01JE7Q".into())
}

fn draft(body: Body) -> EventDraft {
    EventDraft {
        ts: TS.parse().unwrap(),
        call: None,
        cand: None,
        by: By::Kernel,
        body,
    }
}

/// Every regular file under `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(files(&path));
            } else {
                out.push(path);
            }
        }
    }
    out
}

/// A payload of a conversation, as replay finds it.
#[derive(Debug, PartialEq)]
struct Payload {
    /// The event that references it.
    seq: Seq,
    blob: BlobRef,
    content: Content,
}

/// The payloads of the user inputs and model responses in `conv`, in
/// order. A blob that a `redacted` event in `conv` names is redacted even
/// if its bytes are still there.
fn replay(log: &JsonlStore, blobs: &LocalBlobStore, conv: &ConversationId) -> Vec<Payload> {
    let events = log.read(conv, 1, u32::MAX).unwrap();
    let redacted = redactions(&events);
    events
        .iter()
        .filter_map(|e| {
            let blob = match &e.body {
                Body::InputUser(b) => b.message.clone(),
                Body::ModelResponse(b) => b.response.clone(),
                _ => return None,
            };
            let content = match redacted.get(&blob.blob) {
                Some(reason) => Content::Redacted {
                    reason: reason.clone(),
                },
                None => blobs.get(&blob.blob).unwrap(),
            };
            Some(Payload {
                seq: e.seq,
                blob,
                content,
            })
        })
        .collect()
}

#[test]
fn the_same_payload_is_stored_once() {
    let dir = TempDir::new().unwrap();
    let blobs = LocalBlobStore::new(dir.path());

    let a = blobs.put(b"hello").unwrap();
    let again = blobs.put(b"hello").unwrap();
    assert_eq!(a, again);
    assert_eq!(a.size, 5);
    // sha256("hello")
    let hex = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    assert_eq!(a.blob, Digest(format!("sha256:{hex}")));
    let path = dir.path().join("blobs/sha256/2c/f2").join(hex);
    assert_eq!(files(&dir.path().join("blobs")), vec![path.clone()]);
    assert_eq!(fs::read(&path).unwrap(), b"hello");

    let b = blobs.put(b"world").unwrap();
    assert_ne!(a.blob, b.blob);
    assert_eq!(files(&dir.path().join("blobs")).len(), 2);
    assert_eq!(
        blobs.get(&a.blob).unwrap(),
        Content::Present(b"hello".to_vec())
    );
    assert_eq!(
        blobs.get(&b.blob).unwrap(),
        Content::Present(b"world".to_vec())
    );
}

#[test]
fn an_unknown_blob_is_gone_and_a_malformed_digest_is_an_error() {
    let dir = TempDir::new().unwrap();
    let blobs = LocalBlobStore::new(dir.path());
    let unknown = Digest(format!("sha256:{}", "a".repeat(64)));
    assert_eq!(blobs.get(&unknown).unwrap(), Content::Missing);
    for bad in ["sha256:abc", "md5:00", "sha256:../../../../etc/passwd"] {
        assert!(matches!(
            blobs.get(&Digest(bad.into())),
            Err(Error::InvalidDigest(_))
        ));
    }
}

#[test]
fn a_prefix_reads_at_most_its_bytes() {
    let dir = TempDir::new().unwrap();
    let blobs = LocalBlobStore::new(dir.path());
    let blob = blobs.put(b"hello world").unwrap().blob;
    assert_eq!(
        blobs.get_prefix(&blob, 5).unwrap(),
        Content::Present(b"hello".to_vec())
    );
    assert_eq!(
        blobs.get_prefix(&blob, 100).unwrap(),
        Content::Present(b"hello world".to_vec())
    );
    let unknown = Digest(format!("sha256:{}", "a".repeat(64)));
    assert_eq!(blobs.get_prefix(&unknown, 5).unwrap(), Content::Missing);
}

#[test]
fn a_redacted_conversation_verifies_and_replay_reports_what_is_gone() {
    let dir = TempDir::new().unwrap();
    let log = JsonlStore::new(dir.path());
    let blobs = LocalBlobStore::new(dir.path());
    let fence = log.acquire(&conv()).unwrap();

    let question = blobs.put(b"what is in a.py?").unwrap();
    let secret = blobs.put(b"the answer, with a secret").unwrap();
    let lost = blobs.put(b"deleted behind the store's back").unwrap();
    let input = |message: BlobRef| Body::InputUser(InputBody { message });
    log.append(&conv(), draft(input(question.clone())), fence)
        .unwrap();
    log.append(
        &conv(),
        draft(Body::ModelResponse(ModelResponse {
            model: "m".into(),
            response: secret.clone(),
            tokens: Tokens {
                input: 10,
                output: 5,
                reasoning: 0,
            },
            reasoning: None,
        })),
        fence,
    )
    .unwrap();
    log.append(&conv(), draft(input(lost.clone())), fence)
        .unwrap();
    // The same payload again: one blob, two references.
    log.append(&conv(), draft(input(secret.clone())), fence)
        .unwrap();

    let seq = blobs
        .redact(
            &log,
            &conv(),
            fence,
            TS.parse().unwrap(),
            &secret.blob,
            "leaked a key",
        )
        .unwrap();
    assert_eq!(seq, 5);
    fs::remove_file(blobs.path(&lost.blob).unwrap()).unwrap();

    assert_eq!(
        blobs.get(&secret.blob).unwrap(),
        Content::Redacted {
            reason: "leaked a key".into()
        }
    );
    let last = log.read(&conv(), 5, 1).unwrap().remove(0);
    assert_eq!(
        last.body,
        Body::Redacted(Redacted {
            blob: secret.blob.clone(),
            reason: "leaked a key".into()
        })
    );
    assert_eq!(
        log.verify(&conv()).unwrap(),
        Integrity::Intact {
            head: 5,
            anchored: 5
        }
    );

    let redacted = Content::Redacted {
        reason: "leaked a key".into(),
    };
    assert_eq!(
        replay(&log, &blobs, &conv()),
        vec![
            Payload {
                seq: 1,
                blob: question,
                content: Content::Present(b"what is in a.py?".to_vec()),
            },
            Payload {
                seq: 2,
                blob: secret.clone(),
                content: redacted.clone(),
            },
            Payload {
                seq: 3,
                blob: lost,
                content: Content::Missing,
            },
            Payload {
                seq: 4,
                blob: secret,
                content: redacted,
            },
        ]
    );
}

#[test]
fn redaction_needs_the_lease() {
    let dir = TempDir::new().unwrap();
    let log = JsonlStore::new(dir.path());
    let blobs = LocalBlobStore::new(dir.path());
    let fence = log.acquire(&conv()).unwrap();
    let blob = blobs.put(b"payload").unwrap();
    log.release(&conv(), fence).unwrap();

    assert!(matches!(
        blobs.redact(&log, &conv(), fence, TS.parse().unwrap(), &blob.blob, "r"),
        Err(Error::StaleFence)
    ));
    // Nothing was logged, so nothing was deleted.
    assert_eq!(
        blobs.get(&blob.blob).unwrap(),
        Content::Present(b"payload".to_vec())
    );
}

#[test]
fn a_shared_blob_redacted_in_one_conversation_is_redacted_in_all() {
    let dir = TempDir::new().unwrap();
    let log = JsonlStore::new(dir.path());
    let blobs = LocalBlobStore::new(dir.path());
    let a = conv();
    let b = ConversationId("conv_other".into());
    let fence_a = log.acquire(&a).unwrap();
    let fence_b = log.acquire(&b).unwrap();

    let secret = blobs.put(b"a key, pasted twice").unwrap();
    let input = || {
        draft(Body::InputUser(InputBody {
            message: secret.clone(),
        }))
    };
    log.append(&a, input(), fence_a).unwrap();
    log.append(&b, input(), fence_b).unwrap();
    log.release(&b, fence_b).unwrap();

    // Only `a` logs the redaction; `b` isn't touched and needs no lease.
    blobs
        .redact(
            &log,
            &a,
            fence_a,
            TS.parse().unwrap(),
            &secret.blob,
            "leaked a key",
        )
        .unwrap();
    let blob_path = blobs.path(&secret.blob).unwrap();
    assert!(!blob_path.exists());
    assert!(blob_path.with_extension("redacted").exists());
    assert_eq!(log.head(&b).unwrap(), 1);
    assert_eq!(
        log.verify(&b).unwrap(),
        Integrity::Intact {
            head: 1,
            anchored: 1
        }
    );

    // `b` sees why the payload is gone, not just that it is missing.
    assert_eq!(
        replay(&log, &blobs, &b),
        vec![Payload {
            seq: 1,
            blob: secret.clone(),
            content: Content::Redacted {
                reason: "leaked a key".into()
            },
        }]
    );

    // The same bytes can't be stored again.
    assert!(matches!(
        blobs.put(b"a key, pasted twice"),
        Err(Error::Redacted(d)) if d == secret.blob
    ));
    assert!(!blob_path.exists());
}

#[test]
fn a_deleted_conversation_takes_what_no_other_log_names_with_it() {
    let tmp = TempDir::new().unwrap();
    let (log, blobs) = (JsonlStore::new(tmp.path()), LocalBlobStore::new(tmp.path()));
    let id = |id: &str| ConversationId(id.into());
    let (one, two) = (id("conv_1"), id("conv_2"));
    let put = |text: &str| blobs.put(text.as_bytes()).unwrap();
    let send = |log: &JsonlStore, to: &ConversationId, texts: &[&str]| {
        let fence = log.acquire(to).unwrap();
        for text in texts {
            let message = put(text);
            let body = Body::InputUser(InputBody { message });
            log.append(to, draft(body), fence).unwrap();
        }
        fence
    };
    let fence = send(&log, &one, &["mine", "both", "of the ledger", "secret"]);
    let secret = put("secret").blob;
    blobs
        .redact(&log, &one, fence, TS.parse().unwrap(), &secret, "a key")
        .unwrap();
    let other = send(&log, &two, &["both", "theirs"]);
    log.release(&two, other).unwrap();
    // The ledger is a log of the store too.
    send(
        &JsonlStore::ledger(tmp.path()),
        &id(event_log::LEDGER),
        &["of the ledger"],
    );

    // Not while a turn of it runs, also in another process.
    let elsewhere = JsonlStore::new(tmp.path());
    assert!(matches!(elsewhere.delete(&one), Err(Error::Leased)));
    assert_eq!(log.read(&one, 1, 10).unwrap().len(), 5);
    log.release(&one, fence).unwrap();

    let get = |text: &str| blobs.get(&event_log::line_digest(text.as_bytes())).unwrap();
    let there = |text: &str| Content::Present(text.into());
    elsewhere.delete(&one).unwrap();
    assert_eq!(log.conversations().unwrap(), std::slice::from_ref(&two));
    assert_eq!(get("mine"), Content::Missing);
    for kept in ["both", "theirs", "of the ledger"] {
        assert_eq!(get(kept), there(kept));
    }
    // What was redacted can't come back.
    assert!(matches!(blobs.put(b"secret"), Err(Error::Redacted(_))));
    elsewhere.delete(&two).unwrap();
    assert_eq!(get("both"), Content::Missing);
    assert!(log.conversations().unwrap().is_empty());
}

#[test]
fn a_store_of_one_conversation_is_deleted_whole() {
    let (tmp, one) = (
        tempfile::tempdir().unwrap(),
        ConversationId("conv_1".into()),
    );
    let root = tmp.path().join("runs/one");
    let log = JsonlStore::new(&root);
    let fence = log.acquire(&one).unwrap();
    // No line names it, as after a crash.
    LocalBlobStore::new(&root).put(b"mine").unwrap();
    let elsewhere = JsonlStore::new(&root);
    assert!(matches!(elsewhere.delete_all(&one), Err(Error::Leased)));
    let blobs = LocalBlobStore::new(&root);
    let mine = blobs.get(&event_log::line_digest(b"mine")).unwrap();
    assert_eq!(mine, Content::Present("mine".into()));
    log.release(&one, fence).unwrap();
    // Its first events say what it is of. They are there until the others are
    // gone: here one can't be removed, since it is no file.
    let logs = root.join("conversations/conv_1/log");
    fs::write(logs.join(format!("{:020}.jsonl", 1)), "").unwrap();
    let later = logs.join(format!("{:020}.jsonl", 9));
    fs::create_dir(&later).unwrap();
    assert!(elsewhere.delete_all(&one).is_err());
    assert!(logs.join(format!("{:020}.jsonl", 1)).exists());
    fs::remove_dir(&later).unwrap();
    elsewhere.delete_all(&one).unwrap();
    assert!(!root.exists() && tmp.path().join("runs").exists());
}
