//! Same-UID unprivileged mechanism fixtures, not separate-principal proof.
//! Public enrollment still rejects shared U/B identity. Root runs these
//! opt-in tests with an explicit qualifying ext4 parent; none run implicitly.

use super::*;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture {
    path: PathBuf,
    source: StdRootedDir,
    source_path: PathBuf,
    protected: ProtectedRoot,
    protected_path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let parent = PathBuf::from(
            std::env::var_os("CHECKPOINT_BROKER_TEST_PARENT")
                .expect("explicit reviewed ext4 parent required"),
        );
        let path = parent.join(format!(
            "checkpoint-fs-linked-unit-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let source_path = path.join("source");
        let protected_path = path.join("protected");
        for member in [&source_path, &protected_path] {
            fs::create_dir(member).unwrap();
            fs::set_permissions(member, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let source = StdRootedDir::open(&source_path).unwrap();
        let root = StdRootedDir::open(&protected_path).unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let protected = ProtectedRoot {
            registration: Registration {
                project_uid: uid,
                trusted_admin_uid: uid,
                mount_id: mount_id(root.root.broker_file()).unwrap(),
                protected_identity: root.identity(),
                source_identity: source.identity(),
            },
            root,
            broker_uid: uid,
        };
        protected.revalidate().unwrap();
        Self {
            path,
            source,
            source_path,
            protected,
            protected_path,
        }
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.source_path.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    }

    fn directory(&self, name: &str) {
        let path = self.source_path.join(name);
        fs::create_dir(&path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn root_registration(&self) -> ManagedRootRegistration {
        ManagedRootRegistration {
            project_uid: self.protected.broker_uid,
            trusted_admin_uid: self.protected.broker_uid,
            mount_id: self.protected.registration.mount_id,
            parent_identity: StdRootedDir::open(&self.path).unwrap().identity(),
            child_name: "source".into(),
            child_identity: self.source.identity(),
            owner: ManagedRootOwner::Project,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.path).unwrap();
    }
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[test]
fn exact_metadata_role_paths_are_fixed() {
    let roles = [
        LinkedMetadataLeaf::GitFile,
        LinkedMetadataLeaf::WorkspaceMarker,
        LinkedMetadataLeaf::AdminHead,
        LinkedMetadataLeaf::AdminOrigHead,
        LinkedMetadataLeaf::AdminIndex,
        LinkedMetadataLeaf::AdminCommonDir,
        LinkedMetadataLeaf::AdminBacklink,
        LinkedMetadataLeaf::AdminHeadLog,
    ];
    assert_eq!(
        roles.map(LinkedMetadataLeaf::relative_path),
        [
            ".git",
            ".checkpoint-workspace",
            "HEAD",
            "ORIG_HEAD",
            "index",
            "commondir",
            "gitdir",
            "logs/HEAD"
        ]
    );
    assert!(EmptyDirectoryScope::AdminRefs
        .validate("refs/heads")
        .is_err());
    assert!(EmptyDirectoryScope::AdminLogs.validate("other").is_err());
    assert!(EmptyDirectoryScope::Project.validate(".git").is_err());
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn typed_gitfile_and_marker_do_not_open_the_regular_api() {
    let f = Fixture::new();
    for (role, slot) in [
        (LinkedMetadataLeaf::GitFile, "git-file"),
        (LinkedMetadataLeaf::WorkspaceMarker, "marker"),
    ] {
        let data = b"exact preserved metadata";
        f.write(role.relative_path(), data);
        assert_eq!(
            f.protected
                .prepare_regular(&f.source, role.relative_path(), "forbidden")
                .err()
                .unwrap()
                .code,
            "fs/broker-protected-metadata"
        );
        let mut moved = f
            .protected
            .prepare_linked_metadata(&f.source, role, slot)
            .unwrap()
            .move_into_slot()
            .unwrap();
        moved
            .compare_and_unlink(data.len() as u64, &hash(data), 0o640, 1024)
            .unwrap();
        assert!(!f.source_path.join(role.relative_path()).exists());
    }
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn administrative_return_retains_broker_ownership_and_parent_policy_after_reopen() {
    let f = Fixture::new();
    f.write("HEAD", b"ref: refs/heads/main\n");
    let prepared = f
        .protected
        .prepare_linked_metadata(&f.source, LinkedMetadataLeaf::AdminHead, "head")
        .unwrap();
    let id = prepared.identity();
    drop(prepared.move_into_slot().unwrap());
    f.directory("writable");
    fs::set_permissions(
        f.source_path.join("writable"),
        fs::Permissions::from_mode(0o770),
    )
    .unwrap();
    let mut moved = f
        .protected
        .reopen_linked_metadata_slot("head", id, LinkedMetadataLeaf::AdminHead)
        .unwrap()
        .unwrap();
    assert_eq!(
        moved
            .return_to(&f.source, "writable/returned")
            .unwrap_err()
            .code,
        "fs/broker-protected-permissions"
    );
    assert!(f.protected_path.join("head/old").is_file());
    fs::set_permissions(
        f.source_path.join("writable"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    moved.return_to(&f.source, "writable/returned").unwrap();
    assert_eq!(
        fs::read(f.source_path.join("writable/returned")).unwrap(),
        b"ref: refs/heads/main\n"
    );
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn oversized_orig_head_refuses_before_slot_creation() {
    let f = Fixture::new();
    f.write("ORIG_HEAD", &vec![b'a'; 4097]);
    assert_eq!(
        f.protected
            .prepare_linked_metadata(&f.source, LinkedMetadataLeaf::AdminOrigHead, "orig")
            .err()
            .unwrap()
            .code,
        "fs/budget-exceeded"
    );
    assert!(!f.protected_path.join("orig").exists());
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn retained_child_dirfd_newcomer_survives_rmdir_refusal_and_fresh_return() {
    let f = Fixture::new();
    f.directory("empty");
    let writer = StdDir::open_root(&f.source_path.join("empty")).unwrap();
    let prepared = f
        .protected
        .prepare_empty_directory(&f.source, "empty", EmptyDirectoryScope::Project, "dir")
        .unwrap();
    let id = prepared.identity();
    let mut moved = prepared.move_into_slot().unwrap();
    let mut created = writer.create_staging(OsStr::new("newcomer")).unwrap();
    created.write_all(b"not recursively disposable").unwrap();
    created.sync_all().unwrap();
    assert_eq!(
        moved.remove_if_empty().unwrap_err().code,
        "fs/broker-directory-not-empty"
    );
    assert!(!moved.is_removed());
    assert_eq!(
        fs::read(f.protected_path.join("dir/old/newcomer")).unwrap(),
        b"not recursively disposable"
    );
    drop(moved);
    let mut reopened = f
        .protected
        .reopen_empty_directory("dir", id, EmptyDirectoryScope::Project)
        .unwrap()
        .unwrap();
    f.directory("empty");
    assert_eq!(
        reopened.return_to(&f.source, "empty").unwrap_err().code,
        "EEXIST"
    );
    reopened.return_to(&f.source, "fresh-return").unwrap();
    assert_eq!(
        fs::read(f.source_path.join("fresh-return/newcomer")).unwrap(),
        b"not recursively disposable"
    );
    assert!(f.source_path.join("empty").is_dir());
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn directory_source_substitution_is_retained_intact_after_move() {
    let f = Fixture::new();
    f.directory("empty");
    let prepared = f
        .protected
        .prepare_empty_directory(&f.source, "empty", EmptyDirectoryScope::Project, "dir")
        .unwrap();
    let path = f.source_path.clone();
    BEFORE_MOVE.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            fs::rename(path.join("empty"), path.join("original-kept")).unwrap();
            fs::create_dir(path.join("empty")).unwrap();
            fs::write(path.join("empty/newcomer"), b"must remain whole").unwrap();
        }))
    });
    assert_eq!(
        prepared.move_into_slot().err().unwrap().code,
        "fs/broker-directory-identity-changed"
    );
    assert!(f.source_path.join("original-kept").is_dir());
    assert_eq!(
        fs::read(f.protected_path.join("dir/old/newcomer")).unwrap(),
        b"must remain whole"
    );
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn nonempty_directory_refuses_before_move_and_empty_admin_refs_has_exact_role() {
    let f = Fixture::new();
    f.directory("busy");
    f.write("busy/file", b"not disposable");
    assert_eq!(
        f.protected
            .prepare_empty_directory(&f.source, "busy", EmptyDirectoryScope::Project, "busy")
            .err()
            .unwrap()
            .code,
        "fs/broker-directory-not-empty"
    );
    assert!(!f.protected_path.join("busy").exists());
    f.directory("refs");
    assert!(f
        .protected
        .prepare_empty_directory(&f.source, "refs", EmptyDirectoryScope::AdminLogs, "wrong")
        .is_err());
    let mut moved = f
        .protected
        .prepare_empty_directory(&f.source, "refs", EmptyDirectoryScope::AdminRefs, "refs")
        .unwrap()
        .move_into_slot()
        .unwrap();
    let observed = std::cell::RefCell::new(Vec::new());
    moved
        .remove_if_empty_observed(&|name| {
            assert!(!f.protected_path.join("refs/old").exists());
            observed.borrow_mut().push(name.to_string());
        })
        .unwrap();
    assert_eq!(
        *observed.borrow(),
        ["fs:directory-removed", "fs:directory-remove-dir-synced"]
    );
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn managed_root_is_only_rmdir_and_missing_restart_is_not_success() {
    let f = Fixture::new();
    f.write("newcomer", b"cannot be swept");
    let registration = f.root_registration();
    let mut boundary =
        ManagedRootBoundary::acquire(&f.path, registration.clone(), f.protected.broker_uid)
            .unwrap();
    assert_eq!(
        boundary.remove_if_empty().unwrap_err().code,
        "fs/broker-directory-not-empty"
    );
    assert_eq!(
        fs::read(f.source_path.join("newcomer")).unwrap(),
        b"cannot be swept"
    );
    fs::remove_file(f.source_path.join("newcomer")).unwrap();
    let observed = std::cell::RefCell::new(Vec::new());
    boundary
        .remove_if_empty_observed(&|name| {
            assert!(!f.source_path.exists());
            observed.borrow_mut().push(name.to_string());
        })
        .unwrap();
    assert_eq!(
        *observed.borrow(),
        ["fs:managed-root-removed", "fs:managed-root-parent-synced"]
    );
    assert!(boundary.is_removed());
    assert!(ManagedRootBoundary::acquire(&f.path, registration, f.protected.broker_uid).is_err());
    fs::create_dir(&f.source_path).unwrap();
    assert_eq!(
        boundary.remove_if_empty().unwrap_err().code,
        "fs/broker-directory-terminal"
    );
    assert!(f.source_path.is_dir());
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn managed_parent_permissions_and_live_child_binding_refuse_replacements() {
    let f = Fixture::new();
    let mut boundary =
        ManagedRootBoundary::acquire(&f.path, f.root_registration(), f.protected.broker_uid)
            .unwrap();
    fs::set_permissions(&f.path, fs::Permissions::from_mode(0o770)).unwrap();
    assert_eq!(
        boundary.remove_if_empty().unwrap_err().code,
        "fs/broker-protected-permissions"
    );
    fs::set_permissions(&f.path, fs::Permissions::from_mode(0o700)).unwrap();
    fs::rename(&f.source_path, f.path.join("original-source")).unwrap();
    fs::create_dir(&f.source_path).unwrap();
    assert_eq!(
        boundary.remove_if_empty().unwrap_err().code,
        "fs/broker-directory-identity-changed"
    );
    assert!(f.source_path.is_dir() && f.path.join("original-source").is_dir());
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn directory_and_root_completed_mode_changes_refuse_removal() {
    let f = Fixture::new();
    f.directory("empty");
    let mut moved = f
        .protected
        .prepare_empty_directory(&f.source, "empty", EmptyDirectoryScope::Project, "mode-dir")
        .unwrap()
        .move_into_slot()
        .unwrap();
    assert_eq!(moved.mode().unwrap(), 0o700);
    fs::set_permissions(
        f.protected_path.join("mode-dir/old"),
        fs::Permissions::from_mode(0o750),
    )
    .unwrap();
    assert_eq!(
        moved.remove_if_empty_matching_mode(0o700).unwrap_err().code,
        "fs/broker-mode-changed"
    );
    assert!(!moved.is_removed());
    assert!(f.protected_path.join("mode-dir/old").is_dir());
    moved.remove_if_empty_matching_mode(0o750).unwrap();
    let mut root =
        ManagedRootBoundary::acquire(&f.path, f.root_registration(), f.protected.broker_uid)
            .unwrap();
    assert_eq!(root.mode().unwrap(), 0o700);
    fs::set_permissions(&f.source_path, fs::Permissions::from_mode(0o750)).unwrap();
    assert_eq!(
        root.remove_if_empty_matching_mode(0o700).unwrap_err().code,
        "fs/broker-mode-changed"
    );
    assert!(f.source_path.is_dir());
    assert!(!root.is_removed());
    assert_eq!(
        root.remove_if_empty_matching_mode(0o10000)
            .unwrap_err()
            .code,
        "fs/broker-mode-invalid"
    );
    root.remove_if_empty_matching_mode(0o750).unwrap();
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn archive_root_mode_uses_held_binding_and_rejects_invalid_bits() {
    let f = Fixture::new();
    assert_eq!(
        set_linked_archive_root_mode(&f.source, 0o10000)
            .unwrap_err()
            .code,
        "fs/broker-mode-invalid"
    );
    assert_eq!(fs::metadata(&f.source_path).unwrap().mode() & 0o7777, 0o700);
    set_linked_archive_root_mode(&f.source, 0o750).unwrap();
    assert_eq!(fs::metadata(&f.source_path).unwrap().mode() & 0o7777, 0o750);
    let original = f.path.join("moved-source");
    fs::rename(&f.source_path, &original).unwrap();
    fs::create_dir(&f.source_path).unwrap();
    fs::set_permissions(&f.source_path, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(set_linked_archive_root_mode(&f.source, 0o755).is_err());
    assert_eq!(fs::metadata(&original).unwrap().mode() & 0o7777, 0o750);
    assert_eq!(fs::metadata(&f.source_path).unwrap().mode() & 0o7777, 0o700);
}

#[test]
#[ignore = "requires explicit reviewed ext4 parent; set CHECKPOINT_BROKER_TEST_PARENT"]
fn archive_output_is_exclusive_private_and_parent_bound() {
    let f = Fixture::new();
    let parent = StdRootedDir::open(&f.path).unwrap();
    assert!(create_linked_archive_output(&parent, &f.path, "../escape").is_err());
    let child = create_linked_archive_output(&parent, &f.path, "fresh-recovery").unwrap();
    assert_eq!(
        fs::metadata(f.path.join("fresh-recovery")).unwrap().mode() & 0o7777,
        0o700
    );
    fs::write(f.path.join("fresh-recovery/keep"), b"must not replace").unwrap();
    assert!(create_linked_archive_output(&parent, &f.path, "fresh-recovery").is_err());
    assert_eq!(
        fs::read(f.path.join("fresh-recovery/keep")).unwrap(),
        b"must not replace"
    );
    assert!(create_linked_archive_output(&parent, &f.source_path, "wrong-binding").is_err());
    assert!(!f.path.join("wrong-binding").exists());
    // Component-walk authorities have no acquired path; an exact explicit
    // parent label still binds the new child without replacing its held FD.
    let walked = parent.open_child_root("source").unwrap();
    let nested = create_linked_archive_output(&walked, &f.source_path, "nested-recovery").unwrap();
    assert_eq!(
        nested.identity(),
        StdRootedDir::open(&f.source_path.join("nested-recovery"))
            .unwrap()
            .identity()
    );
    fs::set_permissions(&f.path, fs::Permissions::from_mode(0o770)).unwrap();
    assert_eq!(
        create_linked_archive_output(&parent, &f.path, "denied")
            .err()
            .unwrap()
            .code,
        "fs/broker-protected-permissions"
    );
    assert!(!f.path.join("denied").exists());
    fs::set_permissions(&f.path, fs::Permissions::from_mode(0o700)).unwrap();
    let replacement = f.path.join("replacement");
    fs::rename(f.path.join("fresh-recovery"), &replacement).unwrap();
    fs::create_dir(f.path.join("fresh-recovery")).unwrap();
    assert!(set_linked_archive_root_mode(&child, 0o750).is_err());
    assert_eq!(fs::metadata(&replacement).unwrap().mode() & 0o7777, 0o700);
}
