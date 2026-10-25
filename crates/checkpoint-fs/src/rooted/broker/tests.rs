//! Unprivileged mechanism tests. These internal same-UID fixtures bypass
//! only public principal enrollment (which explicitly rejects U == B).
//! Every path/owner/mount/ancestor/identity/hash guard still runs. They do
//! not establish the separate-principal isolation boundary; the reviewed
//! manual actor harness owns that evidence. Set CHECKPOINT_BROKER_TEST_PARENT
//! to an explicitly selected ext4 parent with protected ancestors.

use super::*;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture {
    path: PathBuf,
    source_path: PathBuf,
    protected_path: PathBuf,
    source: StdRootedDir,
    protected: ProtectedRoot,
}

impl Fixture {
    fn new() -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let parent = std::env::var_os("CHECKPOINT_BROKER_TEST_PARENT")
            .map(PathBuf::from)
            .expect("set CHECKPOINT_BROKER_TEST_PARENT to a reviewed local ext4 parent with protected ancestors");
        let path = parent.join(format!(
            "checkpoint-fs-broker-unit-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let source_path = path.join("source");
        let protected_path = path.join("protected");
        fs::create_dir(&source_path).unwrap();
        fs::create_dir(&protected_path).unwrap();
        fs::set_permissions(&source_path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&protected_path, fs::Permissions::from_mode(0o700)).unwrap();
        let source = StdRootedDir::open(&source_path).unwrap();
        let root = StdRootedDir::open(&protected_path).unwrap();
        let broker_uid = rustix::process::geteuid().as_raw();
        let registration = Registration {
            project_uid: broker_uid,
            trusted_admin_uid: broker_uid,
            mount_id: mount_id(root.root.broker_file()).unwrap(),
            protected_identity: root.identity(),
            source_identity: source.identity(),
        };
        let protected = ProtectedRoot {
            root,
            registration,
            broker_uid,
        };
        protected
            .revalidate()
            .expect("the selected parent must satisfy the real protected-chain profile");
        Self {
            path,
            source_path,
            protected_path,
            source,
            protected,
        }
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.source_path.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o640)).unwrap();
    }

    fn slot(&self, slot: &str) -> PathBuf {
        self.protected_path.join(slot).join(OLD)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.path).unwrap();
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[test]
fn public_enrollment_refuses_shared_or_root_principals_before_effects() {
    let uid = rustix::process::geteuid().as_raw();
    for project_uid in [0, uid] {
        let result = ProtectedRoot::open(
            Path::new("/does-not-exist"),
            Registration {
                project_uid,
                trusted_admin_uid: uid,
                mount_id: 0,
                protected_identity: HandleIdentity {
                    device: 0,
                    inode: 0,
                },
                source_identity: HandleIdentity {
                    device: 0,
                    inode: 0,
                },
            },
        );
        assert_eq!(result.err().unwrap().code, "fs/broker-principals");
    }
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn moves_nested_regular_leaf_and_preserves_source_newcomer() {
    let fixture = Fixture::new();
    fixture.write("nested/file", b"rescued bytes");
    let prepared = fixture
        .protected
        .prepare_regular(&fixture.source, "nested/file", "leaf-1")
        .unwrap();
    let expected = prepared.identity();
    assert_eq!(prepared.slot_id(), "leaf-1");
    let mut moved = prepared.move_into_slot().unwrap();
    assert_eq!(moved.identity(), expected);
    assert!(!fixture.source_path.join("nested/file").exists());
    fixture.write("nested/file", b"newcomer");
    moved
        .compare_and_unlink(13, &digest(b"rescued bytes"), 0o640, 1024)
        .unwrap();
    assert!(moved.is_removed());
    assert!(!fixture.slot("leaf-1").exists());
    assert_eq!(
        fs::read(fixture.source_path.join("nested/file")).unwrap(),
        b"newcomer"
    );
    assert_eq!(
        moved
            .compare_and_unlink(13, &digest(b"rescued bytes"), 0o640, 1024)
            .unwrap_err()
            .code,
        "fs/broker-leaf-terminal"
    );
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn changed_content_is_retained_and_reopened_content_is_checked_fresh() {
    let fixture = Fixture::new();
    fixture.write("file", b"before");
    let prepared = fixture
        .protected
        .prepare_regular(&fixture.source, "file", "leaf-1")
        .unwrap();
    let expected = prepared.identity();
    let mut writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.source_path.join("file"))
        .unwrap();
    let mut moved = prepared.move_into_slot().unwrap();
    writer.write_all(b"after!").unwrap();
    assert_eq!(
        moved
            .compare_and_unlink(6, &digest(b"before"), 0o640, 1024)
            .unwrap_err()
            .code,
        "fs/broker-content-changed"
    );
    assert!(!moved.is_removed());
    drop(moved);
    let mut reopened = fixture
        .protected
        .reopen_slot("leaf-1", expected)
        .unwrap()
        .unwrap();
    assert_eq!(
        reopened
            .compare_and_unlink(6, &digest(b"before"), 0o640, 1024)
            .unwrap_err()
            .code,
        "fs/broker-content-changed"
    );
    assert_eq!(fs::read(fixture.slot("leaf-1")).unwrap(), b"after!");
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn completed_mode_change_is_retained_until_a_fresh_rescue_mode_matches() {
    let fixture = Fixture::new();
    fixture.write("file", b"original");
    let prepared = fixture
        .protected
        .prepare_regular(&fixture.source, "file", "leaf-1")
        .unwrap();
    let expected = prepared.identity();
    let mut moved = prepared.move_into_slot().unwrap();
    fs::set_permissions(fixture.slot("leaf-1"), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        moved
            .compare_and_unlink(8, &digest(b"original"), 0o640, 1024)
            .unwrap_err()
            .code,
        "fs/broker-mode-changed"
    );
    assert!(!moved.is_removed());
    assert_eq!(fs::read(fixture.slot("leaf-1")).unwrap(), b"original");
    assert_eq!(
        fs::metadata(fixture.slot("leaf-1")).unwrap().mode() & crate::MODE_MASK,
        0o600
    );
    drop(moved);
    let mut reopened = fixture
        .protected
        .reopen_slot("leaf-1", expected)
        .unwrap()
        .unwrap();
    assert_eq!(
        reopened
            .compare_and_unlink(8, &digest(b"original"), 0o640, 1024)
            .unwrap_err()
            .code,
        "fs/broker-mode-changed"
    );
    // The coordinator must obtain this new expected mode from a new durable
    // rescue; this low-level test supplies that already-authorized value.
    reopened
        .compare_and_unlink(8, &digest(b"original"), 0o600, 1024)
        .unwrap();
    assert!(reopened.is_removed());
    assert!(!fixture.slot("leaf-1").exists());
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn no_replace_movement_preserves_an_occupied_slot_and_source() {
    let fixture = Fixture::new();
    fixture.write("file", b"original");
    let prepared = fixture
        .protected
        .prepare_regular(&fixture.source, "file", "leaf-1")
        .unwrap();
    fs::write(fixture.slot("leaf-1"), b"occupant").unwrap();
    let error = prepared.move_into_slot().err().unwrap();
    assert_eq!(error.code, "EEXIST");
    assert_eq!(
        error.detail.get("stage").and_then(JsonValue::as_str),
        Some("rename")
    );
    assert_eq!(fs::read(fixture.slot("leaf-1")).unwrap(), b"occupant");
    assert_eq!(
        fs::read(fixture.source_path.join("file")).unwrap(),
        b"original"
    );
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn pre_move_source_identity_and_parent_substitution_refuse() {
    let fixture = Fixture::new();
    fixture.write("nested/file", b"original");
    let prepared = fixture
        .protected
        .prepare_regular(&fixture.source, "nested/file", "leaf-1")
        .unwrap();
    fs::rename(
        fixture.source_path.join("nested"),
        fixture.source_path.join("kept"),
    )
    .unwrap();
    fixture.write("nested/file", b"replacement");
    assert_eq!(
        prepared.move_into_slot().err().unwrap().code,
        "fs/broker-source-parent-changed"
    );
    assert_eq!(
        fs::read(fixture.source_path.join("kept/file")).unwrap(),
        b"original"
    );
    assert_eq!(
        fs::read(fixture.source_path.join("nested/file")).unwrap(),
        b"replacement"
    );
    assert!(!fixture.slot("leaf-1").exists());

    let prepared = fixture
        .protected
        .prepare_regular(&fixture.source, "nested/file", "leaf-2")
        .unwrap();
    fs::rename(
        fixture.source_path.join("nested/file"),
        fixture.source_path.join("kept-file"),
    )
    .unwrap();
    fixture.write("nested/file", b"third");
    assert_eq!(
        prepared.move_into_slot().err().unwrap().code,
        "fs/broker-leaf-identity-changed"
    );
    assert_eq!(
        fs::read(fixture.source_path.join("nested/file")).unwrap(),
        b"third"
    );
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn type_swap_at_rename_is_retained_intact_without_recursive_cleanup() {
    let fixture = Fixture::new();
    fixture.write("file", b"original");
    let prepared = fixture
        .protected
        .prepare_regular(&fixture.source, "file", "leaf-1")
        .unwrap();
    let source = fixture.source_path.clone();
    BEFORE_MOVE.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            fs::rename(source.join("file"), source.join("kept-original")).unwrap();
            fs::create_dir(source.join("file")).unwrap();
            fs::write(source.join("file/unsaved"), b"must survive").unwrap();
        }))
    });
    let error = prepared.move_into_slot().err().unwrap();
    assert_eq!(error.code, "fs/broker-source-type-owner");
    assert_eq!(
        error.detail.get("effect").and_then(JsonValue::as_str),
        Some("retained")
    );
    assert_eq!(
        fs::read(fixture.slot("leaf-1").join("unsaved")).unwrap(),
        b"must survive"
    );
    assert_eq!(
        fs::read(fixture.source_path.join("kept-original")).unwrap(),
        b"original"
    );
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn source_symlinks_forbidden_parents_metadata_and_unregistered_roots_refuse() {
    let fixture = Fixture::new();
    fixture.write("file", b"original");
    symlink(
        fixture.source_path.join("file"),
        fixture.source_path.join("link"),
    )
    .unwrap();
    assert!(fixture
        .protected
        .prepare_regular(&fixture.source, "link", "leaf-1")
        .is_err());
    fixture.write("nested/file", b"nested");
    let nested = fixture.source.open_child_root("nested").unwrap();
    let mut forbidden = fixture.source.try_clone().unwrap();
    forbidden.forbid_identity(nested.identity());
    assert_eq!(
        fixture
            .protected
            .prepare_regular(&forbidden, "nested/file", "leaf-2")
            .err()
            .unwrap()
            .code,
        "fs/forbidden-identity"
    );
    fixture.write(".git/config", b"protected");
    assert_eq!(
        fixture
            .protected
            .prepare_regular(&fixture.source, ".git/config", "leaf-3")
            .err()
            .unwrap()
            .code,
        "fs/broker-protected-metadata"
    );
    assert_eq!(
        fixture
            .protected
            .prepare_regular(&nested, "file", "leaf-4")
            .err()
            .unwrap()
            .code,
        "fs/broker-source-unregistered"
    );
    assert_eq!(
        fs::read(fixture.source_path.join("file")).unwrap(),
        b"original"
    );
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn source_root_rebinding_and_mount_mismatch_refuse_before_movement() {
    let mut fixture = Fixture::new();
    fixture.write("file", b"original");
    fixture.protected.registration.mount_id += 1;
    assert_eq!(
        fixture
            .protected
            .prepare_regular(&fixture.source, "file", "leaf-1")
            .err()
            .unwrap()
            .code,
        "fs/broker-mount-mismatch"
    );
    fixture.protected.registration.mount_id -= 1;
    let prepared = fixture
        .protected
        .prepare_regular(&fixture.source, "file", "leaf-1")
        .unwrap();
    fs::rename(&fixture.source_path, fixture.path.join("kept-source")).unwrap();
    fs::create_dir(&fixture.source_path).unwrap();
    assert_eq!(
        prepared.move_into_slot().err().unwrap().code,
        "fs/root-identity-changed"
    );
    assert_eq!(
        fs::read(fixture.path.join("kept-source/file")).unwrap(),
        b"original"
    );
    assert!(!fixture.slot("leaf-1").exists());
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn private_anchor_identity_modes_and_symlinked_ancestors_are_enforced() {
    let mut fixture = Fixture::new();
    fixture.protected.registration.protected_identity.inode += 1;
    assert_eq!(
        fixture.protected.revalidate().unwrap_err().code,
        "fs/root-identity-changed"
    );
    fixture.protected.registration.protected_identity.inode -= 1;
    fs::set_permissions(&fixture.protected_path, fs::Permissions::from_mode(0o750)).unwrap();
    assert_eq!(
        fixture.protected.revalidate().unwrap_err().code,
        "fs/broker-protected-permissions"
    );
    fs::set_permissions(&fixture.protected_path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&fixture.path, fs::Permissions::from_mode(0o770)).unwrap();
    assert_eq!(
        fixture.protected.revalidate().unwrap_err().code,
        "fs/broker-protected-permissions"
    );
    fs::set_permissions(&fixture.path, fs::Permissions::from_mode(0o700)).unwrap();
    let alias = fixture.path.join("alias");
    symlink(&fixture.protected_path, &alias).unwrap();
    assert!(open_protected_chain(
        &alias,
        fixture.protected.registration,
        fixture.protected.broker_uid
    )
    .is_err());
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn prepared_slot_is_never_reused_and_drop_never_discards_a_moved_leaf() {
    let fixture = Fixture::new();
    fixture.write("file", b"original");
    let prepared = fixture
        .protected
        .prepare_regular(&fixture.source, "file", "leaf-1")
        .unwrap();
    assert_eq!(
        fixture
            .protected
            .prepare_regular(&fixture.source, "file", "leaf-1")
            .err()
            .unwrap()
            .code,
        "EEXIST"
    );
    let expected = prepared.identity();
    drop(prepared.move_into_slot().unwrap());
    assert_eq!(fs::read(fixture.slot("leaf-1")).unwrap(), b"original");
    assert!(fixture
        .protected
        .reopen_slot("leaf-1", expected)
        .unwrap()
        .is_some());
    assert!(fixture
        .protected
        .reopen_slot("absent", expected)
        .unwrap()
        .is_none());
    assert!(fixture
        .protected
        .reopen_slot(
            "leaf-1",
            HandleIdentity {
                inode: expected.inode + 1,
                ..expected
            }
        )
        .is_err());
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn return_requires_fresh_root_binding_and_never_replaces_a_newcomer() {
    let fixture = Fixture::new();
    fixture.write("file", b"original");
    fs::set_permissions(
        fixture.source_path.join("file"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    let mut moved = fixture
        .protected
        .prepare_regular(&fixture.source, "file", "leaf-1")
        .unwrap()
        .move_into_slot()
        .unwrap();
    fixture.write("file", b"newcomer");
    assert_eq!(
        moved.return_to(&fixture.source, "file").unwrap_err().code,
        "EEXIST"
    );
    assert_eq!(fs::read(fixture.slot("leaf-1")).unwrap(), b"original");
    assert_eq!(
        fs::read(fixture.source_path.join("file")).unwrap(),
        b"newcomer"
    );
    moved.return_to(&fixture.source, "returned").unwrap();
    assert_eq!(
        fs::read(fixture.source_path.join("returned")).unwrap(),
        b"original"
    );
    assert_eq!(
        fs::metadata(fixture.source_path.join("returned"))
            .unwrap()
            .mode()
            & 0o777,
        0o640
    );
    assert!(!fixture.slot("leaf-1").exists());
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn replaced_slot_inode_and_invalid_content_authority_never_unlink() {
    let fixture = Fixture::new();
    fixture.write("file", b"original");
    let mut moved = fixture
        .protected
        .prepare_regular(&fixture.source, "file", "leaf-1")
        .unwrap()
        .move_into_slot()
        .unwrap();
    assert_eq!(
        moved
            .compare_and_unlink(8, &digest(b"original"), crate::MODE_MASK + 1, 1024)
            .unwrap_err()
            .code,
        "fs/broker-mode-invalid"
    );
    assert_eq!(
        moved
            .compare_and_unlink(8, "not-a-hash", 0o640, 1024)
            .unwrap_err()
            .code,
        "fs/broker-content-invalid"
    );
    assert_eq!(
        moved
            .compare_and_unlink(8, &digest(b"original"), 0o640, 7)
            .unwrap_err()
            .code,
        "fs/budget-exceeded"
    );
    fs::rename(
        fixture.slot("leaf-1"),
        fixture.protected_path.join("leaf-1/kept-original"),
    )
    .unwrap();
    fs::write(fixture.slot("leaf-1"), b"impostor").unwrap();
    assert_eq!(
        moved
            .compare_and_unlink(8, &digest(b"original"), 0o640, 1024)
            .unwrap_err()
            .code,
        "fs/broker-leaf-identity-changed"
    );
    assert_eq!(fs::read(fixture.slot("leaf-1")).unwrap(), b"impostor");
    assert_eq!(
        fs::read(fixture.protected_path.join("leaf-1/kept-original")).unwrap(),
        b"original"
    );
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn retained_writable_fd_still_has_the_explicit_h76_residual() {
    let fixture = Fixture::new();
    fixture.write("file", b"before");
    let mut writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.source_path.join("file"))
        .unwrap();
    let mut moved = fixture
        .protected
        .prepare_regular(&fixture.source, "file", "leaf-1")
        .unwrap()
        .move_into_slot()
        .unwrap();
    let mut late_writer = writer.try_clone().unwrap();
    BEFORE_UNLINK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            late_writer.seek(SeekFrom::Start(0)).unwrap();
            late_writer.write_all(b"after!").unwrap();
        }))
    });
    moved
        .compare_and_unlink(6, &digest(b"before"), 0o640, 1024)
        .unwrap();
    assert!(!fixture.slot("leaf-1").exists());
    writer.seek(SeekFrom::Start(0)).unwrap();
    let mut bytes = Vec::new();
    writer.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"after!");
    assert_ne!(digest(&bytes), digest(b"before"));
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn observers_follow_real_effects_and_each_successful_directory_barrier() {
    let fixture = Fixture::new();
    fixture.write("file", b"original");
    let moved_boundaries = std::cell::RefCell::new(Vec::new());
    let mut moved = fixture
        .protected
        .prepare_regular(&fixture.source, "file", "leaf-1")
        .unwrap()
        .move_into_slot_observed(&|name| {
            assert!(!fixture.source_path.join("file").exists());
            assert_eq!(fs::read(fixture.slot("leaf-1")).unwrap(), b"original");
            moved_boundaries.borrow_mut().push(name.to_string());
        })
        .unwrap();
    assert_eq!(
        *moved_boundaries.borrow(),
        [
            "fs:leaf-renamed",
            "fs:leaf-bound",
            "fs:source-synced",
            "fs:slot-synced"
        ]
    );
    let removed_boundaries = std::cell::RefCell::new(Vec::new());
    moved
        .compare_and_unlink_observed(8, &digest(b"original"), 0o640, 1024, &|name| {
            // In particular, the first observer is after the actual unlink;
            // there is no externally supplied pre-unlink comparison callback.
            assert!(!fixture.slot("leaf-1").exists());
            removed_boundaries.borrow_mut().push(name.to_string());
        })
        .unwrap();
    assert_eq!(
        *removed_boundaries.borrow(),
        ["fs:leaf-unlinked", "fs:unlink-dir-synced"]
    );

    fixture.write("second", b"return");
    let mut returning = fixture
        .protected
        .prepare_regular(&fixture.source, "second", "leaf-2")
        .unwrap()
        .move_into_slot()
        .unwrap();
    let returned_boundaries = std::cell::RefCell::new(Vec::new());
    returning
        .return_to_observed(&fixture.source, "returned", &|name| {
            assert!(!fixture.slot("leaf-2").exists());
            assert_eq!(
                fs::read(fixture.source_path.join("returned")).unwrap(),
                b"return"
            );
            returned_boundaries.borrow_mut().push(name.to_string());
        })
        .unwrap();
    assert_eq!(
        *returned_boundaries.borrow(),
        [
            "fs:leaf-returned",
            "fs:return-destination-synced",
            "fs:return-slot-synced"
        ]
    );
}
