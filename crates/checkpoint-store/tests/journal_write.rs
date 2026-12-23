//! Integration tests for the journal WRITE half (`checkpoint-store/src/
//! journal.rs`).
//!
//! Deterministic clocks and disposable stores only. The travel-target
//! state-machine tables pin the delegated read algebra through THIS crate's
//! `CommandJournal` surface, because G3-TRAVEL consumes exactly that shape.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::parse_json;
use checkpoint_store::{
    assert_reversible, describe_entry, iso_ms_utc, with_lock, CommandJournal, JOURNAL_FILE,
};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-journal-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempRoot(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// Deterministic clock: every append stamps `T0 + n*STEP`, n = appends so far.
const T0: u64 = 1_787_000_000_000;
const STEP: u64 = 60_000;

fn clock() -> (Box<dyn Fn() -> u64 + Send>, impl Fn() -> u64) {
    let counter = std::sync::Arc::new(AtomicU64::new(0));
    let ticker = counter.clone();
    let now = move || T0 + STEP * ticker.fetch_add(1, Ordering::SeqCst);
    let peek = move || T0 + STEP * counter.load(Ordering::SeqCst);
    (Box::new(now), peek)
}

fn journal_at(root: &Path, now: impl Fn() -> u64 + Send + 'static) -> CommandJournal<'static> {
    CommandJournal::new(root).with_now_epoch_ms(now)
}

fn command(name: &str, reversible: bool) -> checkpoint_format::JsonObject {
    let mut entry = checkpoint_format::JsonObject::new();
    entry.set("kind", checkpoint_format::JsonValue::from("command"));
    entry.set("command", checkpoint_format::JsonValue::from("save"));
    entry.set("summary", checkpoint_format::JsonValue::from(name));
    if reversible {
        entry.set(
            "inverse",
            checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([(
                "op",
                checkpoint_format::JsonValue::from("move"),
            )])),
        );
    } else {
        entry.set("inverse", checkpoint_format::JsonValue::Null);
    }
    entry
}

fn rewind(kind: &str, target: i64) -> checkpoint_format::JsonObject {
    let mut entry = checkpoint_format::JsonObject::new();
    entry.set("kind", checkpoint_format::JsonValue::from(kind));
    entry.set("target_seq", checkpoint_format::JsonValue::Int(target));
    entry.set("summary", checkpoint_format::JsonValue::from(kind));
    entry
}

fn rows_on_disk(root: &Path) -> Vec<checkpoint_format::JsonValue> {
    let text = std::fs::read_to_string(root.join(JOURNAL_FILE)).unwrap();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| parse_json(line).unwrap())
        .collect()
}

fn field<'a>(row: &'a checkpoint_format::JsonValue, key: &str) -> &'a checkpoint_format::JsonValue {
    row.as_object().unwrap().get(key).unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn retry_after_append_parent_sync_failure_writes_only_once() {
    use checkpoint_fs::{directory_sync_test, PlatformRootedDir};

    let root = TempRoot::new("append-sync");
    let parent = root.path().join("nested");
    std::fs::create_dir(&parent).unwrap();
    let parent_id = PlatformRootedDir::open(&parent).unwrap().identity();
    let authority = PlatformRootedDir::open(root.path()).unwrap();
    let rel = "nested/journal.jsonl";
    for (sync, bytes, expected) in [
        (false, b"first\n".as_slice(), b"first\n".as_slice()),
        (true, b"second\n", b"first\nsecond\n"),
    ] {
        let hook = directory_sync_test::observe(move |id| {
            if id == parent_id {
                return Err(std::io::Error::other("append parent sync failed"));
            }
            Ok(())
        });
        authority.append_regular_file(rel, bytes, sync).unwrap_err();
        drop(hook);
        authority.append_regular_file(rel, bytes, sync).unwrap();
        assert_eq!(std::fs::read(root.path().join(rel)).unwrap(), expected);
    }
}

// -- append basics -----------------------------------------------------------

#[test]
fn absent_journal_reads_as_empty_and_first_seq_is_one() {
    let root = TempRoot::new("empty");
    let (now, _) = clock();
    let journal = journal_at(root.path(), now);

    let scan = journal.scan().unwrap();
    assert!(scan.rows.is_empty());
    assert!(scan.torn.is_none());
    assert!(journal.undo_target().unwrap().is_none());
    assert!(journal.last().unwrap().is_none());

    // Seeded at 1, not 0 or a count artifact.
    let row = journal.append(&command("first save", true)).unwrap();
    assert_eq!(field(&row, "seq"), &checkpoint_format::JsonValue::Int(1));
    assert_eq!(
        field(&row, "ts"),
        &checkpoint_format::JsonValue::from(iso_ms_utc(T0 as i64))
    );
}

#[test]
fn seq_is_max_plus_one_surviving_row_deletion_not_a_count() {
    let root = TempRoot::new("seq-max");
    let (now, _) = clock();
    let journal = journal_at(root.path(), now);

    for name in ["A", "B", "C"] {
        journal.append(&command(name, true)).unwrap();
    }
    assert_eq!(
        rows_on_disk(root.path())
            .iter()
            .map(|row| field(row, "seq").as_int().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );

    // A retention-style thinner removes an OLD row (seq 2). The file is
    // rewritten by hand; the next seq must be max+1 = 4, NOT rows.len()+1
    // = 3 (which would collide with the surviving seq-3 row).
    let rows = rows_on_disk(root.path());
    let mut surviving = String::new();
    for row in [rows.first().unwrap(), rows.last().unwrap()] {
        surviving.push_str(
            &String::from_utf8(checkpoint_format::canonical_bytes(row).unwrap()).unwrap(),
        );
        surviving.push('\n');
    }
    std::fs::write(root.path().join(JOURNAL_FILE), surviving).unwrap();

    let row = journal.append(&command("D", true)).unwrap();
    assert_eq!(field(&row, "seq"), &checkpoint_format::JsonValue::Int(4));
}

#[test]
fn appended_rows_are_canonical_fixed_point_with_pinned_fields() {
    let root = TempRoot::new("canonical");
    let (now, _) = clock();
    let journal = journal_at(root.path(), now);

    journal.append(&command("save one", true)).unwrap();
    let line = std::fs::read_to_string(root.path().join(JOURNAL_FILE))
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    // Canonical bytes are a fixed point under re-parse + re-canonicalize.
    let parsed = parse_json(&line).unwrap();
    assert_eq!(
        checkpoint_format::canonical_bytes(&parsed).unwrap(),
        line.as_bytes()
    );
    for key in ["seq", "ts", "kind", "command", "summary", "inverse"] {
        assert!(
            parsed.as_object().unwrap().get(key).is_some(),
            "{key} missing from row"
        );
    }
}

// -- torn-tail law -----------------------------------------------------------

#[test]
fn append_terminates_a_complete_last_line_without_losing_history() {
    let line = r#"{ "kind": "command", "seq": 41, "summary": "original", "inverse": {} } "#;
    // A blank unterminated tail needs a separator too, even though the scan
    // drops it from the rows it returns.
    for suffix in ["", "\n\t "] {
        let root = TempRoot::new("unterminated");
        let (now, _) = clock();
        let journal = journal_at(root.path(), now);
        let existing = format!("{line}{suffix}");
        std::fs::write(journal.file(), &existing).unwrap();
        let scan = journal.scan().unwrap();
        assert!(scan.unterminated_tail);
        assert!(scan.torn.is_none());
        let original = parse_json(line).unwrap();
        assert_eq!(scan.rows.as_slice(), std::slice::from_ref(&original));

        let appended = journal.append(&command("new row", true)).unwrap();
        assert_eq!(field(&appended, "seq").as_int(), Some(42));
        let appended = checkpoint_format::parse_json_bytes(
            &checkpoint_format::canonical_bytes(&appended).unwrap(),
        )
        .unwrap();
        let after = std::fs::read_to_string(journal.file()).unwrap();
        assert!(after.starts_with(&format!("{existing}\n")), "{after}");
        assert!(after.ends_with('\n'));
        assert_eq!(journal.undo_target().unwrap().as_ref(), Some(&appended));
        let scan = journal.scan().unwrap();
        assert_eq!(scan.rows, [original, appended]);
        assert!(scan.torn.is_none());
        assert!(!scan.unterminated_tail);
    }
}

const TAIL_GARBAGE: &str = "{\"seq\":9,\"ts\":\"2026-08-17T20";

#[test]
fn torn_last_line_tolerated_and_reported_as_data() {
    let root = TempRoot::new("torn-last");
    let intact_line = r#"{"command":"save","inverse":{"op":"move"},"kind":"command","seq":1,"summary":"A","ts":"2026-08-17T20:53:20.000Z"}"#;
    std::fs::write(
        root.path().join(JOURNAL_FILE),
        format!("{intact_line}\n{TAIL_GARBAGE}"),
    )
    .unwrap();

    let (now, _) = clock();
    let journal = journal_at(root.path(), now);

    // Tolerated AND reported — never silenced, never refused.
    let scan = journal.scan().unwrap();
    assert_eq!(scan.rows.len(), 1);
    assert_eq!(scan.torn.as_deref(), Some(TAIL_GARBAGE));
    // Reads still work off the intact prefix.
    assert_eq!(
        field(&journal.undo_target().unwrap().unwrap(), "seq"),
        &checkpoint_format::JsonValue::Int(1)
    );

    // And the store stays WRITABLE: the next append heals first (see next
    // test for the on-disk assertion); here just prove it does not brick.
    let row = journal.append(&command("B", true)).unwrap();
    assert_eq!(field(&row, "seq"), &checkpoint_format::JsonValue::Int(2));
}

#[test]
fn torn_interior_refuses_journal_torn_interior() {
    let root = TempRoot::new("torn-interior");
    let intact_line = r#"{"kind":"command","seq":1,"summary":"A"}"#;
    let last_line = r#"{"kind":"command","seq":2,"summary":"B"}"#;
    std::fs::write(
        root.path().join(JOURNAL_FILE),
        format!("{intact_line}\n{TAIL_GARBAGE}\n{last_line}\n"),
    )
    .unwrap();

    let (now, _) = clock();
    let journal = journal_at(root.path(), now);

    let err = journal.scan().unwrap_err();
    assert_eq!(err.code, "journal/torn-interior");
    assert!(err.message.contains("unparseable line at position 2 of 3"));
    // Every read refuses the same way rather than reading as anything else.
    assert_eq!(journal.entries().unwrap_err().code, "journal/torn-interior");
    // What was done after the damage can be undone; nothing before it can.
    let target = journal.undo_target().unwrap().unwrap();
    assert_eq!(field(&target, "summary").as_str(), Some("B"));
}

/// The heads are the authority on store state, so damage in the journal must
/// not stop a writer. It goes on after the damage, whose bytes stay exactly
/// where they are, and gives the number of a lost row to nobody else.
#[test]
fn an_append_goes_on_past_damage_and_keeps_every_byte_of_it() {
    let first = r#"{"kind":"command","seq":1,"summary":"A"}"#;
    let third = r#"{"kind":"command","seq":3,"summary":"C"}"#;
    // (the journal, the seq of the next row)
    let cases: [(&str, Vec<u8>, i64); 5] = [
        (
            "interior",
            format!("{first}\n{TAIL_GARBAGE}\n{third}\n").into_bytes(),
            4,
        ),
        // A last line that kept its newline was written whole: it is not
        // what a crash leaves, and the heal must not drop it.
        (
            "last-terminated",
            format!("{first}\n{TAIL_GARBAGE}\n").into_bytes(),
            3,
        ),
        // The heal rewrites the file from the lines that parse. With damage
        // in it, the torn tail is terminated and kept instead.
        (
            "damage-and-torn-tail",
            format!("{TAIL_GARBAGE}\n{third}\n{{\"seq\":4").into_bytes(),
            5,
        ),
        (
            "not-utf8",
            [first.as_bytes(), b"\n{\"seq\":2,\"x\":\"\xff\"}\n"].concat(),
            3,
        ),
        ("nothing-parses", b"\0\0\0\n".to_vec(), 2),
    ];
    for (tag, bytes, next_seq) in cases {
        let root = TempRoot::new(tag);
        let path = root.path().join(JOURNAL_FILE);
        std::fs::write(&path, &bytes).unwrap();
        let (now, _) = clock();
        let journal = journal_at(root.path(), now);
        for more in 0..2 {
            let row = journal.append(&command("after", true)).unwrap();
            assert_eq!(field(&row, "seq").as_int(), Some(next_seq + more), "{tag}");
        }
        let after = std::fs::read(&path).unwrap();
        assert!(after.starts_with(&bytes), "{tag}: nothing is rewritten");
        assert!(after.ends_with(b"\n"), "{tag}");
        let added = after.iter().filter(|b| **b == b'\n').count()
            - bytes.iter().filter(|b| **b == b'\n').count();
        assert_eq!(added, 2 + usize::from(!bytes.ends_with(b"\n")), "{tag}");
        // The damage stays visible to whoever needs the whole journal.
        assert!(journal.scan().is_err(), "{tag}");
    }
}

/// Undo and redo act on the rows after the last damaged line only. Where
/// those do not answer, the damage is the answer, never "nothing to undo".
#[test]
fn undo_and_redo_never_reach_back_past_damage() {
    let root = TempRoot::new("undo-damage");
    let path = root.path().join(JOURNAL_FILE);
    let rows = |text: &str| {
        std::fs::write(&path, text).unwrap();
        let (now, _) = clock();
        journal_at(root.path(), now)
    };
    let command = |seq: i64| {
        format!(r#"{{"inverse":{{}},"kind":"command","seq":{seq},"summary":"c{seq}"}}"#) + "\n"
    };
    let rewind = |kind: &str, seq: i64, target: i64| {
        format!(r#"{{"kind":"{kind}","seq":{seq},"target_seq":{target}}}"#) + "\n"
    };
    let bad = format!("{TAIL_GARBAGE}\n");
    let seq = |row: Option<checkpoint_format::JsonValue>| {
        row.map(|row| field(&row, "seq").as_int().unwrap())
    };
    let damaged = "journal/torn-interior";

    // The last thing that was done is not known.
    let journal = rows(&[command(1), command(2), bad.clone()].concat());
    assert_eq!(journal.undo_target().unwrap_err().code, damaged);
    assert_eq!(journal.redo_target().unwrap_err().code, damaged);
    assert_eq!(journal.is_consecutive_undo().unwrap_err().code, damaged);

    // One command after it, and that one undone: the next is before it.
    let journal = rows(&[command(1), bad.clone(), command(3)].concat());
    assert_eq!(seq(journal.undo_target().unwrap()), Some(3));
    let undone = [command(1), bad.clone(), command(3), rewind("undo", 4, 3)].concat();
    let journal = rows(&undone);
    assert!(journal.is_consecutive_undo().unwrap());
    assert_eq!(journal.undo_target().unwrap_err().code, damaged);
    assert_eq!(seq(journal.redo_target().unwrap()), Some(3));
    let picker = journal.picker(None).unwrap();
    assert_eq!(picker.len(), 1, "only what can be chosen: {picker:?}");

    // The undo itself was before the damage: redo does not repeat it.
    let journal = rows(&[command(1), rewind("undo", 2, 1), bad, command(4)].concat());
    assert_eq!(journal.redo_target().unwrap_err().code, damaged);

    // An unfinished line after it may be a newer command.
    let journal = rows(&(undone + "{\"kind\":\"comm"));
    assert_eq!(journal.undo_target().unwrap_err().code, damaged);
    assert_eq!(journal.redo_target().unwrap_err().code, damaged);
    assert_eq!(journal.is_consecutive_undo().unwrap_err().code, damaged);
}

#[test]
fn heal_before_append_converts_torn_tail_to_clean_parseable_journal() {
    let root = TempRoot::new("heal");
    let intact_line = r#"{"kind":"command","seq":1,"summary":"A"}"#;
    std::fs::write(
        root.path().join(JOURNAL_FILE),
        format!("{intact_line}\n{TAIL_GARBAGE}"),
    )
    .unwrap();

    // KILL-STYLE: the crash half-line is exactly what a SIGKILL mid-append
    // leaves. The heal must REWRITE durably (not append past it), because
    // appending would make the tear interior forever.
    let (now, _) = clock();
    let journal = journal_at(root.path(), now);
    let row = with_lock(root.path(), "undo", |_lock| {
        journal.append(&command("after crash", true))
    })
    .unwrap();

    let on_disk = std::fs::read_to_string(root.path().join(JOURNAL_FILE)).unwrap();
    let lines: Vec<&str> = on_disk.lines().collect();
    assert_eq!(lines.len(), 2, "torn line removed, new row appended");
    let reparsed: Vec<checkpoint_format::JsonValue> =
        lines.iter().map(|line| parse_json(line).unwrap()).collect();
    assert_eq!(
        field(&reparsed[0], "seq"),
        &checkpoint_format::JsonValue::Int(1)
    );
    assert_eq!(field(&reparsed[1], "seq"), field(&row, "seq"));
    // The healed journal parses clean: no torn report remains.
    assert!(CommandJournal::new(root.path())
        .scan()
        .unwrap()
        .torn
        .is_none());
}

#[test]
fn heal_of_all_torn_journal_writes_empty_file_then_seeds_seq_one() {
    let root = TempRoot::new("heal-only-tail");
    std::fs::write(root.path().join(JOURNAL_FILE), TAIL_GARBAGE).unwrap();

    let (now, _) = clock();
    let row = journal_at(root.path(), now)
        .append(&command("fresh", true))
        .unwrap();
    assert_eq!(field(&row, "seq"), &checkpoint_format::JsonValue::Int(1));
    assert_eq!(
        std::fs::read_to_string(root.path().join(JOURNAL_FILE))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

/// H127: a SIGKILL mid-append can cut a row inside a multi-byte character
/// (rows carry non-ASCII summaries verbatim), so the torn tail is not valid
/// UTF-8. The torn-tail law applies to the raw bytes of that final
/// unterminated line: tolerated, reported, healed by the next append —
/// never a `json/invalid-utf8` that refuses every later write.
#[test]
fn a_torn_tail_cut_inside_a_character_is_tolerated_and_healed() {
    let root = TempRoot::new("torn-utf8");
    let intact_line = r#"{"kind":"command","seq":1,"summary":"A"}"#;
    let mut bytes = format!("{intact_line}\n").into_bytes();
    // "café" torn after the first byte of the two-byte "é".
    bytes.extend_from_slice(b"{\"kind\":\"command\",\"seq\":2,\"summary\":\"caf\xc3");
    std::fs::write(root.path().join(JOURNAL_FILE), &bytes).unwrap();

    let (now, _) = clock();
    let journal = journal_at(root.path(), now);
    let scan = journal.scan().unwrap();
    assert_eq!(scan.rows.len(), 1);
    assert!(scan.torn.is_some(), "the tail is reported as torn");

    let row = with_lock(root.path(), "save", |_lock| {
        journal.append(&command("after crash", true))
    })
    .unwrap();
    assert_eq!(field(&row, "seq"), &checkpoint_format::JsonValue::Int(2));
    let on_disk = std::fs::read_to_string(root.path().join(JOURNAL_FILE)).unwrap();
    let lines: Vec<&str> = on_disk.lines().collect();
    assert_eq!(lines.len(), 2, "torn line removed, new row appended");
    assert_eq!(lines[0], intact_line);
    assert!(CommandJournal::new(root.path())
        .scan()
        .unwrap()
        .torn
        .is_none());
}

/// The tolerance is for the crash shape only: invalid UTF-8 in a line that
/// was terminated (an interior line, or a final line with its newline) is
/// not a torn append, and still refuses `json/invalid-utf8`.
#[test]
fn invalid_utf8_in_a_terminated_line_still_refuses() {
    for tail in [&b"\n{\"seq\":3}\n"[..], &b"\n"[..]] {
        let root = TempRoot::new("utf8-terminated");
        let mut bytes = b"{\"seq\":1}\n{\"seq\":2,\"summary\":\"caf\xc3\"}".to_vec();
        bytes.extend_from_slice(tail);
        std::fs::write(root.path().join(JOURNAL_FILE), &bytes).unwrap();
        let (now, _) = clock();
        let err = journal_at(root.path(), now).scan().unwrap_err();
        assert_eq!(err.code, "json/invalid-utf8");
    }
}

// -- travel-target machinery -------------------------------------------------

/// State-machine table over the undo/redo algebra:
/// commands mark nothing; undo marks target undone; redo un-marks it again.
#[test]
fn undo_redo_target_state_machine_table() {
    let root = TempRoot::new("state-table");
    let (now, _) = clock();
    let journal = journal_at(root.path(), now);
    // Extracts the integer `seq` of an undo/redo target row (None = no target).
    let seq = |target: Option<checkpoint_format::JsonValue>| {
        target
            .and_then(|row| {
                row.as_object()
                    .and_then(|object| object.get("seq").cloned())
            })
            .and_then(|value| value.as_int())
    };

    // Empty: nothing to undo or redo.
    assert!(journal.undo_target().unwrap().is_none());
    assert!(journal.redo_target().unwrap().is_none());

    // c1 c2 → undo targets c2, redo stack empty.
    journal.append(&command("c1", true)).unwrap();
    journal.append(&command("c2", true)).unwrap();
    assert_eq!(seq(journal.undo_target().unwrap()), Some(2));
    assert!(journal.redo_target().unwrap().is_none());

    // undo(c2): undo target moves to c1; redo pops back to c2.
    journal.append(&rewind("undo", 2)).unwrap();
    assert_eq!(seq(journal.undo_target().unwrap()), Some(1));
    assert_eq!(seq(journal.redo_target().unwrap()), Some(2));

    // undo(c1): both consumed.
    journal.append(&rewind("undo", 1)).unwrap();
    assert!(journal.undo_target().unwrap().is_none());
    assert_eq!(seq(journal.redo_target().unwrap()), Some(1)); // LIFO pop

    // redo(c1): un-marks c1 — the undone stack after two undos was [c2, c1];
    // redo splices the LAST matching c1, leaving [c2] on top.
    journal.append(&rewind("redo", 1)).unwrap();
    assert_eq!(seq(journal.undo_target().unwrap()), Some(1));
    assert_eq!(seq(journal.redo_target().unwrap()), Some(2));

    // REDO UNMARKS UNDO (the :173 law): after redo(c2) the undone set is
    // EMPTY, so undo targets c2 again even though an undo(c2) exists.
    journal.append(&rewind("redo", 2)).unwrap();
    assert_eq!(seq(journal.undo_target().unwrap()), Some(2));
    assert!(journal.redo_target().unwrap().is_none());
}

#[test]
fn intervening_commands_after_rewind_and_none_without_one() {
    let root = TempRoot::new("intervening");
    let (now, _) = clock();
    let journal = journal_at(root.path(), now);

    // No rewind yet → empty regardless of commands.
    journal.append(&command("c1", true)).unwrap();
    assert!(journal.intervening_commands().unwrap().is_empty());

    journal.append(&command("c2", true)).unwrap();
    journal.append(&rewind("undo", 2)).unwrap();
    journal.append(&command("c3", true)).unwrap(); // the staleness poison

    // Only REAL commands since the most recent rewind, in order.
    let intervening = journal.intervening_commands().unwrap();
    assert_eq!(intervening.len(), 1);
    assert_eq!(
        field(&intervening[0], "seq"),
        &checkpoint_format::JsonValue::Int(4)
    );

    // A later redo resets the rewind point; nothing intervenes since.
    journal.append(&rewind("redo", 2)).unwrap();
    assert!(journal.intervening_commands().unwrap().is_empty());
}

#[test]
fn consecutive_undo_detection() {
    let root = TempRoot::new("consecutive");
    let (now, _) = clock();
    let journal = journal_at(root.path(), now);

    // Empty journal: no last entry at all.
    assert!(!journal.is_consecutive_undo().unwrap());

    journal.append(&command("c1", true)).unwrap();
    assert!(!journal.is_consecutive_undo().unwrap());

    journal.append(&rewind("undo", 1)).unwrap();
    assert!(journal.is_consecutive_undo().unwrap());

    // A redo breaks the streak too (only kind:"undo" counts).
    journal.append(&rewind("redo", 1)).unwrap();
    assert!(!journal.is_consecutive_undo().unwrap());
}

#[test]
fn picker_orders_newest_first_filters_kind_and_limits() {
    let root = TempRoot::new("picker");
    let (now, _) = clock();
    let journal = journal_at(root.path(), now);

    journal.append(&command("c1", true)).unwrap(); // seq 1
    journal.append(&command("c2", false)).unwrap(); // seq 2, irreversible
    journal.append(&rewind("undo", 2)).unwrap(); // never listed
    journal.append(&command("c3", true)).unwrap(); // seq 4
    journal.append(&rewind("redo", 2)).unwrap(); // never listed
    journal.append(&command("c4", true)).unwrap(); // seq 6

    let all = journal.picker(None).unwrap();
    let default_ten = journal.picker(Some(10)).unwrap();
    assert_eq!(all, default_ten, "default limit is 10");
    let seqs: Vec<i64> = all
        .iter()
        .map(|row| field(row, "seq").as_int().unwrap())
        .collect();
    assert_eq!(seqs, vec![6, 4, 2, 1], "commands only, newest first");
    // Row shape: {seq, ts, command, summary, reversible} — reversibility
    // reflects inverse presence, and the irreversible row says so.
    let c2 = all
        .iter()
        .find(|row| field(row, "seq") == &checkpoint_format::JsonValue::Int(2))
        .unwrap();
    assert_eq!(
        field(c2, "reversible"),
        &checkpoint_format::JsonValue::Bool(false)
    );
    assert!(c2.as_object().unwrap().get("kind").is_none());

    let limited = journal.picker(Some(2)).unwrap();
    let seqs: Vec<i64> = limited
        .iter()
        .map(|row| field(row, "seq").as_int().unwrap())
        .collect();
    assert_eq!(seqs, vec![6, 4]);

    // Limit larger than the command count returns everything.
    assert_eq!(journal.picker(Some(100)).unwrap().len(), 4);
}

// -- rendering + reversibility ----------------------------------------------

#[test]
fn describe_entry_renders_relative_age_from_injected_now() {
    let ts = iso_ms_utc((T0 - 90 * 60_000) as i64); // 90 minutes before "now"
    let entry = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
        ("ts", checkpoint_format::JsonValue::from(ts)),
        (
            "summary",
            checkpoint_format::JsonValue::from("overwrite of main"),
        ),
        ("command", checkpoint_format::JsonValue::from("save")),
    ]));

    // now = T0: age ladder bands (m → h rounding).
    assert_eq!(
        describe_entry(Some(&entry), T0 as f64),
        "overwrite of main (2h ago)"
    );
    // Just inside an hour band rounds to minutes.
    let ts = iso_ms_utc((T0 - 59 * 60_000) as i64);
    let entry = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
        ("ts", checkpoint_format::JsonValue::from(ts)),
        (
            "summary",
            checkpoint_format::JsonValue::from("move of main"),
        ),
    ]));
    assert_eq!(
        describe_entry(Some(&entry), T0 as f64),
        "move of main (59m ago)"
    );
    // Seconds band.
    let ts = iso_ms_utc((T0 - 30_000) as i64);
    let entry = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
        ("ts", checkpoint_format::JsonValue::from(ts)),
        ("summary", checkpoint_format::JsonValue::from("fork of dev")),
    ]));
    assert_eq!(
        describe_entry(Some(&entry), T0 as f64),
        "fork of dev (30s ago)"
    );
    // Future timestamps clamp to 0s (Math.max(0, negative)).
    let future = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
        (
            "ts",
            checkpoint_format::JsonValue::from(iso_ms_utc((T0 + 60_000) as i64)),
        ),
        ("summary", checkpoint_format::JsonValue::from("ahead")),
    ]));
    assert_eq!(describe_entry(Some(&future), T0 as f64), "ahead (0s ago)");
    // The null entry names the empty state.
    assert_eq!(describe_entry(None, T0 as f64), "nothing to undo");
}

#[test]
fn assert_reversible_splits_on_inverse_presence() {
    let reversible = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
        ("seq", checkpoint_format::JsonValue::Int(3)),
        ("command", checkpoint_format::JsonValue::from("save")),
        (
            "summary",
            checkpoint_format::JsonValue::from("overwrite of main"),
        ),
        (
            "inverse",
            checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([(
                "op",
                checkpoint_format::JsonValue::from("move"),
            )])),
        ),
    ]));
    assert_eq!(
        assert_reversible(Some(&reversible)).unwrap(),
        reversible,
        "an inverse-present entry passes through"
    );

    // inverse:null — recorded but declared irreversible, loudly, typed.
    let irreversible = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([
        ("seq", checkpoint_format::JsonValue::Int(4)),
        ("command", checkpoint_format::JsonValue::from("promote")),
        (
            "summary",
            checkpoint_format::JsonValue::from("promotion of dev"),
        ),
        ("inverse", checkpoint_format::JsonValue::Null),
    ]));
    let err = match assert_reversible(Some(&irreversible)).unwrap_err() {
        checkpoint_history::error::Error::Checkpoint(error) => error,
        other => panic!("expected a typed refusal, got {other:?}"),
    };
    assert_eq!(err.code, "undo/irreversible");
    assert_eq!(
        err.detail.get("seq"),
        Some(&checkpoint_format::JsonValue::Int(4))
    );
    assert_eq!(
        err.detail.get("command"),
        Some(&checkpoint_format::JsonValue::from("promote"))
    );
    assert!(err.message.contains("promotion of dev cannot be reversed"));

    // Missing inverse entirely is equally irreversible.
    let bare = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([(
        "summary",
        checkpoint_format::JsonValue::from("bare"),
    )]));
    let err = match assert_reversible(Some(&bare)).unwrap_err() {
        checkpoint_history::error::Error::Checkpoint(error) => error,
        other => panic!("expected a typed refusal, got {other:?}"),
    };
    assert_eq!(err.code, "undo/irreversible");
}

// -- failure honesty ---------------------------------------------------------

#[test]
fn unreadable_journal_propagates_never_reads_as_empty() {
    let root = TempRoot::new("unreadable");
    // A DIRECTORY at the journal name cannot be parsed as anything — the
    // rooted authority type-checks it and must REFUSE, not answer "empty".
    std::fs::create_dir(root.path().join(JOURNAL_FILE)).unwrap();

    let (now, _) = clock();
    let journal = journal_at(root.path(), now);

    let err = journal.scan().unwrap_err();
    assert_eq!(err.code, "fs/type-mismatch");
    assert_eq!(journal.entries().unwrap_err().code, "fs/type-mismatch");
    assert_eq!(journal.undo_target().unwrap_err().code, "fs/type-mismatch");

    // And the refusal PRECEDES any write: append must not treat this as a
    // fresh journal.
    let err = journal.append(&command("x", true)).unwrap_err();
    assert_eq!(err.code, "fs/type-mismatch");
}

#[test]
fn append_runs_under_the_real_store_lock_like_every_mutating_entry() {
    let root = TempRoot::new("locked");
    let (now, _) = clock();

    // The verb-composed shape: the lock wraps the whole body (including the
    // heal window), releases through inner refusals.
    let outcome: Result<(), checkpoint_format::CheckpointError> =
        with_lock(root.path(), "checkpoint", |_lock| {
            journal_at(root.path(), now).append(&command("under lock", true))?;
            Err(checkpoint_format::error::refusal(
                "boom/nope",
                "inner refusal still releases",
                checkpoint_format::JsonObject::new(),
            ))
        });
    assert_eq!(outcome.unwrap_err().code, "boom/nope");
    assert!(!root.path().join("lock.json").exists(), "lock released");
    // The append itself landed before the refusal propagated.
    assert_eq!(rows_on_disk(root.path()).len(), 1);
}
