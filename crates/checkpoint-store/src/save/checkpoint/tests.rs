use super::*;

#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::lock::StoreLock;

const FIXED_MS: u64 = 1_787_000_000_000;
const HEAD: &str = "workspace-test";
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
        let _ = std::fs::remove_dir_all(&self.base);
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

fn save_tagged(store: &Store, publisher: &Publisher) -> CheckpointReceipt {
    let receipt = checkpoint_if_changed_and_tag_workspace(
        publisher,
        "project",
        "root",
        || FIXED_MS,
        &args(),
        WORKSPACE,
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
fn first_save_retry_keeps_one_journal_row_after_a_directory_sync_failure() {
    let store = Store::new("retry-first-journal-sync");
    assert_save_retry_keeps_journal_rows(&store, &args(), &[1]);
}

#[cfg(unix)]
#[test]
fn first_save_retry_keeps_one_row_in_an_existing_empty_journal() {
    let store = Store::new("retry-empty-journal-sync");
    std::fs::File::create(store.root.join(crate::JOURNAL_FILE)).unwrap();
    assert_save_retry_keeps_journal_rows(&store, &args(), &[1]);
}

#[cfg(unix)]
#[test]
fn later_save_retry_keeps_the_row_after_a_directory_sync_failure() {
    crate::journal::FORCE_SYNC_APPENDS.set(true);
    for tail in [None, Some(""), Some("{\"seq\":2")] {
        let store = Store::new("retry-existing-journal-sync");
        checkpoint_if_changed(&store.publisher(), "project", "root", || FIXED_MS, &args()).unwrap();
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
        let mut changed = args();
        changed.lanes.push(("state".into(), JsonValue::Int(7)));
        assert_save_retry_keeps_journal_rows(&store, &changed, &[1, 2]);
    }
}

#[cfg(unix)]
fn assert_save_retry_keeps_journal_rows(
    store: &Store,
    args: &CheckpointArgs<'_>,
    expected_seqs: &[i64],
) {
    use checkpoint_fs::{directory_sync_test::observe, PlatformRootedDir};
    use std::sync::{atomic::AtomicBool, Arc};

    let publisher = store.publisher();
    let root_id = PlatformRootedDir::open(&store.root).unwrap().identity();
    let journal = CommandJournal::new(&store.root);
    let journal_path = journal.file();
    let current_path = store.root.join("current-head.json");
    let head_path = store.head_path();
    let old_head = std::fs::read(&head_path).ok();
    // If the journal already exists on the first save, the root is synced
    // once to publish current-head.json before the journal is appended.
    let skip_current_sync = AtomicBool::new(journal_path.exists() && !current_path.exists());
    let injected = Arc::new(AtomicBool::new(false));
    let hook = {
        let injected = Arc::clone(&injected);
        observe(move |dir| {
            if dir == root_id
                && current_path.is_file()
                && journal_path.is_file()
                && std::fs::read(&head_path).is_ok_and(|head| Some(head) != old_head)
                && !skip_current_sync.swap(false, Ordering::SeqCst)
                && !injected.swap(true, Ordering::SeqCst)
            {
                return Err(std::io::Error::from_raw_os_error(5));
            }
            Ok(())
        })
    };
    let save = || checkpoint_if_changed(&publisher, "project", "root", || FIXED_MS, args);
    let error = save().unwrap_err();
    assert!(injected.load(Ordering::SeqCst), "{error:?}");
    assert_eq!(error.code, "EIO", "{error:?}");
    drop(hook);

    let committed = std::fs::read(journal.file()).unwrap();
    let retry = save().unwrap();
    assert!(retry.unchanged);
    assert_eq!(std::fs::read(journal.file()).unwrap(), committed);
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
        WORKSPACE,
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
