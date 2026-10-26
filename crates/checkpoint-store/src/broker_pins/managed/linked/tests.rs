use super::*;

fn observed(device: u64, inode: u64) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("device", JsonValue::from(device.to_string())),
        ("inode", JsonValue::from(inode.to_string())),
    ]))
}

fn checkpoint_ids(values: &[String]) -> JsonValue {
    JsonValue::Array(
        values
            .iter()
            .map(|id| JsonValue::from(id.as_str()))
            .collect(),
    )
}

fn linked_plan(publisher: &Publisher, ids: &[String]) -> JsonObject {
    let store = publisher.rooted().identity();
    // These are enrollment labels, not source-effect authority. Derive native
    // absolute labels so the store protocol scenarios also run on Windows.
    let base = publisher.paths().root.parent().unwrap();
    let workspace_path = base.join("enrolled").join("lane");
    let common_path = base.join("git");
    let git_path = common_path.join("worktrees").join("lane");
    let entry = |key: &str, role: &str, path: &str, kind: &str, slot: Option<&str>, inode| {
        JsonValue::Object(JsonObject::from([
            ("key", JsonValue::from(key)),
            ("source_role", JsonValue::from(role)),
            ("path", JsonValue::from(path)),
            ("kind", JsonValue::from(kind)),
            ("slot_id", slot.map_or(JsonValue::Null, JsonValue::from)),
            ("identity", observed(1, inode)),
        ]))
    };
    let mut plan = JsonObject::from([
        ("version", JsonValue::Int(2)),
        ("instance_id", JsonValue::from("instance")),
        ("operation_id", JsonValue::from("linked-op")),
        ("project_id", JsonValue::from("project")),
        ("workspace_id", JsonValue::from("ws-abcd")),
        (
            "workspace_path",
            JsonValue::from(workspace_path.to_str().unwrap()),
        ),
        ("worktree_id", JsonValue::from("lane")),
        ("marker_nonce", JsonValue::from("nonce")),
        ("git_path", JsonValue::from(git_path.to_str().unwrap())),
        (
            "common_path",
            JsonValue::from(common_path.to_str().unwrap()),
        ),
        ("project_uid", JsonValue::Int(1000)),
        ("mount_id", JsonValue::from("1")),
        ("source_identity", observed(1, 2)),
        ("source_parent_identity", observed(1, 1)),
        ("git_identity", observed(1, 3)),
        ("git_parent_identity", observed(1, 4)),
        ("common_identity", observed(1, 5)),
        ("store_identity", observed(store.device, store.inode)),
        ("protected_identity", observed(1, 6)),
        ("state", JsonValue::from("active")),
        ("checkpoint_ids", checkpoint_ids(ids)),
        ("pin_generation", JsonValue::Int(1)),
        (
            "entries",
            JsonValue::Array(vec![
                entry(
                    "code",
                    "worktree",
                    "src/app.txt",
                    "file",
                    Some("code-slot"),
                    7,
                ),
                entry("metadata", "admin", "index", "file", Some("index-slot"), 8),
                entry(
                    "directory",
                    "worktree",
                    "src",
                    "directory",
                    Some("dir-slot"),
                    9,
                ),
                entry(
                    "worktree-root",
                    "worktree-parent",
                    "lane",
                    "managed-root",
                    None,
                    2,
                ),
                entry(
                    "admin-root",
                    "admin-parent",
                    "lane",
                    "managed-root",
                    None,
                    3,
                ),
            ]),
        ),
    ]);
    plan.set(
        "plan_digest",
        JsonValue::from(linked_plan_digest(&plan).unwrap()),
    );
    plan
}

fn write_object(publisher: &Publisher, rel: &str, object: &JsonObject, stamped: bool) {
    if let Some((parent, _)) = rel.rsplit_once('/') {
        publisher.rooted().ensure_dir_all(parent).unwrap();
    }
    let object = if stamped {
        stamp_config(object).unwrap()
    } else {
        object.clone()
    };
    durable_write_via_tmp_verified(
        publisher,
        rel,
        &canonical_bytes(&JsonValue::Object(object)).unwrap(),
        TERMINAL_BUDGET,
    )
    .unwrap();
}

fn write_plan(publisher: &Publisher, plan: &JsonObject) {
    write_object(publisher, "linked-ops/linked-op.plan.json", plan, true);
}

fn completed(plan: &JsonObject, receipt: &PinGeneration) -> JsonObject {
    let mut terminal = plan.clone();
    terminal.set("state", JsonValue::from("complete"));
    terminal.set("pin_generation", JsonValue::Int(receipt.generation as i64));
    terminal.set("checkpoint_ids", checkpoint_ids(&receipt.checkpoint_ids));
    let entries = plan
        .get("entries")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            let mut entry = entry.as_object().unwrap().clone();
            entry.set("disposition", JsonValue::from("removed"));
            JsonValue::Object(entry)
        })
        .collect();
    terminal.set("entries", JsonValue::Array(entries));
    terminal
}

fn workspace(plan: &JsonObject, receipt: &PinGeneration) -> JsonObject {
    JsonObject::from([
        ("schema", JsonValue::Int(1)),
        ("workspace_id", JsonValue::from("ws-abcd")),
        ("path", plan.get("workspace_path").unwrap().clone()),
        ("project_id", JsonValue::from("project")),
        ("marker_nonce", JsonValue::from("nonce")),
        ("backend", JsonValue::from("broker-linked-prototype")),
        ("state", JsonValue::from("reclaimed")),
        (
            "reclaim",
            JsonValue::Object(JsonObject::from([
                ("op", JsonValue::from("linked-op")),
                ("phase", JsonValue::from("done")),
                ("dir_identity", JsonValue::from("1:2")),
                ("reclaimed_at", JsonValue::from("2026-01-01T00:00:00.000Z")),
                (
                    "rescue_checkpoint",
                    JsonValue::from(receipt.checkpoint_ids[0].as_str()),
                ),
            ])),
        ),
    ])
}

#[test]
fn linked_parent_union_survives_real_gc_restart_and_releases_only_complete_workspace() {
    let fixture = Fixture::new();
    let (plan, a, b, blob_a, blob_b, second) = {
        let publisher = fixture.publisher();
        let pins = BrokerPins::enable_fresh_linked(&publisher, "instance").unwrap();
        let (a, blob_a) = record(&publisher, b"worktree rescue");
        let (b, blob_b) = record(&publisher, b"git metadata rescue");
        let plan = linked_plan(&publisher, std::slice::from_ref(&a));
        write_plan(&publisher, &plan);
        assert!(pins.begin("linked-op", std::slice::from_ref(&a)).is_err());
        let first = pins
            .begin_linked("linked-op", std::slice::from_ref(&a))
            .unwrap();
        assert_eq!(
            pins.begin_linked("linked-op", std::slice::from_ref(&a))
                .unwrap(),
            first
        );
        let second = pins
            .extend("linked-op", 1, std::slice::from_ref(&b))
            .unwrap();
        assert!(pins.finish("linked-op").is_err());
        age_objects(&fixture.root());
        (plan, a, b, blob_a, blob_b, second)
    };
    let publisher = fixture.publisher();
    let pins = BrokerPins::open(&publisher, "instance").unwrap();
    assert_eq!(pins.snapshot("linked-op").unwrap(), second);
    for consented in [false, true] {
        let result = fixture.gc(consented).unwrap();
        for id in [&a, &b] {
            assert!(result
                .payload
                .get("roots")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .any(|root| root.as_object().is_some_and(|root| root.get("kind")
                    == Some(&JsonValue::from("broker-pin"))
                    && root.get("checkpoint_id") == Some(&JsonValue::from(id.as_str())))));
            assert!(record_path(&fixture.root(), id).is_file());
        }
    }
    write_object(
        &publisher,
        "linked-ops/linked-op.json",
        &completed(&plan, &second),
        true,
    );
    assert!(
        pins.finish_linked("linked-op").is_err(),
        "actual workspace proof is mandatory"
    );
    assert_eq!(pins.snapshot("linked-op").unwrap(), second);
    write_object(
        &publisher,
        "workspaces/ws-abcd.json",
        &workspace(&plan, &second),
        false,
    );
    for mode in ["old-generation", "missing-union-member"] {
        let mut invalid = completed(&plan, &second);
        if mode == "old-generation" {
            invalid.set("pin_generation", JsonValue::Int(1));
        } else {
            invalid.set("checkpoint_ids", checkpoint_ids(std::slice::from_ref(&a)));
        }
        write_object(&publisher, "linked-ops/linked-op.json", &invalid, true);
        assert!(pins.finish_linked("linked-op").is_err(), "{mode}");
        assert_eq!(pins.snapshot("linked-op").unwrap(), second);
    }
    write_object(
        &publisher,
        "linked-ops/linked-op.json",
        &completed(&plan, &second),
        true,
    );
    let registry = std::fs::read(fixture.root().join(REGISTRY_FILE)).unwrap();
    std::fs::write(&blob_b, b"corrupt metadata rescue").unwrap();
    assert!(
        pins.finish_linked("linked-op").is_err(),
        "metadata content closure must still verify before release"
    );
    assert_eq!(
        std::fs::read(fixture.root().join(REGISTRY_FILE)).unwrap(),
        registry
    );
    std::fs::write(&blob_b, b"git metadata rescue").unwrap();
    // Repair refreshed this owned blob's mtime. Put the fixture back beyond
    // the real collector's grace horizon; do not bypass production grace.
    age_objects(&fixture.root());
    assert_eq!(pins.finish_linked("linked-op").unwrap(), second);
    assert_eq!(pins.finish_linked("linked-op").unwrap(), second);
    assert!(pins
        .begin_linked("linked-op", std::slice::from_ref(&a))
        .is_err());
    fixture.gc(true).unwrap();
    for path in [
        record_path(&fixture.root(), &a),
        record_path(&fixture.root(), &b),
        blob_a,
        blob_b,
    ] {
        assert!(
            !path.exists(),
            "released old object still exists: {}",
            path.display()
        );
    }
}

#[test]
fn linked_plan_and_terminal_cannot_omit_roots_entries_or_change_initial_union() {
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh_linked(&publisher, "instance").unwrap();
    let (a, _) = record(&publisher, b"complete rescue");
    assert!(pins
        .begin_linked("linked-op", std::slice::from_ref(&a))
        .is_err());
    let plan = linked_plan(&publisher, std::slice::from_ref(&a));
    write_plan(&publisher, &plan);
    let receipt = pins
        .begin_linked("linked-op", std::slice::from_ref(&a))
        .unwrap();
    write_object(
        &publisher,
        "workspaces/ws-abcd.json",
        &workspace(&plan, &receipt),
        false,
    );
    let terminal = completed(&plan, &receipt);
    for index in 0..5 {
        for disposition in ["returned", "retained", "unknown", "pending"] {
            let mut bad = terminal.clone();
            let mut entries = bad.get("entries").unwrap().as_array().unwrap().to_vec();
            let mut entry = entries[index].as_object().unwrap().clone();
            entry.set("disposition", JsonValue::from(disposition));
            entries[index] = JsonValue::Object(entry);
            bad.set("entries", JsonValue::Array(entries));
            write_object(&publisher, "linked-ops/linked-op.json", &bad, true);
            assert!(pins.finish_linked("linked-op").is_err());
            assert_eq!(pins.snapshot("linked-op").unwrap(), receipt);
        }
    }
    let mut subset = terminal.clone();
    let mut entries = subset.get("entries").unwrap().as_array().unwrap().to_vec();
    entries.remove(0);
    subset.set("entries", JsonValue::Array(entries));
    subset.set(
        "plan_digest",
        JsonValue::from(linked_plan_digest(&subset).unwrap()),
    );
    write_plan(&publisher, &subset);
    write_object(&publisher, "linked-ops/linked-op.json", &subset, true);
    assert!(
        pins.finish_linked("linked-op").is_err(),
        "replacing both stamped files cannot change registered membership"
    );
    write_plan(&publisher, &plan);
    write_object(&publisher, "linked-ops/linked-op.json", &terminal, true);
    let (other, _) = record(&publisher, b"other rescue");
    let mut altered = plan.clone();
    altered.set("checkpoint_ids", checkpoint_ids(&[other]));
    write_plan(&publisher, &altered);
    assert!(pins.finish_linked("linked-op").is_err());
    write_plan(&publisher, &plan);
    pins.finish_linked("linked-op").unwrap();
}

#[test]
fn linked_workspace_wrong_state_identity_operation_or_backend_cannot_release() {
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh_linked(&publisher, "instance").unwrap();
    let (a, _) = record(&publisher, b"all rescued");
    let plan = linked_plan(&publisher, &[a]);
    write_plan(&publisher, &plan);
    let receipt = pins
        .begin_linked(
            "linked-op",
            &ids(plan.get("checkpoint_ids").unwrap().as_array().unwrap())
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
        )
        .unwrap();
    write_object(
        &publisher,
        "linked-ops/linked-op.json",
        &completed(&plan, &receipt),
        true,
    );
    let valid = workspace(&plan, &receipt);
    for (key, value) in [
        ("state", "reclaiming"),
        ("workspace_id", "ws-bad"),
        ("path", "/other"),
        ("project_id", "other"),
        ("marker_nonce", "other"),
        ("backend", "adopted"),
    ] {
        let mut bad = valid.clone();
        bad.set(key, JsonValue::from(value));
        write_object(&publisher, "workspaces/ws-abcd.json", &bad, false);
        assert!(pins.finish_linked("linked-op").is_err(), "{key}");
    }
    for (key, value) in [
        ("op", "child-operation"),
        ("phase", "deleting"),
        ("dir_identity", "1:99"),
        ("reclaimed_at", ""),
        ("rescue_checkpoint", "not-in-union"),
    ] {
        let mut bad = valid.clone();
        let mut reclaim = bad.get("reclaim").unwrap().as_object().unwrap().clone();
        reclaim.set(key, JsonValue::from(value));
        bad.set("reclaim", JsonValue::Object(reclaim));
        write_object(&publisher, "workspaces/ws-abcd.json", &bad, false);
        assert!(pins.finish_linked("linked-op").is_err(), "{key}");
    }
    assert_eq!(pins.snapshot("linked-op").unwrap(), receipt);
    write_object(&publisher, "workspaces/ws-abcd.json", &valid, false);
    pins.finish_linked("linked-op").unwrap();
}

#[test]
fn linked_protocol_separation_and_registry_version_mismatch_are_fail_closed() {
    let regular = Fixture::new();
    let publisher = regular.publisher();
    let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
    let (a, _) = record(&publisher, b"regular");
    assert!(pins.begin_linked("linked-op", &[a]).is_err());
    assert!(pins.finish_linked("linked-op").is_err());
    assert!(BrokerPins::enable_fresh_linked(&publisher, "instance").is_err());
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh_linked(&publisher, "instance").unwrap();
    let (a, object) = record(&publisher, b"linked");
    let plan = linked_plan(&publisher, std::slice::from_ref(&a));
    write_plan(&publisher, &plan);
    pins.begin_linked("linked-op", &[a]).unwrap();
    let original = read_stamped(publisher.rooted(), REGISTRY_FILE, REGISTRY_BUDGET).unwrap();
    assert_eq!(original.get("version"), Some(&JsonValue::Int(2)));
    for version in [1, 3] {
        let mut wrong = original.clone();
        wrong.set("version", JsonValue::Int(version));
        write_object(&publisher, REGISTRY_FILE, &wrong, true);
        for consented in [false, true] {
            assert!(fixture.gc(consented).is_err());
        }
        assert!(object.is_file());
        assert!(!fixture.root().join("gc").exists());
        assert!(BrokerPins::open(&publisher, "instance").is_err());
    }
    write_object(&publisher, REGISTRY_FILE, &original, true);
    assert!(BrokerPins::enable_fresh(&publisher, "instance").is_err());
}

#[test]
fn v2_and_v3_plans_require_their_own_complete_terminal_format() {
    for version in [2, 3] {
        let fixture = Fixture::new();
        let publisher = fixture.publisher();
        let pins = BrokerPins::enable_fresh_linked(&publisher, "instance").unwrap();
        let (a, _) = record(&publisher, b"complete rescue");
        let mut plan = linked_plan(&publisher, std::slice::from_ref(&a));
        plan.set("version", JsonValue::Int(version));
        plan.set(
            "plan_digest",
            JsonValue::from(linked_plan_digest(&plan).unwrap()),
        );
        write_plan(&publisher, &plan);
        let receipt = pins.begin_linked("linked-op", &[a]).unwrap();
        let terminal = completed(&plan, &receipt);
        let mut mismatched = terminal.clone();
        mismatched.set("version", JsonValue::Int(if version == 2 { 3 } else { 2 }));
        write_object(&publisher, "linked-ops/linked-op.json", &mismatched, true);
        write_object(
            &publisher,
            "workspaces/ws-abcd.json",
            &workspace(&plan, &receipt),
            false,
        );
        assert!(pins.finish_linked("linked-op").is_err());
        assert_eq!(pins.snapshot("linked-op").unwrap(), receipt);
        write_object(&publisher, "linked-ops/linked-op.json", &terminal, true);
        pins.finish_linked("linked-op").unwrap();
        assert!(pins.snapshot("linked-op").is_err());
    }
}
