use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::{CheckpointError, JsonValue};

use crate::PlatformRootedDir;

const CANONICAL: &str = "objects/victim";
const QUARANTINE: &str = "quarantine/victim";
const ORIGINAL: &[u8] = b"original";
const REPLACEMENT: &[u8] = b"replaced";

type StepHook = Box<dyn FnOnce() -> io::Result<()>>;
thread_local! {
    static BEFORE_STEP: RefCell<Option<(&'static str, StepHook)>> = const { RefCell::new(None) };
}

fn arm_step(op: &'static str, action: impl FnOnce() -> io::Result<()> + 'static) {
    BEFORE_STEP.with(|slot| {
        assert!(slot.borrow_mut().replace((op, Box::new(action))).is_none());
    });
}

pub(super) fn before_step(op: &str) -> io::Result<()> {
    let hook = BEFORE_STEP.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|(step, _)| *step == op) {
            slot.take()
        } else {
            None
        }
    });
    hook.map_or(Ok(()), |(_, run)| run())
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-removal-rollback-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("objects")).unwrap();
        fs::create_dir(path.join("quarantine")).unwrap();
        fs::write(path.join(CANONICAL), ORIGINAL).unwrap();
        Self(path)
    }

    fn fail_stage_at(
        &self,
        op: &'static str,
        action: impl FnOnce(&Path) -> io::Result<()> + 'static,
    ) -> CheckpointError {
        let root = PlatformRootedDir::open(&self.0).unwrap();
        let witness = root.witness_regular_file(CANONICAL).unwrap().unwrap();
        let path = self.0.clone();
        arm_step(op, move || {
            assert!(!path.join(CANONICAL).exists());
            assert_eq!(fs::read(path.join(QUARANTINE)).unwrap(), ORIGINAL);
            action(&path)
        });
        let result = root.stage_witnessed_removal(CANONICAL, QUARANTINE, &witness);
        assert!(BEFORE_STEP.with(|slot| slot.borrow_mut().take().is_none()));
        result.unwrap_err()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn assert_rolled_back(op: &'static str, fault: rustix::io::Errno, code: &str) {
    let fixture = Fixture::new();
    let error = fixture.fail_stage_at(op, move |_| Err(fault.into()));
    assert_eq!(error.code, code, "{error}");
    assert!(error.message.contains(op), "{error}");
    assert_eq!(fs::read(fixture.0.join(CANONICAL)).unwrap(), ORIGINAL);
    assert_eq!(
        fs::read_dir(fixture.0.join("quarantine")).unwrap().count(),
        0
    );
}

#[test]
fn source_parent_sync_failure_restores_the_witnessed_file() {
    assert_rolled_back("sync removal source parent", rustix::io::Errno::IO, "EIO");
}

#[test]
fn quarantine_parent_sync_failure_restores_the_witnessed_file() {
    assert_rolled_back("sync staged-removal parent", rustix::io::Errno::IO, "EIO");
}

#[test]
fn writable_reopen_failure_restores_the_witnessed_file() {
    assert_rolled_back("verify staged removal", rustix::io::Errno::MFILE, "EMFILE");
}

#[test]
fn identity_read_failure_restores_the_witnessed_file() {
    assert_rolled_back("re-witness staged removal", rustix::io::Errno::IO, "EIO");
}

fn assert_rollback_sync_error(op: &'static str) {
    let fixture = Fixture::new();
    let error = fixture.fail_stage_at("verify staged removal", move |path| {
        let path = path.to_path_buf();
        arm_step(op, move || {
            assert_eq!(fs::read(path.join(CANONICAL)).unwrap(), ORIGINAL);
            assert!(!path.join(QUARANTINE).exists());
            Err(rustix::io::Errno::IO.into())
        });
        Err(rustix::io::Errno::MFILE.into())
    });
    assert_eq!(error.code, "fs/removal-recovery-failed");
    assert_eq!(error.detail.get("moved_back"), Some(&JsonValue::Bool(true)));
    assert!(
        error.message.starts_with(&format!(
            "moved the file back to its original path {CANONICAL:?}, but durability could not be confirmed"
        )),
        "{error}"
    );
    assert!(error.message.contains(op), "{error}");
    assert!(
        error.message.ends_with("Rerun the operation to retry."),
        "{error}"
    );
    assert_eq!(fs::read(fixture.0.join(CANONICAL)).unwrap(), ORIGINAL);
    assert!(!fixture.0.join(QUARANTINE).exists());
}

#[test]
fn rollback_source_sync_failure_reports_the_file_was_restored() {
    assert_rollback_sync_error("sync removal rollback source");
}

#[test]
fn rollback_target_sync_failure_reports_the_file_was_restored() {
    assert_rollback_sync_error("sync removal rollback target");
}

#[test]
fn rollback_reports_quarantine_and_preserves_a_reoccupied_address() {
    let fixture = Fixture::new();
    let error = fixture.fail_stage_at("verify staged removal", |path| {
        fs::write(path.join(CANONICAL), REPLACEMENT).unwrap();
        Err(rustix::io::Errno::IO.into())
    });
    assert_eq!(error.code, "fs/removal-recovery-failed");
    assert_eq!(
        error.detail.get("moved_back"),
        Some(&JsonValue::Bool(false))
    );
    assert!(error.message.contains(QUARANTINE), "{error}");
    assert_eq!(
        error.detail.get("staged"),
        Some(&JsonValue::from(QUARANTINE))
    );
    assert_eq!(
        error.detail.get("recovery_error"),
        Some(&JsonValue::from("EEXIST"))
    );
    assert_eq!(fs::read(fixture.0.join(CANONICAL)).unwrap(), REPLACEMENT);
    assert_eq!(fs::read(fixture.0.join(QUARANTINE)).unwrap(), ORIGINAL);
}

#[test]
fn rollback_refuses_a_replaced_quarantine_entry() {
    let fixture = Fixture::new();
    let error = fixture.fail_stage_at("verify staged removal", |path| {
        fs::rename(path.join(QUARANTINE), path.join("displaced")).unwrap();
        fs::write(path.join(QUARANTINE), REPLACEMENT)
    });
    assert_eq!(error.code, "fs/removal-recovery-failed");
    assert_eq!(
        error.detail.get("staged"),
        Some(&JsonValue::from(QUARANTINE))
    );
    assert_eq!(
        error.detail.get("recovery_error"),
        Some(&JsonValue::from("fs/file-identity-changed"))
    );
    assert!(!fixture.0.join(CANONICAL).exists());
    assert_eq!(fs::read(fixture.0.join(QUARANTINE)).unwrap(), REPLACEMENT);
    assert_eq!(fs::read(fixture.0.join("displaced")).unwrap(), ORIGINAL);
}
