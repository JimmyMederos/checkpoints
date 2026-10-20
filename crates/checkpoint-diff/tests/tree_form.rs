//! Tree-form diff (`diff <ref>` against the live working tree) on disposable
//! temp project roots + disposable stores (`init_store` + `save_journey`).
//!
//! Golden structural equality uses the conformance comparator's semantics:
//! object key order ignored, everything else exact.

#![cfg_attr(windows, allow(dead_code, unused_imports, unused_variables))] // unix-only structural fixtures; Windows targets compile partially-unreachable helpers (review F6 baseline)
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_diff::budget::seal_budget;
use checkpoint_diff::{
    diff_tree, Detail, DiffOptions, DEFAULT_DIFF_BUDGET_BYTES, HUNKS_DROPPED_BY_BUDGET,
};
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::{sha256_hex, stringify_json};
use checkpoint_history::store::StoreReader;
use checkpoint_store::save::{save_journey, FilesJourneySpec, SaveJourney};

// ---------------------------------------------------------------------------
// Disposable fixtures
// ---------------------------------------------------------------------------

fn unique_temp(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-diff-tree-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        TempDir {
            path: unique_temp(label),
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn clock() -> String {
    "2026-04-05T06:07:08.000Z".to_string()
}

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

// Windows has no chmod; mode-only expectations are POSIX-gated at the test
// level, so the fixture helper degrades to a no-op there.
#[cfg(not(unix))]
fn chmod(_path: &Path, _mode: u32) {}

fn put(root: &Path, rel: &str, bytes: &[u8], mode: u32) {
    let full = root.join(rel);
    std::fs::write(&full, bytes).unwrap();
    chmod(&full, mode);
}

/// A disposable store + a saved snapshot of a seeded project root.
struct Fixture {
    project: TempDir,
    store: TempDir,
    record_id: String,
}

fn fixture(label: &str, seed: impl FnOnce(&Path)) -> Fixture {
    let project = TempDir::new(&format!("{label}-proj"));
    seed(&project.path);
    let store = TempDir::new(&format!("{label}-store"));
    checkpoint_store::init_store(&store.path, "diff-project", "diff-root", || {
        1_767_225_600_000
    })
    .unwrap();
    let publisher = checkpoint_store::Publisher::open(&store.path).unwrap();
    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: "diff-project",
        root_id: "diff-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: project.path.clone(),
            request: CaptureRequest {
                store_root: Some(store.path.clone()),
                ..Default::default()
            },
        }),
        env: None,
        state: None,
        parent: None,
    };
    let receipt = save_journey(&mut journey).unwrap();
    Fixture {
        project,
        store,
        record_id: receipt.save.record.id().as_str().to_string(),
    }
}

/// The golden project BEFORE the save.
fn seed_golden(base: &Path) {
    // ign* keeps ignored.log out of every capture's opinion.
    put(base, ".secodeignore", b"# no secrets\nign*\n", 0o644);
    put(base, "kept.txt", b"kept line\n", 0o644);
    put(base, "gone.txt", b"gone content\n", 0o644);
    put(base, "changed.txt", b"one\ntwo\n", 0o644);
    put(base, "mode.txt", b"chmod me\n", 0o644);
    put(base, "flip.txt", b"i will become a link\n", 0o644);
    symlink(base, "ln_same", "kept.txt");
    symlink(base, "ln_flip", "kept.txt");
}

#[cfg(unix)]
fn symlink(base: &Path, link: &str, target: &str) {
    // RELATIVE target, so readlink records the verbatim text a capture would.
    std::os::unix::fs::symlink(target, base.join(link)).unwrap();
}

#[cfg(windows)]
fn symlink(base: &Path, link: &str, target: &str) {
    std::os::windows::fs::symlink_file(target, base.join(link)).unwrap();
}

/// The golden project AFTER the save: one of each inversion class.
fn mutate_golden(base: &Path) {
    std::fs::remove_file(base.join("gone.txt")).unwrap(); // → removed
    put(base, "added.txt", b"added\n", 0o644); // → added
    put(base, "changed.txt", b"one\nTHREE\n", 0o644); // → changed
    chmod(&base.join("mode.txt"), 0o755); // → mode-only
    std::fs::remove_file(base.join("flip.txt")).unwrap();
    symlink(base, "flip.txt", "kept.txt"); // kind flip → ONE changed row
    std::fs::remove_file(base.join("ln_flip")).unwrap();
    symlink(base, "ln_flip", "changed.txt"); // retarget → changed (R-1)
    put(base, "ignored.log", b"ignored\n", 0o644); // → ignored_at_capture
}

// ---------------------------------------------------------------------------
// Structural comparator (compare.rs semantics, key order ignored)
// ---------------------------------------------------------------------------

pub fn first_mismatch(expected: &JsonValue, actual: &JsonValue, path: &str) -> Option<String> {
    match (expected, actual) {
        (JsonValue::Null, JsonValue::Null) => None,
        (JsonValue::Bool(a), JsonValue::Bool(b)) if a == b => None,
        (JsonValue::Int(a), JsonValue::Int(b)) if a == b => None,
        (JsonValue::Str(a), JsonValue::Str(b)) if a == b => None,
        (JsonValue::Array(a), JsonValue::Array(b)) => {
            if a.len() != b.len() {
                return Some(format!(
                    "{path}: array length expected {} got {}",
                    a.len(),
                    b.len()
                ));
            }
            for (index, (ea, aa)) in a.iter().zip(b.iter()).enumerate() {
                if let Some(found) = first_mismatch(ea, aa, &format!("{path}[{index}]")) {
                    return Some(found);
                }
            }
            None
        }
        (JsonValue::Object(a), JsonValue::Object(b)) => {
            for (key, ea) in a.iter() {
                match b.get(key) {
                    None => return Some(format!("{path}.{key}: missing in the Rust answer")),
                    Some(aa) => {
                        if let Some(found) = first_mismatch(ea, aa, &format!("{path}.{key}")) {
                            return Some(found);
                        }
                    }
                }
            }
            for (key, _) in b.iter() {
                if a.get(key).is_none() {
                    return Some(format!("{path}.{key}: unexpected key in the Rust answer"));
                }
            }
            None
        }
        _ => Some(format!("{path}: expected {expected:?} got {actual:?}")),
    }
}

fn assert_structural(expected: JsonObject, actual: &JsonValue) {
    let expected = JsonValue::Object(expected);
    match first_mismatch(&expected, actual, "$") {
        None => {}
        Some(found) => panic!(
            "{found}\nexpected:\n{}\nactual:\n{}",
            stringify_json(&expected).unwrap_or_default(),
            stringify_json(actual).unwrap_or_default()
        ),
    }
}

// JSON builders ---------------------------------------------------------------

fn obj(pairs: Vec<(&str, JsonValue)>) -> JsonValue {
    let mut object = JsonObject::new();
    for (key, value) in pairs {
        object.set(key, value);
    }
    JsonValue::Object(object)
}

fn null() -> JsonValue {
    JsonValue::Null
}

fn manifest_side(kind: &str, size: Option<i64>, hash: &str, mode: Option<i64>) -> JsonValue {
    let mut side = vec![
        ("kind", JsonValue::from(kind)),
        ("size", size.map(JsonValue::Int).unwrap_or(JsonValue::Null)),
        ("hash", JsonValue::from(hash)),
        ("source", JsonValue::from("manifest")),
    ];
    if let Some(mode) = mode {
        side.push(("mode", JsonValue::Int(mode)));
    }
    obj(side)
}

fn link_side(source: &str, target: &str) -> JsonValue {
    obj(vec![
        ("kind", JsonValue::from("link")),
        ("size", null()),
        ("hash", null()),
        ("source", JsonValue::from(source)),
        ("target", JsonValue::from(target)),
    ])
}

fn tree_file_side(size: i64) -> JsonValue {
    obj(vec![
        ("kind", JsonValue::from("file")),
        ("size", JsonValue::Int(size)),
        ("hash", null()),
        ("source", JsonValue::from("tree")),
    ])
}

fn tree_row(path: &str, status: &str, from: JsonValue, to: JsonValue) -> JsonValue {
    obj(vec![
        ("path", JsonValue::from(path)),
        ("status", JsonValue::from(status)),
        ("from", from),
        ("to", to),
        ("hunks", JsonValue::Array(vec![])),
        ("hunks_state", JsonValue::from("not-requested")),
        ("more_changes", null()),
    ])
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

// POSIX-only: the golden expectations pin chmod-derived mode values and
// symlink kind-flips, both of which have no Windows shape.
#[cfg(unix)]
#[test]
fn golden_tree_form_matches_hand_built_expected() {
    let fx = fixture("golden", seed_golden);
    mutate_golden(&fx.project.path);

    let store = StoreReader::new(&fx.store.path);
    let resolved = store.resolve(Some(&fx.record_id)).unwrap();
    let options = DiffOptions {
        detail: Detail::Files,
        ..DiffOptions::default()
    };
    let produced = diff_tree(&store, Some(&fx.record_id), &fx.project.path, &options)
        .expect("the tree form compares, it does not refuse");

    // Deterministic capture hashes for the from sides that need them.
    let h_gone = sha256_hex(b"gone content\n");
    let h_changed = sha256_hex(b"one\ntwo\n");
    let h_flip = sha256_hex(b"i will become a link\n");
    let h_mode = sha256_hex(b"chmod me\n");

    let rows = vec![
        tree_row("added.txt", "added", null(), tree_file_side(6)),
        tree_row(
            "changed.txt",
            "changed",
            manifest_side("file", Some(8), &h_changed, Some(0o644)),
            tree_file_side(10),
        ),
        tree_row(
            "flip.txt",
            "changed",
            manifest_side("file", Some(21), &h_flip, Some(0o644)),
            link_side("tree", "kept.txt"),
        ),
        tree_row(
            "gone.txt",
            "removed",
            manifest_side("file", Some(13), &h_gone, Some(0o644)),
            null(),
        ),
        tree_row(
            "ln_flip",
            "changed",
            link_side("manifest", "kept.txt"),
            link_side("tree", "changed.txt"),
        ),
        tree_row(
            "mode.txt",
            "mode-only",
            manifest_side("file", Some(9), &h_mode, Some(0o644)),
            tree_file_side(9),
        ),
    ];

    let summary = obj(vec![
        ("added", JsonValue::Int(1)),
        ("removed", JsonValue::Int(1)),
        ("changed", JsonValue::Int(3)),
        ("mode_only", JsonValue::Int(1)),
        ("files_differing", JsonValue::Int(6)),
        // from_files = .secodeignore, kept, gone, changed, mode, flip,
        // ln_same, ln_flip = 8; unchanged = 8 - 5 non-added rows = 3
        // (.secodeignore, kept, ln_same — ln_same emits NO row under R-1).
        ("unchanged", JsonValue::Int(3)),
        ("ignored_at_capture", JsonValue::Int(1)),
        ("from_files", JsonValue::Int(8)),
        ("files_listed", JsonValue::Int(6)),
        ("files_dropped", JsonValue::Int(0)),
    ]);

    let mut expected = JsonObject::new();
    expected.set("schema", JsonValue::Int(1));
    expected.set("form", JsonValue::from("tree"));
    expected.set(
        "from",
        obj(vec![
            ("kind", JsonValue::from(resolved.kind.as_str())),
            ("ref", JsonValue::from(fx.record_id.as_str())),
            ("id", JsonValue::from(fx.record_id.as_str())),
            (
                "head",
                resolved.head.clone().map(JsonValue::Str).unwrap_or(null()),
            ),
            ("defaulted", JsonValue::Bool(false)),
        ]),
    );
    expected.set(
        "to",
        obj(vec![
            ("kind", JsonValue::from("tree")),
            (
                "root",
                JsonValue::from(fx.project.path.display().to_string()),
            ),
            ("ref", null()),
            ("id", null()),
        ]),
    );
    expected.set("detail_requested", JsonValue::from("files"));
    expected.set("selectors", JsonValue::Array(vec![]));
    expected.set("summary", summary);
    expected.set("files", JsonValue::Array(rows));
    expected.set("notices", JsonValue::Array(vec![]));

    // Stamp the budget receipt the same way production does, then compare.
    let mut budget = JsonObject::new();
    budget.set("requested_bytes", JsonValue::Int(DEFAULT_DIFF_BUDGET_BYTES));
    budget.set("actual_bytes", JsonValue::Int(0));
    budget.set("met", JsonValue::Bool(false));
    budget.set("files_total", JsonValue::Int(6));
    budget.set("hunks_shown", JsonValue::Int(0));
    budget.set("hunks_dropped", JsonValue::Int(0));
    expected.set("budget", JsonValue::Object(budget));
    let stamped = seal_budget(expected, DEFAULT_DIFF_BUDGET_BYTES).expect("seals");

    assert_structural(stamped, &produced);

    // The checkable receipt claim holds for the produced payload too.
    let produced_obj = produced.as_object().unwrap();
    let actual = produced_obj
        .get("budget")
        .and_then(|b| b.as_object())
        .and_then(|b| b.get("actual_bytes"))
        .and_then(JsonValue::as_int)
        .unwrap();
    assert_eq!(
        actual as usize,
        stringify_json(&produced).unwrap().len(),
        "budget.actual_bytes must equal the serialized length"
    );
}

#[test]
fn hunks_are_equal_for_equivalent_contents_and_fill_the_tree_hash() {
    let fx = fixture("hunks", |base| {
        put(base, "doc.txt", b"alpha\nbeta\ngamma\n", 0o644);
    });
    put(&fx.project.path, "doc.txt", b"alpha\nBETA\ngamma\n", 0o644);

    let store = StoreReader::new(&fx.store.path);
    let options = DiffOptions {
        detail: Detail::Hunks,
        ..DiffOptions::default()
    };
    let produced =
        diff_tree(&store, Some(&fx.record_id), &fx.project.path, &options).expect("compares");

    let files = produced
        .as_object()
        .unwrap()
        .get("files")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(files.len(), 1);
    let row = files[0].as_object().unwrap();

    // The tree-side hash is recorded ONLY because the bytes were read anyway.
    assert_eq!(
        row.get("to")
            .and_then(|t| t.as_object())
            .and_then(|t| t.get("hash"))
            .and_then(JsonValue::as_str),
        Some(sha256_hex(b"alpha\nBETA\ngamma\n").as_str())
    );

    let hunk = &row.get("hunks").and_then(JsonValue::as_array).unwrap()[0]
        .as_object()
        .unwrap();
    assert_eq!(
        hunk.get("header").and_then(JsonValue::as_str),
        Some("@@ -1,3 +1,3 @@")
    );
    let lines: Vec<(&str, Option<i64>, Option<i64>, &str)> = hunk
        .get("lines")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .map(|line| {
            let o = line.as_object().unwrap();
            (
                o.get("t").and_then(JsonValue::as_str).unwrap(),
                o.get("old").and_then(JsonValue::as_int),
                o.get("new").and_then(JsonValue::as_int),
                o.get("text").and_then(JsonValue::as_str).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        lines,
        vec![
            ("ctx", Some(1), Some(1), "alpha"),
            ("del", Some(2), None, "beta"),
            ("add", None, Some(2), "BETA"),
            ("ctx", Some(3), Some(3), "gamma"),
        ]
    );
    assert_eq!(
        row.get("hunks_state").and_then(JsonValue::as_str),
        Some("complete")
    );
    assert_eq!(row.get("content").and_then(JsonValue::as_str), Some("text"));
    let newline = row
        .get("final_newline")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(newline.get("from").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(newline.get("to").and_then(JsonValue::as_bool), Some(true));
}

#[test]
fn root_mismatch_is_a_loud_notice_naming_the_flag_never_a_refusal() {
    let source = fixture("root-a", |base| {
        put(base, "a.txt", b"project a\n", 0o644);
    });
    let other = TempDir::new("root-b-proj");
    put(&other.path, "b.txt", b"project b\n", 0o644);

    let store = StoreReader::new(&source.store.path);
    let options = DiffOptions {
        detail: Detail::Files,
        ..DiffOptions::default()
    };
    let produced = diff_tree(&store, Some(&source.record_id), &other.path, &options)
        .expect("a diff writes nothing, so it compares anyway");

    let object = produced.as_object().unwrap();
    assert_eq!(object.get("form").and_then(JsonValue::as_str), Some("tree"));

    let notices = object.get("notices").and_then(JsonValue::as_array).unwrap();
    assert!(
        notices.iter().any(|notice| {
            notice.as_object().is_some_and(|n| {
                n.get("level").and_then(JsonValue::as_str) == Some("loud")
                    && n.get("message")
                        .and_then(JsonValue::as_str)
                        .is_some_and(|m| m.contains("--accept-different-root"))
            })
        }),
        "the DIFFERENT ROOT notice must be loud and name --accept-different-root"
    );

    // And it still answers the question across the foreign root.
    let files = object.get("files").and_then(JsonValue::as_array).unwrap();
    assert_eq!(files.len(), 2, "a.txt removed + b.txt added");
}

// POSIX-only: manufactures EACCES via mode 0o000 permission bits.
#[cfg(unix)]
#[test]
fn unreadable_tree_content_is_named_not_silently_empty() {
    let fx = fixture("unreadable", |base| {
        put(base, "locked.txt", b"readable at capture\n", 0o644);
    });
    let locked = fx.project.path.join("locked.txt");
    put(
        &fx.project.path,
        "locked.txt",
        b"changed and unreadable\n",
        0o644,
    );
    chmod(&locked, 0o000);

    // Running as root defeats permission bits; skip rather than lie.
    if std::fs::File::open(&locked).is_ok() {
        chmod(&locked, 0o644);
        return;
    }

    let store = StoreReader::new(&fx.store.path);
    let options = DiffOptions {
        detail: Detail::Files,
        ..DiffOptions::default()
    };
    let produced =
        diff_tree(&store, Some(&fx.record_id), &fx.project.path, &options).expect("compares");
    let row = produced
        .as_object()
        .unwrap()
        .get("files")
        .and_then(JsonValue::as_array)
        .unwrap()[0]
        .as_object()
        .unwrap();

    assert_eq!(
        row.get("status").and_then(JsonValue::as_str),
        Some("changed")
    );
    // JS parity (:733): the race fact rides a SEPARATE `unreadable` key on an
    // otherwise-null tree side — never a hash marker ("absent is not
    // unreadable" law).
    let to = row.get("to").and_then(|t| t.as_object()).unwrap();
    assert_eq!(to.get("hash"), Some(&JsonValue::Null));
    assert_eq!(
        to.get("unreadable").and_then(JsonValue::as_str),
        Some("EACCES")
    );
    chmod(&locked, 0o644);
}

// POSIX-only: manufactures EACCES via mode 0o000 permission bits.
#[cfg(unix)]
#[test]
fn unreadable_content_reports_hunks_unreadable_with_detail() {
    let fx = fixture("unreadable-hunks", |base| {
        put(base, "locked.txt", b"readable at capture\n", 0o644);
    });
    let locked = fx.project.path.join("locked.txt");
    put(
        &fx.project.path,
        "locked.txt",
        b"changed and unreadable\n",
        0o644,
    );
    chmod(&locked, 0o000);
    if std::fs::File::open(&locked).is_ok() {
        chmod(&locked, 0o644);
        return;
    }

    let store = StoreReader::new(&fx.store.path);
    let options = DiffOptions::default(); // detail: Hunks
    let produced =
        diff_tree(&store, Some(&fx.record_id), &fx.project.path, &options).expect("compares");
    let row = produced
        .as_object()
        .unwrap()
        .get("files")
        .and_then(JsonValue::as_array)
        .unwrap()[0]
        .as_object()
        .unwrap();

    assert_eq!(
        row.get("hunks_state").and_then(JsonValue::as_str),
        Some("unreadable")
    );
    assert_eq!(
        row.get("hunks")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::len),
        Some(0)
    );
    let detail = row.get("hunks_detail").and_then(JsonValue::as_str).unwrap();
    assert!(
        detail.contains("could not be read from the tree"),
        "{detail}"
    );
    assert!(detail.contains("EACCES"), "{detail}");
    chmod(&locked, 0o644);
}

#[test]
fn tight_budget_drops_hunks_never_rows() {
    let fx = fixture("budget", |base| {
        put(base, "big.txt", b"line one\nline two\n", 0o644);
        put(base, "small.txt", b"a\n", 0o644);
    });
    put(&fx.project.path, "big.txt", b"line ONE\nline TWO\n", 0o644);
    put(&fx.project.path, "small.txt", b"b\n", 0o644);

    let store = StoreReader::new(&fx.store.path);
    let options = DiffOptions {
        budget_bytes: 120,
        ..DiffOptions::default()
    };
    let produced =
        diff_tree(&store, Some(&fx.record_id), &fx.project.path, &options).expect("publishes");

    let object = produced.as_object().unwrap();
    // THE FILE LIST IS NEVER TRIMMED.
    let files = object.get("files").and_then(JsonValue::as_array).unwrap();
    assert_eq!(files.len(), 2, "rows survive any budget");
    let dropped = object
        .get("budget")
        .and_then(|b| b.as_object())
        .and_then(|b| b.get("hunks_dropped"))
        .and_then(JsonValue::as_int)
        .unwrap();
    assert!(dropped >= 1, "some hunks were dropped, got {dropped}");
    for file in files {
        let holder = file.as_object().unwrap();
        // Every row still carries its identity even when stripped.
        for key in ["path", "status", "from", "to"] {
            assert!(holder.contains_key(key), "identity key {key} must survive");
        }
        let state = holder
            .get("hunks_state")
            .and_then(JsonValue::as_str)
            .unwrap();
        if state != HUNKS_DROPPED_BY_BUDGET {
            assert_eq!(state, "complete");
        }
    }
    // Receipt honesty below the all-stripped floor.
    let actual = object
        .get("budget")
        .and_then(|b| b.as_object())
        .and_then(|b| b.get("actual_bytes"))
        .and_then(JsonValue::as_int)
        .unwrap();
    assert_eq!(actual as usize, stringify_json(&produced).unwrap().len());
}

#[test]
fn a_corrupt_state_manifest_refuses_the_tree_diff_instead_of_dropping_floors() {
    use checkpoint_store::save::StateJourneySpec;
    let project = TempDir::new("corrupt-state-proj");
    put(&project.path, "a.txt", b"a\n", 0o644);
    std::fs::create_dir_all(project.path.join(".state")).unwrap();
    put(&project.path, ".state/m.jsonl", b"one\n", 0o644);
    let store_dir = TempDir::new("corrupt-state-store");
    checkpoint_store::init_store(&store_dir.path, "diff-project", "diff-root", || {
        1_767_225_600_000
    })
    .unwrap();
    let publisher = checkpoint_store::Publisher::open(&store_dir.path).unwrap();
    let floors = JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
        ("name", JsonValue::from("messages")),
        (
            "path",
            JsonValue::from(project.path.join(".state/m.jsonl").display().to_string()),
        ),
    ]))]);
    let mut journey = SaveJourney {
        publisher: &publisher,
        project_id: "diff-project",
        root_id: "diff-root",
        producer_app: "checkpoint",
        producer_version: "0.0.0",
        now: &clock,
        files: Some(FilesJourneySpec {
            root_path: project.path.clone(),
            request: CaptureRequest {
                store_root: Some(store_dir.path.clone()),
                ..Default::default()
            },
        }),
        env: None,
        state: Some(StateJourneySpec {
            floors,
            transaction: None,
            read_cursor: None,
        }),
        parent: None,
    };
    let receipt = save_journey(&mut journey).unwrap();
    let id = receipt.save.record.id().as_str().to_string();
    let options = DiffOptions {
        detail: Detail::Files,
        ..DiffOptions::default()
    };

    // Control: the healthy lane diffs.
    let store = StoreReader::new(&store_dir.path);
    diff_tree(&store, Some(&id), &project.path, &options).expect("healthy state lane diffs");

    // Corrupt the state manifest blob; the lane stays PRESENT in the record.
    let hash = receipt
        .save
        .record
        .lanes()
        .and_then(|lanes| lanes.get("state"))
        .and_then(JsonValue::as_object)
        .and_then(|entry| entry.get("manifest_hash"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let blob = store_dir.path.join("objects").join(&hash[..2]).join(&hash);
    std::fs::write(&blob, b"{ not the manifest").unwrap();
    let store = StoreReader::new(&store_dir.path);
    let err = diff_tree(&store, Some(&id), &project.path, &options)
        .expect_err("an unreadable state lane must not silently declare no floors");
    assert_ne!(err.code_string(), "lane/absent");
}
