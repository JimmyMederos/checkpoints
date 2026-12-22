use std::collections::HashMap;

use checkpoint_format::JsonObject;

use super::*;
use crate::counted::{self, Reads};
use crate::reachability::ReachableSet;
use crate::test_fixtures::{
    files_payload, mint_record, paths_of, temp_store, write_blob, write_head, write_manifest,
};

const AT: &str = "2026-08-01T00:00:00.000Z";
const FILES: usize = 30;

/// The definition, spelled out: one walk of its own for each head. This is
/// how the numbers were computed before the reads were shared.
fn one_walk_per_head(store: &StoreReader) -> Vec<HeadStorage> {
    let walks: Vec<(String, Option<ReachableSet>)> = store
        .heads
        .list()
        .unwrap()
        .iter()
        .map(|head| {
            let field = |key| js_field(head, key).and_then(JsonValue::as_str).unwrap();
            let root = Root {
                kind: RootKind::Head,
                name: field("name").to_string(),
                checkpoint_id: field("checkpoint_id").to_string(),
            };
            let set = match store.reachable(std::slice::from_ref(&root)).unwrap() {
                WalkOutcome::Complete(set) => Some(set),
                WalkOutcome::CannotTell { .. } => None,
            };
            (root.name, set)
        })
        .collect();
    let mut heads_of = HashMap::new();
    for object in walks.iter().filter_map(|(_, set)| set.as_ref()) {
        for object in &object.objects {
            *heads_of
                .entry((object.kind, object.id.clone()))
                .or_insert(0) += 1;
        }
    }
    let all_complete = walks.iter().all(|(_, set)| set.is_some());
    walks
        .into_iter()
        .map(|(name, set)| HeadStorage {
            name,
            retained_bytes: set
                .as_ref()
                .map(|set| set.objects.iter().map(|object| object.bytes).sum()),
            exclusive_bytes: set.as_ref().filter(|_| all_complete).map(|set| {
                set.objects
                    .iter()
                    .filter(|object| heads_of[&(object.kind, object.id.clone())] == 1)
                    .map(|object| object.bytes)
                    .sum()
            }),
            checkpoints: set.map(|set| set.records),
        })
        .collect()
}

struct Forked {
    root: checkpoint_testdir::TestDir,
    /// The shared line, oldest first, then the tips of the forks.
    trunk: Vec<String>,
    forks: Vec<String>,
}

/// A save of [`FILES`] files, of which one is written anew. File contents
/// have different sizes, so that no two sums agree by accident.
fn save(paths: &checkpoint_format::layout::StorePaths, parent: Option<&str>, n: usize) -> String {
    let hashes: Vec<(String, String)> = (0..FILES)
        .map(|file| {
            let version = if file == n % FILES { n } else { 0 };
            let content = format!("{file}:{}", "x".repeat(version * 7 + file));
            (format!("f{file}"), write_blob(paths, content.as_bytes()))
        })
        .collect();
    let entries: Vec<(&str, &str)> = hashes
        .iter()
        .map(|(path, hash)| (path.as_str(), hash.as_str()))
        .collect();
    let lane = write_manifest(paths, "files", 1, files_payload(&entries));
    let lanes = JsonObject::from([("files", lane)]);
    let parents: Vec<&str> = parent.into_iter().collect();
    mint_record(paths, AT, &parents, lanes, &format!("save-{n}")).id
}

/// A trunk of 12 saves, and a head on every second one with a save or two
/// of its own (heads are named so that their order is not their age).
fn forked(tag: &str) -> Forked {
    let root = temp_store(tag);
    let paths = paths_of(&root);
    let mut trunk: Vec<String> = Vec::new();
    for n in 1..=12 {
        let next = save(&paths, trunk.last().map(String::as_str), n);
        trunk.push(next);
    }
    write_head(&paths, "main", trunk.last().unwrap(), false, None, AT);
    write_head(&paths, "twin", trunk.last().unwrap(), false, None, AT);
    write_head(&paths, "behind", &trunk[3], true, None, AT);
    let mut forks = Vec::new();
    for (fork, base) in trunk.iter().step_by(2).enumerate() {
        let mut tip = save(&paths, Some(base), 100 + fork * 10);
        if fork % 2 == 0 {
            tip = save(&paths, Some(&tip), 101 + fork * 10);
        }
        write_head(&paths, &format!("{}-fork", 9 - fork), &tip, false, None, AT);
        forks.push(tip);
    }
    Forked { root, trunk, forks }
}

fn record_file(store: &StoreReader, id: &str) -> std::path::PathBuf {
    store
        .paths
        .records_dir
        .join(&id[..2])
        .join(format!("{id}.json"))
}

#[test]
fn shared_reads_give_the_numbers_of_one_walk_per_head() {
    let forked = forked("head-storage-shared");
    let store = StoreReader::new(&forked.root);
    let rows = head_storage(&store).unwrap();
    assert_eq!(rows, one_walk_per_head(&store));
    assert_eq!(rows.len(), 9);
    let row = |name: &str| rows.iter().find(|row| row.name == name).unwrap();
    assert_eq!(row("main").checkpoints, Some(12));
    assert_eq!(row("main").exclusive_bytes, Some(0), "its twin has it all");
    assert!(row("9-fork").exclusive_bytes > Some(0));
    assert_eq!(row("9-fork").checkpoints, Some(3));
}

/// The same when some heads cannot be walked: a head that meets the damage
/// is unknown, one that does not keeps its own numbers, in whichever order
/// they are read.
#[test]
fn shared_reads_give_the_same_answer_on_a_damaged_store() {
    // What to damage: a record or an object of the save at this place.
    let break_record = |store: &StoreReader, id: &str| {
        std::fs::write(record_file(store, id), b"{}").unwrap();
    };
    let remove_record = |store: &StoreReader, id: &str| {
        std::fs::remove_file(record_file(store, id)).unwrap();
    };
    let remove_newest_blob = |store: &StoreReader, id: &str| {
        let id = checkpoint_format::RecordId::new(id).unwrap();
        let record = store.records.read(&id).unwrap();
        let payload =
            crate::lanes::read_manifest(&store.blobs, &store.registry, &record, "files").unwrap();
        let hashes = crate::lanes::lane_blob_refs("files", &payload).unwrap();
        // The entry after the first few: the walk has noted objects of this
        // record by the time it fails in it.
        let hash = &hashes.unwrap()[5];
        std::fs::remove_file(store.paths.objects_dir.join(&hash[..2]).join(hash)).unwrap();
    };
    type Damage<'a> = &'a dyn Fn(&StoreReader, &str);
    let damages: [(&str, Damage, usize); 5] = [
        ("tip", &break_record, 11),
        ("middle", &break_record, 5),
        ("gone", &remove_record, 5),
        ("first", &remove_record, 0),
        ("blob", &remove_newest_blob, 5),
    ];
    for (tag, damage, at) in damages {
        let forked = forked(&format!("head-storage-{tag}"));
        let store = StoreReader::new(&forked.root);
        damage(&store, &forked.trunk[at]);
        let rows = head_storage(&store).unwrap();
        assert_eq!(rows, one_walk_per_head(&store), "{tag}");
        let unknown = |row: &HeadStorage| row.retained_bytes.is_none();
        assert!(rows.iter().any(unknown), "{tag}: {rows:?}");
        assert!(rows.iter().all(|row| row.exclusive_bytes.is_none()));
    }
}

/// THE COST: every record, manifest and object size is read once, whatever
/// the number of heads. (One walk per head reads the shared history again
/// for each: every workspace adds a head.)
#[test]
fn the_reads_do_not_grow_with_the_number_of_heads() {
    let forked = forked("head-storage-reads");
    let store = StoreReader::new(&forked.root);
    let saves = store.records.list_ids().unwrap().len();
    assert!(saves > forked.trunk.len() + forked.forks.len());
    let objects = std::fs::read_dir(&store.paths.objects_dir)
        .unwrap()
        .map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap().count())
        .sum::<usize>();

    let (_, few) = counted::during(|| head_storage(&store).unwrap());
    assert_eq!((few.records, few.manifests), (saves, saves));

    let paths = paths_of(&forked.root);
    for n in 0..20 {
        write_head(
            &paths,
            &format!("more-{n}"),
            &forked.trunk[11],
            false,
            None,
            AT,
        );
    }
    let (rows, many) = counted::during(|| head_storage(&store).unwrap());
    assert_eq!(rows.len(), 29);
    assert_eq!(many, few, "20 heads on known history cost nothing");

    let (_, separate) = counted::during(|| one_walk_per_head(&store));
    assert!(separate.manifests > 10 * many.manifests);
    // A size is asked again for a file that a later save also names.
    assert!(many.sizes >= objects - saves && many.sizes <= saves * (FILES + 1));
    assert_ne!(many, Reads::default());
}
