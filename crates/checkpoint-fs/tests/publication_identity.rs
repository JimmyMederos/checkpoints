//! Cross-platform hostile verification of the publication identity leg.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]

mod support;

use checkpoint_fs::{PlatformRootedDir, PublishOptions};
use support::TempDir;

#[test]
fn final_name_swapped_for_a_regular_file_refuses_identity() {
    let base = TempDir::new("swap-regular");
    let root_path = base.path().join("store");
    std::fs::create_dir(&root_path).unwrap();
    let root = PlatformRootedDir::open(&root_path).unwrap();
    let staged = root
        .stage_publication("tmp", "blob", b"staged bytes", PublishOptions::DURABLE)
        .unwrap();

    let final_path = root_path.join("objects/2c/deadbeef");
    let swap = std::sync::Mutex::new(Some(final_path.clone()));
    let on_boundary = move |name: &str| {
        if name == "save:promoted" {
            let path = swap.lock().unwrap().take().expect("fired twice");
            std::fs::remove_file(&path).unwrap();
            // Make immediate identifier reuse attractive. The live staging
            // handle must keep the published identity allocated until final
            // verification on Unix, NTFS, and ReFS.
            for round in 0..128 {
                std::fs::write(&path, format!("attacker-{round}")).unwrap();
                std::fs::remove_file(&path).unwrap();
            }
            std::fs::write(&path, b"attacker bytes").unwrap();
        }
    };
    let options = PublishOptions {
        fsync: true,
        on_boundary: Some(&on_boundary),
        on_pre_promote: None,
        expected_content: None,
    };
    let err = staged
        .promote("objects/2c", "deadbeef", options)
        .unwrap_err();

    assert_eq!(err.code, "fs/promote-unverified", "{err}");
    assert_eq!(
        err.detail.get("reason"),
        Some(&checkpoint_format::JsonValue::from("identity"))
    );
    assert_eq!(std::fs::read(&final_path).unwrap(), b"attacker bytes");
    let leftovers: Vec<_> = std::fs::read_dir(root_path.join("tmp")).unwrap().collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
