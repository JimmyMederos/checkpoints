use super::*;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};

#[path = "../../tests/common/mod.rs"]
mod common;
use common::*;

const ALL: &[&str] = &["src/a.mjs", "src/b.mjs", "src/c.mjs"];

fn ids(w: &TwoLineWorld) -> (String, String) {
    (
        head_checkpoint_id(&read_head(&w.store, "side")),
        head_checkpoint_id(&read_head(&w.store, "main")),
    )
}

fn undo(
    w: &TwoLineWorld,
    paths: &[&str],
    approval: Option<&str>,
) -> Result<Review, CheckpointError> {
    let (before, after) = ids(w);
    reverse(
        &w.store.store_root,
        &w.project_main,
        &before,
        &after,
        paths,
        approval,
    )
}

#[test]
fn reverse_and_redo_all_three_kinds_with_a_scoped_rescue() {
    let w = two_line_world();
    let root = &w.project_main;
    let (before, after) = ids(&w);
    fs::write(root.join("readme.md"), b"later unrelated edit").unwrap();
    fs::write(root.join("src/.env"), b"not in any action").unwrap();
    let review = undo(&w, &[], None).unwrap();
    assert_eq!(
        review
            .rows
            .iter()
            .map(|r| (r.path.as_str(), r.change, r.state))
            .collect::<Vec<_>>(),
        [
            ("src/a.mjs", "modified", "ready"),
            ("src/b.mjs", "created", "ready"),
            ("src/c.mjs", "deleted", "ready")
        ]
    );
    assert!(!review.applied);
    assert!(rescue_heads(&w.store, "action").is_empty());
    // The overview has not measured an explicit selection.
    assert!(undo(&w, ALL, Some(&review.selection)).is_err());
    let review = undo(&w, ALL, None).unwrap();
    assert!(undo(&w, ALL, Some(&review.selection)).unwrap().applied);
    assert_eq!(fs::read(root.join(ALL[0])).unwrap(), b"SIDE-A\n");
    assert!(!root.join(ALL[1]).exists());
    assert_eq!(fs::read(root.join(ALL[2])).unwrap(), b"C-ONLY-IN-SIDE\n");
    assert!(undo(&w, ALL, None)
        .unwrap()
        .rows
        .iter()
        .all(|r| r.state == "already"));
    let rescues = rescue_heads(&w.store, "action");
    assert_eq!(rescues.len(), 1);
    let rescue = head_checkpoint_id(&read_head(&w.store, &rescues[0]));
    let store = w.store.publisher.paths();
    let saved = Image::read(store, &BlobReader::new(store), &rescue).unwrap();
    assert_eq!(
        saved.tree.scope(),
        Some(
            ALL.iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .as_slice()
        )
    );
    assert_eq!(
        saved
            .tree
            .entries()
            .iter()
            .map(ManifestEntry::path)
            .collect::<Vec<_>>(),
        &ALL[..2]
    );
    let redo =
        |approval: Option<&str>| reverse(&w.store.store_root, root, &after, &before, ALL, approval);
    assert!(redo(Some(&review.selection)).is_err());
    let review = redo(None).unwrap();
    assert!(redo(Some(&review.selection)).unwrap().applied);
    assert_eq!(fs::read(root.join(ALL[0])).unwrap(), b"MAIN-A\n");
    assert_eq!(fs::read(root.join(ALL[1])).unwrap(), b"B-ONLY-IN-MAIN\n");
    assert!(!root.join(ALL[2]).exists());
    assert_eq!(
        fs::read(root.join("readme.md")).unwrap(),
        b"later unrelated edit"
    );
    assert_eq!(
        fs::read(root.join("src/.env")).unwrap(),
        b"not in any action"
    );
}

#[test]
fn incomplete_coverage_and_failed_receipts_stop_even_a_confirmed_removal() {
    let w = two_line_world();
    let (before, after) = ids(&w);
    let root = &w.project_main;
    let review = undo(&w, ALL, None).unwrap();
    let run = || {
        reverse_with(
            &w.store.store_root,
            root,
            &before,
            &after,
            ALL,
            Some(Approval {
                selection: &review.selection,
                confirm_unusual: true,
            }),
            || Err(refuse("test/receipt", "could not publish")),
        )
    };
    assert_eq!(run().unwrap_err().code, "test/receipt");
    // An unreadable third record makes history incomplete. Both action
    // snapshots are still readable, but even a second confirmation must
    // stop before the receipt callback.
    let id = "f".repeat(64);
    let dir = w.store.publisher.paths().records_dir.join(&id[..2]);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{id}.json")), b"bad record").unwrap();
    assert_eq!(run().unwrap_err().code, "action/unsafe");
    assert!(rescue_heads(&w.store, "action").is_empty());
    assert_eq!(fs::read(root.join(ALL[1])).unwrap(), b"B-ONLY-IN-MAIN\n");
}

#[test]
fn one_changed_file_refuses_the_whole_selection_even_with_the_same_length() {
    let w = two_line_world();
    let reviewed = undo(&w, ALL, None).unwrap();
    fs::write(w.project_main.join(ALL[0]), b"EDIT-A\n").unwrap();
    assert!(undo(&w, ALL, Some(&reviewed.selection)).is_err());
    let current = undo(&w, ALL, None).unwrap();
    assert_eq!(current.rows[0].state, "conflict");
    assert!(undo(&w, ALL, Some(&current.selection)).is_err());
    assert!(rescue_heads(&w.store, "action").is_empty());
    assert_eq!(fs::read(w.project_main.join(ALL[0])).unwrap(), b"EDIT-A\n");
    assert!(w.project_main.join(ALL[1]).exists());
    assert!(!w.project_main.join(ALL[2]).exists());
    let selected = &ALL[1..];
    let subset = undo(&w, selected, None).unwrap();
    assert!(undo(&w, selected, Some(&subset.selection)).unwrap().applied);
    assert_eq!(fs::read(w.project_main.join(ALL[0])).unwrap(), b"EDIT-A\n");
}

#[test]
fn paths_are_exact_and_bound_to_the_approval() {
    let w = two_line_world();
    for bad in ["src", ".", "", "../src/a.mjs", "readme.md", "not-there"] {
        assert!(undo(&w, &[bad], None).is_err());
    }
    assert!(undo(&w, &[ALL[0], ALL[0]], None).is_err());
    let review = undo(&w, &ALL[..1], None).unwrap();
    for paths in [&[][..], ALL, &ALL[1..2]] {
        assert!(undo(&w, paths, Some(&review.selection)).is_err());
    }
    let guard = RestoreGuard::acquire(&w.store.store_root).unwrap();
    assert!(undo(&w, &ALL[..1], Some(&review.selection)).is_err());
    drop(guard);
    assert!(rescue_heads(&w.store, "action").is_empty());
    assert!(
        undo(&w, &ALL[..1], Some(&review.selection))
            .unwrap()
            .applied
    );
    assert!(w.project_main.join(ALL[1]).exists());
    assert!(!w.project_main.join(ALL[2]).exists());
}

#[test]
fn modes_directories_and_links_are_never_assumed_to_match() {
    let w = two_line_world();
    let review = undo(&w, ALL, None).unwrap();
    fs::set_permissions(
        w.project_main.join(ALL[0]),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::remove_file(w.project_main.join(ALL[1])).unwrap();
    symlink("a.mjs", w.project_main.join(ALL[1])).unwrap();
    fs::create_dir(w.project_main.join(ALL[2])).unwrap();
    let changed = undo(&w, ALL, None).unwrap();
    assert_eq!(
        changed.rows.iter().map(|r| r.state).collect::<Vec<_>>(),
        ["conflict", "unsupported", "unsupported"]
    );
    assert!(undo(&w, ALL, Some(&review.selection)).is_err());
    assert!(w.project_main.join(ALL[1]).is_symlink());
    assert!(w.project_main.join(ALL[2]).is_dir());
}

#[test]
fn deleting_one_creation_keeps_its_empty_parent_and_checks_the_redo_blob() {
    let w = two_line_world();
    let root = &w.project_main;
    let path = "new directory/file";
    let before = capture_files(&w.store, root);
    let bytes = &vec![42; checkpoint_cas::pack::PACK_OBJECT_LIMIT as usize + 1][..];
    write_file(&root.join(path), bytes);
    let after = capture_files(&w.store, root);
    let run = |approval: Option<&str>| {
        reverse(
            &w.store.store_root,
            root,
            &before,
            &after,
            &[path],
            approval,
        )
    };
    let review = run(None).unwrap();
    let blob = BlobReader::new(w.store.publisher.paths())
        .path_for(&ContentHash::new(checkpoint_format::sha256_hex(bytes)).unwrap());
    let hidden = w.base.0.join("hidden");
    fs::rename(&blob, &hidden).unwrap();
    assert!(run(Some(&review.selection)).is_err());
    assert_eq!(fs::read(root.join(path)).unwrap(), bytes);
    assert!(rescue_heads(&w.store, "action").is_empty());
    fs::rename(&hidden, &blob).unwrap();
    assert!(run(Some(&review.selection)).unwrap().applied);
    assert!(!root.join(path).exists());
    assert!(root.join("new directory").is_dir());
    let redo = |approval: Option<&str>| {
        reverse(
            &w.store.store_root,
            root,
            &after,
            &before,
            &[path],
            approval,
        )
    };
    let review = redo(None).unwrap();
    assert!(redo(Some(&review.selection)).unwrap().applied);
    assert_eq!(fs::read(root.join(path)).unwrap(), bytes);
}

#[test]
fn changing_an_exclusion_or_linking_a_file_invalidates_approval() {
    let w = two_line_world();
    let review = undo(&w, ALL, None).unwrap();
    let nested = w.project_main.join("src/.git");
    fs::create_dir(&nested).unwrap();
    assert!(undo(&w, ALL, None)
        .unwrap()
        .rows
        .iter()
        .all(|r| r.state == "unsupported"));
    fs::remove_dir(nested).unwrap();
    let ignore = w.project_main.join(".ckptignore");
    fs::write(&ignore, "src/a.mjs\n").unwrap();
    assert!(undo(&w, ALL, Some(&review.selection)).is_err());
    assert_eq!(undo(&w, ALL, None).unwrap().rows[0].state, "unsupported");
    fs::remove_file(ignore).unwrap();
    fs::hard_link(w.project_main.join(ALL[1]), w.project_main.join("alias")).unwrap();
    assert!(undo(&w, ALL, Some(&review.selection)).is_err());
    assert_eq!(undo(&w, ALL, None).unwrap().rows[1].state, "unsupported");
    assert!(rescue_heads(&w.store, "action").is_empty());
}

#[test]
fn a_late_edit_or_directory_swap_does_not_publish_unapproved_bytes() {
    let w = two_line_world();
    let store = w.store.publisher.paths();
    let blobs = BlobReader::new(store);
    let (_, after_id) = ids(&w);
    let after = Image::read(store, &blobs, &after_id).unwrap();
    let original = after
        .tree
        .entries()
        .iter()
        .find(|e| e.path() == ALL[0])
        .unwrap();
    let rescue = CheckedRescue {
        selectors: vec![ALL[0].to_string()],
        current: Vec::new(),
        expected: BTreeMap::from([(ALL[0], original)]),
        inner: StoreRescue {
            store_root: store.root.clone(),
            basis: "action".into(),
            floor_paths: Vec::new(),
            ignore: Some(IgnoreSet::explicit(None, vec![".env".to_string()])),
        },
    };
    let path = w.project_main.join(ALL[0]);
    let root = open_authority(&w.project_main).unwrap();
    let check = |unexpected: &[u8]| {
        assert!(rescue.capture_from_authority(&root, &[ALL[0]]).is_err());
        assert!(rescue_heads(&w.store, "action").is_empty());
        let hash = ContentHash::new(checkpoint_format::sha256_hex(unexpected)).unwrap();
        assert!(!blobs.has(&hash).unwrap());
    };
    fs::write(&path, b"later work").unwrap();
    check(b"later work");
    fs::remove_file(&path).unwrap();
    write_file(&path.join("new.txt"), b"late directory");
    write_file(&path.join(".env"), b"private file");
    check(b"late directory");
    check(b"private file");
}

#[test]
fn a_mode_only_change_is_reversible_without_losing_content() {
    let w = two_line_world();
    let root = &w.project_main;
    let file = root.join(ALL[0]);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
    let before = capture_files(&w.store, root);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
    let after = capture_files(&w.store, root);
    let run = |approval: Option<&str>| {
        reverse(
            &w.store.store_root,
            root,
            &before,
            &after,
            &ALL[..1],
            approval,
        )
    };
    let preview = run(None).unwrap();
    assert_eq!(preview.rows[0].state, "ready");
    run(Some(&preview.selection)).unwrap();
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(fs::read(&file).unwrap(), b"MAIN-A\n");
}

#[test]
fn neither_side_of_a_file_directory_exchange_is_a_file_selector() {
    let w = two_line_world();
    let root = &w.project_main;
    let before = capture_files(&w.store, root);
    fs::remove_file(root.join("readme.md")).unwrap();
    write_file(&root.join("readme.md/new"), b"other file");
    let after = capture_files(&w.store, root);
    for path in ["readme.md", "readme.md/new"] {
        let result = reverse(&w.store.store_root, root, &before, &after, &[path], None).unwrap();
        assert_eq!(result.rows[0].state, "unsupported");
    }
}

#[test]
fn changed_mode_is_not_silently_restored_by_an_old_approval() {
    let w = two_line_world();
    let root = &w.project_main;
    let old = undo(&w, &ALL[..1], None).unwrap();
    let original = fs::metadata(root.join(ALL[0]))
        .unwrap()
        .permissions()
        .mode();
    fs::set_permissions(
        root.join(ALL[0]),
        fs::Permissions::from_mode(original ^ 0o100),
    )
    .unwrap();
    assert!(undo(&w, &ALL[..1], Some(&old.selection)).is_err());
    assert!(rescue_heads(&w.store, "action").is_empty());
}
