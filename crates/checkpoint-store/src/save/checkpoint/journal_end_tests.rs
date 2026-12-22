//! One save reads the journal once, many saves of one process read it once
//! between them, and what somebody else does to it in between is seen.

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

#[test]
fn a_process_reads_the_journal_once_for_all_its_saves() {
    let store = Store::new("journal-once");
    save(&store.publisher(), HEAD, 0);
    // A new publisher stands for a new process.
    let publisher = store.publisher();
    assert_eq!(reads(|| assert!(!save(&publisher, HEAD, 1).unchanged)), 1);
    let later = reads(|| {
        for state in 2..6 {
            assert!(!save(&publisher, HEAD, state).unchanged);
            assert!(!save(&publisher, "other", state).unchanged);
        }
        for head in [HEAD, "other"] {
            let unchanged = save(&publisher, head, 5);
            assert!(unchanged.unchanged);
            assert_eq!(unchanged.notices, [], "its row is known");
        }
    });
    assert_eq!(later, 0);
    assert_eq!(seqs(&store), (1..=10).collect::<Vec<_>>());
    // What was carried on is what a read finds.
    assert_eq!(
        reads(|| assert!(save(&store.publisher(), HEAD, 5).unchanged)),
        1
    );
}

#[test]
fn a_row_of_another_process_in_between_is_read() {
    let store = Store::new("journal-between");
    let (here, there) = (store.publisher(), store.publisher());
    save(&here, HEAD, 1);
    save(&there, "other", 1);
    save(&there, "other", 2);
    assert_eq!(reads(|| drop(save(&here, HEAD, 2))), 1);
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
