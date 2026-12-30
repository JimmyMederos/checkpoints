use super::*;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt};

fn volume(doc: &Value) -> &Value {
    let volumes = array(doc, "filesystems");
    assert_eq!(volumes.len(), 1, "{doc:?}");
    &volumes[0]
}

fn allocated(file: &Path) -> i64 {
    fs::metadata(file).unwrap().blocks() as i64 * 512
}

#[test]
fn registered_only_and_partial_sources_never_leak_history_or_authority() {
    let w = World::new();
    let args = ["cleanup", "space"];
    let original = snapshot(&w.base);
    assert_eq!(text(&w.run(&args, &[1]), &["code"]), "cleanup/no-projects");
    for invalid in ["--yes", "--handoff", "--output-only", "."] {
        assert_eq!(
            text(&w.run(&["cleanup", "space", invalid], &[2]), &["code"]),
            "cli/usage"
        );
    }
    assert_eq!(snapshot(&w.base), original);
    w.run(&["projects", "add", "."], &[0]);
    let actions = w.base.join("state/ckpt/actions");
    symlink(&w.tree, &actions).unwrap();
    let doc = w.run(&args, &[3]);
    assert!(array(&doc, "issues").contains(&"action_history".into()));
    let measured = volume(&doc);
    assert_eq!(
        int(measured, &["allocated_bytes"]),
        int(measured, &["categories", "worktrees"])
    );
    assert_eq!(int(measured, &["estimated_net_now_bytes"]), 0);
    assert_eq!(
        int(measured, &["device"]),
        fs::metadata(&w.tree).unwrap().dev() as i64
    );
    assert_eq!(int(&doc, &["selectable"]), 0);
    assert!(actions.is_symlink());
    w.pristine();
}

#[test]
fn disjoint_storage_buckets_exclude_links_and_count_physical_blocks_once() {
    let w = World::new();
    w.run(&["projects", "add", "."], &[0]);
    w.run(&["init"], &[0]);
    w.run(&["save", "--files"], &[0]);
    w.run(
        &["action", "start", "--root", w.tree.to_str().unwrap()],
        &[0],
    );
    let parent = w.base.join("external");
    let target = parent.join("task-1");
    fs::create_dir_all(&target).unwrap();
    let marker = target.join(".rustc_info.json");
    fs::write(&marker, "{}").unwrap();
    w.run(&["builds", "add", ".", parent.to_str().unwrap()], &[0]);
    let key = checkpoint_format::sha256_hex(w.main.join(".git").as_os_str().as_encoded_bytes());
    let archive = w
        .base
        .join("state/ckpt")
        .join(format!("output-{}", &key[..24]));
    fs::DirBuilder::new().mode(0o700).create(&archive).unwrap();
    let output = archive.join("compressed");
    fs::write(&output, [42; 8192]).unwrap();
    let shared = archive.join("shared");
    fs::write(&shared, [42; 16384]).unwrap();
    fs::hard_link(&shared, archive.join("other")).unwrap();
    symlink(&w.tree, archive.join("link")).unwrap();
    let before = snapshot(&w.base);
    let doc = w.run(&["cleanup", "space"], &[0, 3]);
    let v = volume(&doc);
    assert_eq!(
        int(v, &["categories", "external_builds"]),
        allocated(&marker)
    );
    assert_eq!(int(v, &["categories", "archives"]), allocated(&output));
    let mut total = 0;
    for name in [
        "action_history",
        "worktrees",
        "checkpoints",
        "external_builds",
        "archives",
    ] {
        let amount = int(v, &["categories", name]);
        assert!(amount > 0, "{doc:?}");
        total += amount;
    }
    assert_eq!(int(v, &["allocated_bytes"]), total);
    assert!(!format!("{doc:?}").contains("selection"));
    assert_eq!(snapshot(&w.base), before);
}

#[test]
fn rescue_cost_is_charged_now_and_quarantine_is_never_counted_as_new_savings() {
    let w = World::new();
    w.drafts();
    w.run(&["projects", "add", "."], &[0]);
    let row = w.only();
    let args = ["cleanup", "space", "--idle", "0s"];
    let doc = w.run(&args, &[0, 3]);
    let v = volume(&doc);
    if reason(&row, "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        assert_eq!(int(&doc, &["selectable"]), 0);
        return;
    }
    let cost = int(&row, &["evidence", "rescue_bytes"]);
    assert!(cost > 0);
    assert_eq!(int(&doc, &["handoff_required"]), 1);
    assert_eq!(
        int(v, &["estimated_net_now_bytes"]),
        int(&row, &["evidence", "output_bytes"]) - cost
    );
    assert_eq!(
        int(v, &["estimated_net_after_purge_bytes"]),
        int(v, &["categories", "worktrees"]) - cost
    );
    assert_eq!(get(v, &["initial_save_unpriced"]), &true.into());
    w.run(&argv(&row, "apply_argv")[1..], &[0]);
    let after = w.run(&args, &[0, 3]);
    let v = volume(&after);
    assert!(int(v, &["categories", "quarantines"]) > 0, "{after:?}");
    assert!(int(v, &["categories", "checkpoints"]) > 0);
    assert_eq!(int(v, &["recorded_rescue_logical_bytes"]), cost);
    assert_eq!(int(v, &["estimated_net_after_purge_bytes"]), 0);
    assert_eq!(int(&after, &["selectable"]), 0);
}

#[test]
fn proposed_batch_uses_the_same_members_as_review_and_excludes_drafts() {
    let w = World::new();
    w.drafts();
    git(&w.main, &["worktree", "add", "-q", "--detach", "../clean"]);
    w.run(&["projects", "add", "."], &[0]);
    let plan = w.plan();
    let clean = array(&plan, "worktrees")
        .iter()
        .find(|r| Path::new(text(r, &["path"])).ends_with("clean"))
        .unwrap();
    if reason(clean, "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    let doc = w.run(&["cleanup", "space", "--idle", "0s"], &[0]);
    let v = volume(&doc);
    let cost = int(clean, &["evidence", "rescue_bytes"]);
    assert_eq!(int(&doc, &["selectable"]), 2);
    assert_eq!(int(&doc, &["batch", "count"]), 1, "{doc:?}");
    assert_eq!(int(&doc, &["batch", "handoff_required"]), 1);
    assert_eq!(int(v, &["batch", "estimated_net_now_bytes"]), -cost);
    assert_eq!(
        int(v, &["batch", "estimated_net_after_purge_bytes"]),
        int(clean, &["evidence", "allocated_bytes"]) - cost
    );
    assert!(int(v, &["rescue_cost_logical_bytes"]) > cost);
    w.pristine();
}

#[test]
fn excessive_depth_withholds_the_entire_failed_root() {
    let w = World::new();
    w.run(&["projects", "add", "."], &[0]);
    let folder = w.base.join("state/ckpt/actions");
    fs::DirBuilder::new().mode(0o700).create(&folder).unwrap();
    fs::write(folder.join("first"), [42; 8192]).unwrap();
    fs::create_dir_all(folder.join("sub/".repeat(129))).unwrap();
    let doc = w.run(&["cleanup", "space"], &[3]);
    assert!(array(&doc, "issues").contains(&"action_history".into()));
    let v = volume(&doc);
    assert_eq!(
        int(v, &["allocated_bytes"]),
        int(v, &["categories", "worktrees"])
    );
    assert!(int(v, &["available_bytes"]) > 0);
}

#[test]
fn interrupted_reclaim_does_not_silently_disappear_from_storage() {
    let w = World::new();
    w.run(&["projects", "add", "."], &[0]);
    let row = w.only();
    if reason(&row, "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    w.run(&argv(&row, "apply_argv")[1..], &[0]);
    let history = w.run(&["cleanup", "history"], &[0]);
    let id = text(&array(&history, "receipts")[0], &["workspace_id"]);
    let file = w
        .main
        .join(".checkpoints/workspaces")
        .join(format!("{id}.json"));
    let mut record = checkpoint_format::parse_json_bytes(&fs::read(&file).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    record.set("state", "reclaiming".into());
    fs::write(
        &file,
        checkpoint_format::canonical_bytes(&record.into()).unwrap(),
    )
    .unwrap();
    let before = snapshot(&w.base);
    let doc = w.run(&["cleanup", "space"], &[3]);
    assert!(
        array(&doc, "issues").contains(&"worktrees".into()),
        "{doc:?}"
    );
    assert_eq!(int(&doc, &["selectable"]), 0);
    assert_eq!(snapshot(&w.base), before);
}

fn can_price(w: &World) -> bool {
    if reason(&w.only(), "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return false;
    }
    true
}

#[test]
fn batch_prices_only_distinct_missing_content_even_with_equal_file_lengths() {
    let w = World::new();
    w.run(&["projects", "add", "."], &[0]);
    if !can_price(&w) {
        return;
    }
    let old_len = fs::metadata(w.tree.join("tracked")).unwrap().len() as i64;
    let common = fs::metadata(w.tree.join(".gitignore")).unwrap().len() as i64;
    // The topic checkout has the original bytes, while two others have a
    // different file with exactly the same path and length.
    fs::write(w.main.join("tracked"), "next\n").unwrap();
    git(&w.main, &["commit", "-qam", "new bytes"]);
    git(&w.main, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    for path in ["../second", "../third"] {
        git(&w.main, &["worktree", "add", "-q", "--detach", path]);
    }
    let args = ["cleanup", "space", "--idle", "0s"];
    let before = snapshot(&w.base);
    let cost = w.run(&args, &[0]);
    assert_eq!(int(&cost, &["batch", "count"]), 3);
    let b = get(volume(&cost), &["batch"]);
    assert_eq!(
        int(b, &["rescue_cost_logical_bytes"]),
        3 * (common + old_len)
    );
    let d = get(b, &["dedup"]);
    assert_eq!(text(d, &["status"]), "complete");
    assert_eq!(int(d, &["distinct_payload_bytes"]), common + 2 * old_len);
    assert_eq!(int(d, &["reused_in_batch_bytes"]), 2 * common + old_len);
    assert_eq!(int(d, &["reused_from_store_bytes"]), 0);
    assert_eq!(int(d, &["incremental_payload_bytes"]), common + 2 * old_len);
    assert_eq!(snapshot(&w.base), before);

    // Saving the primary now leaves one file to charge. No checkpoint
    // manifest costs, hash values or permission to act enter the report.
    w.run(&["init"], &[0]);
    w.run(&["save", "--files"], &[0]);
    let before = snapshot(&w.base);
    let warm = w.run(&args, &[0]);
    let b = get(volume(&warm), &["batch"]);
    let d = get(b, &["dedup"]);
    assert_eq!(int(d, &["incremental_payload_bytes"]), old_len);
    assert_eq!(int(d, &["reused_from_store_bytes"]), common + old_len);
    assert_eq!(int(d, &["estimated_net_now_bytes"]), -old_len);
    assert_eq!(
        int(d, &["estimated_net_after_purge_bytes"]),
        int(b, &["after_purge_additional_bytes"]) - old_len
    );
    assert!(!format!("{warm:?}").contains(&checkpoint_format::sha256_hex(b"base\n")));
    assert_eq!(snapshot(&w.base), before);
}

#[test]
fn duplicate_payload_in_different_stores_costs_space_in_each() {
    let a = World::new();
    let b = World::new();
    a.run(&["projects", "add", ".", b.main.to_str().unwrap()], &[0]);
    let plan = a.plan();
    if array(&plan, "worktrees")
        .iter()
        .any(|row| reason(row, "stale/process-unreadable"))
    {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    let doc = a.run(&["cleanup", "space", "--idle", "0s"], &[0]);
    assert_eq!(int(&doc, &["batch", "count"]), 2);
    let batch = get(volume(&doc), &["batch"]);
    let d = get(batch, &["dedup"]);
    assert_eq!(int(d, &["reused_in_batch_bytes"]), 0);
    assert_eq!(
        int(d, &["incremental_payload_bytes"]),
        int(batch, &["rescue_cost_logical_bytes"])
    );
}

#[test]
fn corrupt_occupant_withholds_the_batch_discount_but_keeps_full_copy_costs() {
    let w = World::new();
    w.run(&["projects", "add", "."], &[0]);
    if !can_price(&w) {
        return;
    }
    w.run(&["init"], &[0]);
    let hash = checkpoint_format::sha256_hex(b"base\n");
    let shard = w.main.join(".checkpoints/objects").join(&hash[..2]);
    fs::create_dir_all(&shard).unwrap();
    fs::write(shard.join(&hash), "fake\n").unwrap();
    let before = snapshot(&w.base);
    let doc = w.run(&["cleanup", "space", "--idle", "0s"], &[3]);
    assert!(
        array(&doc, "issues").contains(&"batch_dedup".into()),
        "{doc:?}"
    );
    let b = get(volume(&doc), &["batch"]);
    assert!(int(b, &["rescue_cost_logical_bytes"]) > 0);
    assert_eq!(text(b, &["dedup", "status"]), "unavailable");
    assert!(!format!("{b:?}").contains("incremental_payload_bytes"));
    assert_eq!(snapshot(&w.base), before);
}
