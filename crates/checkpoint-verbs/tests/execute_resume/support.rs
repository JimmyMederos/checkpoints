//! End-to-end proofs for the destructive restore: the full
//! happy path, consent gates, the interrupted-record law, and the StoreRescue minted
//! against a REAL disposable store.

use std::path::{Path, PathBuf};

use checkpoint_format::CheckpointError;
use checkpoint_reconcile::announce::CapturedPaths;
use checkpoint_reconcile::execute::{execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_reconcile::LiveTreeAuthority;
use checkpoint_verbs::{RescueRef, RescueSink};

pub(super) struct TempRoot(pub(super) PathBuf);
impl TempRoot {
    pub(super) fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("ckpt-exec-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempRoot(p)
    }
}
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn authority(root: &Path) -> LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

pub(super) fn sha(bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    sha2::Digest::update(&mut h, bytes);
    format!("{:x}", sha2::Digest::finalize(h))
}

pub(super) struct FakeRescue {
    pub(super) panic_if_called: bool,
}
impl RescueSink for FakeRescue {
    fn capture(&self, root: &Path) -> Result<RescueRef, CheckpointError> {
        if self.panic_if_called {
            panic!("this run must not take a rescue");
        }
        Ok(RescueRef {
            ref_: "restore-rescue@cafe".to_string(),
            head: Some("restore-rescue".to_string()),
            id: None,
            digests: Some(checkpoint_reconcile::RescueDigests::scan(root)?),
        })
    }
}

pub(super) fn args(control: &Path) -> ExecuteArgs<'static> {
    ExecuteArgs {
        control_dir: control.to_path_buf(),
        control: None,
        dry_run: false,
    }
}

pub(super) fn run(
    root: &TempRoot,
    plan: &RestorePlan,
    a: &ExecuteArgs,
    rescue: &FakeRescue,
    captured: Option<&CapturedPaths>,
) -> Result<checkpoint_reconcile::execute::ExecuteOutcome, checkpoint_format::CheckpointError> {
    let auth = authority(&root.0);
    // CONFIRM FIRST: the typed token binds this exact plan + root.
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        plan,
        captured,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();
    execute_restore::<FakeRescue>(
        &auth,
        plan,
        a,
        Some(&token),
        Some(rescue),
        None,
        captured,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
}
