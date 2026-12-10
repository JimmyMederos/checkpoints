use super::*;
use crate::publish::tests::TempRoot;
use checkpoint_fs::{directory_sync_test::observe, PublishOptions, StdRootedDir};
use std::io;
use std::os::unix::fs::symlink;
use std::sync::{Arc, Mutex};

#[test]
fn pack_promotion_reports_post_rename_verification_failure() {
    let root = TempRoot::new();
    let publisher = Publisher::open(&root.0).unwrap();
    let pack = || {
        let mut writer = PackWriter::new(&publisher, u64::MAX);
        writer
            .append(&Sha256::digest(b"pack bytes"), b"pack bytes", 1)
            .unwrap();
        let pack = writer.finish().unwrap().unwrap();
        pack.staged.sync_file().unwrap();
        pack
    };

    let first = pack();
    let name = format!("{}.pack", first.name);
    let destination = root.0.join(PACK_DIR).join(&name);
    let interfere = |point: &str| {
        if point == "save:promoted" {
            std::fs::rename(&destination, destination.with_extension("moved")).unwrap();
            symlink("missing", &destination).unwrap();
        }
    };
    let err = publisher
        .promote_pack(
            first.staged,
            &first.name,
            &first.required,
            PublishOptions {
                on_boundary: Some(&interfere),
                ..PublishOptions::ATOMIC_ONLY
            },
        )
        .unwrap_err();
    assert_eq!(err.kind, checkpoint_format::ErrorKind::Refusal, "{err}");
    assert_eq!(
        err.detail.get("reason").and_then(JsonValue::as_str),
        Some("identity"),
        "{err}"
    );
    assert!(std::fs::symlink_metadata(&destination)
        .unwrap()
        .is_symlink());

    // A collision at the no-replace rename is different: another publisher
    // reached the same immutable address first.
    std::fs::remove_file(&destination).unwrap();
    let second = pack();
    assert_eq!(format!("{}.pack", second.name), name);
    let source = root.0.join("tmp").join(second.staged.staging_name());
    let race = || {
        std::fs::copy(&source, &destination).unwrap();
    };
    publisher
        .promote_pack(
            second.staged,
            &second.name,
            &second.required,
            PublishOptions {
                on_pre_promote: Some(&race),
                ..PublishOptions::ATOMIC_ONLY
            },
        )
        .unwrap();
    assert!(destination.is_file());
}

#[test]
fn failed_input_removal_sync_refuses_pack_consolidation() {
    let root = TempRoot::new();
    crate::init_store(&root.0, "proj", "root", || 1_787_000_000_000).unwrap();
    let publisher = Publisher::open(&root.0).unwrap();
    let inputs: &[&[u8]] = &[b"one pack", b"a different pack"];
    for bytes in inputs {
        publisher
            .with_batch(|batch| batch.publish_bytes("blob", bytes))
            .unwrap();
    }
    let set = publisher.blob_reader().unwrap().refresh_pack_set().unwrap();
    assert_eq!(set.packs().len(), 2);
    let pack_dir = root.0.join(PACK_DIR);
    let dir = StdRootedDir::open(&pack_dir).unwrap().identity();
    let originals: Vec<_> = set
        .packs()
        .iter()
        .map(|pack| pack_dir.join(format!("{}.pack", pack.name)))
        .collect();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let hook = observe({
        let seen = Arc::clone(&seen);
        let originals = originals.clone();
        move |id| {
            if id == dir {
                let remaining = originals.iter().filter(|path| path.exists()).count();
                seen.lock().unwrap().push(remaining);
                if remaining == 0 {
                    return Err(io::Error::from_raw_os_error(5)); // EIO
                }
            }
            Ok(())
        }
    });
    let err = publisher
        .merge_group(&set, &[0, 1])
        .err()
        .expect("input removal sync must propagate");
    assert_eq!(err.code, CONSOLIDATION_NOT_DURABLE, "{err}");
    assert_eq!(err.detail.get("cause"), Some(&JsonValue::from("EIO")));
    assert_eq!(*seen.lock().unwrap(), [2, 0]);
    drop(hook);
    assert!(originals.iter().all(|path| !path.exists()));
    let reader = BlobReader::new(publisher.paths());
    for bytes in inputs {
        let hash = ContentHash::new(sha256_hex(bytes)).unwrap();
        assert_eq!(&reader.read_bytes(&hash).unwrap(), bytes);
    }
}
