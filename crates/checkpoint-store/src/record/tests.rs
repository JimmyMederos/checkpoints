#![cfg(test)]

use super::*;
use checkpoint_format::{hash_canonical, sha256_hex};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-record-{tag}-{}-{}-{}",
            std::process::id(),
            now.as_nanos(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(path.join("records")).unwrap();
        TempRoot(path)
    }

    fn publisher(&self) -> Publisher {
        Publisher::open(&self.0).unwrap()
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// Rewrite `id`'s record so that it still parses and no longer verifies.
fn damage_record(publisher: &Publisher, id: &checkpoint_format::RecordId) {
    let path = publisher
        .paths()
        .records_dir
        .join(id.shard())
        .join(format!("{id}.json"));
    let original = std::fs::read_to_string(&path).unwrap();
    let damaged = original.replace("2026-08-20", "2026-08-21");
    assert_ne!(original, damaged);
    std::fs::write(path, damaged).unwrap();
}

/// A mint opens its direct parent and no older record. Damage in an old
/// record is `verify`'s to report: refusing here would leave the files of
/// today unsaved and mend nothing. Every ancestor but the parent is damaged,
/// so this also fails if a mint reads the ancestry again (a cost that grows
/// with every save, under the store lock).
#[test]
fn a_mint_reads_its_direct_parent_and_no_older_record() {
    let root = TempRoot::new("ancestor-corruption");
    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);
    let args = MintArgs::new("p", "r", "2026-08-20T00:00:00.000Z");
    let child_of = |parent: &checkpoint_format::RecordId| MintArgs {
        parents: vec![parent.to_string()],
        ..args.clone()
    };
    let mut chain = vec![writer.mint(&args).unwrap().record.id()];
    for _ in 0..40 {
        let next = writer.mint(&child_of(chain.last().unwrap())).unwrap();
        chain.push(next.record.id());
    }
    let (parent, ancestors) = chain.split_last().unwrap();
    for ancestor in ancestors {
        damage_record(&publisher, ancestor);
    }
    let minted = writer.mint(&child_of(parent)).unwrap();
    assert!(minted.created);

    // The direct parent must verify, not only be present.
    damage_record(&publisher, parent);
    let mut again = child_of(parent);
    again.message = Some("another child");
    let error = writer.mint(&again).unwrap_err();
    assert_eq!(error.code, "record/id-mismatch");
}

/// A message is part of the record: it changes the id (so editing it later is
/// detected as damage), it is written as `message`, and a record without one
/// is exactly what older versions wrote.
#[test]
fn a_message_is_hashed_into_the_id_and_absent_leaves_the_record_unchanged() {
    let root = TempRoot::new("message-id");
    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);
    let mint = |message: Option<&str>| {
        writer
            .mint(&MintArgs {
                project_id: "p",
                root_id: "r",
                producer_app: "t",
                producer_version: "1",
                ts: "2026-08-20T00:00:00.000Z",
                parents: Vec::new(),
                timeline_id: None,
                lanes: JsonObject::new(),
                message,
            })
            .unwrap()
    };
    let plain = mint(None);
    assert!(plain.record.value().get("message").is_none());
    let noted = mint(Some("fix the build"));
    assert_ne!(plain.record.id(), noted.record.id());
    assert_eq!(
        noted.record.value().get("message").and_then(|m| m.as_str()),
        Some("fix the build")
    );
    // UTF-16 key sort puts "message" between "lanes" and "parents".
    let expected_canonical = concat!(
        r#"{"lanes":{},"message":"fix the build","parents":[],"#,
        r#""producer":{"app":"t","version":"1"},"project_id":"p","root_id":"r","#,
        r#""schema_version":"1.0","timeline_id":"default","ts":"2026-08-20T00:00:00.000Z"}"#
    );
    assert_eq!(
        noted.record.id().as_str(),
        sha256_hex(expected_canonical.as_bytes())
    );
    // Read back, verified: editing the note after the fact does not verify.
    let text = checkpoint_format::stringify_json(&checkpoint_format::JsonValue::Object(
        noted.record.value().clone(),
    ))
    .unwrap();
    assert!(checkpoint_format::decode_record(&text).is_ok());
    let edited = text.replace("fix the build", "fix the buildX");
    assert!(checkpoint_format::decode_record(&edited).is_err());
}

/// The persisted-bytes claim, independently computed: the minted id is
/// sha256 over a HAND-WRITTEN canonical form of the draft (keys sorted,
/// compact separators) — not over anything this crate produced.
#[test]
fn id_matches_an_independently_written_canonical_form() {
    let root = TempRoot::new("canonical-id");
    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);
    let args = MintArgs {
        project_id: "p",
        root_id: "r",
        producer_app: "t",
        producer_version: "1",
        ts: "2026-08-20T00:00:00.000Z",
        parents: Vec::new(),
        timeline_id: None,
        message: None,
        lanes: JsonObject::new(),
    };
    let minted = writer.mint(&args).unwrap();
    // UTF-16 key sort: "producer" < "project_id" ('d' < 'j' at index 3).
    let expected_canonical = concat!(
        r#"{"lanes":{},"parents":[],"producer":{"app":"t","version":"1"},"#,
        r#""project_id":"p","root_id":"r","schema_version":"1.0","#,
        r#""timeline_id":"default","ts":"2026-08-20T00:00:00.000Z"}"#
    );
    assert_eq!(
        minted.record.id().as_str(),
        sha256_hex(expected_canonical.as_bytes())
    );
    // Persisted bytes are the canonical whole record, filed under the id.
    let minted_id = minted.record.id();
    let path = root.0.join(format!(
        "records/{}/{}.json",
        &minted_id.as_str()[..2],
        minted_id.as_str()
    ));
    let on_disk = std::fs::read_to_string(path).unwrap();
    let decoded = decode_record(&on_disk).unwrap();
    assert_eq!(decoded.id().as_str(), minted.record.id().as_str());
    assert_eq!(
        decoded.short_serial(),
        Some(&minted.record.id().as_str()[..8])
    );
}

/// Integrity = hash over the record MINUS ["integrity"] — i.e. including
/// id and short_serial (computeIntegrity).
#[test]
fn integrity_covers_the_derived_keys() {
    let root = TempRoot::new("integrity");
    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);
    let minted = writer.mint(&MintArgs::new("p", "r", "t0")).unwrap();
    let without = checkpoint_format::omit(minted.record.value(), &["integrity"]);
    assert_eq!(
        minted
            .record
            .value()
            .get("integrity")
            .unwrap()
            .as_str()
            .unwrap(),
        hash_canonical(&JsonValue::Object(without))
            .unwrap()
            .as_str()
    );
}

#[test]
fn double_mint_is_idempotent_and_returns_the_existing_read() {
    let root = TempRoot::new("idempotent");
    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);
    let first = writer.mint(&MintArgs::new("p", "r", "same-ts")).unwrap();
    assert!(first.created);
    let second = writer.mint(&MintArgs::new("p", "r", "same-ts")).unwrap();
    assert!(!second.created);
    assert_eq!(second.record.id().as_str(), first.record.id().as_str());
    // Still exactly one file in the shard.
    let first_id = first.record.id();
    let shard = root.0.join("records").join(&first_id.as_str()[..2]);
    assert_eq!(std::fs::read_dir(shard).unwrap().count(), 1);
}

#[test]
fn refusals_carry_the_exact_js_codes() {
    let root = TempRoot::new("refusals");
    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);

    let err = writer
        .mint(&MintArgs {
            timeline_id: Some("feature-x"),
            message: None,
            ..MintArgs::new("p", "r", "t")
        })
        .unwrap_err();
    assert_eq!(err.code, "record/timeline-reserved");
    assert_eq!(
        err.message,
        r#"timeline_id is reserved in v1 and must be "default"; got "feature-x""#
    );

    let err = writer
        .mint(&MintArgs {
            parents: vec!["a".repeat(64), "b".repeat(64)],
            ..MintArgs::new("p", "r", "t")
        })
        .unwrap_err();
    assert_eq!(err.code, "record/multi-parent-unsupported");

    let missing = "c".repeat(64);
    let err = writer
        .mint(&MintArgs {
            parents: vec![missing.clone()],
            ..MintArgs::new("p", "r", "t")
        })
        .unwrap_err();
    assert_eq!(err.code, "record/unknown-parent");
    assert!(err.message.contains(&missing));
}

/// Short serial starts at 8 hex chars when no sibling competes…
#[test]
fn lone_record_gets_an_eight_char_serial() {
    let root = TempRoot::new("serial8");
    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);
    let minted = writer.mint(&MintArgs::new("p", "r", "only")).unwrap();
    assert_eq!(
        minted.record.short_serial().unwrap(),
        &minted.record.id().as_str()[..8]
    );
}

/// …and extends while colliding among SAME-SHARD siblings. Two ids
/// sharing an 8-hex prefix are manufactured by seeding ts strings until a
/// birthday collision lands in one bucket (~2^16 drafts expected; each is
/// one tiny canonical hash).
#[test]
fn serial_extends_on_a_shard_prefix_collision() {
    let root = TempRoot::new("serial-collision");
    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);

    // Harvest two ts seeds whose draft ids share their first 8 hex chars.
    let mut buckets: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut seed_a = String::new();
    let mut seed_b = String::new();
    for n in 0..500_000u32 {
        let seed = format!("collision-seed-{n}");
        let draft = MintArgs {
            ts: &seed,
            ..MintArgs::new("p", "r", "unused")
        }
        .draft("default");
        let id = compute_id(&draft).unwrap().into_string();
        let prefix = id[..8].to_string();
        if let Some(prev) = buckets.insert(prefix.clone(), seed.clone()) {
            seed_a = prev;
            seed_b = seed;
            break;
        }
    }
    assert!(
        !seed_b.is_empty(),
        "no 8-hex prefix collision found in budget"
    );

    let first = writer
        .mint(&MintArgs {
            ts: &seed_a,
            ..MintArgs::new("p", "r", "x")
        })
        .unwrap();
    assert_eq!(first.record.short_serial().unwrap().len(), 8); // alone so far
    let second = writer
        .mint(&MintArgs {
            ts: &seed_b,
            ..MintArgs::new("p", "r", "y")
        })
        .unwrap();

    let id_a_owned = first.record.id();
    let id_b_owned = second.record.id();
    let id_a = id_a_owned.as_str();
    let id_b = id_b_owned.as_str();
    assert_ne!(id_a, id_b);
    assert_eq!(
        &id_a[..8],
        &id_b[..8],
        "seeds must collide on the shard prefix"
    );

    let serial = second.record.short_serial().unwrap();
    assert!(serial.len() > 8, "serial must extend past 8 on collision");
    assert!(id_b.starts_with(serial));
    assert!(
        !id_a.starts_with(serial),
        "extended serial must disambiguate"
    );
    // First record's serial is untouched — serials are mint-once data.
    assert_eq!(first.record.short_serial().unwrap(), &id_a[..8]);
}

/// COMPLETENESS (records): with the exact option shape the
/// mint now carries (`expected_content` = sha256 of the staged bytes
/// under the `record` role), a final-name swap between the promotion
/// rename and the verification refuses typed — no receipt is ever issued
/// for attacker bytes at `records/<hh>/<id>.json`.
#[test]
fn record_final_name_swapped_between_rename_and_verification_refuses() {
    use std::sync::Mutex;

    let root = TempRoot::new("swap");
    let publisher = root.publisher();

    let bytes = b"record-bytes-swapped";
    let expected_sha256 = sha256_hex(bytes);
    let shard_rel = "records/ab";
    let final_name = "deadbeef.json";

    // The adversary replaces the just-renamed file with attacker bytes,
    // exactly in the rename-to-verification window.
    let final_path = root.0.join(shard_rel).join(final_name);
    let swap = Mutex::new(Some(final_path.clone()));
    let on_boundary = move |name: &str| {
        if name == "save:promoted" {
            let path = swap.lock().unwrap().take().expect("fired twice");
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, b"attacker bytes").unwrap();
        }
    };
    let options = PublishOptions {
        fsync: true,
        on_boundary: Some(&on_boundary),
        on_pre_promote: None,
        expected_content: Some(ContentExpectation {
            sha256_hex: &expected_sha256,
            budget: ByteBudget::RECORD,
        }),
    };

    let err = publisher
        .rooted()
        .stage_named_publication("tmp", "write-probe.tmp", bytes, options)
        .unwrap()
        .promote(shard_rel, final_name, options)
        .unwrap_err();
    assert_eq!(err.code, "fs/promote-unverified", "{err}");
    match err.detail.get("reason") {
        Some(JsonValue::Str(reason)) => {
            assert!(
                matches!(reason.as_str(), "identity" | "content"),
                "{reason}"
            );
        }
        other => panic!("no machine-readable reason in {err}: {other:?}"),
    }

    // The attacker's content sits at the name but is NOT certified.
    assert_eq!(std::fs::read(&final_path).unwrap(), b"attacker bytes");
    // Staging accounted: nothing left in tmp/.
    let leftovers: Vec<_> = std::fs::read_dir(root.0.join("tmp"))
        .expect("tmp exists")
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[cfg(target_os = "macos")]
#[test]
fn mint_retry_rechecks_both_rename_parents() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::io;
    use std::sync::Arc;

    for fail_source in [true, false] {
        let root = TempRoot::new("retry-sync");
        let publisher = root.publisher();
        let writer = RecordWriter::new(&publisher);
        let args = MintArgs {
            project_id: "p",
            root_id: "r",
            producer_app: "t",
            producer_version: "1",
            ts: "2026-08-20T00:00:00.000Z",
            parents: Vec::new(),
            timeline_id: None,
            lanes: JsonObject::new(),
            message: None,
        };
        let id = compute_id(&args.draft(RESERVED_TIMELINE_ID)).unwrap();
        let tmp = root.0.join("tmp");
        let shard = root.0.join("records").join(id.shard());
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::create_dir_all(&shard).unwrap();
        let source = StdRootedDir::open(&tmp).unwrap().identity();
        let dest = StdRootedDir::open(&shard).unwrap().identity();
        let failed = if fail_source { source } else { dest };
        let attempts = Arc::new(AtomicU64::new(0));
        let hook = observe({
            let attempts = Arc::clone(&attempts);
            move |dir| {
                if dir == failed {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    return Err(io::Error::from_raw_os_error(5)); // EIO
                }
                Ok(())
            }
        });
        let error = writer
            .mint(&args)
            .expect_err("first barrier failure must propagate");
        assert_eq!(error.code, "EIO", "{error}");
        assert_eq!(writer.reader.read(&id).unwrap().id(), id);
        let error = writer
            .mint(&args)
            .expect_err("retry barrier failure must propagate");
        assert_eq!(error.code, "EIO", "{error}");
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        drop(hook);

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _hook = observe({
            let seen = Arc::clone(&seen);
            move |dir| {
                if [source, dest].contains(&dir) {
                    seen.lock().unwrap().push(dir);
                }
                Ok(())
            }
        });
        assert!(!writer.mint(&args).unwrap().created);
        assert_eq!(*seen.lock().unwrap(), [dest, source]);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn mint_into_new_shard_syncs_records_parent() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::sync::{Arc, Mutex};

    let root = TempRoot::new("new-record-shard-sync");
    let records_dir = root.0.join("records");
    let tmp_dir = root.0.join("tmp");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let records_id = StdRootedDir::open(&records_dir).unwrap().identity();
    let tmp_id = StdRootedDir::open(&tmp_dir).unwrap().identity();
    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);
    let args = MintArgs::new("p", "r", "2026-08-20T00:00:00.000Z");
    let id = compute_id(&args.draft(RESERVED_TIMELINE_ID)).unwrap();
    let shard_dir = records_dir.join(id.shard());
    assert!(!shard_dir.exists());

    let owner = std::thread::current().id();
    let synced = Arc::new(Mutex::new(Vec::new()));
    let _hook = observe({
        let synced = Arc::clone(&synced);
        move |dir| {
            if std::thread::current().id() == owner {
                synced.lock().unwrap().push(dir);
            }
            Ok(())
        }
    });

    let minted = writer.mint(&args).unwrap();
    assert!(minted.created);
    let shard_id = StdRootedDir::open(&shard_dir).unwrap().identity();
    assert_eq!(*synced.lock().unwrap(), vec![records_id, shard_id, tmp_id]);
}

#[cfg(target_os = "linux")]
#[test]
fn publish_bytes_into_new_shard_syncs_objects_parent() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::sync::{Arc, Mutex};

    let root = TempRoot::new("new-object-shard-sync");
    let objects_dir = root.0.join("objects");
    let tmp_dir = root.0.join("tmp");
    std::fs::create_dir_all(&objects_dir).unwrap();
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let objects_id = StdRootedDir::open(&objects_dir).unwrap().identity();
    let tmp_id = StdRootedDir::open(&tmp_dir).unwrap().identity();
    let publisher = root.publisher();

    let bytes = b"payload into brand new shard";
    let expected_hash = sha256_hex(bytes);
    let shard_dir = objects_dir.join(&expected_hash[..2]);
    assert!(!shard_dir.exists());

    let owner = std::thread::current().id();
    let synced = Arc::new(Mutex::new(Vec::new()));
    let _hook = observe({
        let synced = Arc::clone(&synced);
        move |dir| {
            if std::thread::current().id() == owner {
                synced.lock().unwrap().push(dir);
            }
            Ok(())
        }
    });

    let receipt = publisher.publish_bytes("blob", bytes).unwrap();
    assert!(!receipt.deduped);
    let shard_id = StdRootedDir::open(&shard_dir).unwrap().identity();
    assert_eq!(*synced.lock().unwrap(), vec![objects_id, shard_id, tmp_id]);
}

#[cfg(target_os = "linux")]
#[test]
fn publication_fsync_counts_match_main_for_existing_shards_and_add_one_on_create() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::sync::{Arc, Mutex};

    let root = TempRoot::new("fsync-counts-matrix");
    let records_dir = root.0.join("records");
    let objects_dir = root.0.join("objects");
    let tmp_dir = root.0.join("tmp");
    std::fs::create_dir_all(&objects_dir).unwrap();
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let root_id = StdRootedDir::open(&root.0).unwrap().identity();
    let records_id = StdRootedDir::open(&records_dir).unwrap().identity();
    let objects_id = StdRootedDir::open(&objects_dir).unwrap().identity();
    let tmp_id = StdRootedDir::open(&tmp_dir).unwrap().identity();

    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);

    let rec1 = MintArgs::new("p", "r", "2026-08-20T00:00:01.000Z");
    let rec1_id = compute_id(&rec1.draft(RESERVED_TIMELINE_ID)).unwrap();
    let mut rec2_ts = String::new();
    for i in 1u32..10_000 {
        let candidate = format!("2026-08-20T00:00:01.{i:03}Z");
        let probe = MintArgs::new("p", "r", &candidate);
        if compute_id(&probe.draft(RESERVED_TIMELINE_ID))
            .unwrap()
            .shard()
            == rec1_id.shard()
        {
            rec2_ts = candidate;
            break;
        }
    }
    assert!(!rec2_ts.is_empty(), "found sibling record in same shard");
    let rec2 = MintArgs::new("p", "r", &rec2_ts);

    let obj1 = b"first blob for fsync count matrix".to_vec();
    let obj1_hash = sha256_hex(&obj1);
    let obj2 = (1u32..10_000)
        .map(|i| format!("sibling blob #{i}").into_bytes())
        .find(|bytes| sha256_hex(bytes)[..2] == obj1_hash[..2])
        .expect("found sibling blob in same shard");

    let owner = std::thread::current().id();
    let synced = Arc::new(Mutex::new(Vec::new()));
    let _hook = observe({
        let synced = Arc::clone(&synced);
        move |dir| {
            if std::thread::current().id() == owner {
                synced.lock().unwrap().push(dir);
            }
            Ok(())
        }
    });
    let take = || std::mem::take(&mut *synced.lock().unwrap());

    // 1. mint creating a new shard: records/, shard, tmp (3 fsyncs = main + 1).
    assert!(writer.mint(&rec1).unwrap().created);
    let rec_shard_id = StdRootedDir::open(&records_dir.join(rec1_id.shard()))
        .unwrap()
        .identity();
    assert_eq!(take(), vec![records_id, rec_shard_id, tmp_id]);

    // 2. mint new record into existing shard: shard, tmp (2 fsyncs = main).
    assert!(writer.mint(&rec2).unwrap().created);
    assert_eq!(take(), vec![rec_shard_id, tmp_id]);

    // 3. mint reused record in existing shard: shard, tmp (2 fsyncs = main).
    assert!(!writer.mint(&rec1).unwrap().created);
    assert_eq!(take(), vec![rec_shard_id, tmp_id]);

    // 4. publish_bytes creating a new shard: objects/, shard, tmp (3 fsyncs = main + 1).
    assert!(!publisher.publish_bytes("blob", &obj1).unwrap().deduped);
    let obj_shard_id = StdRootedDir::open(&objects_dir.join(&obj1_hash[..2]))
        .unwrap()
        .identity();
    assert_eq!(take(), vec![objects_id, obj_shard_id, tmp_id]);

    // 5. publish_bytes new object into existing shard: shard, tmp (2 fsyncs = main).
    assert!(!publisher.publish_bytes("blob", &obj2).unwrap().deduped);
    assert_eq!(take(), vec![obj_shard_id, tmp_id]);

    // 6. publish_bytes reused object in existing shard: shard, tmp (2 fsyncs = main).
    assert!(publisher.publish_bytes("blob", &obj1).unwrap().deduped);
    let reused = take();
    assert_eq!(reused, vec![obj_shard_id, tmp_id]);
    assert!(!reused.contains(&root_id));
}

#[cfg(target_os = "linux")]
#[test]
fn interrupted_creation_after_mkdir_has_already_synced_shard_parent() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::{PublishOptions, StdRootedDir};
    use std::sync::{Arc, Mutex};

    let root = TempRoot::new("interrupted-after-mkdir");
    let records_dir = root.0.join("records");
    let objects_dir = root.0.join("objects");
    let tmp_dir = root.0.join("tmp");
    std::fs::create_dir_all(&objects_dir).unwrap();
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let records_id = StdRootedDir::open(&records_dir).unwrap().identity();
    let objects_id = StdRootedDir::open(&objects_dir).unwrap().identity();
    let tmp_id = StdRootedDir::open(&tmp_dir).unwrap().identity();
    let publisher = root.publisher();
    let writer = RecordWriter::new(&publisher);

    let owner = std::thread::current().id();
    let synced = Arc::new(Mutex::new(Vec::new()));
    let _hook = observe({
        let synced = Arc::clone(&synced);
        move |dir| {
            if std::thread::current().id() == owner {
                synced.lock().unwrap().push(dir);
            }
            Ok(())
        }
    });
    let take = || std::mem::take(&mut *synced.lock().unwrap());

    // (a) Interrupted promotion into a new records/<hh> shard: inject a rename
    //     failure (EISDIR via a blocker directory planted in on_pre_promote)
    //     after mkdir and verify records/ was already synced.
    let args = MintArgs::new("p", "r", "2026-08-20T00:00:03.000Z");
    let rec_id = compute_id(&args.draft(RESERVED_TIMELINE_ID)).unwrap();
    let rec_shard_rel = format!("records/{}", rec_id.shard());
    let rec_final = format!("{}.json", rec_id.as_str());
    let rec_blocker = records_dir.join(rec_id.shard()).join(&rec_final);
    assert!(!records_dir.join(rec_id.shard()).exists());

    let staged = publisher
        .rooted()
        .stage_publication("tmp", "record", b"{}", PublishOptions::DURABLE)
        .unwrap();
    let err = staged
        .promote(
            &rec_shard_rel,
            &rec_final,
            PublishOptions {
                on_pre_promote: Some(&|| {
                    std::fs::create_dir(&rec_blocker).unwrap();
                }),
                ..PublishOptions::DURABLE
            },
        )
        .unwrap_err();
    assert_eq!(err.code, "EISDIR", "{err}");
    assert_eq!(take(), vec![records_id]);
    std::fs::remove_dir(&rec_blocker).unwrap();

    // A later mint into the now-existing shard needs only shard + tmp.
    assert!(writer.mint(&args).unwrap().created);
    let rec_shard_id = StdRootedDir::open(&records_dir.join(rec_id.shard()))
        .unwrap()
        .identity();
    assert_eq!(take(), vec![rec_shard_id, tmp_id]);

    // (b) Same for a new objects/<hh> shard.
    let bytes = b"payload for interrupted object shard mkdir";
    let obj_hash = sha256_hex(bytes);
    let obj_shard_rel = format!("objects/{}", &obj_hash[..2]);
    let obj_blocker = objects_dir.join(&obj_hash[..2]).join(&obj_hash);
    assert!(!objects_dir.join(&obj_hash[..2]).exists());

    let staged = publisher
        .rooted()
        .stage_publication("tmp", "blob", bytes, PublishOptions::DURABLE)
        .unwrap();
    let err = staged
        .promote(
            &obj_shard_rel,
            &obj_hash,
            PublishOptions {
                on_pre_promote: Some(&|| {
                    std::fs::create_dir(&obj_blocker).unwrap();
                }),
                ..PublishOptions::DURABLE
            },
        )
        .unwrap_err();
    assert_eq!(err.code, "EISDIR", "{err}");
    assert_eq!(take(), vec![objects_id]);
    std::fs::remove_dir(&obj_blocker).unwrap();

    assert!(!publisher.publish_bytes("blob", bytes).unwrap().deduped);
    let obj_shard_id = StdRootedDir::open(&objects_dir.join(&obj_hash[..2]))
        .unwrap()
        .identity();
    assert_eq!(take(), vec![obj_shard_id, tmp_id]);
}

#[cfg(target_os = "linux")]
#[test]
fn failed_parent_sync_at_mkdir_refuses_before_rename_and_retries_cleanly() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::io;
    use std::sync::{Arc, Mutex};

    // (a) RecordWriter::mint retry after EIO on records/ at mkdir time
    {
        let root = TempRoot::new("retry-records-parent");
        let records_dir = root.0.join("records");
        let tmp_dir = root.0.join("tmp");
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let records_id = StdRootedDir::open(&records_dir).unwrap().identity();
        let tmp_id = StdRootedDir::open(&tmp_dir).unwrap().identity();
        let publisher = root.publisher();
        let writer = RecordWriter::new(&publisher);
        let args = MintArgs::new("p", "r", "2026-08-20T00:00:02.000Z");
        let id = compute_id(&args.draft(RESERVED_TIMELINE_ID)).unwrap();
        let shard_dir = records_dir.join(id.shard());

        let attempts = Arc::new(AtomicU64::new(0));
        let hook = observe({
            let attempts = Arc::clone(&attempts);
            move |dir| {
                if dir == records_id {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    return Err(io::Error::from_raw_os_error(5)); // EIO
                }
                Ok(())
            }
        });
        assert_eq!(writer.mint(&args).unwrap_err().code, "EIO");
        assert!(
            !shard_dir.exists(),
            "empty shard removed on parent-sync EIO"
        );
        assert_eq!(writer.mint(&args).unwrap_err().code, "EIO");
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        drop(hook);

        let owner = std::thread::current().id();
        let synced = Arc::new(Mutex::new(Vec::new()));
        let _hook = observe({
            let synced = Arc::clone(&synced);
            move |dir| {
                if std::thread::current().id() == owner {
                    synced.lock().unwrap().push(dir);
                }
                Ok(())
            }
        });
        assert!(writer.mint(&args).unwrap().created);
        let shard_id = StdRootedDir::open(&shard_dir).unwrap().identity();
        assert_eq!(*synced.lock().unwrap(), vec![records_id, shard_id, tmp_id]);
    }

    // (b) publish_bytes retry after EIO on objects/ at mkdir time
    {
        let root = TempRoot::new("retry-objects-parent");
        let objects_dir = root.0.join("objects");
        let tmp_dir = root.0.join("tmp");
        std::fs::create_dir_all(&objects_dir).unwrap();
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let objects_id = StdRootedDir::open(&objects_dir).unwrap().identity();
        let tmp_id = StdRootedDir::open(&tmp_dir).unwrap().identity();
        let publisher = root.publisher();
        let bytes = b"retry payload after objects parent eio";
        let shard_dir = objects_dir.join(&sha256_hex(bytes)[..2]);

        let attempts = Arc::new(AtomicU64::new(0));
        let hook = observe({
            let attempts = Arc::clone(&attempts);
            move |dir| {
                if dir == objects_id {
                    attempts.fetch_add(1, Ordering::Relaxed);
                    return Err(io::Error::from_raw_os_error(5)); // EIO
                }
                Ok(())
            }
        });
        assert_eq!(
            publisher.publish_bytes("blob", bytes).unwrap_err().code,
            "EIO"
        );
        assert!(
            !shard_dir.exists(),
            "empty shard removed on parent-sync EIO"
        );
        assert_eq!(
            publisher.publish_bytes("blob", bytes).unwrap_err().code,
            "EIO"
        );
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        drop(hook);

        let owner = std::thread::current().id();
        let synced = Arc::new(Mutex::new(Vec::new()));
        let _hook = observe({
            let synced = Arc::clone(&synced);
            move |dir| {
                if std::thread::current().id() == owner {
                    synced.lock().unwrap().push(dir);
                }
                Ok(())
            }
        });
        assert!(!publisher.publish_bytes("blob", bytes).unwrap().deduped);
        let shard_id = StdRootedDir::open(&shard_dir).unwrap().identity();
        assert_eq!(*synced.lock().unwrap(), vec![objects_id, shard_id, tmp_id]);
    }
}
