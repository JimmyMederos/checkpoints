#[cfg(unix)]
use std::io::{Read as _, Seek as _, SeekFrom};

#[cfg(unix)]
use checkpoint_reconcile::announce::ManifestEntry;
use checkpoint_reconcile::execute::{confirm_plan, execute_restore, RestorePlan};

use super::common::TempDir;
#[cfg(unix)]
use super::support::put_blob;
use super::support::{authority, FakeRescue, FixtureControl, THRESHOLDS};

// ---------------------------------------------------------------------------
// PLATFORM LANES (Linux-runnable now; guarded #[cfg(unix)] where the
// probe depends on POSIX semantics).
// ---------------------------------------------------------------------------

/// HARDLINK RESTORE: the manifest entry's target currently exists as a
/// HARDLINK to another path. The staged rename replaces THE LINK — the
/// other name keeps the OLD bytes, untouched.
#[cfg(unix)]
#[test]
fn hardlink_restore_replaces_only_the_named_link() {
    let t = TempDir::new("hardlink");
    std::fs::write(t.0.join("shared.txt"), b"ORIGINAL-BYTES").unwrap();
    std::fs::hard_link(t.0.join("shared.txt"), t.0.join("target.txt")).unwrap();
    let fresh = b"FRESH-BYTES-FROM-THE-CHECKPOINT";
    let store = TempDir::new("hardlink-store");
    let digest = put_blob(&store.0, fresh);

    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "target.txt".into(),
            digest,
            size: fresh.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.0));
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue),
        Some(&blobs),
        None,
        THRESHOLDS,
    )
    .unwrap();
    assert_eq!(outcome.written, vec!["target.txt".to_string()]);
    // The named link carries NEW bytes...
    assert_eq!(std::fs::read(t.0.join("target.txt")).unwrap(), fresh);
    // ...and the OTHER hardlink keeps the OLD inode's bytes, untouched.
    assert_eq!(
        std::fs::read(t.0.join("shared.txt")).unwrap(),
        b"ORIGINAL-BYTES"
    );
}

/// LOCKED-FILE RESTORE: the target held open for WRITE in-process. The
/// staged rename does not care — restore succeeds; the disk reads NEW
/// bytes while the retained open handle still reads the OLD inode (the
/// atomicity law, observed from both sides).
#[cfg(unix)]
#[test]
fn locked_file_restore_succeeds_over_an_open_write_handle() {
    let t = TempDir::new("lockedfile");
    std::fs::write(t.0.join("target.txt"), b"ORIGINAL-BYTES").unwrap();
    let mut handle = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(t.0.join("target.txt"))
        .unwrap();

    let fresh = b"REPLACED-BYTES-FROM-THE-CHECKPOINT";
    let store = TempDir::new("lockedfile-store");
    let digest = put_blob(&store.0, fresh);
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "target.txt".into(),
            digest,
            size: fresh.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let token = confirm_plan(&auth, &plan, None, THRESHOLDS, true).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.0));
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &FixtureControl::new(&control).args(false),
        Some(&token),
        Some(&FakeRescue),
        Some(&blobs),
        None,
        THRESHOLDS,
    )
    .unwrap();
    assert_eq!(outcome.written, vec!["target.txt".to_string()]);

    // NEW bytes on disk...
    assert_eq!(std::fs::read(t.0.join("target.txt")).unwrap(), fresh);
    // ...while the OPEN HANDLE seek-reads the OLD inode it pinned.
    handle.seek(SeekFrom::Start(0)).unwrap();
    let mut old = Vec::new();
    handle.read_to_end(&mut old).unwrap();
    assert_eq!(old, b"ORIGINAL-BYTES");
}

/// Effective uid via /proc/self/status (std-only); u32::MAX treated as
/// "not root" (the safe direction: never skip coverage silently).
#[cfg(all(unix, not(target_os = "macos")))]
fn euid() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(field) = rest.split_whitespace().nth(1) {
                    if let Ok(euid) = field.parse() {
                        return euid;
                    }
                }
            }
        }
    }
    u32::MAX
}

#[cfg(target_os = "macos")]
fn euid() -> u32 {
    let output = std::process::Command::new("id").arg("-u").output().unwrap();
    assert!(
        output.status.success(),
        "id -u failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// UNREADABLE-PATH DELETE: the doomed file sits inside a directory made
/// non-traversable AFTER consent. resolve_for_unlink cannot look THROUGH
/// it, and CannotTell propagates the RAW typed error — the executor errs,
/// the file still exists, and permissions are restored for cleanup.
/// (The 0o000 lands on the containing directory because lstat of the file
/// itself needs no read permission — chmod-ing only the file would still
/// unlink cleanly, which would prove nothing.)
#[cfg(unix)]
#[test]
fn unreadable_path_delete_refuses_and_preserves() {
    use std::os::unix::fs::PermissionsExt;

    if euid() == 0 {
        // chmod-based denial is a no-op for root — FAIL LOUDLY rather than
        // let root CI claim a rung it never executed (a silent skip would
        // report this lane green while proving nothing).
        panic!("unreadable-path evidence cannot execute as root; run the suite as a non-root user");
    }
    let t = TempDir::new("unreadable");
    std::fs::create_dir_all(t.0.join("sub")).unwrap();
    std::fs::write(t.0.join("sub").join("doomed.txt"), b"survives").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["sub/doomed.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();

    // APFS needs to list the locked parent during consent measurement.
    // Other backends can confirm the unmeasurable consequence and then
    // refuse when resolving the delete. Both leave the file intact.
    let sub = t.0.join("sub");
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = confirm_plan(&auth, &plan, None, THRESHOLDS, true).and_then(|token| {
        execute_restore::<FakeRescue>(
            &auth,
            &plan,
            &FixtureControl::new(&control).args(false),
            Some(&token),
            Some(&FakeRescue),
            None,
            None,
            THRESHOLDS,
        )
    });
    // RESTORE PERMISSIONS FIRST — cleanup must be able to remove the tree.
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let err = result.unwrap_err();
    // The raw typed error passes through UNCHANGED (no re-wrap): the io
    // error's errno spelling IS the code.
    assert_eq!(err.code, "EACCES", "got {:?}", err.message);
    let refused_path = if auth.apfs_names().is_some() {
        "sub"
    } else {
        "doomed.txt"
    };
    assert!(
        err.message.contains(refused_path),
        "refusal must name what could not be measured: {}",
        err.message
    );
    // NOTHING was deleted.
    assert_eq!(
        std::fs::read(t.0.join("sub").join("doomed.txt")).unwrap(),
        b"survives"
    );
}

/// PROTECTED-BOUNDARY DELETE: a delete list hitting a `.git/config`-style
/// path INSIDE the root refuses with `restore/boundary-escape` and the
/// file stays intact. (Portable: boundary classification is by NAME, so
/// no unix guard is needed.)
#[test]
fn protected_boundary_delete_refuses_inside_root() {
    let t = TempDir::new("boundary");
    std::fs::create_dir_all(t.0.join(".git")).unwrap();
    std::fs::write(t.0.join(".git").join("config"), b"[core]").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![".git/config".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let err = confirm_plan(&auth, &plan, None, THRESHOLDS, true)
        .and_then(|token| {
            execute_restore::<FakeRescue>(
                &auth,
                &plan,
                &FixtureControl::new(&control).args(false),
                Some(&token),
                Some(&FakeRescue),
                None,
                None,
                THRESHOLDS,
            )
        })
        .unwrap_err();
    assert_eq!(err.code, "restore/boundary-escape", "got {:?}", err.message);
    // FILE INTACT.
    assert_eq!(
        std::fs::read(t.0.join(".git").join("config")).unwrap(),
        b"[core]"
    );
}
