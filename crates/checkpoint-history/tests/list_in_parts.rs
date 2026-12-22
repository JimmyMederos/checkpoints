//! File lists stored in parts (codec 2), read through the lane registry and
//! marked by the walk that `gc` believes.

mod common;

use checkpoint_format::layout::StorePaths;
use checkpoint_format::{canonicalize, JsonObject, JsonValue, RecordId};
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::{ReachableSet, Root, RootKind, StoreReader, WalkOutcome};
use common::{
    files_payload, mint_record, paths_of, temp_store, write_blob, write_files_v2, write_manifest,
    Get, Minted,
};

const T0: &str = "2026-08-01T00:00:00.000Z";

/// `n` files, each with a content of its own. The one at `edited` has another.
fn files(paths: &StorePaths, n: usize, edited: Option<usize>) -> Vec<(String, String)> {
    (0..n)
        .map(|at| {
            let more = if Some(at) == edited { "edited" } else { "" };
            let hash = write_blob(paths, format!("content {at}{more}").as_bytes());
            (format!("dir/file-{at:04}.txt"), hash)
        })
        .collect()
}

fn record(paths: &StorePaths, parents: &[&str], files_lane: JsonValue) -> Minted {
    let lanes = JsonObject::from([(FILES_LANE, files_lane)]);
    mint_record(paths, T0, parents, lanes, "parts")
}

fn root(id: &str) -> Root {
    Root {
        kind: RootKind::Head,
        name: "main".into(),
        checkpoint_id: id.into(),
    }
}

fn read(store: &StoreReader, id: &str) -> Result<JsonValue, checkpoint_history::Error> {
    let record = store.records.read(&RecordId::new(id).unwrap()).unwrap();
    read_manifest(&store.blobs, &store.registry, &record, FILES_LANE)
}

fn marked(outcome: WalkOutcome<ReachableSet>) -> Vec<String> {
    let WalkOutcome::Complete(set) = outcome else {
        panic!("the walk must be complete: {outcome:?}");
    };
    set.objects.into_iter().map(|object| object.id).collect()
}

fn remove_blob(paths: &StorePaths, id: &str) {
    std::fs::remove_file(paths.objects_dir.join(&id[..2]).join(id)).unwrap();
}

#[test]
fn a_list_in_parts_reads_as_the_same_list_in_one_piece() {
    let root = temp_store("parts-same");
    let paths = paths_of(&root);
    for n in [0, 1, 8, 9, 700] {
        let files = files(&paths, n, None);
        let (lane, parts) = write_files_v2(&paths, &files);
        assert_eq!(parts.is_empty(), n <= 8, "{n} files");
        let v2 = record(&paths, &[], lane);
        let rows: Vec<_> = files
            .iter()
            .map(|(p, h)| (p.as_str(), h.as_str()))
            .collect();
        let v1 = write_manifest(&paths, FILES_LANE, 1, files_payload(&rows));
        let v1 = record(&paths, &[], v1);
        let store = StoreReader::new(&root);
        let [v1, v2] = [v1, v2].map(|r| canonicalize(&read(&store, &r.id).unwrap()).unwrap());
        assert_eq!(v1, v2, "{n} files");
    }
}

#[test]
fn the_mark_has_every_part_and_every_file_of_a_history() {
    let dir = temp_store("parts-mark");
    let paths = paths_of(&dir);
    let mut expect = std::collections::BTreeSet::new();
    let mut tip: Option<String> = None;
    for edited in [None, Some(3), Some(400)] {
        let files = files(&paths, 700, edited);
        let (lane, parts) = write_files_v2(&paths, &files);
        expect.insert(lane.g("manifest_hash").as_str().unwrap().to_string());
        expect.extend(parts);
        expect.extend(files.into_iter().map(|(_, hash)| hash));
        let minted = record(
            &paths,
            &tip.iter().map(String::as_str).collect::<Vec<_>>(),
            lane,
        );
        expect.insert(minted.id.clone());
        tip = Some(minted.id);
    }
    let garbage = write_blob(&paths, b"nothing names this");

    let store = StoreReader::new(&dir);
    let found = marked(store.reachable(&[root(&tip.unwrap())]).unwrap());
    assert_eq!(found.len(), expect.len(), "each once");
    assert!(!found.contains(&garbage));
    assert_eq!(
        found.into_iter().collect::<std::collections::BTreeSet<_>>(),
        expect
    );
}

/// A project can have a file with the very bytes of a part (a copy of a store
/// does). The walk meets it as content first, and must still go into the part.
#[test]
fn a_file_with_the_bytes_of_a_part_does_not_hide_what_the_part_names() {
    let dir = temp_store("parts-as-content");
    let paths = paths_of(&dir);
    let (lane, parts) = write_files_v2(&paths, &files(&paths, 700, None));
    let old = record(&paths, &[], lane);
    let all = marked(StoreReader::new(&dir).reachable(&[root(&old.id)]).unwrap());

    let copies: Vec<_> = parts
        .iter()
        .enumerate()
        .map(|(at, part)| (format!("copy/{at:04}"), part.clone()))
        .collect();
    for in_parts in [false, true] {
        let lane = if in_parts {
            write_files_v2(&paths, &copies).0
        } else {
            let rows: Vec<_> = copies
                .iter()
                .map(|(p, h)| (p.as_str(), h.as_str()))
                .collect();
            write_manifest(&paths, FILES_LANE, 1, files_payload(&rows))
        };
        let new = record(&paths, &[&old.id], lane);
        let store = StoreReader::new(&dir);
        let found = marked(store.reachable(&[root(&new.id)]).unwrap());
        for id in &all {
            assert!(found.contains(id), "{id} is needed and was not marked");
        }
        // Both ways round, and for each root by itself.
        let other = Root {
            name: "old".into(),
            ..root(&old.id)
        };
        let WalkOutcome::Complete(set) = store.reachable(&[other, root(&new.id)]).unwrap() else {
            panic!("complete");
        };
        for object in set.objects.iter().filter(|object| all.contains(&object.id)) {
            assert_eq!(object.roots.len(), 2, "{}", object.id);
        }
    }
}

/// What is missing, what this version does not know, and what was written by a
/// newer one are three answers, and none of them is an empty list.
#[test]
fn a_missing_part_an_unknown_part_and_an_unknown_codec_are_three_answers() {
    let dir = temp_store("parts-three");
    let paths = paths_of(&dir);
    let list = files(&paths, 700, None);
    let (lane, parts) = write_files_v2(&paths, &list);
    let missing = record(&paths, &[], lane.clone());

    let (hash, first) = (write_blob(&paths, b"{\"rows\":[]}"), &list[0].0);
    let top = JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
        ("first", JsonValue::from(first.as_str())),
        ("hash", JsonValue::from(hash.as_str())),
    ]))]);
    let mut payload = files_payload(&[]).into_object().unwrap();
    payload.remove("entries");
    payload.set("parts", top);
    let unknown_part = write_manifest(&paths, FILES_LANE, 2, JsonValue::Object(payload.clone()));
    let unknown_part = record(&paths, &[], unknown_part);
    let unknown_codec = write_manifest(&paths, FILES_LANE, 3, JsonValue::Object(payload));
    let unknown_codec = record(&paths, &[], unknown_codec);

    let store = StoreReader::new(&dir);
    assert!(read(&store, &missing.id).is_ok());
    remove_blob(&paths, &parts[2]);
    let store = StoreReader::new(&dir);
    for (minted, code) in [
        (&missing, "cas/missing-object"),
        (&unknown_part, "files/unknown-part"),
        (&unknown_codec, "lane/codec-too-new"),
    ] {
        let error = read(&store, &minted.id).unwrap_err();
        assert_eq!(error.code_string(), code);
        let names_files = error.to_string().contains("the files from \"dir/file-");
        assert_eq!(names_files, code != "lane/codec-too-new", "{error}");

        let roots = [root(&minted.id)];
        let WalkOutcome::CannotTell { reason, detail } = store.reachable(&roots).unwrap() else {
            panic!("{code}: the mark must not be complete");
        };
        let missing = code == "cas/missing-object";
        assert_eq!(
            detail.g("code").as_str(),
            Some(if missing { "ENOENT" } else { code })
        );
        assert_eq!(
            reason,
            if missing {
                "object-unreadable"
            } else {
                "lane-manifest-unreadable"
            }
        );

        // `verify` goes on behind a missing part, and says what it cannot see.
        match store.reachable_lenient(&roots).unwrap() {
            WalkOutcome::Complete(reach) if missing => {
                assert!(reach.set.objects.iter().any(|o| o.id == parts[2]));
                assert_eq!(reach.unwalked.len(), 1);
                assert!(reach.unwalked[0].starts_with("the files from \"dir/file-"));
                assert_eq!(reach.referrers[&format!("blob:{}", parts[2])], minted.id);
            }
            WalkOutcome::CannotTell { .. } if !missing => {}
            other => panic!("{code}: {other:?}"),
        }
    }
}

/// One checkpoint has a sound part in a wrong place. `gc` believes this walk:
/// it must refuse, or mark all that the sound checkpoint needs, whichever of
/// the two comes first and also when the reads are shared.
#[test]
fn a_part_misplaced_by_one_checkpoint_never_shortens_the_mark_of_another() {
    let dir = temp_store("parts-place");
    let paths = paths_of(&dir);
    let (lane, parts) = write_files_v2(&paths, &files(&paths, 700, None));
    let good = record(&paths, &[], lane);
    let all = marked(StoreReader::new(&dir).reachable(&[root(&good.id)]).unwrap());

    for part in &parts {
        // Its first path is wrong here; or the one after it comes too soon.
        let bytes = StoreReader::new(&dir)
            .blobs
            .read_bytes(&checkpoint_format::ContentHash::new(part.as_str()).unwrap())
            .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let at = text.find("dir/file-").unwrap();
        let first = &text[at..at + "dir/file-0000.txt".len()];
        for rows in [
            format!(r#"[{{"first":"a","hash":"{part}"}}]"#),
            format!(
                r#"[{{"first":"{first}","hash":"{part}"}},{{"first":"{first}x","hash":"{part}"}}]"#
            ),
        ] {
            let mut payload = files_payload(&[]).into_object().unwrap();
            payload.remove("entries");
            payload.set("parts", checkpoint_format::parse_json(&rows).unwrap());
            let lane = write_manifest(&paths, FILES_LANE, 2, JsonValue::Object(payload));
            let bad = record(&paths, &[], lane);
            let store = StoreReader::new(&dir);
            for ids in [[&good.id, &bad.id], [&bad.id, &good.id]] {
                let roots = ids.map(|id| root(id));
                let marked = store.reachable(&roots).unwrap();
                assert!(matches!(marked, WalkOutcome::CannotTell { .. }), "{rows}");
            }
            let again = marked(store.reachable(&[root(&good.id)]).unwrap());
            assert_eq!(again, all);
        }
    }
}
