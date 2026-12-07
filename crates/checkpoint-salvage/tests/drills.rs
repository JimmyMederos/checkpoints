//! Recovery drills: every one of the 14 committed conformance fixtures is
//! hash-gated, copied to a temp dir (the committed corpus is READ-ONLY,
//! always), assessed undamaged against the expected ground truth, then
//! damaged per a small recipe set (delete a blob, corrupt a record, tear
//! the journal tail, remove a head) and re-assessed. A reconstruct leg
//! proves the recovered store in a witnessed-empty destination.
//!
//! Ground truth comes from `checkpoint-conformance/expected/*.json`
//! (read-only). The report shape is this tool's own — independence is the
//! point — so the drills MAP expected answers onto report facts rather than
//! byte-comparing documents:
//!
//! - expected `verify.counts` → overall verdict (damaged > cannot-tell >
//!   intact);
//! - expected `verify.findings` → the same members must be damaged /
//!   cannot-tell here (`object-verifies` → damaged blob; `record-verifies`
//!   → damaged record; `head-resolves` → head whose target is not
//!   authentic; `object-present` → reachability `object-unreadable` with
//!   ENOENT; `lane-known` → reachability `lane-unknown`);
//! - expected `reachability` → `complete`, `reason`, and (when complete)
//!   the exact object key set, plus expected roots ⊆ our roots;
//! - expected `heads` → current name and per-head checkpoint ids;
//! - expected `records` → the exact id set of authentic records;
//! - expected `verify.journal.entries` → parsed journal row count.

mod support;

use std::collections::BTreeSet;
use std::path::Path;

use checkpoint_format::{JsonObject, JsonValue};
use support::*;

fn get<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    value
        .as_object()
        .and_then(|o| o.get(key))
        .unwrap_or(&JsonValue::Null)
}

fn get_str<'a>(value: &'a JsonValue, key: &str) -> Option<&'a str> {
    get(value, key).as_str()
}

fn answers(doc: &JsonValue) -> &JsonObject {
    get(doc, "answers").as_object().expect("answers object")
}

/// Writer-journey fixtures carry only their writer_* keys; drills that
/// need a specific recorded answer skip those (their gating lives in
/// checkpoint-conformance).
fn doc_has_answer(name: &str, key: &str) -> bool {
    let doc = expected_doc(name);
    answers(&doc).get(key).is_some()
}

/// Index a `JsonObject` by key, yielding Null when absent.
fn oget<'a>(obj: &'a JsonObject, key: &str) -> &'a JsonValue {
    obj.get(key).unwrap_or(&JsonValue::Null)
}

/// The id set of an array of objects carrying `id`.
fn id_set(value: &JsonValue) -> BTreeSet<String> {
    value
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| get_str(row, "id").map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Assert the undamaged-copy report matches the fixture's ground truth.
fn assert_matches_ground_truth(name: &str, report: &JsonValue, expected: &JsonValue) {
    let answers = answers(expected);

    // -- verdict from verify counts ----------------------------------------
    let counts = get(oget(answers, "verify"), "counts").as_object().unwrap();
    let count = |key: &str| counts.get(key).and_then(JsonValue::as_int).unwrap_or(0);
    let expected_verdict = if count("damaged") > 0 {
        "damaged"
    } else if count("cannot-tell") > 0 {
        "cannot-tell"
    } else {
        "intact"
    };
    assert_eq!(
        get_str(report, "verdict"),
        Some(expected_verdict),
        "{name}: verdict"
    );

    // -- per-finding agreement ---------------------------------------------
    let findings = get(oget(answers, "verify"), "findings")
        .as_array()
        .map(<[JsonValue]>::to_vec)
        .unwrap_or_default();
    let damaged_record_ids: BTreeSet<String> = id_set(&JsonValue::Array(
        findings
            .iter()
            .filter(|f| {
                get_str(f, "state") == Some("damaged") && get_str(f, "q") == Some("record-verifies")
            })
            .cloned()
            .collect(),
    ));
    let my_damaged_records: BTreeSet<String> = get(get(report, "records"), "list")
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| get_str(r, "state") == Some("damaged"))
        .map(|r| get_str(r, "filed_id").unwrap().to_string())
        .collect();
    assert_eq!(
        my_damaged_records, damaged_record_ids,
        "{name}: damaged record set"
    );

    let damaged_blob_ids: BTreeSet<String> = id_set(&JsonValue::Array(
        findings
            .iter()
            .filter(|f| {
                get_str(f, "state") == Some("damaged") && get_str(f, "q") == Some("object-verifies")
            })
            .cloned()
            .collect(),
    ));
    let my_damaged_blobs: BTreeSet<String> = get(get(report, "blobs"), "list")
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| get_str(b, "state") == Some("damaged"))
        .map(|b| get_str(b, "hash").unwrap().to_string())
        .collect();
    assert_eq!(
        my_damaged_blobs, damaged_blob_ids,
        "{name}: damaged blob set"
    );

    // head-resolves findings: our heads whose target is not authentic.
    let expected_bad_heads: BTreeSet<String> = findings
        .iter()
        .filter(|f| {
            get_str(f, "state") == Some("damaged") && get_str(f, "q") == Some("head-resolves")
        })
        .filter_map(|f| get_str(f, "id").map(str::to_string))
        .collect();
    let my_bad_heads: BTreeSet<String> = get(get(report, "heads"), "list")
        .as_array()
        .unwrap()
        .iter()
        .filter(|h| {
            get_str(h, "state") == Some("intact") && get_str(h, "target") != Some("authentic")
        })
        .map(|h| get_str(h, "name").unwrap().to_string())
        .collect();
    assert_eq!(my_bad_heads, expected_bad_heads, "{name}: unresolved heads");

    // object-present findings: referenced but absent → our reachability
    // object-unreadable/ENOENT reasons.
    let expected_missing: BTreeSet<String> = id_set(&JsonValue::Array(
        findings
            .iter()
            .filter(|f| {
                get_str(f, "state") == Some("damaged") && get_str(f, "q") == Some("object-present")
            })
            .cloned()
            .collect(),
    ));
    let my_missing: BTreeSet<String> = get(get(report, "reachability"), "reasons")
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| {
            get_str(r, "reason") == Some("object-unreadable")
                && get_str(get(r, "detail"), "code") == Some("ENOENT")
        })
        .filter_map(|r| get_str(get(r, "detail"), "id").map(str::to_string))
        .collect();
    assert_eq!(
        my_missing, expected_missing,
        "{name}: missing referenced objects"
    );

    // lane-known findings: records whose lane graph is unknown.
    let expected_unknown_lane_records: BTreeSet<String> = id_set(&JsonValue::Array(
        findings
            .iter()
            .filter(|f| {
                get_str(f, "state") == Some("cannot-tell") && get_str(f, "q") == Some("lane-known")
            })
            .cloned()
            .collect(),
    ));
    let my_unknown_lane_records: BTreeSet<String> = get(get(report, "reachability"), "reasons")
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| get_str(r, "reason") == Some("lane-unknown"))
        .filter_map(|r| get_str(get(r, "detail"), "id").map(str::to_string))
        .collect();
    assert_eq!(
        my_unknown_lane_records, expected_unknown_lane_records,
        "{name}: unknown-lane records"
    );

    // -- reachability --------------------------------------------------------
    let expected_reach = oget(
        oget(answers, "reachability").as_object().unwrap(),
        "reachable",
    );
    let my_reach = get(report, "reachability");
    if get(expected_reach, "complete").as_bool() == Some(true) {
        let expected_keys: BTreeSet<String> = get(expected_reach, "objects")
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|o| get_str(o, "key").map(str::to_string))
            .collect();
        let my_keys: BTreeSet<String> = get(my_reach, "objects")
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|o| get_str(o, "key").map(str::to_string))
            .collect();
        // Deliberate safe-direction divergence from the engine's reachability
        // walk (which only stats blobs without rehashing content): salvage
        // authenticates every blob during scan and marks a damaged referenced
        // blob as an incomplete walk (`object-unreadable` / `cas/corrupt-object`)
        // because reconstruction excludes damaged blobs, while still keeping
        // the blob in `reachability.objects`.
        let damaged_reachable: BTreeSet<String> = damaged_blob_ids
            .iter()
            .filter(|id| expected_keys.contains(&format!("blob:{id}")))
            .cloned()
            .collect();
        if damaged_reachable.is_empty() {
            assert_eq!(
                get(my_reach, "complete").as_bool(),
                Some(true),
                "{name}: reachability complete"
            );
        } else {
            assert_eq!(
                get(my_reach, "complete").as_bool(),
                Some(false),
                "{name}: damaged referenced blob must flip reachability complete to false"
            );
            assert_eq!(
                get_str(my_reach, "reason"),
                Some("object-unreadable"),
                "{name}: damaged referenced blob reason"
            );
            let my_damaged_reasons: BTreeSet<String> = get(my_reach, "reasons")
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| {
                    get_str(r, "reason") == Some("object-unreadable")
                        && get_str(get(r, "detail"), "code") == Some("cas/corrupt-object")
                })
                .filter_map(|r| get_str(get(r, "detail"), "id").map(str::to_string))
                .collect();
            assert_eq!(
                my_damaged_reasons, damaged_reachable,
                "{name}: damaged referenced blobs recorded in reachability reasons"
            );
        }
        assert_eq!(my_keys, expected_keys, "{name}: reachable object key set");
    } else {
        assert_eq!(
            get(my_reach, "complete").as_bool(),
            Some(false),
            "{name}: reachability complete"
        );
        assert_eq!(
            get_str(my_reach, "reason"),
            get_str(expected_reach, "reason"),
            "{name}: reachability reason"
        );
    }
    // Roots: everything the engine rooted, we root (we root MORE only by
    // declining the retention horizon — recovery is not a sweep).
    let expected_roots = oget(oget(answers, "reachability").as_object().unwrap(), "roots");
    let expected_root_set: BTreeSet<String> = get(expected_roots, "roots")
        .as_array()
        .map(|rows| {
            rows.iter()
                .map(|r| {
                    format!(
                        "{}:{}:{}",
                        get_str(r, "kind").unwrap_or(""),
                        get_str(r, "name").unwrap_or(""),
                        get_str(r, "checkpoint_id").unwrap_or("")
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let my_root_set: BTreeSet<String> = get(my_reach, "roots")
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            format!(
                "{}:{}:{}",
                get_str(r, "kind").unwrap_or(""),
                get_str(r, "name").unwrap_or(""),
                get_str(r, "checkpoint_id").unwrap_or("")
            )
        })
        .collect();
    for root in &expected_root_set {
        assert!(
            my_root_set.contains(root),
            "{name}: engine root {root} missing from our roots {:?}",
            my_root_set
        );
    }

    // -- heads ---------------------------------------------------------------
    let expected_heads = oget(answers, "heads");
    assert_eq!(
        get_str(get(report, "current_head"), "name"),
        get_str(expected_heads, "current"),
        "{name}: current head"
    );
    let expected_head_rows = get(expected_heads, "list").as_array().unwrap();
    let my_heads = get(get(report, "heads"), "list").as_array().unwrap();
    assert_eq!(
        my_heads.len(),
        expected_head_rows.len(),
        "{name}: head count"
    );
    for expected_head in expected_head_rows {
        let name = get_str(expected_head, "name").unwrap();
        let mine = my_heads
            .iter()
            .find(|h| get_str(h, "name") == Some(name))
            .unwrap_or_else(|| panic!("{name}: head {name} missing"));
        assert_eq!(
            get_str(mine, "checkpoint_id"),
            get_str(expected_head, "checkpoint_id"),
            "{name}: head {name} checkpoint_id"
        );
        assert_eq!(
            get(mine, "promoted").as_bool(),
            get(expected_head, "promoted").as_bool(),
            "{name}: head {name} promoted"
        );
    }

    // -- records -------------------------------------------------------------
    let expected_record_ids: BTreeSet<String> = id_set(oget(answers, "records"));
    let my_authentic_ids: BTreeSet<String> = get(get(report, "records"), "list")
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| get_str(r, "state") == Some("authentic"))
        .map(|r| get_str(r, "id").unwrap().to_string())
        .collect();
    // Every expected record that was NOT convicted damaged above must be
    // present and authentic; the expected doc's `records` list names the
    // damaged members too (no per-row state there).
    for id in &expected_record_ids {
        if damaged_record_ids.contains(id) {
            continue;
        }
        assert!(
            my_authentic_ids.contains(id),
            "{name}: expected record {id} not authentic in our report"
        );
    }

    // -- journal --------------------------------------------------------------
    let expected_entries = get(oget(answers, "verify"), "journal")
        .as_object()
        .and_then(|j| j.get("entries"))
        .and_then(JsonValue::as_int)
        .unwrap();
    assert_eq!(
        get(get(report, "journal"), "entries").as_int(),
        Some(expected_entries),
        "{name}: journal entries"
    );
    // Journal state: intact when the fixture ships a journal, absent when it
    // does not (e.g. empty-store) — both are honest, neither is damage.
    let expected_journal_state = if fixtures_dir().join(name).join("journal.jsonl").exists() {
        "intact"
    } else {
        "absent"
    };
    assert_eq!(
        get_str(get(report, "journal"), "state"),
        Some(expected_journal_state),
        "{name}: journal state"
    );
}

/// The store-member files of a fixture copy, relative paths, excluding
/// transient members (tmp/, quarantine/, lock.json) the reconstruction
/// never carries.
fn store_member_files(root: &Path) -> BTreeSet<String> {
    tree_hashes(root)
        .into_iter()
        .map(|(rel, _)| rel)
        .filter(|rel| {
            !rel.starts_with("tmp/")
                && !rel.starts_with("quarantine/")
                && !rel.starts_with("restore/")
                && !rel.starts_with("gc/")
                && rel != "lock.json"
        })
        .collect()
}

#[test]
fn drill_all_fixtures_undamaged_reports_match_ground_truth() {
    for name in fixture_names() {
        assert_fixture_hash_gate(&name);
        // Ground-truth comparison needs answers.verify; writer-journey
        // fixtures carry only their writer_* keys and are gated in
        // checkpoint-conformance.
        if !doc_has_answer(&name, "verify") {
            continue;
        }
        let temp = TempDir::new(&format!("drill-pristine-{name}"));
        copy_dir(&fixtures_dir().join(&name), temp.path());
        let (_, report) = run_binary(temp.path(), None);
        assert_matches_ground_truth(&name, &report, &expected_doc(&name));
        assert_fixture_hash_gate(&name);
        eprintln!("drill {name}: pristine report matches ground truth");
    }
}

#[test]
fn drill_all_fixtures_reconstruct_round_trips_authentic_bytes() {
    for name in fixture_names() {
        assert_fixture_hash_gate(&name);
        let temp = TempDir::new(&format!("drill-rebuild-{name}"));
        copy_dir(&fixtures_dir().join(&name), temp.path());
        let expected = expected_doc(&name);
        // Same declared-key scoping as the pristine drill above.
        if !doc_has_answer(&name, "verify") {
            continue;
        }
        let counts = get(oget(answers(&expected), "verify"), "counts")
            .as_object()
            .unwrap()
            .clone();
        let expected_clean = counts
            .get("damaged")
            .and_then(JsonValue::as_int)
            .unwrap_or(0)
            == 0
            && counts
                .get("cannot-tell")
                .and_then(JsonValue::as_int)
                .unwrap_or(0)
                == 0;

        let dest_parent = TempDir::new(&format!("drill-dest-{name}"));
        let dest = dest_parent.path().join("recovered");
        let (code, report) = run_binary(temp.path(), Some(&dest));

        if expected_clean {
            assert_eq!(code, 0, "{name}: clean fixture reconstructs fully");
            // Every store member landed byte-identical.
            let source_hashes: std::collections::BTreeMap<String, String> =
                tree_hashes(temp.path()).into_iter().collect();
            for rel in store_member_files(temp.path()) {
                let rebuilt = dest.join(&rel);
                assert!(
                    rebuilt.exists(),
                    "{name}: {rel} missing from reconstruction"
                );
                let bytes = std::fs::read(&rebuilt).unwrap();
                assert_eq!(
                    checkpoint_format::sha256_hex(&bytes),
                    source_hashes[&rel],
                    "{name}: {rel} bytes differ"
                );
            }
            // The destination holds nothing but store members.
            let dest_files = store_member_files(&dest);
            assert_eq!(
                dest_files,
                store_member_files(temp.path()),
                "{name}: destination member set"
            );
            // And the reconstructed store assesses intact on its own.
            let (code, re_report) = run_binary(&dest, None);
            assert_eq!(code, 0, "{name}: reconstructed store re-assesses clean");
            assert_eq!(get_str(&re_report, "verdict"), Some("intact"), "{name}");
        } else {
            // Damaged/cannot-tell fixtures: the exclusion list names exactly
            // the damaged members, and the destination carries no damaged
            // member.
            assert_ne!(code, 0, "{name}: damaged fixture is a partial recovery");
            let excluded = get(get(&report, "reconstruction"), "excluded")
                .as_array()
                .unwrap();
            let excluded_ids: BTreeSet<String> = excluded
                .iter()
                .filter_map(|e| get_str(e, "id").map(str::to_string))
                .collect();
            let findings = get(oget(answers(&expected), "verify"), "findings")
                .as_array()
                .map(<[JsonValue]>::to_vec)
                .unwrap_or_default();
            for finding in &findings {
                if get_str(finding, "state") == Some("damaged")
                    && matches!(
                        get_str(finding, "q"),
                        Some("record-verifies") | Some("object-verifies")
                    )
                {
                    let id = get_str(finding, "id").unwrap();
                    assert!(
                        excluded_ids.contains(id),
                        "{name}: damaged {id} not excluded from reconstruction"
                    );
                }
            }
            // No damaged member in the destination.
            let (_, re_report) = run_binary(&dest, None);
            let damaged_in_dest = get(get(&re_report, "records"), "list")
                .as_array()
                .unwrap()
                .iter()
                .chain(
                    get(get(&re_report, "blobs"), "list")
                        .as_array()
                        .unwrap()
                        .iter(),
                )
                .filter(|m| get_str(m, "state") == Some("damaged"))
                .count();
            assert_eq!(damaged_in_dest, 0, "{name}: corrupt bytes were copied");
        }
        assert_fixture_hash_gate(&name);
        eprintln!("drill {name}: reconstruct leg ok (clean={expected_clean})");
    }
}

#[test]
fn drill_damage_recipe_delete_a_blob() {
    for name in fixture_names() {
        assert_fixture_hash_gate(&name);
        let temp = TempDir::new(&format!("drill-delblob-{name}"));
        copy_dir(&fixtures_dir().join(&name), temp.path());
        let (_, pristine) = run_binary(temp.path(), None);
        // The victim must be a REACHABLE blob: deleting an object no root
        // reaches (e.g. truncated-record's blob, orphaned by the record
        // damage) is unobservable to the walk and proves nothing.
        let reachable_blob_keys: Vec<String> = get(get(&pristine, "reachability"), "objects")
            .as_array()
            .map(|objects| {
                objects
                    .iter()
                    .filter_map(|o| get_str(o, "key").map(str::to_string))
                    .filter(|key| key.starts_with("blob:"))
                    .collect()
            })
            .unwrap_or_default();
        let Some(victim_key) = reachable_blob_keys.first() else {
            eprintln!("drill {name}: no reachable blob to delete, recipe skipped");
            continue;
        };
        let victim = victim_key.trim_start_matches("blob:").to_string();
        std::fs::remove_file(
            temp.path()
                .join(format!("objects/{}/{}", &victim[..2], victim)),
        )
        .unwrap();
        let (code, report) = run_binary(temp.path(), None);
        assert_eq!(code, 1, "{name}");
        assert_eq!(get_str(&report, "verdict"), Some("damaged"), "{name}");
        // The referenced object that went missing is cannot-tell for the
        // walk (object-unreadable/ENOENT) — the same fact, two honest
        // surfaces.
        let reasons = get(get(&report, "reachability"), "reasons")
            .as_array()
            .unwrap();
        assert!(
            reasons.iter().any(|r| {
                get_str(r, "reason") == Some("object-unreadable")
                    && get_str(get(r, "detail"), "id") == Some(victim.as_str())
            }),
            "{name}: deleted blob {victim} not named in reachability reasons"
        );
        assert_fixture_hash_gate(&name);
        eprintln!("drill {name}: delete-a-blob ok");
    }
}

#[test]
fn drill_damage_recipe_corrupt_a_record() {
    for name in fixture_names() {
        assert_fixture_hash_gate(&name);
        let temp = TempDir::new(&format!("drill-corrupt-{name}"));
        copy_dir(&fixtures_dir().join(&name), temp.path());
        let (_, pristine) = run_binary(temp.path(), None);
        let records = get(get(&pristine, "records"), "list").as_array().unwrap();
        let Some(victim) = records.iter().find_map(|r| get_str(r, "id")) else {
            eprintln!("drill {name}: no records to corrupt, recipe skipped");
            continue;
        };
        let victim = victim.to_string();
        let rel = format!("records/{}/{}.json", &victim[..2], victim);
        let mut bytes = std::fs::read(temp.path().join(&rel)).unwrap();
        // Flip a byte inside the JSON content.
        bytes[10] ^= 0xFF;
        std::fs::write(temp.path().join(&rel), &bytes).unwrap();

        let (code, report) = run_binary(temp.path(), None);
        assert_eq!(code, 1, "{name}");
        assert_eq!(get_str(&report, "verdict"), Some("damaged"), "{name}");
        let row = get(get(&report, "records"), "list")
            .as_array()
            .unwrap()
            .iter()
            .find(|r| get_str(r, "filed_id") == Some(victim.as_str()))
            .expect("corrupted record row");
        assert_eq!(get_str(row, "state"), Some("damaged"), "{name}");
        assert_fixture_hash_gate(&name);
        eprintln!("drill {name}: corrupt-a-record ok");
    }
}

#[test]
fn drill_damage_recipe_tear_the_journal_tail() {
    for name in fixture_names() {
        assert_fixture_hash_gate(&name);
        let temp = TempDir::new(&format!("drill-teartail-{name}"));
        copy_dir(&fixtures_dir().join(&name), temp.path());
        let journal = temp.path().join("journal.jsonl");
        let pristine_state = if journal.exists() {
            let mut bytes = std::fs::read(&journal).unwrap();
            bytes.extend_from_slice(b"{\"seq\":999,\"torn\":");
            std::fs::write(&journal, &bytes).unwrap();
            "present"
        } else {
            // No journal: create one that is nothing but a torn tail.
            std::fs::write(&journal, b"{\"seq\":1,\"torn\":").unwrap();
            "created"
        };
        let (_, report) = run_binary(temp.path(), None);
        let row = get(&report, "journal");
        assert_eq!(get_str(row, "state"), Some("intact"), "{name}");
        assert_eq!(
            get(row, "torn_tail_tolerated").as_bool(),
            Some(true),
            "{name}: torn tail reported ({pristine_state})"
        );
        assert_fixture_hash_gate(&name);
        eprintln!("drill {name}: tear-the-journal-tail ok");
    }
}

#[test]
fn drill_damage_recipe_remove_a_head() {
    for name in fixture_names() {
        assert_fixture_hash_gate(&name);
        let temp = TempDir::new(&format!("drill-rmhead-{name}"));
        copy_dir(&fixtures_dir().join(&name), temp.path());
        let heads_dir = temp.path().join("heads");
        let heads: Vec<_> = std::fs::read_dir(&heads_dir)
            .map(|rd| {
                rd.map(|e| e.expect("readable heads dir entry").file_name())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let Some(victim) = heads.first().map(|h| h.to_string_lossy().into_owned()) else {
            eprintln!("drill {name}: no heads to remove, recipe skipped");
            continue;
        };
        std::fs::remove_file(heads_dir.join(&victim)).unwrap();
        let (code, report) = run_binary(temp.path(), None);
        let head_names: Vec<String> = get(get(&report, "heads"), "list")
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| get_str(h, "file").map(str::to_string))
            .collect();
        assert!(
            !head_names.contains(&victim),
            "{name}: removed head still listed"
        );
        // If the removed head was the current one, the report says dangling
        // — a real state, exit still reflects whatever else is true.
        let expected = expected_doc(&name);
        let current = get_str(oget(answers(&expected), "heads"), "current");
        let victim_name = victim.trim_end_matches(".json");
        if Some(victim_name) == current {
            assert_eq!(
                get(get(&report, "current_head"), "dangling").as_bool(),
                Some(true),
                "{name}: current head removal must read as dangling"
            );
        }
        let _ = code;
        assert_fixture_hash_gate(&name);
        eprintln!("drill {name}: remove-a-head ok");
    }
}
