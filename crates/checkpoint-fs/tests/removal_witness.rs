use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use checkpoint_fs::backend::{
    DirEntryInfo, DirHandle, EntryMeta, HandleIdentity, NameSemantics, ReplaceProbe,
};
use checkpoint_fs::PlatformDir;

use checkpoint_fs::PlatformRootedDir;
use checkpoint_fs::PublishOptions;

fn root() -> checkpoint_testdir::TestDir {
    let path = std::env::temp_dir().join(format!(
        "checkpoint-removal-witness-{}-{}-{}",
        std::process::id(),
        {
            // The clock alone is not unique (a coarse Windows timer gives two
            // parallel tests the same reading); this counter is.
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        },
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&path).unwrap();
    checkpoint_testdir::TestDir::adopt(path)
}

#[test]
fn no_replace_publication_never_clobbers_an_existing_canonical_name() {
    let path = root();
    std::fs::create_dir_all(path.join("tmp")).unwrap();
    std::fs::create_dir_all(path.join("objects/aa")).unwrap();
    std::fs::write(path.join("objects/aa/address"), b"attacker").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let staged = authority
        .stage_publication("tmp", "gc-recover", b"validated", PublishOptions::DURABLE)
        .unwrap();
    let error = staged
        .promote_noreplace("objects/aa", "address", PublishOptions::DURABLE)
        .unwrap_err();
    assert!(error.code == "EEXIST" || error.code == "ERROR_FILE_EXISTS");
    assert_eq!(
        std::fs::read(path.join("objects/aa/address")).unwrap(),
        b"attacker"
    );
    assert!(std::fs::read_dir(path.join("tmp"))
        .unwrap()
        .next()
        .is_none());
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn witnessed_regular_file_is_removed_and_parent_is_synced() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    assert_eq!(witness.len(), 5);
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();
    authority.finish_staged_removal(&staged).unwrap();
    assert!(!path.join("victim").exists());
    assert_eq!(
        std::fs::metadata(path.join("gc/run/removals/victim"))
            .unwrap()
            .len(),
        0
    );
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn same_name_attacker_replacement_is_never_deleted_or_certified() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    std::fs::remove_file(path.join("victim")).unwrap();
    std::fs::write(path.join("victim"), b"attacker").unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let error = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap_err();
    assert_eq!(error.code, "fs/file-identity-changed");
    assert_eq!(std::fs::read(path.join("victim")).unwrap(), b"attacker");
    assert!(!path.join("gc/run/removals/victim").exists());
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn crash_stranded_transition_restores_before_a_fresh_decision() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();
    assert!(!path.join("victim").exists());
    assert!(authority
        .restore_staged_removal("victim", "gc/run/removals/victim", &staged)
        .unwrap());
    assert_eq!(std::fs::read(path.join("victim")).unwrap(), b"owned");
    assert!(!path.join("gc/run/removals/victim").exists());
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn recovery_conflict_preserves_both_names_and_refuses() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();
    std::fs::write(path.join("victim"), b"attacker").unwrap();
    let error = authority
        .restore_staged_removal("victim", "gc/run/removals/victim", &staged)
        .unwrap_err();
    assert_eq!(error.code, "fs/removal-recovery-conflict");
    assert_eq!(std::fs::read(path.join("victim")).unwrap(), b"attacker");
    assert_eq!(
        std::fs::read(path.join("gc/run/removals/victim")).unwrap(),
        b"owned"
    );
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn final_effect_follows_retained_transition_not_a_same_name_replacement() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();
    std::fs::rename(
        path.join("gc/run/removals/victim"),
        path.join("gc/run/removals/displaced"),
    )
    .unwrap();
    std::fs::write(path.join("gc/run/removals/victim"), b"attacker").unwrap();
    let error = authority.finish_staged_removal(&staged).unwrap_err();
    assert_eq!(error.code, "fs/file-identity-changed");
    assert_eq!(
        std::fs::read(path.join("gc/run/removals/victim")).unwrap(),
        b"attacker"
    );
    assert_eq!(
        std::fs::read(path.join("gc/run/removals/displaced")).unwrap(),
        b"owned",
        "finish_staged_removal must never truncate the old inode"
    );
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn atomic_stage_and_restore_never_replace_a_racing_destination() {
    let path = root();
    std::fs::write(path.join("victim"), b"owned").unwrap();
    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    std::fs::write(path.join("gc/run/removals/victim"), b"planted").unwrap();
    let error = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap_err();
    assert_eq!(error.code, "fs/removal-transition-exists");
    assert_eq!(std::fs::read(path.join("victim")).unwrap(), b"owned");
    assert_eq!(
        std::fs::read(path.join("gc/run/removals/victim")).unwrap(),
        b"planted"
    );
    std::fs::remove_dir_all(&path).unwrap();
}

#[test]
fn hard_linked_staged_removal_swaps_marker_without_truncating_shared_inode() {
    let path = root();
    let outside = root();
    std::fs::write(path.join("victim"), b"shared-payload").unwrap();
    let backup_before = outside.join("backup-before-stage");
    std::fs::hard_link(path.join("victim"), &backup_before).unwrap();

    let authority = PlatformRootedDir::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    authority.ensure_dir_all("gc/run/removals").unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();
    // Simulate a backup hard-linking the staged file right before the swap.
    let backup_staged = outside.join("backup-from-staged");
    std::fs::hard_link(path.join("gc/run/removals/victim"), &backup_staged).unwrap();

    authority.finish_staged_removal(&staged).unwrap();
    assert!(!path.join("victim").exists());
    assert_eq!(
        std::fs::metadata(path.join("gc/run/removals/victim"))
            .unwrap()
            .len(),
        0,
        "staged name should be atomically replaced by a fresh 0-byte marker"
    );
    assert_eq!(
        std::fs::read(&backup_before).unwrap(),
        b"shared-payload",
        "pre-existing hard link must keep its bytes intact"
    );
    assert_eq!(
        std::fs::read(&backup_staged).unwrap(),
        b"shared-payload",
        "hard link created at staged path just before swap must keep its bytes intact"
    );
    std::fs::remove_dir_all(&outside).unwrap();
    std::fs::remove_dir_all(&path).unwrap();
}

/// A platform directory without the atomic exchange (`replace_verified`
/// keeps the fail-closed `Unsupported` default). With `FORWARD_ENTRY = false`
/// it also keeps the `Unsupported` default of `open_entry_for_removal`, so
/// best-effort cleanup has to take the by-name fallback on every platform.
struct NoExchangeDir<const FORWARD_ENTRY: bool>(PlatformDir);

impl<const FORWARD_ENTRY: bool> DirHandle for NoExchangeDir<FORWARD_ENTRY> {
    fn open_root(path: &Path) -> io::Result<Self> {
        PlatformDir::open_root(path).map(Self)
    }
    fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
        self.0.open_subdir(name).map(Self)
    }
    fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
        self.0.open_subdir_no_xdev(name).map(Self)
    }
    fn open_subdir_read(&self, name: &OsStr) -> io::Result<Self> {
        self.0.open_subdir_read(name).map(Self)
    }
    fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }
    fn open_file(&self, name: &OsStr) -> io::Result<File> {
        self.0.open_file(name)
    }
    fn open_file_write(&self, name: &OsStr) -> io::Result<File> {
        self.0.open_file_write(name)
    }
    fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta> {
        self.0.symlink_metadata(name)
    }
    fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
        self.0.read_link(name)
    }
    fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
        self.0.entries()
    }
    fn create_dir(&self, name: &OsStr) -> io::Result<()> {
        self.0.create_dir(name)
    }
    fn create_staging(&self, name: &OsStr) -> io::Result<File> {
        self.0.create_staging(name)
    }
    fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        self.0.rename(from, &dest_dir.0, to)
    }
    fn rename_noreplace(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
        self.0.rename_noreplace(from, &dest_dir.0, to)
    }
    // Deliberately inherits the default fail-closed `replace_verified` (`Unsupported`).
    fn remove_file(&self, name: &OsStr) -> io::Result<()> {
        self.0.remove_file(name)
    }
    fn open_entry_for_removal(&self, name: &OsStr) -> io::Result<File> {
        if FORWARD_ENTRY {
            self.0.open_entry_for_removal(name)
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "this backend cannot open an entry itself for removal",
            ))
        }
    }
    fn remove_opened_file(&self, name: &OsStr, opened: &File) -> io::Result<()> {
        self.0.remove_opened_file(name, opened)
    }
    fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        self.0.remove_dir(name)
    }
    fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        self.0.create_symlink(target, name)
    }
    fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        self.0.chmod(name, mode)
    }
    fn sync_dir(&self) -> io::Result<bool> {
        self.0.sync_dir()
    }
    fn identity(&self) -> io::Result<HandleIdentity> {
        self.0.identity()
    }
    fn probe_replace(&self, name: &OsStr) -> io::Result<Option<ReplaceProbe>> {
        self.0.probe_replace(name)
    }
    fn name_semantics(&self) -> NameSemantics {
        self.0.name_semantics()
    }
}

#[test]
fn finish_staged_removal_refuses_when_exchange_is_unavailable_without_blind_replace() {
    refuses_without_exchange_and_cleans_marker::<true>();
}

/// A backend that keeps the documented `Unsupported` default for
/// `open_entry_for_removal` must still get its marker cleaned up (by name,
/// after an identity check), not leaked. Before the fallback existed, Windows
/// skipped the cleanup outright.
#[test]
fn finish_staged_removal_cleans_marker_when_entry_open_is_unsupported() {
    refuses_without_exchange_and_cleans_marker::<false>();
}

/// A staging file discarded through a backend without
/// `open_entry_for_removal` is still removed.
#[test]
fn discarded_staging_is_removed_when_entry_open_is_unsupported() {
    let path = root();
    std::fs::create_dir_all(path.join("tmp")).unwrap();
    let authority = checkpoint_fs::RootedDir::<NoExchangeDir<false>>::open(&path).unwrap();
    let staged = authority
        .stage_publication("tmp", "discard", b"bytes", PublishOptions::DURABLE)
        .unwrap();
    let name = staged.staging_name().to_owned();
    assert!(path.join("tmp").join(&name).exists());
    staged.discard();
    assert!(
        !path.join("tmp").join(&name).exists(),
        "discarded staging must be removed through the by-name fallback"
    );
    let dropped = authority
        .stage_publication("tmp", "dropped", b"bytes", PublishOptions::DURABLE)
        .unwrap();
    let name = dropped.staging_name().to_owned();
    drop(dropped);
    assert!(
        !path.join("tmp").join(&name).exists(),
        "dropped staging must be removed through the by-name fallback"
    );
    std::fs::remove_dir_all(&path).unwrap();
}

fn refuses_without_exchange_and_cleans_marker<const FORWARD_ENTRY: bool>() {
    let path = root();
    std::fs::create_dir_all(path.join("gc/run/removals")).unwrap();
    std::fs::write(path.join("victim"), b"must-not-blind-replace").unwrap();
    let authority = checkpoint_fs::RootedDir::<NoExchangeDir<FORWARD_ENTRY>>::open(&path).unwrap();
    let witness = authority.witness_regular_file("victim").unwrap().unwrap();
    let staged = authority
        .stage_witnessed_removal("victim", "gc/run/removals/victim", &witness)
        .unwrap()
        .unwrap();

    let err = authority
        .finish_staged_removal(&staged)
        .expect_err("missing atomic exchange must refuse, never fall back to blind replace");
    assert_eq!(err.kind, checkpoint_format::ErrorKind::Io, "{err}");
    assert_eq!(
        std::fs::read(path.join("gc/run/removals/victim")).unwrap(),
        b"must-not-blind-replace",
        "staged file must stay untouched when exchange is unavailable"
    );
    let markers: Vec<_> = std::fs::read_dir(path.join("gc/run/removals"))
        .unwrap()
        .flatten()
        .filter(|e| checkpoint_fs::is_removal_marker_name(&e.file_name().to_string_lossy()))
        .collect();
    assert!(
        markers.is_empty(),
        "temp marker must be cleaned up on error"
    );
    std::fs::remove_dir_all(&path).unwrap();
}
