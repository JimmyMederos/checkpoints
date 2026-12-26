//! A stored part of a file list that is damaged or gone is written anew by the
//! next save that has the same part, and `verify` then says intact.

use std::path::Path;

use checkpoint_capture::payload::CaptureRequest;
use checkpoint_format::files_list::List;
use checkpoint_format::{parse_json_bytes, ContentHash, JsonValue, RecordId};
use checkpoint_history::lanes::{open_lane, FILES_LANE};
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::verify::verify_store;
use checkpoint_store::save::captured_files_lane;
use checkpoint_store::{
    checkpoint_if_changed, init_store, CheckpointArgs, CheckpointReceipt, Publisher,
};
use checkpoint_testdir::{damage_stored, remove_stored, TestDir};

const NOW: u64 = 1_787_000_000_000;

struct World {
    dir: TestDir,
}

impl World {
    /// A project of 80 files with one checkpoint of them.
    fn new(tag: &str, packed: bool) -> (World, CheckpointReceipt) {
        let dir =
            std::env::temp_dir().join(format!("ckpt-list-repair-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("project/src")).unwrap();
        let world = World {
            dir: TestDir::adopt(dir),
        };
        for at in 0..80 {
            let path = world.dir.join(format!("project/src/{at:03}.rs"));
            std::fs::write(path, format!("file {at}\n")).unwrap();
        }
        init_store(&world.store(), "proj", "root", || NOW).unwrap();
        let first = world.save("2026-08-17T20:53:20.000Z");
        assert!(!first.unchanged);
        if !packed {
            // Keep loose-object repair coverage without writing codec 2 to a
            // legacy store. Schema 3 accepts either layout on read.
            let store = world.store();
            let packs = StoreReader::new(&store).blobs.pack_set().unwrap();
            assert!(!packs.packs().is_empty());
            for pack in packs.packs() {
                for entry in &pack.index.entries {
                    let hash = checkpoint_cas::pack::hex_from_raw(&entry.hash);
                    let dir = store.join("objects").join(&hash[..2]);
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join(hash), pack.verify_entry_bytes(entry).unwrap())
                        .unwrap();
                }
            }
            drop(packs);
            std::fs::remove_dir_all(store.join("objects/pack")).unwrap();
        }
        (world, first)
    }

    fn store(&self) -> std::path::PathBuf {
        self.dir.join("store")
    }

    fn save(&self, ts: &str) -> CheckpointReceipt {
        // A new process each time: nothing is known of the store.
        let publisher = Publisher::open(&self.store()).unwrap();
        let project = self.dir.join("project");
        let files = captured_files_lane(&publisher, &project, &CaptureRequest::default()).unwrap();
        let mut args = CheckpointArgs::new(vec![(FILES_LANE.to_string(), files)], ts);
        args.source_tree = Some(&project);
        checkpoint_if_changed(&publisher, "proj", "root", || NOW, &args).unwrap()
    }

    /// The verdict, and what the findings that are not intact cover.
    fn verify(&self) -> (String, Vec<String>) {
        let verdict = verify_store(&StoreReader::new(self.store()), true, || 0.0).unwrap();
        let text = |row: &JsonValue, key: &str| {
            let value = row.as_object().unwrap().get(key);
            value.and_then(JsonValue::as_str).unwrap_or("-").to_string()
        };
        let findings = verdict.as_object().unwrap().get("findings").unwrap();
        let findings = findings.as_array().unwrap().iter();
        let bad = findings.filter(|row| text(row, "state") != "intact");
        (
            text(&verdict, "state"),
            bad.map(|row| text(row, "covers")).collect(),
        )
    }
}

/// The manifest of a checkpoint, and the first part of its list that has files.
fn manifest_and_part(store: &Path, receipt: &CheckpointReceipt) -> [ContentHash; 2] {
    let store = StoreReader::new(store);
    let id: &RecordId = &receipt.record.id();
    let record = store.records.read(id).unwrap();
    let entry = record.lanes().unwrap().get(FILES_LANE).unwrap();
    let hash = entry.as_object().unwrap().get("manifest_hash").unwrap();
    let lane = open_lane(&store.blobs, &store.registry, &record, FILES_LANE).unwrap();
    let Some(List::Parts(parts)) = lane.list else {
        panic!("80 files are stored in parts");
    };
    let manifest = ContentHash::new(hash.as_str().unwrap()).unwrap();
    let mut part = parts[0].hash.clone();
    loop {
        let bytes = store.blobs.read_bytes(&part).unwrap();
        let mut held = parse_json_bytes(&bytes).unwrap().into_object().unwrap();
        match List::take_from(&mut held).unwrap() {
            List::Parts(below) => part = below[0].hash.clone(),
            List::Files(_) => return [manifest, part],
        }
    }
}

#[test]
fn a_damaged_part_is_written_anew_by_the_next_save() {
    for packed in [false, true] {
        for edited in [false, true] {
            let tag = format!("part-{packed}-{edited}");
            let (world, first) = World::new(&tag, packed);
            let [_, part] = manifest_and_part(&world.store(), &first);
            let bytes = StoreReader::new(world.store())
                .blobs
                .read_bytes(&part)
                .unwrap();
            assert_eq!(damage_stored(&world.store(), &bytes), 1, "{tag}");
            let (state, covers) = world.verify();
            assert_eq!(state, "damaged", "{tag}");
            assert_eq!(covers.len(), 1, "{tag}: {covers:?}");
            assert!(
                covers[0].starts_with("the files from \"src/000.rs\""),
                "{covers:?}"
            );

            if edited {
                // Far from the first part, which stays what it was.
                std::fs::write(world.dir.join("project/src/079.rs"), "edited\n").unwrap();
            }
            let second = world.save("2026-08-17T20:54:20.000Z");
            assert_eq!(second.unchanged, !edited, "{tag}");
            assert_eq!(world.verify(), ("intact".to_string(), vec![]), "{tag}");
        }
    }
}

/// The manifest is an object like the parts.
#[test]
fn a_damaged_manifest_is_written_anew_by_a_save_of_the_same_files() {
    for packed in [false, true] {
        let (world, first) = World::new(&format!("top-{packed}"), packed);
        let [manifest, _] = manifest_and_part(&world.store(), &first);
        let store = StoreReader::new(world.store());
        let bytes = store.blobs.read_bytes(&manifest).unwrap();
        assert_eq!(damage_stored(&world.store(), &bytes), 1);
        assert_eq!(world.verify().0, "damaged");
        assert!(world.save("2026-08-17T20:54:20.000Z").unchanged);
        assert_eq!(world.verify().0, "intact");
    }
}

/// The whole pack of the list gone, and with it every part of it.
#[test]
fn parts_that_are_gone_are_written_anew_too() {
    let (world, first) = World::new("gone", true);
    let [_, part] = manifest_and_part(&world.store(), &first);
    let store = StoreReader::new(world.store());
    let bytes = store.blobs.read_bytes(&part).unwrap();
    assert_eq!(remove_stored(&world.store(), &bytes), 1);
    assert_eq!(world.verify().0, "damaged");
    assert!(world.save("2026-08-17T20:54:20.000Z").unchanged);
    assert_eq!(world.verify(), ("intact".to_string(), vec![]));
}
