use super::*;

#[path = "automatic_tests.rs"]
mod automatic;
#[path = "journal_end_tests.rs"]
mod journal_end;

#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::lock::StoreLock;

const FIXED_MS: u64 = 1_787_000_000_000;
const HEAD: &str = "ws-0123456789abcdef";
const WORKSPACE: &str = "workspace-test";

struct Store {
    base: PathBuf,
    root: PathBuf,
}

impl Store {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-workspace-transaction-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let root = base.join("store");
        crate::init_store(&root, "project", "root", || FIXED_MS).unwrap();
        Self { base, root }
    }

    fn head_path(&self) -> PathBuf {
        self.root
            .join("heads")
            .join(checkpoint_format::heads::head_filename(HEAD).unwrap())
    }

    fn head(&self) -> JsonObject {
        checkpoint_format::parse_json_bytes(&std::fs::read(self.head_path()).unwrap())
            .unwrap()
            .as_object()
            .unwrap()
            .clone()
    }

    fn tip(&self) -> Option<String> {
        let head = self.head_path().exists().then(|| self.head())?;
        Some(head.get("checkpoint_id")?.as_str()?.to_owned())
    }

    fn publisher(&self) -> Publisher {
        Publisher::open(&self.root).unwrap()
    }

    fn assert_next_claimant(&self) {
        let mut next = StoreLock::new(&self.root).unwrap();
        next.acquire_waiting("next-workspace-writer", None).unwrap();
        assert!(next.release().unwrap());
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

fn args() -> CheckpointArgs<'static> {
    let payload = JsonValue::Object(JsonObject::from([(
        "entries",
        JsonValue::Array(Vec::new()),
    )]));
    let mut args = CheckpointArgs::new(vec![("files".to_string(), payload)], "fixed");
    args.head = Some(HEAD);
    args
}

fn by_hand(from: Option<&str>) -> WorkspaceSave<'_> {
    WorkspaceSave {
        workspace_id: WORKSPACE,
        automatic: false,
        from,
        still: &|| Ok(()),
    }
}

fn save_tagged(store: &Store, publisher: &Publisher) -> CheckpointReceipt {
    let from = store.tip();
    let receipt = checkpoint_if_changed_and_tag_workspace(
        publisher,
        "project",
        "root",
        || FIXED_MS,
        &args(),
        &by_hand(from.as_deref()),
    )
    .unwrap();
    assert_eq!(
        store.head().get("workspace").and_then(JsonValue::as_str),
        Some(WORKSPACE)
    );
    receipt
}

#[test]
fn unchanged_files_still_drop_an_omitted_known_lane() {
    let store = Store::new("omitted-lane");
    let publisher = store.publisher();
    let mut both = args();
    both.lanes.push(("state".into(), JsonValue::Int(7)));
    let first = checkpoint(&publisher, "project", "root", || FIXED_MS, &both).unwrap();
    assert!(first.record.lanes().unwrap().contains_key("state"));

    // Omitting a known lane changes the prospective record even though the
    // supplied file payload is unchanged. The optimized save must have the
    // same lane membership as an ordinary checkpoint.
    let files = args();
    let second = checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &files).unwrap();
    assert!(!second.unchanged, "dropping a known lane is a real change");
    assert!(!second.record.lanes().unwrap().contains_key("state"));
    assert_ne!(second.record.id(), first.record.id());
    let third = checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &files).unwrap();
    assert!(third.unchanged);
    assert_eq!(third.record.id(), second.record.id());
}

#[cfg(unix)]
#[test]
fn first_save_retains_the_row_after_journal_parent_sync_fails() {
    use checkpoint_fs::directory_sync_test::WritePhase;

    for empty in [false, true] {
        let store = Store::new("retry-first-journal-parent-sync");
        if empty {
            std::fs::File::create(store.root.join(crate::JOURNAL_FILE)).unwrap();
        }
        assert_save_retry_journal(&store, &args(), WritePhase::ParentSync, &[1]);
    }
}

#[cfg(unix)]
#[test]
fn later_save_retry_keeps_the_row_after_journal_parent_sync_fails() {
    use checkpoint_fs::directory_sync_test::WritePhase;

    crate::journal::FORCE_SYNC_APPENDS.set(true);
    for tail in [None, Some(""), Some("{\"seq\":2")] {
        let store = Store::new("retry-existing-journal-parent-sync");
        let changed = later_save(&store);
        if let Some(tail) = tail {
            let path = store.root.join(crate::JOURNAL_FILE);
            let mut bytes = std::fs::read(&path).unwrap();
            if tail.is_empty() {
                assert_eq!(bytes.pop(), Some(b'\n'));
            } else {
                bytes.extend_from_slice(tail.as_bytes());
            }
            std::fs::write(path, bytes).unwrap();
        }
        assert_save_retry_journal(&store, &changed, WritePhase::ParentSync, &[1, 2]);
    }
}

#[cfg(unix)]
#[test]
fn unchanged_save_repairs_an_absent_or_empty_journal_after_write_or_file_sync_failure() {
    use checkpoint_fs::directory_sync_test::WritePhase;

    for phase in [WritePhase::Write, WritePhase::FileSync] {
        for empty in [false, true] {
            let store = Store::new("retry-first-journal-row");
            if empty {
                std::fs::File::create(store.root.join(crate::JOURNAL_FILE)).unwrap();
            }
            assert_save_retry_journal(&store, &args(), phase, &[1]);
        }
    }
}

#[cfg(unix)]
#[test]
fn unchanged_save_repairs_a_later_row_after_write_or_file_sync_failure() {
    use checkpoint_fs::directory_sync_test::WritePhase;

    crate::journal::FORCE_SYNC_APPENDS.set(true);
    for phase in [WritePhase::Write, WritePhase::FileSync] {
        let store = Store::new("retry-later-journal-row");
        let changed = later_save(&store);
        assert_save_retry_journal(&store, &changed, phase, &[1, 2]);
    }
}

#[cfg(unix)]
#[test]
fn unchanged_save_leaves_history_alone_when_another_move_changes_the_head() {
    use checkpoint_fs::directory_sync_test::{with_write_fault, WritePhase};

    let store = Store::new("retry-different-move");
    let changed = later_save(&store);
    let publisher = store.publisher();
    let save = || checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &changed);
    with_write_fault(crate::JOURNAL_FILE, WritePhase::Write, save).unwrap_err();
    let moved = store.head();
    let tip = moved
        .get("checkpoint_id")
        .and_then(JsonValue::as_str)
        .unwrap();
    HeadStore::new(&publisher)
        .with_now_epoch_ms(|| FIXED_MS)
        .move_head(
            HEAD,
            tip,
            &crate::MoveOptions {
                reason: "overwrite",
            },
        )
        .unwrap();

    let retry = save().unwrap();
    assert!(retry.unchanged);
    assert!(retry.notices.iter().any(|notice| {
        notice.get("code").and_then(JsonValue::as_str) == Some("save/journal-repair-uncertain")
    }));
    assert_eq!(CommandJournal::new(&store.root).entries().unwrap().len(), 1);
}

#[cfg(unix)]
fn later_save(store: &Store) -> CheckpointArgs<'static> {
    checkpoint_if_changed(&store.publisher(), "project", "root", || FIXED_MS, &args()).unwrap();
    let mut changed = args();
    changed.lanes.push(("state".into(), JsonValue::Int(7)));
    changed
}

#[cfg(unix)]
fn assert_save_retry_journal(
    store: &Store,
    args: &CheckpointArgs<'_>,
    phase: checkpoint_fs::directory_sync_test::WritePhase,
    expected_seqs: &[i64],
) {
    use checkpoint_fs::directory_sync_test::{with_write_fault, WritePhase};

    let publisher = store.publisher();
    let journal = CommandJournal::new(&store.root);
    let save = || checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, args);
    let error = with_write_fault(crate::JOURNAL_FILE, phase, save).unwrap_err();
    assert_eq!(error.code, "EIO", "{error:?}");
    assert_eq!(
        error.detail.get("path").and_then(JsonValue::as_str),
        Some(crate::JOURNAL_FILE),
    );
    let head = store.head();
    let complete_before_retry = if phase == WritePhase::ParentSync {
        expected_seqs.len()
    } else {
        expected_seqs.len() - 1
    };
    assert_eq!(journal.entries().unwrap().len(), complete_before_retry);
    let retry = save().unwrap();
    assert!(retry.unchanged);
    assert_eq!(store.head(), head);
    let reported_repair = retry.notices.iter().any(|notice| {
        notice.get("code").and_then(JsonValue::as_str) == Some("save/journal-repaired")
    });
    assert_eq!(reported_repair, phase != WritePhase::ParentSync);
    let scan = journal.scan().unwrap();
    assert!(scan.torn.is_none());
    assert!(!scan.unterminated_tail);
    let seqs: Vec<_> = scan
        .rows
        .iter()
        .map(|row| {
            let row = row.as_object().unwrap();
            assert_eq!(
                row.get("command").and_then(JsonValue::as_str),
                Some("checkpoint")
            );
            row.get("seq").and_then(JsonValue::as_int).unwrap()
        })
        .collect();
    assert_eq!(seqs, expected_seqs);
    if phase == WritePhase::ParentSync {
        assert!(error.message.contains("head moved"));
        assert!(error.message.contains("journal row is visible"));
    }
    let bytes = std::fs::read(journal.file()).unwrap();
    assert!(save().unwrap().unchanged);
    assert_eq!(std::fs::read(journal.file()).unwrap(), bytes);
}

#[cfg(unix)]
#[test]
fn an_unchanged_retry_requires_the_head_destination_to_sync() {
    use checkpoint_fs::{directory_sync_test::observe, PlatformRootedDir};
    use std::sync::{Arc, Mutex};

    let store = Store::new("retry-head-sync");
    let publisher = store.publisher();
    checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &args()).unwrap();
    let head_path = store.head_path();
    let before = std::fs::read(&head_path).unwrap();
    let head_id = PlatformRootedDir::open(head_path.parent().unwrap())
        .unwrap()
        .identity();
    let state = Arc::new(Mutex::new((true, 0)));
    let _hook = {
        let state = Arc::clone(&state);
        observe(move |dir| {
            if dir != head_id {
                return Ok(());
            }
            assert_ne!(std::fs::read(&head_path).unwrap(), before, "head renamed");
            let mut state = state.lock().unwrap();
            state.1 += 1;
            if state.0 {
                return Err(std::io::Error::from_raw_os_error(5)); // EIO
            }
            Ok(())
        })
    };
    let mut changed = args();
    changed.lanes.push(("state".into(), JsonValue::Int(7)));
    let save = || checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &changed);

    assert_eq!(save().unwrap_err().code, "EIO");
    let renamed = std::fs::read(store.head_path()).unwrap();
    assert_eq!(*state.lock().unwrap(), (true, 1));

    assert_eq!(save().unwrap_err().code, "EIO");
    assert_eq!(*state.lock().unwrap(), (true, 2));

    state.lock().unwrap().0 = false;
    let receipt = save().unwrap();
    assert!(receipt.unchanged);
    assert_eq!(receipt.head, store.head());
    assert_eq!(std::fs::read(store.head_path()).unwrap(), renamed);
    assert_eq!(*state.lock().unwrap(), (false, 3));
}

#[cfg(target_os = "linux")]
#[test]
fn source_sync_failure_leaves_the_head_durable_for_an_unchanged_retry() {
    use checkpoint_fs::directory_sync_test::observe;
    use checkpoint_fs::StdRootedDir;
    use std::sync::{Arc, Mutex};

    let store = Store::new("head-tmp-sync");
    let publisher = store.publisher();
    let head_path = store.head_path();
    let head_id = StdRootedDir::open(head_path.parent().unwrap())
        .unwrap()
        .identity();
    let tmp_id = StdRootedDir::open(&store.root.join("tmp"))
        .unwrap()
        .identity();
    let syncs = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&syncs);
    let hook = observe(move |dir| {
        if head_path.is_file() {
            if dir == head_id {
                observed.lock().unwrap().push("heads");
            }
            if dir == tmp_id {
                let mut syncs = observed.lock().unwrap();
                if !syncs.contains(&"tmp") {
                    syncs.push("tmp");
                    return Err(std::io::Error::from_raw_os_error(5)); // EIO
                }
            }
        }
        Ok(())
    });
    let save = || checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &args());
    assert_eq!(save().unwrap_err().code, "EIO");
    assert_eq!(*syncs.lock().unwrap(), ["heads", "tmp"]);
    drop(hook);

    let retry = save().unwrap();
    assert!(retry.unchanged);
    assert_eq!(
        store
            .head()
            .get("checkpoint_id")
            .and_then(JsonValue::as_str),
        Some(retry.record.id().as_str())
    );
}

#[test]
fn workspace_composition_tags_written_and_unchanged_receipts_without_rewriting_a_matching_tag() {
    let store = Store::new("idempotent");
    let publisher = store.publisher();
    let first = save_tagged(&store, &publisher);
    assert!(!first.unchanged);
    assert!(first.head.get("workspace").is_none(), "pre-tag receipt");
    let bytes = std::fs::read(store.head_path()).unwrap();
    let modified = std::fs::metadata(store.head_path())
        .unwrap()
        .modified()
        .unwrap();
    let again = save_tagged(&store, &publisher);
    assert!(again.unchanged);
    assert_eq!(again.record.id(), first.record.id());
    assert_eq!(std::fs::read(store.head_path()).unwrap(), bytes);
    assert_eq!(
        std::fs::metadata(store.head_path())
            .unwrap()
            .modified()
            .unwrap(),
        modified
    );
    store.assert_next_claimant();
}

#[test]
fn default_checkpoint_keeps_its_untagged_behavior_and_composition_tags_an_unchanged_head() {
    let store = Store::new("default");
    let publisher = store.publisher();
    let plain = checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &args()).unwrap();
    assert!(store.head().get("workspace").is_none());
    let combined = save_tagged(&store, &publisher);
    assert!(combined.unchanged);
    assert_eq!(combined.record.id(), plain.record.id());
    assert!(combined.head.get("workspace").is_none(), "pre-tag receipt");
    store.assert_next_claimant();
}

#[test]
fn workspace_composition_requires_an_explicit_head_before_acquiring() {
    let store = Store::new("explicit-head");
    let publisher = store.publisher();
    let mut args = args();
    args.head = None;
    let error = checkpoint_if_changed_and_tag_workspace(
        &publisher,
        "project",
        "root",
        || FIXED_MS,
        &args,
        &by_hand(None),
    )
    .unwrap_err();
    assert_eq!(error.code, "ws/head-required");
    assert!(!store.root.join("lock.json").exists());
    assert!(!store.head_path().exists());
}

#[test]
fn workspace_tag_reads_missing_malformed_and_conflicting_heads_after_publication() {
    for (case, expected) in [
        ("missing", "head/missing"),
        ("malformed", "head/bad-shape"),
        ("conflicting", "head/workspace-mismatch"),
    ] {
        let store = Store::new(case);
        let publisher = store.publisher();
        let mut reached = false;
        let error = checkpoint_if_changed_then(
            &publisher,
            "project",
            "root",
            || FIXED_MS,
            &args(),
            None,
            || {
                reached = true;
                assert!(store.head_path().is_file(), "checkpoint already published");
                match case {
                    "missing" => std::fs::remove_file(store.head_path()).unwrap(),
                    "malformed" => std::fs::write(store.head_path(), b"[]").unwrap(),
                    "conflicting" => {
                        HeadStore::new(&publisher)
                            .set_workspace(HEAD, "different-workspace")
                            .unwrap();
                    }
                    _ => unreachable!(),
                }
                tag_workspace_after_checkpoint(&publisher, HEAD, WORKSPACE)
            },
        )
        .unwrap_err();
        assert!(reached);
        assert_eq!(error.code, expected, "{case}: {error}");
        assert!(!store.root.join("lock.json").exists());
        store.assert_next_claimant();
    }
}

#[test]
fn a_contender_is_excluded_at_the_composed_boundary_and_can_enter_after_release() {
    let store = Store::new("contender");
    let publisher = store.publisher();
    checkpoint_if_changed_then(
        &publisher,
        "project",
        "root",
        || FIXED_MS,
        &args(),
        None,
        || {
            let root = store.root.clone();
            let denied = std::thread::spawn(move || {
                let mut contender = StoreLock::new(&root).unwrap();
                match contender.acquire_waiting("workspace-contender", None) {
                    Ok(()) => {
                        contender.release().unwrap();
                        None
                    }
                    Err(error) => Some(error),
                }
            })
            .join()
            .unwrap()
            .expect("publication and tag must share ownership");
            assert_eq!(denied.code, "lock/held");
            assert_eq!(
                denied.detail.get("reason").and_then(JsonValue::as_str),
                Some("process-alive")
            );
            tag_workspace_after_checkpoint(&publisher, HEAD, WORKSPACE)
        },
    )
    .unwrap();
    store.assert_next_claimant();
}

// Linux can rename roots held by the publisher. Windows does not support
// this fixture operation; portable composition behavior is tested above.
#[cfg(target_os = "linux")]
#[test]
fn a_replaced_root_is_refused_before_fresh_or_idempotent_tagging_without_replacement_effects() {
    for matching_tag in [false, true] {
        let store = Store::new(if matching_tag {
            "root-match"
        } else {
            "root-new"
        });
        let publisher = store.publisher();
        if matching_tag {
            save_tagged(&store, &publisher);
        } else {
            checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &args()).unwrap();
        }
        let original_head = std::fs::read(store.head_path()).unwrap();
        let detached = store.base.join("detached");
        let error = checkpoint_if_changed_then(
            &publisher,
            "project",
            "root",
            || FIXED_MS,
            &args(),
            None,
            || {
                std::fs::rename(&store.root, &detached).unwrap();
                std::fs::create_dir(&store.root).unwrap();
                tag_workspace_after_checkpoint(&publisher, HEAD, WORKSPACE)
            },
        )
        .unwrap_err();
        assert_eq!(error.code, "fs/root-identity-changed");
        assert_eq!(std::fs::read_dir(&store.root).unwrap().count(), 0);
        let detached_head = detached
            .join("heads")
            .join(checkpoint_format::heads::head_filename(HEAD).unwrap());
        assert_eq!(std::fs::read(detached_head).unwrap(), original_head);
        assert!(detached.join("lock.json").exists());
    }
}

#[cfg(target_os = "linux")]
fn obstruct_release_preparation(root: &Path) {
    std::fs::rename(root.join("tmp"), root.join("tmp-held")).unwrap();
    std::fs::write(root.join("tmp"), b"owned release obstruction").unwrap();
}

#[cfg(target_os = "linux")]
fn restore_release_preparation(root: &Path) {
    std::fs::remove_file(root.join("tmp")).unwrap();
    std::fs::rename(root.join("tmp-held"), root.join("tmp")).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_successful_tag_remains_visible_when_real_checked_release_preparation_fails() {
    let store = Store::new("release-error");
    let publisher = store.publisher();
    let error = checkpoint_if_changed_then(
        &publisher,
        "project",
        "root",
        || FIXED_MS,
        &args(),
        None,
        || {
            tag_workspace_after_checkpoint(&publisher, HEAD, WORKSPACE)?;
            obstruct_release_preparation(&store.root);
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "fs/type-mismatch", "{error}");
    assert_eq!(
        error.detail.get("path").and_then(JsonValue::as_str),
        Some("tmp")
    );
    assert!(store.root.join("lock.json").is_file());
    assert_eq!(
        store.head().get("workspace").and_then(JsonValue::as_str),
        Some(WORKSPACE)
    );
    restore_release_preparation(&store.root);
}

#[cfg(target_os = "linux")]
#[test]
fn a_real_tag_error_wins_over_the_same_checked_release_preparation_failure() {
    let store = Store::new("double-error");
    let publisher = store.publisher();
    let error = checkpoint_if_changed_then(
        &publisher,
        "project",
        "root",
        || FIXED_MS,
        &args(),
        None,
        || {
            HeadStore::new(&publisher)
                .set_workspace(HEAD, "different-workspace")
                .unwrap();
            let tag_error =
                tag_workspace_after_checkpoint(&publisher, HEAD, WORKSPACE).unwrap_err();
            assert_eq!(tag_error.code, "head/workspace-mismatch");
            obstruct_release_preparation(&store.root);
            // Observe the exact real release prerequisite independently of
            // the final work error. The successful-tag case above also
            // witnesses the real checked release returning this refusal.
            let release_prerequisite = publisher.rooted().ensure_dir_all("tmp").unwrap_err();
            assert_eq!(release_prerequisite.code, "fs/type-mismatch");
            assert_eq!(
                release_prerequisite
                    .detail
                    .get("path")
                    .and_then(JsonValue::as_str),
                Some("tmp")
            );
            Err(tag_error)
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "head/workspace-mismatch");
    assert!(store.root.join("lock.json").is_file());
    assert_eq!(
        store.head().get("workspace").and_then(JsonValue::as_str),
        Some("different-workspace")
    );
    restore_release_preparation(&store.root);
}

#[cfg(unix)]
fn pending_intent_exists(store: &Store) -> bool {
    store
        .root
        .join(journal_intent::path(HEAD).unwrap())
        .exists()
}

#[cfg(unix)]
fn journal_seqs(store: &Store) -> Vec<i64> {
    CommandJournal::new(&store.root)
        .entries()
        .unwrap()
        .iter()
        .map(|row| {
            row.as_object()
                .and_then(|row| row.get("seq"))
                .and_then(JsonValue::as_int)
                .unwrap()
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn a_completed_save_left_pending_survives_a_later_load_of_another_head() {
    use checkpoint_fs::directory_sync_test::{with_write_fault, WritePhase};

    let store = Store::new("pending-after-load");
    let publisher = store.publisher();
    let mut main = args();
    main.head = None;
    checkpoint(&publisher, "project", "root", || FIXED_MS, &main).unwrap();
    let mut feature = args();
    feature.head = Some("feature");
    feature.lanes.push(("state".into(), JsonValue::Int(1)));
    checkpoint(&publisher, "project", "root", || FIXED_MS, &feature).unwrap();

    // The save's row is written but its directory barrier fails, so the
    // intent outlives the completed save.
    let save = || checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &args());
    with_write_fault(crate::JOURNAL_FILE, WritePhase::ParentSync, save).unwrap_err();
    assert!(pending_intent_exists(&store));
    let head = store.head();

    // A later, journaled load legitimately moves current-head.json.
    crate::load_head(
        &publisher,
        || FIXED_MS,
        &crate::LoadArgs {
            name: "feature",
            expect_tip: None,
            confirm: true,
            files_before: crate::verbs::FilesBefore::Unsaid,
        },
    )
    .unwrap();
    let seqs = journal_seqs(&store);

    let retry = save().unwrap();
    assert!(retry.unchanged);
    assert_eq!(store.head(), head);
    assert!(
        !pending_intent_exists(&store),
        "the leftover intent is cleaned up"
    );
    assert_eq!(journal_seqs(&store), seqs, "no row is added or repeated");
    assert_eq!(
        HeadStore::new(&publisher).current().unwrap().as_deref(),
        Some("feature")
    );
}

#[cfg(unix)]
#[test]
fn a_retry_with_an_explicit_parent_repairs_the_pending_row_first() {
    use checkpoint_fs::directory_sync_test::{with_write_fault, WritePhase};

    let store = Store::new("pending-explicit-parent");
    let publisher = store.publisher();
    let first = checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &args()).unwrap();
    let parent = first.record.id().as_str().to_string();
    let mut child = args();
    child.parent = Some(&parent);
    child.lanes.push(("state".into(), JsonValue::Int(2)));
    let save = || checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &child);
    with_write_fault(crate::JOURNAL_FILE, WritePhase::FileSync, save).unwrap_err();
    assert!(pending_intent_exists(&store));
    let tip = store.head().get("checkpoint_id").cloned();

    // A later timestamp: a fresh save would mint a different record, so
    // only a completed retry can hand back the interrupted one.
    let mut again = args();
    again.ts = "retried";
    again.parent = Some(&parent);
    again.lanes.push(("state".into(), JsonValue::Int(2)));
    let retry = checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &again).unwrap();
    assert!(retry.unchanged);
    assert_eq!(
        Some(JsonValue::from(retry.record.id().as_str())),
        tip,
        "the identical retry returns the checkpoint it interrupted"
    );
    assert!(retry.notices.iter().any(|notice| {
        notice.get("code").and_then(JsonValue::as_str) == Some("save/journal-repaired")
    }));
    assert_eq!(journal_seqs(&store), vec![1, 2]);
    assert!(!pending_intent_exists(&store));
}

#[cfg(unix)]
#[test]
fn a_save_with_changed_files_repairs_the_pending_row_before_its_own() {
    use checkpoint_fs::directory_sync_test::{with_write_fault, WritePhase};

    let store = Store::new("pending-changed-files");
    let publisher = store.publisher();
    let changed = later_save(&store);
    let save = || checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &changed);
    with_write_fault(crate::JOURNAL_FILE, WritePhase::FileSync, save).unwrap_err();
    assert!(pending_intent_exists(&store));
    let interrupted = store.head().get("checkpoint_id").cloned();

    let mut edited = args();
    edited.lanes.push(("state".into(), JsonValue::Int(8)));
    let next = checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, &edited).unwrap();
    assert!(!next.unchanged);
    assert_ne!(
        Some(JsonValue::from(next.record.id().as_str())),
        interrupted
    );
    assert_eq!(journal_seqs(&store), vec![1, 2, 3]);
    let rows = CommandJournal::new(&store.root).entries().unwrap();
    let moved_to = |row: &JsonValue| {
        row.as_object()
            .and_then(|row| row.get("forward"))
            .and_then(JsonValue::as_object)
            .and_then(|forward| forward.get("heads"))
            .and_then(JsonValue::as_object)
            .and_then(|heads| heads.get(HEAD))
            .and_then(JsonValue::as_object)
            .and_then(|head| head.get("checkpoint_id"))
            .cloned()
    };
    assert_eq!(
        moved_to(&rows[1]),
        interrupted,
        "the interrupted save keeps its row"
    );
    assert!(!pending_intent_exists(&store));
}

#[test]
fn a_deleted_heads_pending_intent_does_not_block_its_other_spelling() {
    let store = Store::new("pending-other-spelling");
    let publisher = store.publisher();
    let heads = HeadStore::new(&publisher);
    let first = checkpoint(&publisher, "project", "root", || FIXED_MS, &args()).unwrap();
    let id = first.record.id().as_str().to_string();

    // What a killed `save` onto `foo` leaves behind.
    let options = || crate::heads::CreateOptions {
        promoted: false,
        forked_from: None,
        rescue: false,
    };
    heads.create("foo", &id, &options()).unwrap();
    let named = |value| JsonValue::Object(JsonObject::from([("foo", value)]));
    let side = |value| {
        JsonValue::Object(JsonObject::from([
            ("heads", named(value)),
            ("current", JsonValue::from(HEAD)),
        ]))
    };
    let head = JsonObject::from([("checkpoint_id", JsonValue::from(id.as_str()))]);
    let receipt = JsonObject::from([
        (
            "entry",
            JsonValue::Object(JsonObject::from([
                ("command", JsonValue::from("checkpoint")),
                ("inverse", side(JsonValue::Null)),
                ("forward", side(JsonValue::Object(head))),
            ])),
        ),
        ("request", JsonValue::Null),
        ("journal_tail", JsonValue::Null),
    ]);
    let receipt = checkpoint_format::canonical_bytes(&JsonValue::Object(receipt)).unwrap();
    let intent = store.root.join("journal-pending").join("foo.json");
    let upper = intent.with_file_name("FOO.json");
    std::fs::create_dir_all(intent.parent().unwrap()).unwrap();
    crate::delete_head(&publisher, || FIXED_MS, "foo", true).unwrap();
    heads.create("FOO", &id, &options()).unwrap();

    let mut other = args();
    other.head = Some("FOO");
    other.lanes.push(("state".into(), JsonValue::Int(3)));
    let save = || checkpoint(&publisher, "project", "root", || FIXED_MS, &other);

    // An intent filed under this very name is damaged if it records another.
    std::fs::write(&upper, &receipt).unwrap();
    assert_eq!(save().unwrap_err().code, "save/bad-journal-intent");
    assert!(upper.exists());
    std::fs::remove_file(&upper).unwrap();

    // Where the volume folds case, `FOO` finds the intent `foo` left.
    std::fs::write(&intent, &receipt).unwrap();
    let folds = upper.exists();
    assert_ne!(save().unwrap().record.id().as_str(), id);
    assert_eq!(intent.exists(), !folds);
}
