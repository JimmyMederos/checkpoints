use checkpoint_format::{parse_json, stringify_plain_json, JsonObject, JsonValue};
use checkpoint_store::{garbage_collect, GcRequest};

use super::authority::{clear_pause_env, paused_gc, wait_for};
use super::support::{add_orphans, fixture, with_clock};

fn current_record(root: &std::path::Path) -> String {
    let head_path = std::fs::read_dir(root.join("heads"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    parse_json(&std::fs::read_to_string(head_path).unwrap())
        .unwrap()
        .as_object()
        .unwrap()
        .get("checkpoint_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string()
}

#[test]
fn pending_decision_is_re_marked_and_reachable_content_is_announced_not_replayed() {
    let root = fixture();
    let id = current_record(&root);
    let old = root.join("gc/old-run");
    std::fs::create_dir_all(&old).unwrap();
    let row = JsonValue::Object(JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-decision")),
        ("run", JsonValue::from("old-run")),
        ("kind", JsonValue::from("record")),
        ("id", JsonValue::from(id.as_str())),
        ("bytes", JsonValue::Int(1)),
        ("age_ms", JsonValue::Int(4_000_000)),
        ("verdict", JsonValue::from("collectable")),
        ("reason", JsonValue::from("old decision")),
        ("swept", JsonValue::Bool(false)),
    ]));
    std::fs::write(
        old.join("decisions.jsonl"),
        format!("{}\n", stringify_plain_json(&row).unwrap()),
    )
    .unwrap();
    let record_path = root
        .join("records")
        .join(&id[..2])
        .join(format!("{id}.json"));
    let before = std::fs::read(&record_path).unwrap();
    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap()
    });
    assert_eq!(std::fs::read(record_path).unwrap(), before);
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    let resurrected = sweep.get("resurrected").unwrap().as_array().unwrap();
    assert!(resurrected.iter().any(|row| {
        row.as_object()
            .and_then(|row| row.get("id"))
            .and_then(JsonValue::as_str)
            == Some(id.as_str())
    }));
    let done = checkpoint_format::parse_plain_json(
        std::fs::read_to_string(old.join("done.json"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(
        done.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec![
            "record_type",
            "run",
            "armed",
            "swept",
            "superseded_by",
            "why",
            "finished_at"
        ]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resurrection_preserves_bytes_presence_value_and_key_order() {
    let root = fixture();
    let ids: Vec<String> = std::fs::read_dir(root.join("objects"))
        .unwrap()
        .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
        .take(4)
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(ids.len(), 4);
    let old = root.join("gc/old-shapes");
    std::fs::create_dir_all(&old).unwrap();
    let mut rows = Vec::new();
    for (id, bytes) in ids.iter().zip([
        None,
        Some(JsonValue::Null),
        Some(checkpoint_format::parse_plain_json("1.5").unwrap()),
        Some(checkpoint_format::parse_plain_json("9007199254740992").unwrap()),
    ]) {
        let mut row = JsonObject::from([
            ("verdict", JsonValue::from("collectable")),
            ("kind", JsonValue::from("blob")),
            ("id", JsonValue::from(id.as_str())),
        ]);
        if let Some(bytes) = bytes {
            row.set("bytes", bytes);
        }
        rows.extend_from_slice(
            format!(
                "{}\n",
                stringify_plain_json(&JsonValue::Object(row)).unwrap()
            )
            .as_bytes(),
        );
    }
    std::fs::write(old.join("decisions.jsonl"), rows).unwrap();
    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap()
    });
    let resurrected = outcome
        .payload
        .get("sweep")
        .unwrap()
        .as_object()
        .unwrap()
        .get("resurrected")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(resurrected.len(), 4);
    assert_eq!(
        resurrected[0]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        vec!["run", "kind", "id"]
    );
    for row in &resurrected[1..] {
        assert_eq!(
            row.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["run", "kind", "id", "bytes"]
        );
    }
    assert_eq!(
        resurrected[1].as_object().unwrap().get("bytes"),
        Some(&JsonValue::Null)
    );
    assert_eq!(
        stringify_plain_json(resurrected[2].as_object().unwrap().get("bytes").unwrap()).unwrap(),
        "1.5"
    );
    assert_eq!(
        stringify_plain_json(resurrected[3].as_object().unwrap().get("bytes").unwrap()).unwrap(),
        "9007199254740992"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn crash_stranded_live_record_is_restored_before_the_fresh_mark() {
    let root = fixture();
    let id = current_record(&root);
    let record_rel = format!("records/{}/{}.json", &id[..2], id);
    let record_path = root.join(&record_rel);
    let before = std::fs::read(&record_path).unwrap();
    let run = "stranded-run";
    let run_dir = root.join("gc").join(run);
    std::fs::create_dir_all(run_dir.join("removals")).unwrap();
    let decision = JsonValue::Object(JsonObject::from([
        ("verdict", JsonValue::from("collectable")),
        ("kind", JsonValue::from("record")),
        ("id", JsonValue::from(id.as_str())),
        ("bytes", JsonValue::Int(before.len() as i64)),
    ]));
    std::fs::write(
        run_dir.join("decisions.jsonl"),
        format!("{}\n", stringify_plain_json(&decision).unwrap()),
    )
    .unwrap();
    let authority = checkpoint_fs::PlatformRootedDir::open(&root).unwrap();
    let witness = authority
        .witness_regular_file(&record_rel)
        .unwrap()
        .unwrap();
    let staged = format!("gc/{run}/removals/record-{id}");
    authority
        .stage_witnessed_removal(&record_rel, &staged, &witness)
        .unwrap();
    assert!(!record_path.exists());
    drop(witness);
    drop(authority);
    with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap();
    });
    assert_eq!(std::fs::read(record_path).unwrap(), before);
    assert_eq!(std::fs::read(root.join(staged)).unwrap(), before);
    assert!(run_dir.join("done.json").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn readable_done_is_finished_and_missing_decisions_is_safely_superseded() {
    let root = fixture();
    let finished = root.join("gc/finished");
    let empty = root.join("gc/empty-pending");
    std::fs::create_dir_all(&finished).unwrap();
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::write(
        finished.join("done.json"),
        b"readable but intentionally malformed\n",
    )
    .unwrap();
    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap()
    });
    assert_eq!(
        std::fs::read(finished.join("done.json")).unwrap(),
        b"readable but intentionally malformed\n"
    );
    assert!(empty.join("done.json").exists());
    assert!(outcome
        .payload
        .get("sweep")
        .unwrap()
        .as_object()
        .unwrap()
        .get("resurrected")
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn pending_transition_content_must_match_its_claimed_address_before_restore() {
    for (kind, id) in [
        (
            "blob",
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        ),
        (
            "record",
            "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
        ),
    ] {
        let root = fixture();
        let run = format!("bad-{kind}");
        let run_dir = root.join("gc").join(&run);
        std::fs::create_dir_all(run_dir.join("removals")).unwrap();
        let row = JsonValue::Object(JsonObject::from([
            ("verdict", JsonValue::from("collectable")),
            ("kind", JsonValue::from(kind)),
            ("id", JsonValue::from(id)),
        ]));
        std::fs::write(
            run_dir.join("decisions.jsonl"),
            format!("{}\n", stringify_plain_json(&row).unwrap()),
        )
        .unwrap();
        let staged = run_dir.join("removals").join(format!("{kind}-{id}"));
        std::fs::write(&staged, b"attacker-controlled bytes").unwrap();
        let canonical = if kind == "blob" {
            root.join("objects").join(&id[..2]).join(id)
        } else {
            root.join("records")
                .join(&id[..2])
                .join(format!("{id}.json"))
        };
        let error = with_clock("4102444800000", || {
            garbage_collect(GcRequest {
                root: root.clone(),
                consented: true,
                project_id: None,
            })
            .unwrap_err()
        });
        assert_eq!(error.code, "gc/cannot-assess");
        assert_eq!(
            std::fs::read(&staged).unwrap(),
            b"attacker-controlled bytes"
        );
        assert!(!canonical.exists());
        assert!(!run_dir.join("done.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn post_validation_transition_swap_never_installs_attacker_bytes() {
    with_clock("4102444800000", || {
        let root = fixture();
        let canonical = std::fs::read_dir(root.join("objects"))
            .unwrap()
            .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
            .next()
            .unwrap()
            .unwrap()
            .path();
        let id = canonical.file_name().unwrap().to_str().unwrap().to_string();
        let original = std::fs::read(&canonical).unwrap();
        let run = "validated-swap";
        let run_dir = root.join("gc").join(run);
        std::fs::create_dir_all(run_dir.join("removals")).unwrap();
        let decision = JsonValue::Object(JsonObject::from([
            ("verdict", JsonValue::from("collectable")),
            ("kind", JsonValue::from("blob")),
            ("id", JsonValue::from(id.as_str())),
        ]));
        std::fs::write(
            run_dir.join("decisions.jsonl"),
            format!("{}\n", stringify_plain_json(&decision).unwrap()),
        )
        .unwrap();
        let staged = run_dir.join("removals").join(format!("blob-{id}"));
        std::fs::rename(&canonical, &staged).unwrap();
        let displaced = run_dir.join("removals/displaced-valid");
        let signal = root.with_extension("validated-signal");
        let release = root.with_extension("validated-release");
        std::env::set_var("CHECKPOINT_PAUSE_SIGNAL", &signal);
        std::env::set_var("CHECKPOINT_PAUSE_RELEASE", &release);
        let child = paused_gc(
            root.clone(),
            "gc:recovery-preflight-complete-before-publish",
        );
        wait_for(&signal);
        std::fs::rename(&staged, &displaced).unwrap();
        std::fs::write(&staged, b"attacker").unwrap();
        std::fs::write(&release, b"release\n").unwrap();
        child.join().unwrap().unwrap();
        assert_eq!(std::fs::read(&canonical).unwrap(), original);
        assert_eq!(std::fs::read(&staged).unwrap(), b"attacker");
        assert_eq!(std::fs::read(&displaced).unwrap(), original);
        clear_pause_env();
        let _ = std::fs::remove_file(signal);
        let _ = std::fs::remove_file(release);
        std::fs::remove_dir_all(root).unwrap();
    });
}

#[test]
fn malformed_pending_decision_refuses_before_a_new_run_or_deletion() {
    let root = fixture();
    let (record, blob) = add_orphans(&root);
    let pending = root.join("gc/bad-pending");
    std::fs::create_dir_all(&pending).unwrap();
    std::fs::write(pending.join("decisions.jsonl"), b"{bad\n").unwrap();
    let before_record = std::fs::read(&record).unwrap();
    let before_blob = std::fs::read(&blob).unwrap();
    let error = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap_err()
    });
    assert_eq!(error.code, "json/malformed");
    assert_eq!(std::fs::read(record).unwrap(), before_record);
    assert_eq!(std::fs::read(blob).unwrap(), before_blob);
    assert_eq!(std::fs::read_dir(root.join("gc")).unwrap().count(), 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn malformed_decision_authority_and_unexplained_transitions_refuse() {
    for malformed_row in [true, false] {
        let root = fixture();
        let pending = root.join("gc/authority-gap");
        std::fs::create_dir_all(pending.join("removals")).unwrap();
        let row = if malformed_row {
            JsonValue::Object(JsonObject::from([
                ("verdict", JsonValue::from("collectable")),
                (
                    "id",
                    JsonValue::from(
                        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    ),
                ),
            ]))
        } else {
            JsonValue::Object(JsonObject::from([("verdict", JsonValue::from("withheld"))]))
        };
        std::fs::write(
            pending.join("decisions.jsonl"),
            format!("{}\n", stringify_plain_json(&row).unwrap()),
        )
        .unwrap();
        if !malformed_row {
            std::fs::write(pending.join("removals/unexplained"), b"evidence").unwrap();
        }
        let error = with_clock("4102444800000", || {
            garbage_collect(GcRequest {
                root: root.clone(),
                consented: true,
                project_id: None,
            })
            .unwrap_err()
        });
        assert_eq!(error.code, "gc/cannot-assess");
        assert!(!pending.join("done.json").exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn duplicate_pending_targets_refuse_before_any_recovery_write() {
    let root = fixture();
    let canonical = std::fs::read_dir(root.join("objects"))
        .unwrap()
        .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
        .next()
        .unwrap()
        .unwrap()
        .path();
    let id = canonical.file_name().unwrap().to_str().unwrap().to_string();
    let bytes = std::fs::read(&canonical).unwrap();
    let pending = root.join("gc/duplicate/removals");
    std::fs::create_dir_all(&pending).unwrap();
    let row = JsonValue::Object(JsonObject::from([
        ("verdict", JsonValue::from("collectable")),
        ("kind", JsonValue::from("blob")),
        ("id", JsonValue::from(id.as_str())),
    ]));
    let line = stringify_plain_json(&row).unwrap();
    std::fs::write(
        root.join("gc/duplicate/decisions.jsonl"),
        format!("{line}\n{line}\n"),
    )
    .unwrap();
    let staged = pending.join(format!("blob-{id}"));
    std::fs::rename(&canonical, &staged).unwrap();
    let error = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap_err()
    });
    assert_eq!(error.code, "gc/cannot-assess");
    assert!(!canonical.exists());
    assert_eq!(std::fs::read(staged).unwrap(), bytes);
    assert!(!root.join("gc/duplicate/done.json").exists());
    std::fs::remove_dir_all(root).unwrap();
}

/// H130: two pending runs may claim one target (two interrupted runs), but
/// stranded copies that disagree byte for byte are not one object restored
/// twice: refuse before any recovery write, both copies kept as evidence.
#[test]
fn two_runs_stranding_conflicting_bytes_for_one_target_refuse() {
    let root = fixture();
    let id = current_record(&root);
    let record_rel = format!("records/{}/{}.json", &id[..2], id);
    let record_path = root.join(&record_rel);
    let before = std::fs::read(&record_path).unwrap();
    // The same record, re-serialized: it still verifies (hashes are over the
    // parsed object) but its bytes differ.
    let mut reformatted = before.clone();
    reformatted.push(b'\n');
    let row = JsonValue::Object(JsonObject::from([
        ("verdict", JsonValue::from("collectable")),
        ("kind", JsonValue::from("record")),
        ("id", JsonValue::from(id.as_str())),
    ]));
    let line = stringify_plain_json(&row).unwrap();
    let mut staged = Vec::new();
    for (run, bytes) in [("run-a", &before), ("run-b", &reformatted)] {
        let dir = root.join("gc").join(run);
        std::fs::create_dir_all(dir.join("removals")).unwrap();
        std::fs::write(dir.join("decisions.jsonl"), format!("{line}\n")).unwrap();
        let path = dir.join("removals").join(format!("record-{id}"));
        std::fs::write(&path, bytes).unwrap();
        staged.push((path, bytes.clone()));
    }
    std::fs::remove_file(&record_path).unwrap();
    let error = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap_err()
    });
    assert_eq!(error.code, "gc/cannot-assess");
    assert_eq!(
        error.message,
        "pending GC runs stranded conflicting bytes for the same canonical target"
    );
    assert!(!record_path.exists());
    for (path, bytes) in staged {
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    assert!(!root.join("gc/run-a/done.json").exists());
    assert!(!root.join("gc/run-b/done.json").exists());
    std::fs::remove_dir_all(root).unwrap();
}

/// One pending run named `run` that meant to replace pack `name` and was
/// killed with `bytes` stranded under its transition name.
fn strand_pack(root: &std::path::Path, run: &str, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let dir = root.join("gc").join(run);
    std::fs::create_dir_all(dir.join("removals")).unwrap();
    let row = JsonValue::Object(JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-pack")),
        ("run", JsonValue::from(run)),
        ("pack", JsonValue::from(name)),
    ]));
    std::fs::write(
        dir.join("packs.jsonl"),
        format!("{}\n", stringify_plain_json(&row).unwrap()),
    )
    .unwrap();
    let staged = dir.join("removals").join(format!("pack-{name}"));
    std::fs::write(&staged, bytes).unwrap();
    staged
}

/// H130 follow-up: a pack's name is the hash of its INDEX, so opening a
/// stranded copy proves its index, not its body. A copy whose entry bytes
/// rotted still opened, and recovery restored whichever validated copy it
/// met first — run A's rotted one over run B's good one. Recovery now
/// verifies every entry (header and content hash): any copy that verifies
/// is restored (bytes the index does not cover may differ between copies;
/// every one serves the same verified objects). When none verifies, GC is
/// not wedged: the entries that verify in any copy are salvaged as loose
/// objects, the copies stay where they are, and the objects no copy holds
/// intact are named in a receipt and in the outcome.
#[test]
fn a_stranded_pack_whose_body_rotted_is_never_restored() {
    // The first loose blob of the fixture: REACHABLE from its records.
    let survivor = |root: &std::path::Path| {
        std::fs::read_dir(root.join("objects"))
            .unwrap()
            .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
            .map(|entry| entry.unwrap().path())
            .find(|path| path.is_file())
            .unwrap()
    };
    let gc_once = |root: &std::path::Path| {
        with_clock("4102444800000", || {
            garbage_collect(GcRequest {
                root: root.to_path_buf(),
                consented: true,
                project_id: None,
            })
        })
    };
    let header = checkpoint_cas::pack::HEADER_LEN as usize;
    let entry_header = checkpoint_cas::pack::ENTRY_HEADER_LEN as usize;

    // Run A's copy rotted, run B's is good: B's is restored.
    let root = fixture();
    let bytes = std::fs::read(survivor(&root)).unwrap();
    let (good, name) = checkpoint_cas::pack::encode_pack(&[(&bytes, 1_000)]);
    let mut rotted = good.clone();
    rotted[header + entry_header] ^= 0xff;
    strand_pack(&root, "run-a", &name, &rotted);
    strand_pack(&root, "run-b", &name, &good);
    gc_once(&root).unwrap();
    let canonical = root.join("objects/pack").join(format!("{name}.pack"));
    assert!(
        std::fs::read(&canonical).unwrap() == good,
        "the verified copy is restored, not the rotted one"
    );
    std::fs::remove_dir_all(root).unwrap();

    // The only copy has one rotted entry: the intact entry (the reachable
    // object, here held only by this pack) is salvaged as a loose object,
    // the rotted one is named, the copy is kept, and GC goes on.
    let root = fixture();
    let survivor_path = survivor(&root);
    let bytes = std::fs::read(&survivor_path).unwrap();
    let orphan = b"an orphan the run meant to collect\n".to_vec();
    let orphan_id = checkpoint_format::sha256_hex(&orphan);
    let (good, name) = checkpoint_cas::pack::encode_pack(&[(&bytes, 1_000), (&orphan, 1_000)]);
    let mut rotted = good.clone();
    rotted[header + entry_header + bytes.len() + entry_header] ^= 0xff;
    std::fs::remove_file(&survivor_path).unwrap();
    let staged = strand_pack(&root, "gc-0-old", &name, &rotted);
    let outcome = gc_once(&root).expect("a rotted entry does not wedge GC");
    assert!(
        std::fs::read(&survivor_path).unwrap() == bytes,
        "the intact entry is back at its loose address"
    );
    assert!(!root
        .join("objects/pack")
        .join(format!("{name}.pack"))
        .exists());
    assert!(
        std::fs::read(&staged).unwrap() == rotted,
        "the copy is kept"
    );
    let salvage = outcome
        .payload
        .get("pack_salvage")
        .and_then(JsonValue::as_array)
        .expect("the salvage is reported");
    assert_eq!(salvage.len(), 1);
    let row = salvage[0].as_object().unwrap();
    assert_eq!(row.get("pack"), Some(&JsonValue::from(name.as_str())));
    assert_eq!(
        row.get("unrecoverable"),
        Some(&JsonValue::Array(vec![JsonValue::from(orphan_id.as_str())]))
    );
    assert!(root.join("gc/gc-0-old/done.json").exists());
    assert!(root
        .join("gc/gc-0-old")
        .join(format!("salvage-{name}.json"))
        .is_file());
    gc_once(&root).expect("and GC stays usable");
    // The damaged copies (which may still hold most bytes of the objects
    // named unrecoverable) and the receipt naming them outlive receipt
    // retention: enough further runs to prune gc-0-old many times over leave
    // both in place, and the run is reported kept, with the reason.
    let receipt = root
        .join("gc/gc-0-old")
        .join(format!("salvage-{name}.json"));
    let mut last = None;
    for _ in 0..12 {
        last = Some(gc_once(&root).expect("GC keeps working"));
    }
    assert!(
        std::fs::read(&staged).unwrap() == rotted,
        "the copy outlives retention"
    );
    assert!(receipt.is_file(), "the receipt outlives retention");
    let retention = last
        .unwrap()
        .payload
        .get("sweep")
        .and_then(|sweep| sweep.as_object()?.get("receipt_retention").cloned())
        .expect("retention payload");
    let skipped = retention
        .as_object()
        .and_then(|r| r.get("skipped"))
        .and_then(JsonValue::as_array)
        .expect("skipped runs");
    assert!(
        skipped.iter().any(|row| {
            let row = row.as_object().unwrap();
            row.get("run") == Some(&JsonValue::from("gc-0-old"))
                && row.get("reason") == Some(&JsonValue::from("salvage-evidence"))
        }),
        "gc-0-old is kept for its salvage evidence: {skipped:?}"
    );
    // Removing the receipt by hand releases the run to ordinary retention.
    std::fs::remove_file(&receipt).unwrap();
    gc_once(&root).unwrap();
    assert!(!root.join("gc/gc-0-old").exists(), "released, then pruned");
    std::fs::remove_dir_all(root).unwrap();

    // Two runs each hold a rotted copy: every run holding a copy keeps the
    // receipt, so retention keeps BOTH copies, not only the first run's.
    let root = fixture();
    let survivor_path = survivor(&root);
    let bytes = std::fs::read(&survivor_path).unwrap();
    let orphan = b"another orphan the runs meant to collect\n".to_vec();
    let (good, name) = checkpoint_cas::pack::encode_pack(&[(&bytes, 1_000), (&orphan, 1_000)]);
    let mut rotted = good.clone();
    rotted[header + entry_header + bytes.len() + entry_header] ^= 0xff;
    std::fs::remove_file(&survivor_path).unwrap();
    let staged_a = strand_pack(&root, "gc-0-old-a", &name, &rotted);
    let staged_b = strand_pack(&root, "gc-0-old-b", &name, &rotted);
    gc_once(&root).expect("salvage across two runs");
    for _ in 0..12 {
        gc_once(&root).expect("GC keeps working");
    }
    for (run, staged) in [("gc-0-old-a", &staged_a), ("gc-0-old-b", &staged_b)] {
        assert!(staged.is_file(), "{run}'s copy outlives retention");
        assert!(
            root.join("gc")
                .join(run)
                .join(format!("salvage-{name}.json"))
                .is_file(),
            "{run} holds the receipt"
        );
    }
    std::fs::remove_dir_all(root).unwrap();

    // Two copies that both verify but differ in a header byte no index
    // covers: either serves the same verified objects, so one is restored.
    let root = fixture();
    let bytes = std::fs::read(survivor(&root)).unwrap();
    let (good, name) = checkpoint_cas::pack::encode_pack(&[(&bytes, 1_000)]);
    let mut other = good.clone();
    other[12] ^= 0x01;
    strand_pack(&root, "run-a", &name, &good);
    strand_pack(&root, "run-b", &name, &other);
    gc_once(&root).unwrap();
    let restored = std::fs::read(root.join("objects/pack").join(format!("{name}.pack"))).unwrap();
    assert!(restored == good || restored == other);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn receipt_rows_keep_exact_field_order_and_done_discriminator() {
    let root = fixture();
    add_orphans(&root);
    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
            project_id: None,
        })
        .unwrap()
    });
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    let run = sweep.get("run").unwrap().as_str().unwrap();
    let run_dir = root.join("gc").join(run);
    let first_decision = std::fs::read_to_string(run_dir.join("decisions.jsonl"))
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let decision = checkpoint_format::parse_plain_json(&first_decision).unwrap();
    assert_eq!(
        decision.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec![
            "record_type",
            "run",
            "kind",
            "id",
            "bytes",
            "age_ms",
            "verdict",
            "reason",
            "swept"
        ]
    );
    let done = checkpoint_format::parse_plain_json(
        std::fs::read_to_string(run_dir.join("done.json"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    let done_object = done.as_object().unwrap();
    assert_eq!(
        done_object.keys().collect::<Vec<_>>(),
        vec![
            "record_type",
            "run",
            "armed",
            "swept",
            "swept_objects",
            "swept_bytes",
            "already_absent",
            "receipts",
            "announced_objects",
            "announced_bytes",
            "resurrected",
            "finished_at",
        ]
    );
    assert_eq!(
        done_object.get("record_type").and_then(JsonValue::as_str),
        Some("checkpoint-gc-run")
    );
    let progress = checkpoint_format::parse_plain_json(
        std::fs::read_to_string(run_dir.join("swept.jsonl"))
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        progress.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["record_type", "run", "kind", "id", "bytes", "present", "at"]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn salvage_into_new_shard_syncs_objects_parent_and_rechecks_on_retry() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::io;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    let header = checkpoint_cas::pack::HEADER_LEN as usize;
    let entry_header = checkpoint_cas::pack::ENTRY_HEADER_LEN as usize;
    let gc_once = |root: &std::path::Path| {
        with_clock("4102444800000", || {
            garbage_collect(GcRequest {
                root: root.to_path_buf(),
                consented: true,
                project_id: None,
            })
        })
    };

    // Pick a reachable blob whose shard holds only that blob, then remove both
    // the file and its shard directory so salvage must create objects/<hh>.
    let absent_reachable_shard = |root: &std::path::Path| {
        for shard in std::fs::read_dir(root.join("objects")).unwrap() {
            let shard_dir = shard.unwrap().path();
            if !shard_dir.is_dir() {
                continue;
            }
            let files: Vec<_> = std::fs::read_dir(&shard_dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            if files.len() == 1 && files[0].is_file() {
                let path = files[0].clone();
                let bytes = std::fs::read(&path).unwrap();
                std::fs::remove_file(&path).unwrap();
                std::fs::remove_dir(&shard_dir).unwrap();
                assert!(!shard_dir.exists());
                return (bytes, path, shard_dir);
            }
        }
        panic!("expected a single-object shard in fixture");
    };

    // (a) Clean salvage into a new shard syncs objects/ at mkdir time, before the shard.
    {
        let root = fixture();
        let (intact, intact_path, shard_dir) = absent_reachable_shard(&root);
        let doomed = b"rotted entry in stranded pack\n".to_vec();
        let (good, name) = checkpoint_cas::pack::encode_pack(&[(&intact, 1_000), (&doomed, 1_000)]);
        let mut rotted = good;
        rotted[header + entry_header + intact.len() + entry_header] ^= 0xff;
        strand_pack(&root, "gc-salvage-sync", &name, &rotted);

        let objects_id = StdRootedDir::open(&root.join("objects"))
            .unwrap()
            .identity();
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

        gc_once(&root).unwrap();
        let shard_id = StdRootedDir::open(&shard_dir).unwrap().identity();
        let synced = synced.lock().unwrap();
        let objects_pos = synced
            .iter()
            .position(|&dir| dir == objects_id)
            .expect("objects/ parent must be synced for new salvaged shard");
        let shard_pos = synced
            .iter()
            .position(|&dir| dir == shard_id)
            .expect("salvaged shard must be synced");
        assert!(objects_pos < shard_pos);
        assert_eq!(std::fs::read(&intact_path).unwrap(), intact);
        std::fs::remove_dir_all(root).unwrap();
    }

    // (b) EIO on objects/ at mkdir time refuses before rename (cleaning up the
    //     empty shard) so retries still cross the objects/ barrier.
    {
        let root = fixture();
        let (intact, target, shard_dir) = absent_reachable_shard(&root);
        let doomed = b"rotted entry for retry test\n".to_vec();
        let (good, name) = checkpoint_cas::pack::encode_pack(&[(&intact, 1_000), (&doomed, 1_000)]);
        let mut rotted = good;
        rotted[header + entry_header + intact.len() + entry_header] ^= 0xff;
        strand_pack(&root, "gc-salvage-retry", &name, &rotted);

        let objects_id = StdRootedDir::open(&root.join("objects"))
            .unwrap()
            .identity();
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

        assert_eq!(gc_once(&root).unwrap_err().code, "EIO");
        assert!(!target.exists());
        assert!(!shard_dir.exists());
        assert!(!root.join("gc/gc-salvage-retry/done.json").exists());

        assert_eq!(gc_once(&root).unwrap_err().code, "EIO");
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
        gc_once(&root).unwrap();
        let shard_id = StdRootedDir::open(&shard_dir).unwrap().identity();
        let synced = synced.lock().unwrap();
        let objects_pos = synced.iter().position(|&d| d == objects_id).unwrap();
        let shard_pos = synced.iter().position(|&d| d == shard_id).unwrap();
        assert!(objects_pos < shard_pos);
        assert_eq!(std::fs::read(&target).unwrap(), intact);
        assert!(root.join("gc/gc-salvage-retry/done.json").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    // (c) EIO on the shard itself (after rename) leaves the salvaged file
    //     visible; retry re-syncs the shard without extra objects/ syncs.
    {
        let root = fixture();
        let (intact, target, shard_dir) = absent_reachable_shard(&root);
        let doomed = b"rotted entry for shard-retry test\n".to_vec();
        let (good, name) = checkpoint_cas::pack::encode_pack(&[(&intact, 1_000), (&doomed, 1_000)]);
        let mut rotted = good;
        rotted[header + entry_header + intact.len() + entry_header] ^= 0xff;
        strand_pack(&root, "gc-salvage-shard-retry", &name, &rotted);

        let objects_id = StdRootedDir::open(&root.join("objects"))
            .unwrap()
            .identity();
        let fail_shard = shard_dir.clone();
        let hook = observe(move |dir| {
            if let Ok(opened) = StdRootedDir::open(&fail_shard) {
                if dir == opened.identity() {
                    return Err(io::Error::from_raw_os_error(5)); // EIO
                }
            }
            Ok(())
        });
        assert_eq!(gc_once(&root).unwrap_err().code, "EIO");
        assert_eq!(std::fs::read(&target).unwrap(), intact);
        drop(hook);

        let shard_id = StdRootedDir::open(&shard_dir).unwrap().identity();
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
        gc_once(&root).unwrap();
        let synced = synced.lock().unwrap();
        assert!(synced.contains(&shard_id));
        assert!(!synced.contains(&objects_id));
        assert!(root.join("gc/gc-salvage-shard-retry/done.json").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }
}
