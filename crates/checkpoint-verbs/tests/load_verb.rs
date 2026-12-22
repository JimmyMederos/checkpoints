//! `load` PUTS THE FILES BACK — composition proofs. Pins:
//! three-direction restore, rescue independently loadable back, dry-run
//! honesty, one ceremony on either path, pointer-only says so,
//! pruned-tip cannot-tell AND the pointer still moves, stale tip refuses
//! BEFORE the tree is touched, idempotent re-load.

mod common;
#[path = "wave3_malformed_heads.rs"]
mod wave3_malformed_heads;

use std::path::Path;

use checkpoint_reconcile::announce::{Announcement, OverwriteRow, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_verbs::load::{load_save_file, load_sentence};

use common::*;

const THRESHOLDS: checkpoint_reconcile::announce::DeleteThresholds = DEFAULT_DELETE_THRESHOLDS;

struct LoadWorld {
    base: TempDir,
    store: StoreFixture,
    project: PathBuf,
}

/// One snapshot at "main": a.txt + sub/b.txt. The working tree then
/// diverges (a.txt edited, extra.txt added) and load must pull it back.
fn load_world() -> LoadWorld {
    let base = TempDir::new("load");
    let project = base.0.join("project");
    seed_tree(
        &project,
        &[
            FileRow::File("a.txt", b"alpha\n"),
            FileRow::File("sub/b.txt", b"beta\n"),
        ],
    );
    let store = open_store(&base.0);
    let record = capture_files(&store, &project);
    name_head(&store, "main", &record);
    set_current(&store, "main");
    // Diverge the tree AFTER the save.
    write_file(&project.join("a.txt"), b"CHANGED\n");
    write_file(&project.join("extra.txt"), b"extra\n");
    LoadWorld {
        base,
        store,
        project,
    }
}

fn load(
    world: &LoadWorld,
    name: &str,
    yes: bool,
    dry_run: bool,
) -> Result<checkpoint_verbs::load::LoadOutcome, checkpoint_format::CheckpointError> {
    // confirm_unusual=true throughout: the diverged tree deletes a file
    // no checkpoint ever held (extra.txt), which is exactly the
    // never-captured escalation an earlier review pinned.
    load_save_file(
        &world.store.publisher,
        epoch_ms,
        name,
        Some(&world.project),
        None,
        yes,
        true,
        false,
        dry_run,
        THRESHOLDS,
    )
}

#[test]
fn load_restores_the_files_in_all_three_directions_and_moves_the_pointer() {
    let w = load_world();
    let out = load(&w, "main", true, false).unwrap();
    assert_eq!(std::fs::read(w.project.join("a.txt")).unwrap(), b"alpha\n");
    assert_eq!(
        std::fs::read(w.project.join("sub/b.txt")).unwrap(),
        b"beta\n"
    );
    assert!(
        !w.project.join("extra.txt").exists(),
        "extra file must be deleted"
    );
    assert_eq!(out.deleted, vec!["extra.txt".to_string()]);
    assert_eq!(current_name(&w.store).as_deref(), Some("main"));
    assert!(out.rescue_ref.is_some(), "rescue minted before any effect");
    assert!(
        out.lines[0].starts_with("rescued the pre-load tree as checkpoint pre-load-"),
        "the outcome NAMES the rescue first: {:?}",
        out.lines
    );
}

#[test]
fn the_rescue_is_a_head_you_can_load_back() {
    let w = load_world();
    load(&w, "main", true, false).unwrap();
    let rescues = rescue_heads(&w.store, "load");
    assert_eq!(rescues.len(), 1);
    // The displaced tree comes back byte-for-byte in a DIFFERENT root.
    let back_root = w.base.0.join("recovered");
    std::fs::create_dir_all(&back_root).unwrap();
    name_head(
        &w.store,
        "rescue-named",
        &head_checkpoint_id(&read_head(&w.store, &rescues[0])),
    );
    let _out = load_save_file(
        &w.store.publisher,
        epoch_ms,
        "rescue-named",
        Some(&back_root),
        None,
        true,
        false,
        true, // cross-root: the rescue was captured from another directory
        false,
        THRESHOLDS,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(back_root.join("a.txt")).unwrap(),
        b"CHANGED\n"
    );
    assert_eq!(
        std::fs::read(back_root.join("extra.txt")).unwrap(),
        b"extra\n"
    );
}

#[test]
fn dry_run_changes_nothing_at_all() {
    let w = load_world();
    let out = load(&w, "main", true, true).unwrap();
    assert!(out.dry_run);
    assert!(out.lines[0].contains("would load \"main\""));
    assert!(
        out.lines
            .iter()
            .any(|l| l.contains("DELETE 1 file(s)") && l.contains("extra.txt"))
            || out.lines.iter().any(|l| l.contains("delete extra.txt"))
    );
    assert_eq!(
        std::fs::read(w.project.join("a.txt")).unwrap(),
        b"CHANGED\n"
    );
    assert!(w.project.join("extra.txt").exists());
    assert!(
        rescue_heads(&w.store, "load").is_empty(),
        "no rescue minted on a dry run"
    );
}

#[test]
fn without_yes_load_refuses_with_the_full_sentence_and_touches_nothing() {
    let w = load_world();
    let err = load(&w, "main", false, false).unwrap_err();
    assert_eq!(err.code, "ceremony/confirmation-required");
    assert!(err.message.contains("RESTORES YOUR FILES"));
    assert!(err.message.contains("will be DELETED"));
    assert!(err
        .message
        .contains("rescued onto its own head BEFORE anything is deleted"));
    assert_eq!(
        std::fs::read(w.project.join("a.txt")).unwrap(),
        b"CHANGED\n"
    );
    assert!(w.project.join("extra.txt").exists());
    assert!(rescue_heads(&w.store, "load").is_empty());
    // The consequence is the FULL machine contract.
    let consequence = match err.detail.get("consequence") {
        Some(checkpoint_format::JsonValue::Object(c)) => c.clone(),
        other => panic!("no consequence object: {other:?}"),
    };
    for key in [
        "verb",
        "sentence",
        "head",
        "from",
        "destructive",
        "root",
        "announcement",
        "assessment",
    ] {
        assert!(consequence.get(key).is_some(), "consequence missing {key}");
    }
    assert_eq!(
        consequence.get("head"),
        Some(&checkpoint_format::JsonValue::Str("main".to_string()))
    );
    let announcement = match consequence.get("announcement") {
        Some(checkpoint_format::JsonValue::Object(a)) => a.clone(),
        other => panic!("no announcement object: {other:?}"),
    };
    // MACHINE KEYS (pinned announcement fields).
    for key in [
        "count",
        "total_bytes",
        "targets",
        "top_paths",
        "overwrite_count",
        "overwrite_bytes",
        "overwrite_top_paths",
        "create_count",
        "relink_count",
        "verified_count",
        "mode_change_count",
        "mode_changes",
    ] {
        assert!(
            announcement.get(key).is_some(),
            "announcement missing pinned key {key}"
        );
    }
    let targets = match announcement.get("targets") {
        Some(checkpoint_format::JsonValue::Array(rows)) => rows.clone(),
        other => panic!("no targets array: {other:?}"),
    };
    assert_eq!(targets.len(), 1);
    assert!(format!("{targets:?}").contains("extra.txt"));
}

#[test]
fn the_returned_rescue_head_is_the_independently_loadable_one() {
    let w = load_world();
    let out = load(&w, "main", true, false).unwrap();
    // The outcome NAMES the rescue head — no scanning.
    let rescue_head = out
        .rescue_head
        .expect("executor returns the rescue head name");
    assert!(rescue_head.starts_with("pre-load-"), "{rescue_head}");
    // And THAT EXACT HEAD restores the displaced tree byte-for-byte.
    let back_root = w.base.0.join("recovered");
    std::fs::create_dir_all(&back_root).unwrap();
    let back = load_save_file(
        &w.store.publisher,
        epoch_ms,
        &rescue_head,
        Some(&back_root),
        None,
        true,
        true,
        true,
        false,
        THRESHOLDS,
    )
    .unwrap_or_else(|e| {
        panic!(
            "loading returned head {rescue_head} failed: {} {}",
            e.code, e.message
        )
    });
    assert_eq!(back.files_state, "restored");
    assert_eq!(
        std::fs::read(back_root.join("a.txt")).unwrap(),
        b"CHANGED\n"
    );
    assert_eq!(
        std::fs::read(back_root.join("extra.txt")).unwrap(),
        b"extra\n"
    );
}

#[test]
fn an_unfinished_restore_blocks_a_load_before_any_rescue() {
    let w = load_world();
    let control = w.store.store_root.join("restore");
    std::fs::create_dir_all(&control).unwrap();
    let intent = checkpoint_reconcile::describe::RestoreIntent {
        phase: checkpoint_reconcile::describe::RestorePhase::Writing,
        root: w.project.display().to_string(),
        root_id: "whatever".to_string(),
        rescue_ref: "pre-load-x".to_string(),
        rescue_head: None,
        announced: checkpoint_reconcile::describe::AnnouncedTotals {
            count: 0,
            total_bytes: 0,
            overwrite_count: 0,
            overwrite_bytes: 0,
        },
        confirmed_unusual: false,
        unusual_reasons: vec![],
        planned_deletes: vec![],
        planned_writes: vec![],
        plan_digest: None,
        started_at: "t".into(),
        finished_at: None,
        lineage: None,
    };
    checkpoint_reconcile::describe::record_intent(&control, &intent).unwrap();
    let before = rescue_heads(&w.store, "load");
    let err = load(&w, "main", true, false).unwrap_err();
    assert_eq!(err.code, "restore/incomplete-restore-present");
    assert_eq!(
        rescue_heads(&w.store, "load"),
        before,
        "no rescue over an unfinished restore"
    );
}

#[test]
fn a_swapped_root_after_acquisition_refuses_before_any_effect() {
    // THE DETERMINISTIC SWAP PIN: exact refusal, no
    // rescue minted, no intent written, BOTH trees byte-unchanged.
    use checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS;
    use checkpoint_reconcile::execute::{confirm_plan, execute_restore};
    let base = TempDir::new("swap");
    let project = base.0.join("project");
    seed_tree(
        &project,
        &[
            FileRow::File("a.txt", b"alpha\n"),
            FileRow::File("doomed.txt", b"bye\n"),
        ],
    );
    let store = open_store(&base.0);
    let record = capture_files(&store, &project);
    name_head(&store, "main", &record);
    set_current(&store, "main");

    // Acquire BEFORE planning; observe through ITS doors.
    let resolved = checkpoint_capture::walk::lexical_resolve(&project);
    let authority = open_authority_pub(&resolved);
    write_file(&project.join("extra.txt"), b"extra\n");
    let payload = files_lane_payload(&store, &record);
    let planned = checkpoint_verbs::plan::build_restore_plan(
        &store.publisher,
        &payload,
        &resolved,
        &authority,
        Some(&store.store_root),
        vec![],
        None,
        false,
    )
    .unwrap();

    // A sentinel in the ORIGINAL tree renames away with it.
    write_file(&project.join("original-sentinel.txt"), b"original");
    let displaced = base.0.join("displaced-tree");
    std::fs::rename(&project, &displaced).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    seed_tree(
        &project,
        &[
            FileRow::File("a.txt", b"alpha\n"),
            FileRow::File("doomed.txt", b"bye\n"),
        ],
    );
    std::fs::write(project.join("replacement-sentinel.txt"), b"replacement").unwrap();

    let captured = checkpoint_verbs::plan::captured_paths(&store.publisher).unwrap();
    let token = confirm_plan(
        &authority,
        &planned.plan,
        Some(&captured),
        DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .expect("consent binds plan identity; the BINDING is checked at effects");
    let err = execute_restore(
        &authority,
        &planned.plan,
        &FixtureControl::new(store.store_root.join("restore")).args(false),
        Some(&token),
        Some(&checkpoint_verbs::StoreRescue {
            store_root: store.store_root.clone(),
            basis: "load".into(),
            floor_paths: vec![],
            ignore: None,
        }),
        None,
        Some(&captured),
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    // THE EXACT REFUSAL — revalidation caught the replacement.
    assert_eq!(err.code, "restore/root-identity-changed");
    // NO RESCUE was minted over either tree.
    assert!(
        rescue_heads(&store, "load").is_empty(),
        "a swapped-root run must never reach the rescue"
    );
    // NO durable intent was written.
    assert!(!store
        .store_root
        .join("restore/restore-intent.json")
        .exists());
    // NEITHER tree was touched.
    assert_eq!(
        std::fs::read(project.join("replacement-sentinel.txt")).unwrap(),
        b"replacement"
    );
    assert_eq!(
        std::fs::read(displaced.join("original-sentinel.txt")).unwrap(),
        b"original"
    );
}

pub fn open_authority_pub(root: &Path) -> checkpoint_reconcile::LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    checkpoint_reconcile::LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

pub fn files_lane_payload(store: &StoreFixture, record_id: &str) -> checkpoint_format::JsonValue {
    use checkpoint_history::lanes::{read_manifest, FILES_LANE};
    use checkpoint_history::records::RecordStoreReader;
    let id = checkpoint_format::RecordId::new(record_id).unwrap();
    let record = RecordStoreReader::new(&store.publisher.paths().records_dir)
        .read(&id)
        .unwrap();
    let blobs = checkpoint_cas::BlobReader::new(store.publisher.paths());
    read_manifest(
        &blobs,
        &checkpoint_history::lanes::LaneRegistryReader::engine_lanes(),
        &record,
        FILES_LANE,
    )
    .map_err(|e| panic!("files lane: {e}"))
    .unwrap()
}

#[test]
fn no_files_lane_moves_the_pointer_and_says_the_tree_was_not_touched() {
    let base = TempDir::new("load-absent");
    let project = base.0.join("project");
    seed_tree(&project, &[FileRow::File("a.txt", b"keep\n")]);
    let store = open_store(&base.0);
    let record = capture_without_files(&store);
    name_head(&store, "env-only", &record);
    name_head(&store, "start", &record);
    set_current(&store, "start");
    let out = load_save_file(
        &store.publisher,
        epoch_ms,
        "env-only",
        Some(&project),
        None,
        true, // pointer-only path takes the POINTER verb's own ceremony
        false,
        false,
        false,
        THRESHOLDS,
    )
    .unwrap();
    assert_eq!(out.files_state, "absent");
    let notice = out.notices.first().expect("pointer-only says why");
    assert_eq!(notice.code, "load/files-absent");
    assert!(notice.message.contains("carries no files lane"));
    assert_eq!(
        current_name(&store).as_deref(),
        Some("env-only"),
        "pointer moved"
    );
    assert_eq!(
        std::fs::read(project.join("a.txt")).unwrap(),
        b"keep\n",
        "tree untouched"
    );
}

#[test]
fn a_pruned_tip_is_cannot_tell_and_the_pointer_still_moves() {
    let base = TempDir::new("load-pruned");
    let project = base.0.join("project");
    seed_tree(&project, &[FileRow::File("a.txt", b"keep\n")]);
    let store = open_store(&base.0);
    let files_record = capture_files(&store, &project);
    name_head(&store, "gone", &files_record);
    name_head(&store, "start", &files_record);
    set_current(&store, "start");
    // COLLECT the tip's bytes: remove the record file from the store.
    let rec_path = store
        .store_root
        .join("records")
        .join(format!("{files_record}.json"));
    let removed = std::fs::remove_file(&rec_path).or_else(|_| {
        std::fs::remove_file(store.store_root.join("records").join(files_record.clone()))
    });
    if removed.is_err() {
        // records dir layout differs; find it.
        let hit = find_file(&store.store_root.join("records"), &files_record)
            .expect("record file to prune");
        std::fs::remove_file(hit).unwrap();
    }
    let out = load_save_file(
        &store.publisher,
        epoch_ms,
        "gone",
        Some(&project),
        None,
        true,
        false,
        false,
        false,
        THRESHOLDS,
    )
    .unwrap();
    assert_eq!(out.files_state, "cannot-tell");
    assert_eq!(out.notices[0].code, "load/files-cannot-tell");
    assert!(out.notices[0].message.contains("UNKNOWABLE"));
    assert_eq!(
        current_name(&store).as_deref(),
        Some("gone"),
        "pointer moved anyway"
    );
    assert_eq!(std::fs::read(project.join("a.txt")).unwrap(), b"keep\n");
}

fn find_file(dir: &Path, needle: &str) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).ok()?.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p
                .file_name()
                .is_some_and(|n| n.to_string_lossy().contains(needle))
            {
                return Some(p);
            }
        }
    }
    None
}

use std::path::PathBuf;

#[test]
fn stale_expect_tip_refuses_before_the_tree_is_touched() {
    let w = load_world();
    // A REAL record the head is NOT at (the diverged tree, re-captured):
    // resolve succeeds, the pin comparison refuses.
    let other = capture_files(&w.store, &w.project);
    let err = load_save_file(
        &w.store.publisher,
        epoch_ms,
        "main",
        Some(&w.project),
        Some(&other[..8]),
        true,
        true,
        false,
        false,
        THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "head/tip-moved");
    assert_eq!(
        std::fs::read(w.project.join("a.txt")).unwrap(),
        b"CHANGED\n"
    );
    assert!(w.project.join("extra.txt").exists());
    assert_eq!(current_name(&w.store).as_deref(), Some("main"));
}

#[test]
fn re_running_load_is_idempotent() {
    let w = load_world();
    load(&w, "main", true, false).unwrap();
    let second = load(&w, "main", true, false).unwrap();
    assert!(second.deleted.is_empty(), "nothing left to delete");
    assert!(second.written.is_empty(), "nothing left to write");
    // Every path verified on the second run.
    let manifest_paths = ["a.txt", "sub/b.txt"];
    for rel in manifest_paths {
        assert!(
            second.verified.contains(&rel.to_string()),
            "{rel} must verify"
        );
    }
}

#[test]
fn load_sentence_carries_both_halves_byte_for_byte_shape() {
    let announcement = Announcement {
        mode_changes: vec![],
        root: String::new(),
        deletes: Vec::new(),
        overwrites: vec![OverwriteRow {
            path: "changed.txt".to_string(),
            bytes_at_risk: 7,
            new_size: Some(9),
            is_link: false,
        }],
        creates: Vec::new(),
        relinks: Vec::new(),
        verified_count: 0,
        emptied_dirs: Vec::new(),
        kept_dirs: Vec::new(),
        gone_deletes: Vec::new(),
        escaped_deletes: Vec::new(),
        boundary_escaped_deletes: Vec::new(),
        directory_collisions: Vec::new(),
        cannot_tell_deletes: Vec::new(),
        orphan_staging: Vec::new(),
        protected_by_boundary: Vec::new(),
        inert_by_boundary: Vec::new(),
        blocked_writes: Vec::new(),
        write_refused: Vec::new(),
        root_override: None,
        left_by_current_ignore: 0,
        replaces_ignored: vec![],
    };
    let sentence = load_sentence("main", Some("old"), Path::new("/tmp/tree"), &announcement);
    assert!(sentence.starts_with(
        "Loading save file \"main\" (you are leaving \"old\", which keeps its own line)."
    ));
    assert!(sentence.contains("RESTORES YOUR FILES"));
    assert!(sentence.contains("0 file(s) will be DELETED (0 bytes)"));
    assert!(sentence.contains("1 written (1 of them OVERWRITING 7 bytes"));
}

/// A load that only moves the pointer adds to the journal like any other, so
/// it passes on that the journal is damaged, before its own notice.
#[test]
fn a_pointer_only_load_says_that_the_journal_is_damaged() {
    let base = TempDir::new("load-pointer-damage");
    let project = base.0.join("project");
    seed_tree(&project, &[FileRow::File("kept.txt", b"kept\n")]);
    let store = open_store(&base.0);
    let record = capture_without_files(&store);
    name_head(&store, "empty", &record);
    write_file(&store.store_root.join("journal.jsonl"), b"{torn\n");
    let world = LoadWorld {
        base,
        store,
        project,
    };
    let outcome = load(&world, "empty", true, false).unwrap();
    let codes: Vec<_> = outcome.notices.iter().map(|n| n.code.as_str()).collect();
    assert_eq!(codes, ["journal/damaged-line", "load/files-absent"]);
}

/// A world whose checkpoint carries a STATE lane declaring a floor inside
/// the project root, then diverged so a load WOULD plan deletions.
fn load_world_with_state() -> (LoadWorld, String) {
    let base = TempDir::new("load-state");
    let project = base.0.join("project");
    seed_tree(
        &project,
        &[
            FileRow::File("a.txt", b"alpha\n"),
            FileRow::File(".state/messages.jsonl", b"one\n"),
        ],
    );
    let store = open_store(&base.0);
    let record = capture_files_and_state(&store, &project, &project.join(".state/messages.jsonl"));
    name_head(&store, "main", &record);
    set_current(&store, "main");
    write_file(&project.join("extra.txt"), b"extra\n");
    (
        LoadWorld {
            base,
            store,
            project,
        },
        record,
    )
}

#[test]
fn a_healthy_state_lane_still_loads() {
    let (w, _) = load_world_with_state();
    load(&w, "main", true, false).expect("a readable state lane declares its floors and loads");
}

#[test]
fn a_corrupt_state_manifest_refuses_the_load_instead_of_dropping_floors() {
    let (w, record) = load_world_with_state();
    corrupt_state_manifest(&w.store, &record);
    let err = load(&w, "main", true, false).expect_err("floors cannot be derived: must refuse");
    assert_ne!(
        err.code, "lane/absent",
        "unreadable is not absent: {}",
        err.message
    );
    assert!(
        w.project.join("extra.txt").exists(),
        "a refused load touches nothing"
    );
    assert_eq!(
        rescue_heads(&w.store, "load").len(),
        0,
        "no rescue minted either"
    );
}
