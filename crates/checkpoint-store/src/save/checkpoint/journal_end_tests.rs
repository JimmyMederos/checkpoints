//! A save reads the journal once while it holds the store lock, and what
//! somebody else does to the file before the next save is seen, always.

use super::*;
use crate::journal::READS;

fn save(publisher: &Publisher, head: &str, state: i64) -> CheckpointReceipt {
    let mut args = args();
    args.head = Some(head);
    args.lanes.push(("state".into(), JsonValue::Int(state)));
    checkpoint_if_changed(publisher, "project", "root", || FIXED_MS, &args).unwrap()
}

/// How often `run` read the journal.
fn reads(run: impl FnOnce()) -> usize {
    let before = READS.get();
    run();
    READS.get() - before
}

fn seqs(store: &Store) -> Vec<i64> {
    let rows = CommandJournal::new(&store.root).scan_past_damage().unwrap();
    let seq = |row: &JsonValue| row.as_object()?.get("seq")?.as_int();
    rows.rows.iter().filter_map(seq).collect()
}

fn damaged(receipt: &CheckpointReceipt) -> bool {
    let code = JsonValue::from("journal/damaged-line");
    receipt
        .notices
        .iter()
        .any(|notice| notice.get("code") == Some(&code))
}

/// The lock is free between two saves, and nothing about the file proves that
/// nobody wrote to it there: so the second reads it too, also in one process.
#[test]
fn every_save_reads_the_journal_once() {
    let store = Store::new("journal-once");
    let publisher = store.publisher();
    for state in 0..4 {
        for head in [HEAD, "other"] {
            let changed = || assert!(!save(&publisher, head, state).unchanged);
            assert_eq!(reads(changed), 1, "{head} {state}");
            let unchanged = || {
                let receipt = save(&publisher, head, state);
                assert!(receipt.unchanged);
                assert_eq!(receipt.notices, [], "its row is found");
            };
            assert_eq!(reads(unchanged), 1, "{head} {state} unchanged");
        }
    }
    assert_eq!(seqs(&store), (1..=8).collect::<Vec<_>>());
}

#[test]
fn a_row_of_another_process_in_between_is_read() {
    let store = Store::new("journal-between");
    let (here, there) = (store.publisher(), store.publisher());
    save(&here, HEAD, 1);
    save(&there, "other", 1);
    save(&there, "other", 2);
    save(&here, HEAD, 2);
    assert_eq!(seqs(&store), [1, 2, 3, 4]);
    // The other's head, saved unchanged from here: its row is found.
    assert_eq!(save(&here, "other", 2).notices, []);
}

#[test]
fn a_journal_that_was_changed_by_hand_is_read_again() {
    let store = Store::new("journal-by-hand");
    let journal = store.root.join(crate::JOURNAL_FILE);
    let publisher = store.publisher();
    save(&publisher, HEAD, 1);
    save(&publisher, HEAD, 2);
    let good = std::fs::read(&journal).unwrap();

    // Damaged in place, of the same length and with the same last line.
    let mut bad = good.clone();
    bad[0] = b'x';
    std::fs::write(&journal, &bad).unwrap();
    assert!(damaged(&save(&publisher, HEAD, 2)), "an unchanged save");
    assert!(damaged(&save(&publisher, HEAD, 3)));
    assert!(damaged(&save(&publisher, HEAD, 4)), "and every later one");
    assert!(std::fs::read(&journal).unwrap().starts_with(&bad));

    // Another file of the same name, as a copy put back is.
    let copy = store.root.join("copy");
    std::fs::write(&copy, &good).unwrap();
    std::fs::rename(&copy, &journal).unwrap();
    assert!(!damaged(&save(&publisher, HEAD, 5)));
    assert_eq!(seqs(&store), [1, 2, 3]);

    // A crash of another process left half a row: it is taken out.
    let mut torn = std::fs::read(&journal).unwrap();
    torn.extend_from_slice(b"{\"seq\":4,");
    std::fs::write(&journal, &torn).unwrap();
    assert!(!damaged(&save(&publisher, HEAD, 6)));
    assert_eq!(seqs(&store), [1, 2, 3, 4]);

    // Gone: a new one begins, and the head's move is no longer on record.
    std::fs::remove_file(&journal).unwrap();
    assert_eq!(save(&publisher, HEAD, 6).notices.len(), 1);
    save(&publisher, HEAD, 7);
    assert_eq!(seqs(&store), [1]);
}

/// What was read before an append that failed is not what the file has now.
#[cfg(unix)]
#[test]
fn an_append_that_fails_leaves_nothing_remembered() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let store = Store::new("journal-failed");
    let file = store.root.join(crate::JOURNAL_FILE);
    let publisher = store.publisher();
    save(&publisher, HEAD, 1);
    let may_write = |mode| {
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    crate::lock::with_lock(&store.root, "test", |lock| {
        let journal = CommandJournal::with_publisher(&publisher, lock, || FIXED_MS)?;
        let entry = JsonObject::from([("kind", JsonValue::from("command"))]);
        assert_eq!(journal.end()?.highest_seq, 1);
        may_write(0o444);
        journal.append_synced(&entry).unwrap_err();
        may_write(0o644);
        // Half a row, as a write leaves it that the disk had no room for.
        let mut half = std::fs::File::options().append(true).open(&file).unwrap();
        half.write_all(b"{\"seq\":2,").unwrap();
        let again = reads(|| drop(journal.append_synced(&entry).unwrap()));
        assert_eq!(again, 1);
        let kept = reads(|| drop(journal.append_synced(&entry).unwrap()));
        assert_eq!(kept, 0, "the lock is still held");
        Ok(())
    })
    .unwrap();
    assert_eq!(seqs(&store), [1, 2, 3]);
}
