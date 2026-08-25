//! `load` PUTS THE FILES BACK — composition proofs (GATE4-WAVE3-PLAN.md).
//! Mirrors the frozen JS suite pins (test/checkpoint-load-verb.test.mjs):
//! three-direction restore, rescue independently loadable back, dry-run
//! honesty, one ceremony on either path, pointer-only says so,
//! pruned-tip cannot-tell AND the pointer still moves, stale tip refuses
//! BEFORE the tree is touched, idempotent re-load.

mod common;

use std::path::Path;

use checkpoint_restore::announce::{Announcement, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_verbs::load::{load_save_file, load_sentence};

use common::*;

const THRESHOLDS: checkpoint_restore::announce::DeleteThresholds = DEFAULT_DELETE_THRESHOLDS;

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
    // never-captured escalation the Wave-1 review pinned.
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
        root: String::new(),
        deletes: Vec::new(),
        overwrites: Vec::new(),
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
    };
    let sentence = load_sentence("main", Some("old"), Path::new("/tmp/tree"), &announcement);
    assert!(sentence.starts_with(
        "Loading save file \"main\" (you are leaving \"old\", which keeps its own line)."
    ));
    assert!(sentence.contains("RESTORES YOUR FILES"));
    assert!(sentence.contains("0 file(s) will be DELETED (0 bytes)"));
}
