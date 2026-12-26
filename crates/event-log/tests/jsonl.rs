//! The "Done when" of the JSONL log store, on a real file system in temp dirs.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use event_log::{
    Break, Error, EventDraft, Fence, GATE, Integrity, JsonlStore, LEDGER, LogStore, Problem,
    REGISTRY, line_digest,
};
use tempfile::TempDir;
use types::{Body, By, ConversationId, ConversationState, Event, Seq};

/// Small segments, so a few dozen events span several of them.
const SEGMENT_BYTES: u64 = 600;

fn conv() -> ConversationId {
    ConversationId("conv_01JE7Q".into())
}

fn store(dir: &TempDir) -> JsonlStore {
    JsonlStore::new(dir.path()).with_segment_bytes(SEGMENT_BYTES)
}

fn draft(step: u32) -> EventDraft {
    EventDraft {
        ts: "2026-12-03T10:15:02.123Z".parse().unwrap(),
        call: None,
        cand: None,
        by: By::Kernel,
        body: Body::ConversationState(ConversationState::Running { step }),
    }
}

fn append_n(store: &JsonlStore, fence: Fence, n: u32) -> Vec<Seq> {
    (0..n)
        .map(|i| store.append(&conv(), draft(i), fence).unwrap().seq)
        .collect()
}

fn log_dir(dir: &TempDir) -> PathBuf {
    dir.path().join("conversations/conv_01JE7Q/log")
}

/// Files in the log directory with this extension, sorted.
fn files(dir: &TempDir, ext: &str) -> Vec<PathBuf> {
    let mut out: Vec<_> = fs::read_dir(log_dir(dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == ext))
        .collect();
    out.sort();
    out
}

fn seqs(events: &[Event]) -> Vec<Seq> {
    events.iter().map(|e| e.seq).collect()
}

fn read_all(store: &JsonlStore) -> Vec<Event> {
    store.read(&conv(), 0, u32::MAX).unwrap()
}

/// Every line, across segments, with the segment it is in.
fn lines(dir: &TempDir) -> Vec<(PathBuf, String)> {
    files(dir, "jsonl")
        .into_iter()
        .flat_map(|path| {
            let text = fs::read_to_string(&path).unwrap();
            text.lines()
                .map(|l| (path.clone(), l.to_owned()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Replace the line for `seq` with `new`.
fn rewrite_line(dir: &TempDir, seq: Seq, new: impl FnOnce(&str) -> String) {
    let all = lines(dir);
    let (path, old) = &all[(seq - 1) as usize];
    let text = fs::read_to_string(path).unwrap();
    let new = new(old);
    assert_ne!(*old, new);
    fs::write(path, text.replacen(old.as_str(), &new, 1)).unwrap();
}

fn append_raw(path: &Path, bytes: &[u8]) {
    OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[test]
fn seq_is_gapless_across_rotations_and_restarts() {
    let dir = TempDir::new().unwrap();
    {
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        assert_eq!(append_n(&store, fence, 15), (1..=15).collect::<Vec<_>>());
        store.release(&conv(), fence).unwrap();
    }
    {
        // A restart without release: the lease ends with the process.
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        assert_eq!(append_n(&store, fence, 15), (16..=30).collect::<Vec<_>>());
    }
    let store = store(&dir);
    let fence = store.acquire(&conv()).unwrap();
    assert_eq!(append_n(&store, fence, 10), (31..=40).collect::<Vec<_>>());

    let segments = files(&dir, "jsonl");
    assert!(segments.len() > 3, "only {} segments", segments.len());
    for path in &segments {
        let first = fs::read_to_string(path).unwrap();
        let first: Event = serde_json::from_str(first.lines().next().unwrap()).unwrap();
        let name = path.file_stem().unwrap().to_str().unwrap();
        assert_eq!(name, format!("{:020}", first.seq));
        assert!(fs::metadata(path).unwrap().len() <= SEGMENT_BYTES);
    }

    let events = read_all(&store);
    assert_eq!(seqs(&events), (1..=40).collect::<Vec<_>>());
    assert!(events[0].prev.is_none());
    let raw = lines(&dir);
    for (i, event) in events.iter().enumerate().skip(1) {
        assert_eq!(event.prev, Some(line_digest(raw[i - 1].1.as_bytes())));
        assert_eq!(event.conversation, conv());
    }
    assert_eq!(store.head(&conv()).unwrap(), 40);
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Intact {
            head: 40,
            anchored: 40
        }
    );

    let head: serde_json::Value = serde_json::from_slice(
        &fs::read(dir.path().join("conversations/conv_01JE7Q/head")).unwrap(),
    )
    .unwrap();
    assert_eq!(head["seq"], 40);
    assert_eq!(head["hash"], line_digest(raw[39].1.as_bytes()).0);
}

#[test]
fn an_empty_conversation_has_head_zero() {
    let dir = TempDir::new().unwrap();
    let store = store(&dir);
    assert_eq!(store.head(&conv()).unwrap(), 0);
    assert!(read_all(&store).is_empty());
    store.acquire(&conv()).unwrap();
    assert_eq!(store.head(&conv()).unwrap(), 0);
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Intact {
            head: 0,
            anchored: 0
        }
    );
}

#[test]
fn a_crash_mid_write_loses_only_the_unacknowledged_line() {
    let dir = TempDir::new().unwrap();
    let acked = {
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        append_n(&store, fence, 12)
    };
    let last = files(&dir, "jsonl").pop().unwrap();
    let durable_len = fs::metadata(&last).unwrap().len();
    // The process died while writing seq 13: part of its line reached the disk.
    append_raw(&last, br#"{"v":1,"seq":13,"ts":"2026-12-03T10:1"#);

    let store = store(&dir);
    assert_eq!(store.head(&conv()).unwrap(), 12);
    assert_eq!(seqs(&read_all(&store)), acked);
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Intact {
            head: 12,
            anchored: 12
        }
    );

    let fence = store.acquire(&conv()).unwrap();
    assert_eq!(fs::metadata(&last).unwrap().len(), durable_len);
    assert_eq!(store.append(&conv(), draft(99), fence).unwrap().seq, 13);
    assert_eq!(seqs(&read_all(&store)), (1..=13).collect::<Vec<_>>());
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Intact {
            head: 13,
            anchored: 13
        }
    );
}

#[test]
fn a_crash_right_after_rotation_reopens_cleanly() {
    let dir = TempDir::new().unwrap();
    {
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        append_n(&store, fence, 10);
    }
    // The new segment was created, but its first line never finished.
    let next = log_dir(&dir).join(format!("{:020}.jsonl", 11));
    fs::write(&next, br#"{"v":1,"seq":11,"#).unwrap();

    let store = store(&dir);
    let fence = store.acquire(&conv()).unwrap();
    assert!(!next.exists());
    assert_eq!(append_n(&store, fence, 10), (11..=20).collect::<Vec<_>>());
    assert_eq!(seqs(&read_all(&store)), (1..=20).collect::<Vec<_>>());
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Intact {
            head: 20,
            anchored: 20
        }
    );
}

#[test]
fn verify_names_the_seq_of_any_edited_line() {
    for edited in 1..=12 {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        append_n(&store, fence, 12);
        assert!(files(&dir, "jsonl").len() > 1);

        rewrite_line(&dir, edited, |l| l.replace(".123Z", ".124Z"));
        assert_eq!(
            store.verify(&conv()).unwrap(),
            Integrity::Broken(Break {
                seq: edited,
                problem: Problem::Edited
            }),
            "edited seq {edited}"
        );
    }
}

#[test]
fn verify_names_the_seq_of_an_edited_prev() {
    for edited in 2..=12 {
        let dir = TempDir::new().unwrap();
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        append_n(&store, fence, 12);

        // Flip one hex digit of the line's own `prev`: the line before it
        // is untouched.
        rewrite_line(&dir, edited, |l| {
            let i = l.find("\"prev\":\"sha256:").unwrap() + 15;
            let mut b = l.as_bytes().to_vec();
            b[i] = if b[i] == b'0' { b'1' } else { b'0' };
            String::from_utf8(b).unwrap()
        });
        assert_eq!(
            store.verify(&conv()).unwrap(),
            Integrity::Broken(Break {
                seq: edited,
                problem: Problem::Edited
            }),
            "edited the prev of seq {edited}"
        );
    }
}

#[test]
fn verify_says_how_far_the_head_file_anchors() {
    let dir = TempDir::new().unwrap();
    let store = store(&dir);
    let fence = store.acquire(&conv()).unwrap();
    append_n(&store, fence, 5);
    let head = log_dir(&dir).parent().unwrap().join("head");
    let at_5 = fs::read(&head).unwrap();
    append_n(&store, fence, 2);
    // As after a crash between an append and its head write, or two lines
    // added by hand.
    fs::write(&head, at_5).unwrap();
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Intact {
            head: 7,
            anchored: 5
        }
    );
    // An edited `prev` on a line past the head file: nothing after it
    // vouches for it, so it is the one named.
    rewrite_line(&dir, 7, |l| {
        let i = l.find("\"prev\":\"sha256:").unwrap() + 15;
        let mut b = l.as_bytes().to_vec();
        b[i] = if b[i] == b'0' { b'1' } else { b'0' };
        String::from_utf8(b).unwrap()
    });
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Broken(Break {
            seq: 7,
            problem: Problem::Edited
        })
    );
}

#[test]
fn verify_finds_removed_lines() {
    let dir = TempDir::new().unwrap();
    let store = JsonlStore::new(dir.path());
    let fence = store.acquire(&conv()).unwrap();
    append_n(&store, fence, 6);
    let all = lines(&dir);
    assert_eq!(files(&dir, "jsonl").len(), 1);
    let path = &all[0].0;
    let text: Vec<&str> = all.iter().map(|(_, l)| l.as_str()).collect();

    // Seq 3 removed.
    let gap = [&text[..2], &text[3..]].concat().join("\n") + "\n";
    fs::write(path, gap).unwrap();
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Broken(Break {
            seq: 3,
            problem: Problem::WrongSeq { found: 4 }
        })
    );

    // The last line removed: only the head file still knows it.
    let cut = text[..5].join("\n") + "\n";
    fs::write(path, cut).unwrap();
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Broken(Break {
            seq: 6,
            problem: Problem::Missing
        })
    );
}

#[test]
fn deleting_idx_files_changes_no_result() {
    let dir = TempDir::new().unwrap();
    let store = store(&dir);
    let fence = store.acquire(&conv()).unwrap();
    append_n(&store, fence, 30);
    assert!(files(&dir, "idx").len() > 1);

    let snapshot = |store: &JsonlStore| {
        let reads: Vec<Vec<Event>> = (0..=32)
            .flat_map(|start| [1, 7, 100].map(|limit| store.read(&conv(), start, limit).unwrap()))
            .collect();
        (
            reads,
            store.head(&conv()).unwrap(),
            store.verify(&conv()).unwrap(),
        )
    };
    let before = snapshot(&store);
    assert_eq!(before.0[3 * 5 + 1].len(), 7);
    assert_eq!(before.0[3 * 5 + 1][0].seq, 5);

    for idx in files(&dir, "idx") {
        fs::remove_file(idx).unwrap();
    }
    assert_eq!(snapshot(&store), before);

    // Garbage in an index is as good as none.
    for path in files(&dir, "jsonl") {
        fs::write(path.with_extension("idx"), [0xAB; 40]).unwrap();
    }
    assert_eq!(snapshot(&store), before);

    // The next lease rebuilds them.
    store.release(&conv(), fence).unwrap();
    let fence = store.acquire(&conv()).unwrap();
    for path in files(&dir, "jsonl") {
        let lines = fs::read_to_string(&path).unwrap().lines().count() as u64;
        assert_eq!(
            fs::metadata(path.with_extension("idx")).unwrap().len(),
            lines * 8
        );
    }
    assert_eq!(snapshot(&store), before);
    assert_eq!(store.append(&conv(), draft(0), fence).unwrap().seq, 31);
}

#[test]
fn a_stale_fence_cannot_append() {
    let dir = TempDir::new().unwrap();
    let store = store(&dir);
    let first = store.acquire(&conv()).unwrap();
    assert!(matches!(store.acquire(&conv()), Err(Error::Leased)));
    // Another store on the same root, as another process would be.
    let other = JsonlStore::new(dir.path());
    assert!(matches!(other.acquire(&conv()), Err(Error::Leased)));
    assert!(matches!(
        other.append(&conv(), draft(0), first),
        Err(Error::StaleFence)
    ));

    assert_eq!(store.append(&conv(), draft(0), first).unwrap().seq, 1);
    store.release(&conv(), first).unwrap();
    assert!(matches!(
        store.append(&conv(), draft(0), first),
        Err(Error::StaleFence)
    ));

    let second = other.acquire(&conv()).unwrap();
    assert!(second > first);
    assert!(matches!(
        other.append(&conv(), draft(0), first),
        Err(Error::StaleFence)
    ));
    assert_eq!(other.append(&conv(), draft(0), second).unwrap().seq, 2);
    // Reading needs no lease.
    assert_eq!(seqs(&read_all(&store)), vec![1, 2]);
}

#[test]
fn ids_that_are_not_plain_names_are_refused() {
    let dir = TempDir::new().unwrap();
    let store = store(&dir);
    for id in ["", "..", "../x", "a/b", ".hidden"] {
        let id = ConversationId(id.into());
        assert!(matches!(
            store.acquire(&id),
            Err(Error::InvalidConversation(_))
        ));
        assert!(matches!(
            store.head(&id),
            Err(Error::InvalidConversation(_))
        ));
    }
}

#[test]
fn the_ledger_is_a_stream_next_to_the_conversations_and_none_of_them() {
    let dir = TempDir::new().unwrap();
    let ledger = JsonlStore::ledger(dir.path()).with_segment_bytes(SEGMENT_BYTES);
    let name = ConversationId(LEDGER.into());
    assert_eq!(ledger.head(&name).unwrap(), 0);
    assert!(ledger.read(&name, 0, u32::MAX).unwrap().is_empty());
    let fence = ledger.acquire(&name).unwrap();
    for step in 0..12 {
        ledger.append(&name, draft(step), fence).unwrap();
    }
    // Its files are in `<root>/ledger/log`, in the format of a
    // conversation, and no conversation was made for them.
    let segments = |log: &str| {
        let files = fs::read_dir(dir.path().join(log)).unwrap();
        let mut files: Vec<PathBuf> = files.map(|f| f.unwrap().path()).collect();
        files.retain(|f| f.extension().is_some_and(|e| e == "jsonl"));
        files.sort();
        files
    };
    assert!(segments("ledger/log").len() > 1);
    assert!(!dir.path().join("conversations").exists());
    // It holds that one stream.
    let other = ledger.acquire(&conv());
    assert!(matches!(other, Err(Error::InvalidConversation(_))));

    // A store of conversations does not list it, and a conversation with
    // its name is another log.
    let store = store(&dir);
    assert!(store.conversations().unwrap().is_empty());
    let theirs = store.acquire(&name).unwrap();
    assert_eq!(store.append(&name, draft(0), theirs).unwrap().seq, 1);
    assert_eq!(store.conversations().unwrap(), vec![name.clone()]);
    assert_eq!(segments("conversations/ledger/log").len(), 1);
    assert_eq!(ledger.head(&name).unwrap(), 12);

    // Its hash chain verifies, and names a line that was edited.
    let intact = Integrity::Intact {
        head: 12,
        anchored: 12,
    };
    assert_eq!(ledger.verify(&name).unwrap(), intact);
    let first = &segments("ledger/log")[0];
    let text = fs::read_to_string(first).unwrap();
    assert!(text.contains("\"seq\":2,"));
    let edited = text.replacen("\"step\":1", "\"step\":7", 1);
    assert_ne!(edited, text);
    fs::write(first, edited).unwrap();
    assert_eq!(
        ledger.verify(&name).unwrap(),
        Integrity::Broken(Break {
            seq: 2,
            problem: Problem::Edited
        })
    );
}

#[test]
fn the_record_of_the_gate_is_a_stream_that_neither_the_ledger_nor_a_conversation_reaches() {
    let dir = TempDir::new().unwrap();
    let gate = JsonlStore::gate(dir.path());
    let name = ConversationId(GATE.into());
    let fence = gate.acquire(&name).unwrap();
    for step in 0..3 {
        gate.append(&name, draft(step), fence).unwrap();
    }
    assert!(dir.path().join("gate/log").is_dir());
    assert!(!dir.path().join("conversations").exists());
    assert!(!dir.path().join("ledger").exists());

    // The ledger holds its one stream, and the gate's is not it.
    let ledger = JsonlStore::ledger(dir.path());
    let theirs = ledger.read(&name, 1, u32::MAX);
    assert!(matches!(theirs, Err(Error::InvalidConversation(_))));
    let ours = gate.read(&ConversationId(LEDGER.into()), 1, u32::MAX);
    assert!(matches!(ours, Err(Error::InvalidConversation(_))));
    // A conversation with its name is another log, with nothing in it.
    let store = store(&dir);
    assert!(store.conversations().unwrap().is_empty());
    assert!(store.read(&name, 1, u32::MAX).unwrap().is_empty());
    assert_eq!(gate.head(&name).unwrap(), 3);
}

#[test]
fn the_registry_is_a_stream_that_no_other_store_reaches() {
    let dir = TempDir::new().unwrap();
    let registry = JsonlStore::registry(dir.path());
    let name = ConversationId(REGISTRY.into());
    let fence = registry.acquire(&name).unwrap();
    registry.append(&name, draft(0), fence).unwrap();
    assert!(dir.path().join("registry/log").is_dir());
    let gate = JsonlStore::gate(dir.path()).read(&name, 1, u32::MAX);
    assert!(matches!(gate, Err(Error::InvalidConversation(_))));
    assert!(store(&dir).conversations().unwrap().is_empty());
    assert!(store(&dir).read(&name, 1, u32::MAX).unwrap().is_empty());
}

/// Copy a store root, so each case starts from the same files.
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let dest = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_dir(&path, &dest);
        } else {
            fs::copy(&path, &dest).unwrap();
        }
    }
}

#[test]
fn reopening_does_not_hide_an_edited_last_line() {
    let dir = TempDir::new().unwrap();
    {
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        append_n(&store, fence, 12);
    }
    // Only the head file covers the last line.
    rewrite_line(&dir, 12, |l| l.replace(".123Z", ".124Z"));

    let store = store(&dir);
    assert!(matches!(store.acquire(&conv()), Err(Error::Corrupt(_))));
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Broken(Break {
            seq: 12,
            problem: Problem::Edited
        })
    );
}

#[test]
fn reopening_does_not_hide_removed_lines() {
    let dir = TempDir::new().unwrap();
    {
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        append_n(&store, fence, 12);
    }
    let (path, last) = lines(&dir).pop().unwrap();
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replacen(&format!("{last}\n"), "", 1)).unwrap();

    let store = store(&dir);
    assert!(matches!(store.acquire(&conv()), Err(Error::Corrupt(_))));
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Broken(Break {
            seq: 12,
            problem: Problem::Missing
        })
    );
}

#[test]
fn a_stale_or_unreadable_head_file_still_reopens() {
    let dir = TempDir::new().unwrap();
    let head = dir.path().join("conversations/conv_01JE7Q/head");
    {
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        append_n(&store, fence, 8);
    }
    let old = fs::read(&head).unwrap();
    {
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        append_n(&store, fence, 4);
    }
    // Appends don't fsync the head file: after a crash it can lag behind
    // the log, or be empty.
    fs::write(&head, &old).unwrap();
    {
        let store = store(&dir);
        let fence = store.acquire(&conv()).unwrap();
        assert_eq!(store.append(&conv(), draft(0), fence).unwrap().seq, 13);
    }
    fs::write(&head, b"").unwrap();
    let store = store(&dir);
    let fence = store.acquire(&conv()).unwrap();
    assert_eq!(store.append(&conv(), draft(0), fence).unwrap().seq, 14);
    assert_eq!(
        store.verify(&conv()).unwrap(),
        Integrity::Intact {
            head: 14,
            anchored: 14
        }
    );
}

#[test]
fn every_cut_of_the_last_line_recovers() {
    // Five acknowledged lines, in one segment.
    let base = TempDir::new().unwrap();
    {
        let store = JsonlStore::new(base.path());
        let fence = store.acquire(&conv()).unwrap();
        append_n(&store, fence, 5);
    }
    // The exact bytes the sixth append writes.
    let full = TempDir::new().unwrap();
    copy_dir(base.path(), full.path());
    {
        let store = JsonlStore::new(full.path());
        let fence = store.acquire(&conv()).unwrap();
        assert_eq!(store.append(&conv(), draft(5), fence).unwrap().seq, 6);
    }
    let sixth = lines(&full).pop().unwrap().1;
    let segment = files(&base, "jsonl").pop().unwrap();
    let segment = segment.strip_prefix(base.path()).unwrap();

    // The process dies after any number of the sixth line's bytes reached the disk.
    for cut in 1..=sixth.len() {
        let dir = TempDir::new().unwrap();
        copy_dir(base.path(), dir.path());
        append_raw(&dir.path().join(segment), &sixth.as_bytes()[..cut]);

        let store = JsonlStore::new(dir.path());
        let fence = store.acquire(&conv()).unwrap();
        assert_eq!(store.head(&conv()).unwrap(), 5, "cut at byte {cut}");
        assert_eq!(store.append(&conv(), draft(5), fence).unwrap().seq, 6);
        assert_eq!(lines(&dir).pop().unwrap().1, sixth, "cut at byte {cut}");
        assert_eq!(
            store.verify(&conv()).unwrap(),
            Integrity::Intact {
                head: 6,
                anchored: 6
            }
        );
    }
}

#[test]
fn concurrent_appends_keep_every_log_gapless() {
    let dir = TempDir::new().unwrap();
    let store = store(&dir);
    let ids: Vec<ConversationId> = (0..4).map(|i| ConversationId(format!("par{i}"))).collect();
    let fences: Vec<Fence> = ids.iter().map(|c| store.acquire(c).unwrap()).collect();

    // Three threads per conversation, four conversations at once.
    std::thread::scope(|s| {
        for (c, fence) in ids.iter().zip(&fences) {
            for _ in 0..3 {
                let store = &store;
                s.spawn(move || {
                    for i in 0..10 {
                        store.append(c, draft(i), *fence).unwrap();
                    }
                });
            }
        }
    });

    for c in &ids {
        let events = store.read(c, 1, u32::MAX).unwrap();
        assert_eq!(seqs(&events), (1..=30).collect::<Vec<_>>());
        assert_eq!(
            store.verify(c).unwrap(),
            Integrity::Intact {
                head: 30,
                anchored: 30
            }
        );
    }
}

#[test]
fn reading_past_the_end_does_not_scan() {
    let dir = TempDir::new().unwrap();
    let store = JsonlStore::new(dir.path());
    let fence = store.acquire(&conv()).unwrap();
    append_n(&store, fence, 5);
    assert!(store.read(&conv(), 6, 10).unwrap().is_empty());
    assert!(store.read(&conv(), 1000, 10).unwrap().is_empty());
    assert!(store.read(&conv(), 1, 0).unwrap().is_empty());

    // Break line 2 and drop the index: a scan would now fail, so an empty
    // answer past the end shows that none happened.
    rewrite_line(&dir, 2, |_| "not json".into());
    for idx in files(&dir, "idx") {
        fs::remove_file(idx).unwrap();
    }
    assert!(store.read(&conv(), 6, 10).unwrap().is_empty());
    assert!(store.read(&conv(), 1, 10).is_err());
}

#[test]
fn a_bad_last_line_does_not_hide_the_lines_before_it() {
    let dir = TempDir::new().unwrap();
    let store = store(&dir);
    let fence = store.acquire(&conv()).unwrap();
    append_n(&store, fence, 10);
    assert!(files(&dir, "jsonl").len() > 1);
    rewrite_line(&dir, 10, |_| "not json".into());

    assert_eq!(
        seqs(&store.read(&conv(), 1, 9).unwrap()),
        (1..=9).collect::<Vec<_>>()
    );
    assert_eq!(store.read_raw(&conv(), 4, 3).unwrap().len(), 3);
    assert!(store.read(&conv(), 1, 10).is_err());
    // The head file says where the log ends. Without it nothing does.
    assert_eq!(store.head(&conv()).unwrap(), 10);
    fs::remove_file(log_dir(&dir).parent().unwrap().join("head")).unwrap();
    assert!(matches!(store.head(&conv()), Err(Error::Corrupt(_))));
    assert_eq!(store.read_raw(&conv(), 4, 3).unwrap().len(), 3);
}

#[test]
fn nothing_past_the_head_file_is_read() {
    let dir = TempDir::new().unwrap();
    let store = store(&dir);
    assert_eq!(store.head(&conv()).unwrap(), 0);
    let fence = store.acquire(&conv()).unwrap();
    append_n(&store, fence, 3);

    // A line in the file but not yet durable, as while its append waits for the fsync.
    let line = lines(&dir).pop().unwrap().1;
    let line = line.replacen("\"seq\":3", "\"seq\":4", 1);
    append_raw(
        files(&dir, "jsonl").last().unwrap(),
        format!("{line}\n").as_bytes(),
    );
    assert_eq!(read_all(&store).len(), 3);
    assert_eq!(store.head(&conv()).unwrap(), 3);
}

#[test]
fn the_store_lists_its_conversations() {
    let dir = TempDir::new().unwrap();
    let store = store(&dir);
    assert_eq!(store.conversations().unwrap(), []);

    for id in ["conv_b", "conv_a"] {
        store.acquire(&ConversationId(id.into())).unwrap();
    }
    // Neither a file nor a name that is no id is a conversation.
    let all = dir.path().join("conversations");
    fs::write(all.join("notes.txt"), "x").unwrap();
    fs::create_dir(all.join(".hidden")).unwrap();
    let ids: Vec<String> = store
        .conversations()
        .unwrap()
        .into_iter()
        .map(|c| c.0)
        .collect();
    assert_eq!(ids, ["conv_a", "conv_b"]);
}

#[cfg(unix)]
#[test]
fn a_released_lease_is_free_while_a_forked_child_holds_its_file() {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::time::Duration;

    let dir = TempDir::new().unwrap();
    let store = store(&dir);
    let fence = store.acquire(&conv()).unwrap();

    // A child that waits between fork and exec, where it holds a copy of
    // every open file, as one does for a moment whenever this process
    // starts a command.
    let (mut forked, said) = std::io::pipe().unwrap();
    let mut cmd = Command::new("true");
    // SAFETY: write and sleep are async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            (&said).write_all(b"x")?;
            std::thread::sleep(Duration::from_millis(500));
            Ok(())
        });
    }
    let child = std::thread::spawn(move || cmd.status());
    forked.read_exact(&mut [0]).unwrap();

    store.release(&conv(), fence).unwrap();
    let again = store.acquire(&conv());
    assert!(child.join().unwrap().unwrap().success());
    assert!(again.unwrap() > fence);
}
