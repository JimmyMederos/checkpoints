//! HeadStore WRITE-half tests: disposable stores
//! via `init_store`, deterministic clocks, byte-level assertions against
//! hand-built canonical JSON. The laws pinned:
//! create/move/setPromoted/setCurrent/delete, the ENOENT-only absences,
//! and the unreadable-head "rescue eats the rescue" protection

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_store::{CreateOptions, HeadStore, MoveOptions};

const FIXED_MS: u64 = 1_787_000_000_000; // 2026-08-17T20:53:20.000Z

fn temp_root(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-store-heads-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

struct Store {
    root: PathBuf,
}

impl Store {
    fn new(label: &str) -> Self {
        let root = temp_root(label).join("store");
        checkpoint_store::init_store(&root, "proj", "root", || FIXED_MS).unwrap();
        Store { root }
    }

    fn with_heads<T>(&self, f: impl FnOnce(HeadStore<'_>) -> T) -> T {
        let publisher = checkpoint_store::Publisher::open(&self.root).unwrap();
        f(HeadStore::new(&publisher).with_now_epoch_ms(|| FIXED_MS))
    }

    fn heads_bytes(&self, name: &str) -> Vec<u8> {
        let encoded = checkpoint_format::heads::head_filename(name).unwrap();
        std::fs::read(self.root.join("heads").join(encoded)).unwrap()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // Undo any chmod-000 left by fault-injection tests so removal works.
            let _ = std::fs::set_permissions(
                self.root.join("heads"),
                std::fs::Permissions::from_mode(0o755),
            );
            let _ = std::fs::set_permissions(
                self.root.join("current-head.json"),
                std::fs::Permissions::from_mode(0o644),
            );
        }
        let _ = std::fs::remove_dir_all(self.root.parent().unwrap());
    }
}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

/// Skip guard for permission-injection tests: running as root defeats chmod.
#[cfg(unix)]
fn permissions_are_enforced() -> bool {
    // Root (uid 0) can read anything.
    !nix_free_uid_is_zero()
}

// No libc dependency: probe rootness by attempting to make a file unreadable
// and reading it back through plain std — if we can still read it, perms are
// not enforced in this environment and the test must skip rather than lie.
#[cfg(unix)]
fn nix_free_uid_is_zero() -> bool {
    let probe = temp_root("perm-probe").join("probe");
    std::fs::write(&probe, b"x").unwrap();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = std::fs::read(&probe).is_ok();
    let _ = std::fs::remove_file(&probe);
    readable
}

const ID_A: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const ID_B: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

#[test]
fn create_happy_path_writes_exact_canonical_bytes() {
    let store = Store::new("create-bytes");
    store.with_heads(|heads| {
        let head = heads
            .create("main", ID_A, &CreateOptions::default())
            .unwrap();
        assert_eq!(head.get("name"), Some(&JsonValue::from("main")));
        assert_eq!(head.get("checkpoint_id"), Some(&JsonValue::from(ID_A)));
        assert_eq!(head.get("promoted"), Some(&JsonValue::Bool(false)));
        assert_eq!(head.get("forked_from"), Some(&JsonValue::Null));
        let at = "2026-08-17T20:53:20.000Z";
        assert_eq!(head.get("created_at"), Some(&JsonValue::from(at)));
        assert_eq!(head.get("updated_at"), Some(&JsonValue::from(at)));
    });

    // Byte-level: canonical sorted keys, exactly the pinned field set.
    let expected = format!(
        "{{\"checkpoint_id\":\"{ID_A}\",\"created_at\":\"2026-08-17T20:53:20.000Z\",\
         \"forked_from\":null,\"name\":\"main\",\"promoted\":false,\
         \"updated_at\":\"2026-08-17T20:53:20.000Z\"}}"
    );
    assert_eq!(store.heads_bytes("main"), expected.as_bytes());

    // exists() answers from the same bytes.
    store.with_heads(|heads| {
        assert!(heads.exists("main").unwrap());
        assert!(!heads.exists("other").unwrap());
    });
}

#[test]
fn double_create_refuses_head_exists_without_touching_bytes() {
    let store = Store::new("double-create");
    store.with_heads(|heads| {
        heads
            .create("main", ID_A, &CreateOptions::default())
            .unwrap();
        let err = heads
            .create("main", ID_B, &CreateOptions::default())
            .unwrap_err();
        assert_eq!(err.code, "head/exists");
        assert_eq!(err.detail.get("name"), Some(&JsonValue::from("main")));
    });
    // The refusal never rewrote the first head.
    assert!(String::from_utf8(store.heads_bytes("main"))
        .unwrap()
        .contains(ID_A));
}

/// A head is the file spelled exactly by its name. Where `heads/` folds
/// case (case-insensitive APFS, NTFS), `MAIN` would open `main`'s file: every
/// read and write of `MAIN` refuses `head/name-alias` and `main` is left as
/// it was. Where names are exact (Linux ext4/tmpfs), `MAIN` is its own head.
#[test]
fn a_head_name_differing_only_in_case_never_reaches_another_head() {
    let store = Store::new("case-alias");
    store.with_heads(|heads| {
        heads
            .create("main", ID_A, &CreateOptions::default())
            .unwrap();
        // Asked once `main.json` is there, as the writer asks: an empty
        // directory gives the case probe nothing to answer with, and a
        // directory that cannot tell is treated as one that folds.
        let folds = checkpoint_fs::name_semantics_at(&store.root.join("heads")).folds_boundaries();
        if folds {
            for result in [
                heads.exists("MAIN").map(|_| ()),
                heads
                    .create("MAIN", ID_B, &CreateOptions::default())
                    .map(|_| ()),
                heads
                    .move_head("MAIN", ID_B, &MoveOptions::default())
                    .map(|_| ()),
                heads.set_current("MAIN").map(|_| ()),
                heads.delete("MAIN").map(|_| ()),
            ] {
                let err = result.unwrap_err();
                assert_eq!(err.code, "head/name-alias", "{err}");
                assert_eq!(err.detail.get("name"), Some(&JsonValue::from("MAIN")));
            }
            // The exact spelling still works.
            assert!(heads.exists("main").unwrap());
        } else {
            assert!(!heads.exists("MAIN").unwrap());
            heads
                .create("MAIN", ID_B, &CreateOptions::default())
                .unwrap();
            assert!(heads.exists("MAIN").unwrap());
        }
    });
    assert!(String::from_utf8(store.heads_bytes("main"))
        .unwrap()
        .contains(ID_A));
}

#[test]
fn create_carries_promoted_and_forked_from() {
    let store = Store::new("forked-roundtrip");
    store.with_heads(|heads| {
        heads
            .create(
                "release",
                ID_A,
                &CreateOptions {
                    promoted: true,
                    forked_from: Some("main"),
                    rescue: false,
                },
            )
            .unwrap();
    });
    let expected = format!(
        "{{\"checkpoint_id\":\"{ID_A}\",\"created_at\":\"2026-08-17T20:53:20.000Z\",\
         \"forked_from\":\"main\",\"name\":\"release\",\"promoted\":true,\
         \"updated_at\":\"2026-08-17T20:53:20.000Z\"}}"
    );
    assert_eq!(store.heads_bytes("release"), expected.as_bytes());

    // Strict round-trip through the format crate's decoder.
    let text = String::from_utf8(store.heads_bytes("release")).unwrap();
    let head = checkpoint_format::heads::decode_head(&text).unwrap();
    assert_eq!(head.name, "release");
    assert!(head.promoted);
    assert_eq!(head.forked_from.as_deref(), Some("main"));
}

#[test]
fn move_records_previous_checkpoint_id_and_reason_exactly() {
    let store = Store::new("move-bytes");
    store.with_heads(|heads| {
        heads
            .create("main", ID_A, &CreateOptions::default())
            .unwrap();
    });

    // A later clock tick pins updated_at deterministically.
    const MOVE_MS: u64 = FIXED_MS + 5_000;
    let publisher = checkpoint_store::Publisher::open(&store.root).unwrap();
    let heads = HeadStore::new(&publisher).with_now_epoch_ms(|| MOVE_MS);
    let moved = heads
        .move_head(
            "main",
            ID_B,
            &MoveOptions {
                reason: "overwrite",
            },
        )
        .unwrap();
    drop(heads);

    assert_eq!(
        moved.get("previous_checkpoint_id"),
        Some(&JsonValue::from(ID_A))
    );
    assert_eq!(
        moved.get("last_move_reason"),
        Some(&JsonValue::from("overwrite"))
    );

    let expected = format!(
        "{{\"checkpoint_id\":\"{ID_B}\",\"created_at\":\"2026-08-17T20:53:20.000Z\",\
         \"forked_from\":null,\"last_move_reason\":\"overwrite\",\"name\":\"main\",\
         \"previous_checkpoint_id\":\"{ID_A}\",\"promoted\":false,\
         \"updated_at\":\"{}\"}}",
        checkpoint_store::iso_ms_utc(MOVE_MS as i64)
    );
    assert_eq!(store.heads_bytes("main"), expected.as_bytes());
}

#[test]
fn move_missing_head_refuses_head_missing() {
    let store = Store::new("move-missing");
    store.with_heads(|heads| {
        let err = heads
            .move_head("ghost", ID_A, &MoveOptions::default())
            .unwrap_err();
        assert_eq!(err.code, "head/missing");
        assert_eq!(err.detail.get("name"), Some(&JsonValue::from("ghost")));
    });
}

#[test]
fn set_promoted_stamps_only() {
    let store = Store::new("promote");
    store.with_heads(|heads| {
        heads
            .create("main", ID_A, &CreateOptions::default())
            .unwrap();
    });
    const PIN_MS: u64 = FIXED_MS + 1_000;
    let publisher = checkpoint_store::Publisher::open(&store.root).unwrap();
    let heads = HeadStore::new(&publisher).with_now_epoch_ms(|| PIN_MS);
    heads.set_promoted("main", true).unwrap();
    drop(heads);

    let expected = format!(
        "{{\"checkpoint_id\":\"{ID_A}\",\"created_at\":\"2026-08-17T20:53:20.000Z\",\
         \"forked_from\":null,\"name\":\"main\",\"promoted\":true,\
         \"updated_at\":\"{}\"}}",
        checkpoint_store::iso_ms_utc(PIN_MS as i64)
    );
    assert_eq!(store.heads_bytes("main"), expected.as_bytes());
}

#[test]
fn set_current_round_trip_and_missing_refusal() {
    let store = Store::new("current");
    store.with_heads(|heads| {
        // No pointer yet.
        assert_eq!(heads.current().unwrap(), None);

        heads
            .create("main", ID_A, &CreateOptions::default())
            .unwrap();
        heads.set_current("main").unwrap();
        assert_eq!(heads.current().unwrap(), Some("main".to_string()));

        // Named head absent → head/missing, pointer unchanged.
        let err = heads.set_current("ghost").unwrap_err();
        assert_eq!(err.code, "head/missing");
    });

    let expected = "{\"name\":\"main\",\"updated_at\":\"2026-08-17T20:53:20.000Z\"}";
    assert_eq!(
        std::fs::read(store.root.join("current-head.json")).unwrap(),
        expected.as_bytes()
    );
}

#[test]
fn current_absent_is_none_but_unreadable_propagates() {
    let store = Store::new("current-unreadable");

    // Absent file → None ("no pointer yet").
    store.with_heads(|heads| {
        assert_eq!(heads.current().unwrap(), None);
    });

    // Unreadable pointer → error, NEVER None.
    std::fs::write(store.root.join("current-head.json"), b"{\"name\":\"main\"}").unwrap();
    #[cfg(unix)]
    {
        if !permissions_are_enforced() {
            return;
        }
        std::fs::set_permissions(
            store.root.join("current-head.json"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        store.with_heads(|heads| {
            let err = heads.current().unwrap_err();
            assert_ne!(err.code, "head/missing");
        });
    }
}

#[test]
fn unreadable_head_cannot_be_clobbered_by_create() {
    let store = Store::new("unreadable-create");
    let original = {
        store.with_heads(|heads| {
            heads
                .create("main", ID_A, &CreateOptions::default())
                .unwrap();
        });
        store.heads_bytes("main")
    };

    #[cfg(unix)]
    {
        if !permissions_are_enforced() {
            return;
        }
        // Make the heads DIRECTORY unreadable: every read inside it fails
        // EACCES while durableWrite's rename would still clobber happily.
        std::fs::set_permissions(
            store.root.join("heads"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();

        store.with_heads(|heads| {
            // exists must NOT answer false for what it cannot read...
            assert!(heads.exists("main").is_err(), "unreadable is cannot-tell");
            // ...so create refuses instead of overwriting the rescue target.
            let err = heads
                .create("main", ID_B, &CreateOptions::default())
                .unwrap_err();
            assert_ne!(err.code, "ok");
        });

        // The original head bytes survived untouched.
        std::fs::set_permissions(
            store.root.join("heads"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(store.heads_bytes("main"), original);
    }
    #[cfg(not(unix))]
    {
        let _ = original;
    }
}

#[test]
fn name_law_table_across_entry_points() {
    let store = Store::new("name-law");

    // VALID names (including dots, dashes, one-level slash) all pass.
    let valid = [
        "main",
        "a",
        "A0._-",
        "a/b/c",
        "release-1.2_x",
        &"x".repeat(128),
    ];
    store.with_heads(|heads| {
        for name in valid {
            heads
                .create(name, ID_A, &CreateOptions::default())
                .unwrap_or_else(|e| panic!("name {name:?} must be valid: {}", e.message));
        }
    });

    // INVALID names refuse `head/bad-name` on every entry point that takes
    // a name (create shown; the gate lives in #pathFor so all share it).
    let invalid = [
        "",
        ".lead",
        "/lead",
        "..",
        "a//b",
        "trail/",
        &"x".repeat(129),
        "héllo",
    ];
    store.with_heads(|heads| {
        for name in invalid {
            let err = heads
                .create(name, ID_A, &CreateOptions::default())
                .unwrap_err();
            assert_eq!(err.code, "head/bad-name", "input {name:?}");
            assert_eq!(
                err.detail.get("rule"),
                Some(&JsonValue::from(
                    "1-128 chars of [A-Za-z0-9._/-], starting alphanumeric, no '..', no '//', \
                     no trailing '/'"
                )),
                "input {name:?}"
            );
        }
        // Same law through exists / move / set_promoted / delete / set_current.
        assert_eq!(heads.exists("bad name").unwrap_err().code, "head/bad-name");
        assert_eq!(
            heads
                .move_head("bad name", ID_A, &MoveOptions::default())
                .unwrap_err()
                .code,
            "head/bad-name"
        );
        assert_eq!(
            heads.set_promoted("bad name", true).unwrap_err().code,
            "head/bad-name"
        );
        assert_eq!(heads.delete("bad name").unwrap_err().code, "head/bad-name");
        assert_eq!(
            heads.set_current("bad name").unwrap_err().code,
            "head/bad-name"
        );
    });
}

#[test]
fn delete_removes_only_the_head_file() {
    let store = Store::new("delete");
    store.with_heads(|heads| {
        heads
            .create("main", ID_A, &CreateOptions::default())
            .unwrap();
        heads
            .create("fork", ID_B, &CreateOptions::default())
            .unwrap();
    });

    store.with_heads(|heads| {
        let deleted = heads.delete("fork").unwrap();
        assert_eq!(deleted.get("name"), Some(&JsonValue::from("fork")));
        assert!(!heads.exists("fork").unwrap());
        // Second delete: the read-back already refused head/missing.
        assert_eq!(heads.delete("fork").unwrap_err().code, "head/missing");
    });

    // ONLY the fork's file is gone: main survives byte-identical, the heads
    // directory itself remains.
    assert!(store.root.join("heads").is_dir());
    let main_text = String::from_utf8(store.heads_bytes("main")).unwrap();
    assert!(main_text.contains(ID_A));
    assert!(!main_text.contains(ID_B));
}

#[test]
fn mutations_compose_with_the_real_store_lock() {
    // The verbs own the lock; HeadStore composes under crate::lock's
    // with_lock without acquiring anything itself (no re-entrancy).
    let store = Store::new("locked");
    let outcome = checkpoint_store::lock::with_lock(&store.root, "checkpoint", |_lock| {
        store.with_heads(|heads| heads.create("main", ID_A, &CreateOptions::default()))
    });
    outcome.unwrap();
    assert!(store
        .heads_bytes("main")
        .starts_with(b"{\"checkpoint_id\":"));
    // The lock was released by the wrapper even through inner work.
    assert!(!store.root.join("lock.json").exists());
}

#[test]
fn rescue_stamp_is_written_only_when_true_and_survives_move_and_promote() {
    let store = Store::new("rescue-stamp");
    store.with_heads(|heads| {
        heads
            .create(
                "pre-main-0817",
                ID_A,
                &CreateOptions {
                    rescue: true,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
        heads
            .create("plain", ID_A, &CreateOptions::default())
            .unwrap();
    });
    let text = String::from_utf8(store.heads_bytes("pre-main-0817")).unwrap();
    assert!(text.contains("\"rescue\":true"), "{text}");
    let plain = String::from_utf8(store.heads_bytes("plain")).unwrap();
    assert!(
        !plain.contains("rescue"),
        "ordinary heads stay byte-identical"
    );

    store.with_heads(|heads| {
        heads
            .move_head("pre-main-0817", ID_B, &MoveOptions::default())
            .unwrap();
        heads.set_promoted("pre-main-0817", true).unwrap();
    });
    let moved = String::from_utf8(store.heads_bytes("pre-main-0817")).unwrap();
    assert!(
        moved.contains("\"rescue\":true"),
        "move/promote keep unknown keys: {moved}"
    );

    // Readers tolerate the key (decode keeps the raw object).
    let reader = checkpoint_history::heads::HeadStoreReader::new(
        store.root.join("heads"),
        store.root.join("current-head.json"),
    );
    let value = reader.read("pre-main-0817").unwrap();
    assert_eq!(
        value.as_object().unwrap().get("rescue"),
        Some(&JsonValue::Bool(true))
    );
}

#[test]
fn restore_raw_preserves_every_field_byte_for_byte() {
    let store = Store::new("restore-raw-exact");
    let raw = JsonObject::from([
        ("name", JsonValue::from("ws-0000000000000001")),
        ("checkpoint_id", JsonValue::from(ID_B)),
        ("promoted", JsonValue::Bool(false)),
        ("forked_from", JsonValue::Null),
        ("created_at", JsonValue::from("2026-07-01T10:00:00.000Z")),
        ("updated_at", JsonValue::from("2026-07-15T12:00:00.000Z")),
        ("previous_checkpoint_id", JsonValue::from(ID_A)),
        ("last_move_reason", JsonValue::from("checkpoint")),
        ("rescue", JsonValue::Bool(true)),
        ("workspace", JsonValue::from("ws-0000000000000001")),
        ("reclaimed_at", JsonValue::from("2026-07-15T12:00:00.000Z")),
        ("extra_field", JsonValue::from("kept-verbatim")),
    ]);
    let expected = checkpoint_format::canonical_bytes(&JsonValue::Object(raw.clone())).unwrap();

    store.with_heads(|heads| {
        let restored = heads.restore_raw("ws-0000000000000001", &raw).unwrap();
        assert_eq!(restored, raw);
    });
    assert_eq!(store.heads_bytes("ws-0000000000000001"), expected);
}

#[test]
fn restore_raw_normalizes_mismatched_name_and_accepts_legacy_shapes() {
    let store = Store::new("restore-raw-v10-legacy");
    store.with_heads(|heads| {
        // STORE-FORMAT V10: embedded `name` disagrees with target filename
        // (e.g. `cp heads/main.json heads/backup.json`). `restore_raw` sets
        // `name` to the target spelling and keeps every other field intact.
        let v10 = JsonObject::from([
            ("name", JsonValue::from("main")),
            ("checkpoint_id", JsonValue::from(ID_A)),
            ("promoted", JsonValue::Bool(false)),
            ("forked_from", JsonValue::Null),
            ("created_at", JsonValue::from("2026-07-01T10:00:00.000Z")),
            ("updated_at", JsonValue::from("2026-07-15T12:00:00.000Z")),
            ("extra_note", JsonValue::from("from-copy")),
        ]);
        let restored = heads.restore_raw("backup", &v10).unwrap();
        assert_eq!(restored.get("name"), Some(&JsonValue::from("backup")));
        assert_eq!(
            restored.get("extra_note"),
            Some(&JsonValue::from("from-copy"))
        );

        // Minimal head object accepted by main (no name, timestamps, promoted,
        // or forked_from).
        let minimal = JsonObject::from([("checkpoint_id", JsonValue::from(ID_B))]);
        let restored_min = heads.restore_raw("minimal", &minimal).unwrap();
        assert_eq!(restored_min.get("name"), Some(&JsonValue::from("minimal")));
        assert_eq!(
            restored_min.get("checkpoint_id"),
            Some(&JsonValue::from(ID_B))
        );

        // Legacy/foreign shapes accepted by main: non-string embedded name,
        // non-boolean promoted, non-string forked_from, null move fields.
        let legacy = JsonObject::from([
            ("name", JsonValue::Int(42)),
            ("checkpoint_id", JsonValue::from(ID_A)),
            ("promoted", JsonValue::Int(1)),
            ("forked_from", JsonValue::Int(7)),
            ("previous_checkpoint_id", JsonValue::Null),
            ("last_move_reason", JsonValue::Null),
        ]);
        let restored_legacy = heads.restore_raw("legacy", &legacy).unwrap();
        assert_eq!(
            restored_legacy.get("name"),
            Some(&JsonValue::from("legacy"))
        );
        assert_eq!(restored_legacy.get("promoted"), Some(&JsonValue::Int(1)));
        assert_eq!(
            restored_legacy.get("previous_checkpoint_id"),
            Some(&JsonValue::Null)
        );
    });

    let backup_text = String::from_utf8(store.heads_bytes("backup")).unwrap();
    assert!(backup_text.contains("\"name\":\"backup\""), "{backup_text}");
    assert!(
        backup_text.contains("\"extra_note\":\"from-copy\""),
        "{backup_text}"
    );
    let min_text = String::from_utf8(store.heads_bytes("minimal")).unwrap();
    assert_eq!(
        min_text,
        format!("{{\"checkpoint_id\":\"{ID_B}\",\"name\":\"minimal\"}}")
    );
}

#[test]
fn restore_raw_enforces_name_exists_alias_unreadable_shape_and_budget() {
    let store = Store::new("restore-raw-checks");
    let valid = |name: &str| {
        JsonObject::from([
            ("name", JsonValue::from(name)),
            ("checkpoint_id", JsonValue::from(ID_A)),
            ("promoted", JsonValue::Bool(false)),
            ("forked_from", JsonValue::Null),
            ("created_at", JsonValue::from("2026-08-17T20:53:20.000Z")),
            ("updated_at", JsonValue::from("2026-08-17T20:53:20.000Z")),
        ])
    };

    store.with_heads(|heads| {
        // Invalid head name refuses head/bad-name.
        assert_eq!(
            heads
                .restore_raw("bad name", &valid("bad name"))
                .unwrap_err()
                .code,
            "head/bad-name"
        );
        // Bad checkpoint_id refuses record/bad-id.
        let mut bad_id = valid("bad-id");
        bad_id.set("checkpoint_id", JsonValue::from("not-a-record-id"));
        assert_eq!(
            heads.restore_raw("bad-id", &bad_id).unwrap_err().code,
            "record/bad-id"
        );
        // Mistyped GC metadata (hand-edited heads) is restored exactly as
        // written, never refused: the store reads these fields leniently
        // everywhere, and main's undo restored such heads, so refusing them
        // would leave undo at a dead end (review round 2 of #88).
        for (i, (field, odd_val)) in [
            ("rescue", JsonValue::from("yes")),
            ("rescue", JsonValue::Null),
            ("workspace", JsonValue::Int(1)),
            ("workspace", JsonValue::Null),
            ("reclaimed_at", JsonValue::Bool(true)),
            ("reclaimed_at", JsonValue::Null),
            ("reclaimed_at", JsonValue::from("not-a-timestamp")),
            ("reclaimed_at", JsonValue::from("2026-08-17T20:53:20Z")),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("odd-meta-{i}");
            let mut odd = valid(&name);
            odd.set(field, odd_val.clone());
            let written = heads.restore_raw(&name, &odd).unwrap_or_else(|e| {
                panic!("field {field} = {odd_val:?} must restore, got {}", e.code)
            });
            assert_eq!(
                written.get(field),
                Some(&odd_val),
                "field {field} kept as written"
            );
            assert!(heads.exists(&name).unwrap());
        }
        // Oversized head (> 2 MiB) refuses fs/budget-exceeded before writing.
        let mut huge = valid("huge");
        huge.set("pad", JsonValue::from("x".repeat(2 * 1024 * 1024 + 64)));
        assert_eq!(
            heads.restore_raw("huge", &huge).unwrap_err().code,
            "fs/budget-exceeded"
        );
        assert!(!heads.exists("huge").unwrap());

        // Existing head refuses head/exists without clobbering.
        heads
            .create("main", ID_A, &CreateOptions::default())
            .unwrap();
        let mut replacing = valid("main");
        replacing.set("checkpoint_id", JsonValue::from(ID_B));
        assert_eq!(
            heads.restore_raw("main", &replacing).unwrap_err().code,
            "head/exists"
        );

        // Case alias on folding filesystem refuses head/name-alias.
        let folds = checkpoint_fs::name_semantics_at(&store.root.join("heads")).folds_boundaries();
        if folds {
            assert_eq!(
                heads.restore_raw("MAIN", &valid("MAIN")).unwrap_err().code,
                "head/name-alias"
            );
        }
    });
    assert!(String::from_utf8(store.heads_bytes("main"))
        .unwrap()
        .contains(ID_A));

    // Unreadable heads directory must propagate, never clobber.
    #[cfg(unix)]
    if permissions_are_enforced() {
        let original = store.heads_bytes("main");
        std::fs::set_permissions(
            store.root.join("heads"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        store.with_heads(|heads| {
            let mut replacing = valid("main");
            replacing.set("checkpoint_id", JsonValue::from(ID_B));
            assert!(heads.restore_raw("main", &replacing).is_err());
        });
        std::fs::set_permissions(
            store.root.join("heads"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(store.heads_bytes("main"), original);
    }
}
