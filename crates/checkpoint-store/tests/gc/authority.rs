use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_store::{garbage_collect, GcRequest};

use super::support::{add_orphans, fixture, with_clock};

pub(super) fn wait_for(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(Instant::now() < deadline, "GC pause seam did not engage");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn paused_gc(
    root: PathBuf,
    seam: &'static str,
) -> std::thread::JoinHandle<Result<checkpoint_store::GcOutcome, checkpoint_format::CheckpointError>>
{
    std::env::set_var("CHECKPOINT_ALLOW_PAUSE_POINTS", "1");
    std::env::set_var("CHECKPOINT_PAUSE_AT", seam);
    std::thread::spawn(move || {
        garbage_collect(GcRequest {
            root,
            consented: true,
            project_id: None,
        })
    })
}

pub(super) fn clear_pause_env() {
    for name in [
        "CHECKPOINT_ALLOW_PAUSE_POINTS",
        "CHECKPOINT_PAUSE_AT",
        "CHECKPOINT_PAUSE_SIGNAL",
        "CHECKPOINT_PAUSE_RELEASE",
    ] {
        std::env::remove_var(name);
    }
}

#[test]
fn persistent_root_replacement_refuses_at_every_gc_authority_boundary() {
    for seam in checkpoint_format::seam::GC_PAUSE_POINTS
        .iter()
        .copied()
        .filter(|seam| {
            !seam.starts_with("gc:transition-validated")
                && !seam.starts_with("gc:recovery-preflight")
                && !seam.starts_with("gc:recovery-target")
        })
    {
        with_clock("4102444800000", || {
            let root = fixture();
            let replacement = fixture();
            let (original_record, original_blob) = add_orphans(&root);
            let (replacement_record, replacement_blob) = add_orphans(&replacement);
            let displaced = root.with_extension("original");
            let signal = root.with_extension("signal");
            let release = root.with_extension("release");
            std::env::set_var("CHECKPOINT_PAUSE_SIGNAL", &signal);
            std::env::set_var("CHECKPOINT_PAUSE_RELEASE", &release);
            let child = paused_gc(root.clone(), seam);
            wait_for(&signal);
            std::fs::rename(&root, &displaced).unwrap();
            std::fs::rename(&replacement, &root).unwrap();
            std::fs::write(&release, b"release\n").unwrap();
            let error = match child.join().unwrap() {
                Ok(_) => panic!("GC unexpectedly succeeded at {seam}"),
                Err(error) => error,
            };
            assert_eq!(error.code, "fs/root-identity-changed", "{seam}");
            assert!(displaced
                .join(original_record.strip_prefix(&root).unwrap())
                .exists());
            assert!(displaced
                .join(original_blob.strip_prefix(&root).unwrap())
                .exists());
            assert!(root
                .join(replacement_record.strip_prefix(&replacement).unwrap())
                .exists());
            assert!(root
                .join(replacement_blob.strip_prefix(&replacement).unwrap())
                .exists());
            assert!(!root.join("gc").exists(), "{seam}");
            clear_pause_env();
            let _ = std::fs::remove_file(signal);
            let _ = std::fs::remove_file(release);
            std::fs::remove_dir_all(root).unwrap();
            std::fs::remove_dir_all(displaced).unwrap();
        });
    }
}

#[test]
fn swap_back_cannot_mix_an_attacker_mark_with_the_original_sweep() {
    with_clock("4102444800000", || {
        let root = fixture();
        let attacker = fixture();
        let (original_record, original_blob) = add_orphans(&root);
        let (attacker_record, attacker_blob) = add_orphans(&attacker);
        let displaced = root.with_extension("original");
        let attacker_displaced = root.with_extension("attacker");
        let signal = root.with_extension("signal");
        let release = root.with_extension("release");
        std::env::set_var("CHECKPOINT_PAUSE_SIGNAL", &signal);
        std::env::set_var("CHECKPOINT_PAUSE_RELEASE", &release);
        let child = paused_gc(root.clone(), "gc:authority-opened-before-mark");
        wait_for(&signal);
        std::fs::rename(&root, &displaced).unwrap();
        std::fs::rename(&attacker, &root).unwrap();
        std::fs::rename(&root, &attacker_displaced).unwrap();
        std::fs::rename(&displaced, &root).unwrap();
        std::fs::write(&release, b"release\n").unwrap();
        child.join().unwrap().unwrap();
        assert!(!original_record.exists());
        assert!(!original_blob.exists());
        assert!(attacker_displaced
            .join(attacker_record.strip_prefix(&attacker).unwrap())
            .exists());
        assert!(attacker_displaced
            .join(attacker_blob.strip_prefix(&attacker).unwrap())
            .exists());
        clear_pause_env();
        let _ = std::fs::remove_file(signal);
        let _ = std::fs::remove_file(release);
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(attacker_displaced).unwrap();
    });
}

#[test]
fn replacement_store_writer_lock_is_never_bypassed() {
    with_clock("4102444800000", || {
        let root = fixture();
        let replacement = fixture();
        let (original_record, original_blob) = add_orphans(&root);
        let (replacement_record, replacement_blob) = add_orphans(&replacement);
        let mut replacement_lock = checkpoint_store::StoreLock::new(&replacement).unwrap();
        replacement_lock.acquire("writer").unwrap();
        let displaced = root.with_extension("original");
        let signal = root.with_extension("signal");
        let release = root.with_extension("release");
        std::env::set_var("CHECKPOINT_PAUSE_SIGNAL", &signal);
        std::env::set_var("CHECKPOINT_PAUSE_RELEASE", &release);
        let child = paused_gc(root.clone(), "gc:authority-opened-before-lock");
        wait_for(&signal);
        std::fs::rename(&root, &displaced).unwrap();
        std::fs::rename(&replacement, &root).unwrap();
        std::fs::write(&release, b"release\n").unwrap();
        let error = child.join().unwrap().unwrap_err();
        assert_eq!(error.code, "fs/root-identity-changed");
        assert!(displaced
            .join(original_record.strip_prefix(&root).unwrap())
            .exists());
        assert!(displaced
            .join(original_blob.strip_prefix(&root).unwrap())
            .exists());
        assert!(root
            .join(replacement_record.strip_prefix(&replacement).unwrap())
            .exists());
        assert!(root
            .join(replacement_blob.strip_prefix(&replacement).unwrap())
            .exists());
        clear_pause_env();
        let _ = replacement_lock.release();
        let _ = std::fs::remove_file(signal);
        let _ = std::fs::remove_file(release);
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(displaced).unwrap();
    });
}
