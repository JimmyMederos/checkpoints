//! PR #26 review 2, item 3: a preview (a dry run of the executor, which the
//! verbs run holding no guard) looks the
//! record up with the control directory's last component opened no-follow,
//! never by a path that follows a link put at `<store>/restore` after the
//! guard probe (docs/HAZARDS.md R19).

use std::path::{Path, PathBuf};

use super::{execute_restore_with, ExecuteArgs, RestoreContext, RestorePlan};
use crate::announce::{ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use crate::{LiveTreeAuthority, RescueRef, RescueSink};

/// A dry run rescues nothing.
struct NoRescue;
impl RescueSink for NoRescue {
    fn capture(&self, _root: &Path) -> Result<RescueRef, checkpoint_format::CheckpointError> {
        unreachable!("a preview rescues nothing")
    }
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn authority(root: &Path) -> LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

fn preview(tree: &Path, control_dir: &Path) -> Result<(), checkpoint_format::CheckpointError> {
    let bytes = b"restored\n";
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "a.txt".into(),
            digest: checkpoint_format::sha256_hex(bytes),
            size: bytes.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    #[cfg(target_os = "macos")]
    let parent = checkpoint_fs::PlatformRootedDir::open(
        control_dir
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )?;
    #[cfg(target_os = "macos")]
    let args = ExecuteArgs::in_store(
        &parent,
        control_dir.file_name().unwrap().to_str().unwrap(),
        control_dir.to_path_buf(),
        true,
    );
    #[cfg(not(target_os = "macos"))]
    let args = ExecuteArgs {
        control_dir: control_dir.to_path_buf(),
        control: None,
        dry_run: true,
    };
    execute_restore_with::<NoRescue>(
        &authority(tree),
        &plan,
        &args,
        None,
        None,
        None,
        None,
        DEFAULT_DELETE_THRESHOLDS,
        &RestoreContext::default(),
    )
    .map(|_| ())
}

#[test]
fn a_preview_does_not_follow_a_link_at_the_control_directory() {
    let base = std::env::temp_dir().join(format!("ckpt-preview-nofollow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let _scratch = Scratch(base.clone());
    let tree = base.join("tree");
    let store = base.join("store");
    let control = store.join("restore");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(tree.join("a.txt"), b"old\n").unwrap();

    // No `restore/` yet: nothing is happening, the preview runs.
    preview(&tree, &control).expect("an absent control directory is no record");
    // A plain, empty `restore/`: the same.
    std::fs::create_dir(&control).unwrap();
    preview(&tree, &control).expect("an empty control directory is no record");
    // A link to an EMPTY directory at `restore`: by path it would read as no
    // record and the preview would promise a run; looked up no-follow it is
    // refused.
    std::fs::remove_dir(&control).unwrap();
    let elsewhere = base.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &control).unwrap();
    let refused = preview(&tree, &control).expect_err("a link at restore is not followed");
    assert_eq!(
        refused.code, "restore/intent-inspect-failed",
        "{}",
        refused.message
    );
    assert!(
        refused.message.contains("not followed") || refused.message.contains("symlink component"),
        "{}",
        refused.message
    );
}

/// Serializes the tests that change the PROCESS working directory (it is
/// process-global; every other test here uses absolute paths).
static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Moves into a directory and back again on drop.
struct ChDir(PathBuf);
impl ChDir {
    fn new(path: &Path) -> Self {
        let old = std::env::current_dir().unwrap();
        std::env::set_current_dir(path).unwrap();
        ChDir(old)
    }
}
impl Drop for ChDir {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

/// PR #26 review 3, item 2: a direct caller passing a one-component
/// `control_dir` (`restore`) got a preview that skipped an existing record or
/// link, because the parent of such a path is empty and `"".exists()` is
/// false. The empty parent is the current directory.
#[test]
fn a_one_component_control_dir_is_looked_up_in_the_current_directory() {
    let _cwd = CWD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = std::env::temp_dir().join(format!("ckpt-preview-relative-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let _scratch = Scratch(base.clone());
    let tree = base.join("tree");
    let store = base.join("store");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::create_dir_all(store.join("restore")).unwrap();
    std::fs::write(tree.join("a.txt"), b"old\n").unwrap();
    let relative = Path::new("restore");
    let _in_store = ChDir::new(&store);

    // An empty `restore/`: nothing is happening, the preview runs.
    preview(&tree, relative).expect("an empty control directory is no record");
    // A record there (torn): the preview refuses it, as the real run would.
    let record = store
        .join("restore")
        .join(crate::describe::RESTORE_INTENT_FILE);
    std::fs::write(&record, b"{\"record_type\": \"restore-in").unwrap();
    assert!(matches!(
        crate::describe::inspect_intent_no_follow(relative).unwrap(),
        crate::RestoreInspection::Unreadable { .. }
    ));
    let refused = preview(&tree, relative).expect_err("a record in ./restore is seen");
    assert!(
        refused.code.starts_with("restore/"),
        "{}: {}",
        refused.code,
        refused.message
    );
    // A link at `./restore`: refused, never followed.
    std::fs::remove_file(&record).unwrap();
    std::fs::remove_dir(store.join("restore")).unwrap();
    let elsewhere = base.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, store.join("restore")).unwrap();
    let refused = preview(&tree, relative).expect_err("a link at ./restore is not followed");
    assert_eq!(
        refused.code, "restore/intent-inspect-failed",
        "{}",
        refused.message
    );
}
