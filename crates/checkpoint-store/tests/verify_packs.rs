//! `verify` over a store whose blobs are packed: full verify rehashes the
//! packed bytes, `--quick` answers presence from the index, damaged and
//! unreadable packs and unknown pack-directory files are reported, and
//! orphan accounting includes packed objects.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_format::{sha256_hex, JsonValue};
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::verify_store;
use checkpoint_store::save::{captured_files_lane, save_prefix, SaveArgs};
use checkpoint_store::{init_store, Publisher};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
    store: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "ckpt-verify-packs-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("proj");
        for (rel, body) in [
            ("a.txt", "alpha verify payload\n"),
            ("b.txt", "bravo verify payload\n"),
            ("sub/c.txt", "charlie verify payload\n"),
        ] {
            let path = project.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let store = root.join("store");
        init_store(&store, "proj", "root", || 1_787_000_000_000).unwrap();
        let publisher = Publisher::open(&store).unwrap();
        let clock = || "2026-08-17T20:53:20.000Z".to_string();
        let files = captured_files_lane(
            &publisher,
            &project,
            &CaptureRequest {
                store_root: Some(store.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        save_prefix(
            &publisher,
            "proj",
            "root",
            &SaveArgs {
                source_tree: Some(&project),
                ..SaveArgs::new(vec![("files".to_string(), files)], &clock())
            },
        )
        .unwrap();
        Fixture { root, store }
    }

    fn verify(&self, read_data: bool) -> JsonValue {
        verify_store(&StoreReader::new(&self.store), read_data, || 0.0).unwrap()
    }

    /// The pack of the contents. The file list is in the other one.
    fn pack(&self) -> PathBuf {
        let mut packs: Vec<PathBuf> = std::fs::read_dir(self.store.join("objects/pack"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(packs.len(), 2, "the contents, and the list");
        packs.sort_by_key(|pack| std::fs::read(pack).unwrap().len());
        packs.pop().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.root);
    }
}

fn state(report: &JsonValue) -> &str {
    report
        .as_object()
        .unwrap()
        .get("state")
        .and_then(JsonValue::as_str)
        .unwrap()
}

fn finding_qs(report: &JsonValue) -> Vec<String> {
    let JsonValue::Array(rows) = report.as_object().unwrap().get("findings").unwrap() else {
        panic!("findings is an array");
    };
    rows.iter()
        .map(|row| {
            row.as_object()
                .unwrap()
                .get("q")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

fn orphans(report: &JsonValue) -> (i64, i64) {
    let o = report
        .as_object()
        .unwrap()
        .get("orphans")
        .and_then(JsonValue::as_object)
        .unwrap();
    let get = |k: &str| match o.get(k) {
        Some(JsonValue::Int(n)) => *n,
        other => panic!("orphans.{k}: {other:?}"),
    };
    (get("objects"), get("bytes"))
}

#[test]
fn full_verify_of_a_packed_store_is_intact_and_reports_the_pack() {
    let fx = Fixture::new("intact");
    let report = fx.verify(true);
    assert_eq!(state(&report), "intact", "{report:?}");
    let packs = report
        .as_object()
        .unwrap()
        .get("packs")
        .and_then(JsonValue::as_object)
        .expect("a store with packs carries a packs section");
    assert_eq!(packs.get("count"), Some(&JsonValue::Int(2)));
    assert_eq!(
        orphans(&report),
        (0, 0),
        "pack files are not orphan objects"
    );
}

#[test]
fn quick_verify_answers_presence_from_the_index() {
    let fx = Fixture::new("quick");
    let report = fx.verify(false);
    // Presence is not integrity: quick never says intact for object bytes.
    assert_eq!(state(&report), "cannot-tell");
    assert!(finding_qs(&report).iter().all(|q| q != "object-present"));
}

#[test]
fn a_damaged_packed_entry_is_damage_not_absence() {
    let fx = Fixture::new("damaged");
    let pack = fx.pack();
    let mut bytes = std::fs::read(&pack).unwrap();
    bytes[16 + 41 + 1] ^= 0xff;
    std::fs::write(&pack, bytes).unwrap();
    let report = fx.verify(true);
    assert_eq!(state(&report), "damaged");
    let qs = finding_qs(&report);
    assert!(qs.iter().any(|q| q == "object-verifies"), "{qs:?}");
    assert!(
        qs.iter().all(|q| q != "object-present"),
        "never reported missing"
    );
}

#[test]
fn a_torn_pack_is_reported_unreadable_and_its_objects_are_not_called_gone() {
    let fx = Fixture::new("torn");
    let pack = fx.pack();
    let len = std::fs::metadata(&pack).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&pack)
        .unwrap()
        .set_len(len - 9)
        .unwrap();
    let report = fx.verify(true);
    assert_eq!(state(&report), "damaged");
    assert!(finding_qs(&report).iter().any(|q| q == "pack-readable"));
}

#[test]
fn an_entry_header_that_disagrees_with_the_index_is_damage() {
    let fx = Fixture::new("header");
    let pack = fx.pack();
    let mut bytes = std::fs::read(&pack).unwrap();
    // The first entry's hash field, inside its header (offset 16 + 1).
    bytes[16 + 1] ^= 0x01;
    std::fs::write(&pack, bytes).unwrap();
    let report = fx.verify(true);
    assert_eq!(state(&report), "damaged");
    assert!(finding_qs(&report).iter().any(|q| q == "pack-entry-header"));
}

#[test]
fn unknown_files_in_the_pack_directory_are_reported_not_judged() {
    let fx = Fixture::new("unknown");
    std::fs::write(fx.store.join("objects/pack/NOTES.txt"), b"hello").unwrap();
    let report = fx.verify(true);
    assert_eq!(state(&report), "intact");
    let packs = report
        .as_object()
        .unwrap()
        .get("packs")
        .and_then(JsonValue::as_object)
        .unwrap();
    let unknown = packs.get("unknown").and_then(JsonValue::as_array).unwrap();
    assert_eq!(unknown.len(), 1);
}

#[test]
fn packed_objects_nothing_references_count_as_orphans() {
    let fx = Fixture::new("orphans");
    let extra = b"an object no record names\n".to_vec();
    let (bytes, name) = {
        // A second pack holding one unreferenced object (the writer's own
        // format helper is reachable through the reader crate).
        checkpoint_cas::pack::encode_pack(&[(extra.as_slice(), 5)])
    };
    std::fs::write(fx.store.join(format!("objects/pack/{name}.pack")), bytes).unwrap();
    let report = fx.verify(true);
    assert_eq!(state(&report), "intact");
    assert_eq!(orphans(&report), (1, extra.len() as i64));
    let _ = sha256_hex(&extra);
    let _: &Path = &fx.store;
}

#[test]
fn verify_with_authority_under_dt_unknown_loads_packs_and_treats_metadata_error_as_cannot_tell() {
    let fx = Fixture::new("dt-unknown");
    let pack_file = fx
        .pack()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let pack_rel = format!("objects/pack/{pack_file}");
    let authority = checkpoint_fs::PlatformRootedDir::open(&fx.store).unwrap();

    // Part 1: under DT_UNKNOWN, packs resolve via authority metadata and verify INTACT.
    {
        let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
        let store = StoreReader::from_authority(&fx.store, &authority).unwrap();
        let report = verify_store(&store, true, || 0.0).unwrap();
        assert_eq!(state(&report), "intact", "{report:?}");
        let packs = report
            .as_object()
            .unwrap()
            .get("packs")
            .and_then(JsonValue::as_object)
            .unwrap();
        assert_eq!(packs.get("count"), Some(&JsonValue::Int(2)));
    }

    // Part 2: metadata failure on the DT_UNKNOWN pack is CANNOT TELL, never DAMAGED.
    {
        let _unknown = checkpoint_fs::dt_unknown_test::force_unknown_entries();
        let _meta = checkpoint_fs::dt_unknown_test::on_metadata(move |rel| {
            if rel == pack_rel {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected EACCES on pack metadata",
                ));
            }
            Ok(())
        });
        let store = StoreReader::from_authority(&fx.store, &authority).unwrap();
        let report = verify_store(&store, true, || 0.0).unwrap();
        assert_eq!(state(&report), "cannot-tell", "{report:?}");
        let JsonValue::Array(rows) = report.as_object().unwrap().get("findings").unwrap() else {
            panic!("findings is an array");
        };
        assert!(
            rows.iter().any(|row| {
                let obj = row.as_object().unwrap();
                obj.get("q") == Some(&JsonValue::from("pack-readable"))
                    && obj.get("state") == Some(&JsonValue::from("cannot-tell"))
            }),
            "expected pack-readable cannot-tell row: {rows:?}"
        );
        assert!(
            rows.iter().all(|row| {
                row.as_object().unwrap().get("state") != Some(&JsonValue::from("damaged"))
            }),
            "metadata failure must never report damaged: {rows:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn verify_mode_000_pack_on_typed_listing_is_cannot_tell_not_damaged() {
    use std::os::unix::fs::PermissionsExt;

    struct RestoreMode(std::path::PathBuf);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
        }
    }

    let fx = Fixture::new("mode-000-typed");
    let pack_path = fx.pack();
    std::fs::set_permissions(&pack_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _restore = RestoreMode(pack_path.clone());
    if std::fs::File::open(&pack_path).is_ok() {
        eprintln!(
            "SKIP verify_mode_000_pack_on_typed_listing_is_cannot_tell_not_damaged: \
             chmod 000 did not deny read (running as root or CAP_DAC_OVERRIDE)"
        );
        return;
    }

    let authority = checkpoint_fs::PlatformRootedDir::open(&fx.store).unwrap();
    let stores = [
        StoreReader::from_authority(&fx.store, &authority).unwrap(),
        StoreReader::new(&fx.store),
    ];
    for store in stores {
        let report = verify_store(&store, true, || 0.0).unwrap();
        assert_eq!(state(&report), "cannot-tell", "{report:?}");
        let JsonValue::Array(rows) = report.as_object().unwrap().get("findings").unwrap() else {
            panic!("findings is an array");
        };
        assert!(
            rows.iter().any(|row| {
                let obj = row.as_object().unwrap();
                obj.get("q") == Some(&JsonValue::from("pack-readable"))
                    && obj.get("state") == Some(&JsonValue::from("cannot-tell"))
                    && obj
                        .get("detail")
                        .and_then(JsonValue::as_str)
                        .is_some_and(|d| d.starts_with("i/o error:"))
            }),
            "expected pack-readable cannot-tell row with i/o error detail: {rows:?}"
        );
        assert!(
            rows.iter().all(|row| {
                row.as_object().unwrap().get("state") != Some(&JsonValue::from("damaged"))
            }),
            "mode-000 pack on a typed listing must report cannot-tell, never damaged: {rows:?}"
        );
    }
}

#[test]
fn verify_unsupported_pack_version_is_cannot_tell_not_damaged() {
    let fx = Fixture::new("unsupported-version");
    let pack_path = fx.pack();
    let mut bytes = std::fs::read(&pack_path).unwrap();

    // A newer pack format version (2) cannot be read by this build: CANNOT TELL.
    bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
    std::fs::write(&pack_path, &bytes).unwrap();
    let authority = checkpoint_fs::PlatformRootedDir::open(&fx.store).unwrap();
    for store in [
        StoreReader::from_authority(&fx.store, &authority).unwrap(),
        StoreReader::new(&fx.store),
    ] {
        let report = verify_store(&store, true, || 0.0).unwrap();
        assert_eq!(state(&report), "cannot-tell", "{report:?}");
        let JsonValue::Array(rows) = report.as_object().unwrap().get("findings").unwrap() else {
            panic!("findings is an array");
        };
        assert!(
            rows.iter().any(|row| {
                let obj = row.as_object().unwrap();
                obj.get("q") == Some(&JsonValue::from("pack-readable"))
                    && obj.get("state") == Some(&JsonValue::from("cannot-tell"))
                    && obj.get("detail") == Some(&JsonValue::from("unsupported pack version 2"))
            }),
            "expected pack-readable cannot-tell row for newer pack version: {rows:?}"
        );
        assert!(
            rows.iter().all(|row| {
                row.as_object().unwrap().get("state") != Some(&JsonValue::from("damaged"))
            }),
            "newer pack version must report cannot-tell, never damaged: {rows:?}"
        );
    }

    // Version 0 never existed: malformed header -> DAMAGED.
    bytes[8..12].copy_from_slice(&0u32.to_le_bytes());
    std::fs::write(&pack_path, &bytes).unwrap();
    let report = fx.verify(true);
    assert_eq!(state(&report), "damaged", "{report:?}");
    let JsonValue::Array(rows) = report.as_object().unwrap().get("findings").unwrap() else {
        panic!("findings is an array");
    };
    assert!(
        rows.iter().any(|row| {
            let obj = row.as_object().unwrap();
            obj.get("q") == Some(&JsonValue::from("pack-readable"))
                && obj.get("state") == Some(&JsonValue::from("damaged"))
                && obj.get("detail") == Some(&JsonValue::from("unsupported pack version 0"))
        }),
        "expected pack-readable damaged row for version 0: {rows:?}"
    );
}
