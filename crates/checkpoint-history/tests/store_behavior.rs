//! Store-backed behavioral tests: fixture stores written with the
//! engine's exact byte law (see `tests/common`), exercised through the
//! read-only readers. Byte-for-byte agreement with the original JavaScript
//! implementation was certified before that engine was retired.

mod common;

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;

use checkpoint_history::{
    assert_reversible, collect_roots, divergence, find_fork_point, head_storage, reachable_objects,
    read_graph, total_bytes, CurrentHead, EntryState, HeadStoreReader, JournalHorizon,
    JournalReader, LaneRegistryReader, ObjectKind, RecordStoreReader, ResolutionKind, RootKind,
    StoreReader, WalkOutcome, JOURNAL_HORIZON_MS,
};
use common::*;

const T0: &str = "2026-08-01T00:00:00.000Z";

/// Mint a chain of `n` records, returning the ids oldest-first.
fn mint_chain(paths: &checkpoint_format::StorePaths, n: usize, salt: &str) -> Vec<Minted> {
    let mut out = Vec::new();
    for i in 0..n {
        let parents: Vec<&str> = out
            .last()
            .map(|m: &Minted| m.id.as_str())
            .into_iter()
            .collect();
        out.push(mint_record(
            paths,
            T0,
            &parents,
            JsonObject::new(),
            &format!("{salt}-{i}"),
        ));
    }
    out
}

// --------------------------------------------------------------------------
// records
// --------------------------------------------------------------------------

#[test]
fn records_list_read_resolve_traverse() {
    let root = temp_store("records");
    let paths = paths_of(&root);
    let chain = mint_chain(&paths, 3, "chain");
    let records = RecordStoreReader::new(&paths.records_dir);

    let mut sorted: Vec<String> = chain.iter().map(|m| m.id.clone()).collect();
    sorted.sort();
    assert_eq!(records.list_ids().unwrap(), sorted);

    let tip = &chain[2];
    let record = records
        .read(&RecordId::new(tip.id.clone()).unwrap())
        .unwrap();
    assert_eq!(record.id().as_str(), tip.id);
    assert_eq!(record.short_serial(), Some(tip.short_serial.as_str()));

    // read of an absent id is record/missing; a malformed id is record/bad-id.
    let err = records
        .read(&RecordId::new("f".repeat(64)).unwrap())
        .unwrap_err();
    assert_eq!(err.code_string(), "record/missing");
    // The id gate now lives in `RecordId::new` — the read-boundary typing
    // moved it there with identical code/message/detail bytes.
    let err = RecordId::new("not-hex").unwrap_err();
    assert_eq!(err.code, "record/bad-id");
    assert_eq!(err.message, "not a checkpoint id: not-hex");

    // resolve: full id, unique serial prefix, unknown prefix, bad reference.
    assert_eq!(records.resolve(&tip.id).unwrap().as_str(), tip.id);
    assert_eq!(records.resolve(&tip.id[..8]).unwrap().as_str(), tip.id);
    assert_eq!(
        records
            .resolve(&tip.id.to_uppercase()[..8])
            .unwrap()
            .as_str(),
        tip.id
    ); // lowercased
    let err = records.resolve(&"f".repeat(8)).unwrap_err();
    assert_eq!(err.code_string(), "record/missing");
    let err = records.resolve("zzz").unwrap_err();
    assert_eq!(err.code_string(), "record/bad-reference");

    // traverse: the full chain newest-first, complete, not truncated.
    let walk = records.traverse(&tip.id, None).unwrap();
    assert!(walk.complete && !walk.truncated);
    let walked: Vec<&str> = walk.entries.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(
        walked,
        vec![
            chain[2].id.as_str(),
            chain[1].id.as_str(),
            chain[0].id.as_str()
        ]
    );

    // A limit of 2 truncates honestly.
    let walk = records.traverse(&tip.id, Some(2)).unwrap();
    assert!(!walk.complete && walk.truncated);
    assert_eq!(walk.entries.len(), 2);

    // A pruned parent is reported and ends the walk.
    std::fs::remove_file(
        paths
            .records_dir
            .join(&chain[1].id[..2])
            .join(format!("{}.json", chain[1].id)),
    )
    .unwrap();
    let walk = records.traverse(&tip.id, None).unwrap();
    assert!(!walk.complete && !walk.truncated);
    assert_eq!(walk.entries.len(), 2);
    assert_eq!(walk.entries[1].state, EntryState::Pruned);
}

#[test]
fn serial_ambiguity_refuses_with_all_candidates() {
    let root = temp_store("ambiguity");
    let paths = paths_of(&root);
    let records = RecordStoreReader::new(&paths.records_dir);

    // Two record FILES sharing an 8-char prefix. Listing paths never parse
    // content, so hand-placed files are enough to pin the
    // refusal law; reads of them would fail integrity, which is not what
    // this test exercises.
    let a = "abcdef01".to_string() + &"0".repeat(56);
    let b = "abcdef01".to_string() + &"1".repeat(56);
    let shard = paths.records_dir.join("ab");
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(format!("{a}.json")), b"{}").unwrap();
    std::fs::write(shard.join(format!("{b}.json")), b"{}").unwrap();

    let err = records.resolve("abcdef01").unwrap_err();
    assert_eq!(err.code_string(), "record/ambiguous-reference");
    let detail = match &err {
        checkpoint_history::Error::Checkpoint(e) => &e.detail,
        other => panic!("expected checkpoint refusal, got {other:?}"),
    };
    let candidates = detail.g("candidates").as_array().unwrap();
    let got: Vec<&str> = candidates.iter().map(|c| c.as_str().unwrap()).collect();
    assert_eq!(got, vec![a.as_str(), b.as_str()]); // sorted, ALL of them

    // mintSerial extends past the shared prefix for BOTH ids.
    assert_eq!(records.mint_serial(&a).unwrap(), "abcdef010");
    assert_eq!(records.mint_serial(&b).unwrap(), "abcdef011");

    // The longer prefix resolves again.
    assert_eq!(records.resolve("abcdef010").unwrap().as_str(), a);
    assert_eq!(records.resolve("abcdef011").unwrap().as_str(), b);
}

// --------------------------------------------------------------------------
// heads + divergence
// --------------------------------------------------------------------------

#[test]
fn heads_list_current_and_missing() {
    let root = temp_store("heads");
    let paths = paths_of(&root);
    let chain = mint_chain(&paths, 2, "heads");
    write_head(&paths, "b", &chain[0].id, false, None, T0);
    // `a` and `A` are one file on a case-insensitive volume (NTFS, default
    // macOS), so the tie-break order is only observable where they can coexist.
    let case_sensitive = !cfg!(windows);
    if case_sensitive {
        write_head(&paths, "A", &chain[1].id, true, None, T0);
    }
    write_head(&paths, "a", &chain[1].id, false, Some("b"), T0);
    let heads = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);

    // localeCompare order: case-insensitive primary, lowercase first on ties.
    let listed = heads.list().unwrap();
    let names: Vec<&str> = listed
        .iter()
        .map(|h| h.g("name").as_str().unwrap())
        .collect();
    let expected: Vec<&str> = if case_sensitive {
        vec!["a", "A", "b"]
    } else {
        vec!["a", "b"]
    };
    assert_eq!(names, expected);

    // No current-head file → Absent (null).
    assert_eq!(heads.current().unwrap(), CurrentHead::Absent);
    write_current(&paths, "a", T0);
    assert_eq!(
        heads.current().unwrap(),
        CurrentHead::Name(JsonValue::from("a"))
    );

    // read / exists / missing.
    let head = heads.read("a").unwrap();
    assert_eq!(head.g("checkpoint_id").as_str().unwrap(), chain[1].id);
    assert!(heads.exists("b").unwrap());
    assert!(!heads.exists("nope").unwrap());
    let err = heads.read("nope").unwrap_err();
    assert_eq!(err.code_string(), "head/missing");
}

#[test]
fn divergence_counts_past_the_base() {
    let root = temp_store("divergence");
    let paths = paths_of(&root);
    let base = mint_chain(&paths, 2, "base");
    // A side: two more on top of base tip.
    let a1 = mint_record(&paths, T0, &[&base[1].id], JsonObject::new(), "a1");
    let a2 = mint_record(&paths, T0, &[&a1.id], JsonObject::new(), "a2");
    // B side: one more on top of base tip.
    let b1 = mint_record(&paths, T0, &[&base[1].id], JsonObject::new(), "b1");

    let d = divergence(
        &RecordStoreReader::new(&paths.records_dir),
        &a2.id,
        &b1.id,
        None,
    )
    .unwrap();
    assert_eq!(d.base, Some(JsonValue::from(base[1].id.as_str())));
    assert_eq!((d.ahead, d.behind), (2, 1));
    assert!(d.complete);

    // Unrelated lines: no base, counts are the full walks.
    let other = mint_chain(&paths, 1, "unrelated");
    let d = divergence(
        &RecordStoreReader::new(&paths.records_dir),
        &a2.id,
        &other[0].id,
        None,
    )
    .unwrap();
    assert_eq!(d.base, None);
    assert_eq!((d.ahead, d.behind), (4, 1));
    assert!(d.complete);

    // A limit cuts the walk and the result says so.
    let d = divergence(
        &RecordStoreReader::new(&paths.records_dir),
        &a2.id,
        &b1.id,
        Some(2),
    )
    .unwrap();
    assert!(!d.complete);
}

// --------------------------------------------------------------------------
// journal
// --------------------------------------------------------------------------

#[test]
fn journal_torn_tail_law() {
    let root = temp_store("torn");
    let paths = paths_of(&root);
    let journal = JournalReader::new(&root);

    // Absent file = empty journal.
    assert!(journal.entries().unwrap().is_empty());
    assert_eq!(journal.last().unwrap(), None);

    let rows = vec![
        journal_row(
            1,
            T0,
            "command",
            Some("save"),
            "overwrite of main",
            heads_snapshot(&[("main", Some("aa"))]),
            JsonValue::Null,
        ),
        journal_row(
            2,
            T0,
            "command",
            Some("save"),
            "second",
            heads_snapshot(&[("main", Some("bb"))]),
            JsonValue::Null,
        ),
    ];
    write_journal(&root, &rows);
    assert_eq!(journal.entries().unwrap().len(), 2);
    assert_eq!(journal.last().unwrap().unwrap().g("seq").as_int(), Some(2));

    // A torn LAST line is tolerated and RETURNED by the scan.
    append_journal_raw(&root, "{\"seq\":3,\"ts\":\"2026-08");
    let scan = journal.scan().unwrap();
    assert_eq!(scan.rows.len(), 2);
    assert_eq!(scan.torn.as_deref(), Some("{\"seq\":3,\"ts\":\"2026-08"));
    assert_eq!(scan.intact.len(), 2);

    // A torn INTERIOR line means the file was rewritten — a refusal.
    std::fs::write(
        root.join("journal.jsonl"),
        "{\"seq\":1,\"oops\n{\"seq\":2,\"ts\":\"2026-08-01T00:00:00.000Z\",\"kind\":\"command\"}\n",
    )
    .unwrap();
    let err = journal.entries().unwrap_err();
    assert_eq!(err.code_string(), "journal/torn-interior");
    let _ = paths;
}

#[test]
fn blank_journal_lines_drop_anywhere() {
    let root = temp_store("blank-lines");
    let journal = JournalReader::new(&root);
    std::fs::write(
        root.join("journal.jsonl"),
        "\n{\"seq\":1,\"kind\":\"command\"}\n\n  \t\n{\"seq\":2,\"kind\":\"command\"}\n\n",
    )
    .unwrap();
    let scan = journal.scan().unwrap();
    assert_eq!(scan.rows.len(), 2);
    assert_eq!(scan.torn, None);
}

#[test]
fn journal_undo_redo_targets() {
    let root = temp_store("undo");
    let journal = JournalReader::new(&root);
    // NOTE the pinned law: undoTarget is the newest COMMAND not already
    // undone — it does NOT skip irreversible rows. Irreversibility is
    // asserted later, by assertReversible, at the point of use.
    let rows = vec![
        journal_row(
            1,
            T0,
            "command",
            Some("save"),
            "first",
            heads_snapshot(&[("main", None)]),
            JsonValue::Null,
        ),
        journal_row(
            2,
            T0,
            "command",
            Some("save"),
            "second",
            heads_snapshot(&[("main", Some("aa"))]),
            JsonValue::Null,
        ),
        journal_row(
            3,
            T0,
            "command",
            Some("tag"),
            "tagged",
            JsonValue::Null,
            JsonValue::Null,
        ),
    ];
    write_journal(&root, &rows);

    // The newest command, reversible or not.
    let target = journal.undo_target().unwrap().unwrap();
    assert_eq!(target.g("seq").as_int(), Some(3));
    assert!(!journal.is_consecutive_undo().unwrap());
    // ...and asserting reversibility on it is the refusal.
    let tag = journal.entries().unwrap().remove(2);
    assert_eq!(
        assert_reversible(Some(&tag)).unwrap_err().code_string(),
        "undo/irreversible"
    );
    // A reversible command passes the gate.
    let first = journal.entries().unwrap().remove(0);
    assert!(assert_reversible(Some(&first)).is_ok());

    // An undo row marks its target undone; redo resurrects it.
    let mut undo = JsonObject::from([
        ("seq", JsonValue::Int(4)),
        ("ts", JsonValue::from(T0)),
        ("kind", JsonValue::from("undo")),
        ("target_seq", JsonValue::Int(3)),
        ("summary", JsonValue::from("undo: tagged")),
    ]);
    undo.set("rewind", JsonValue::Bool(true));
    write_journal(
        &root,
        &[
            rows[0].clone(),
            rows[1].clone(),
            rows[2].clone(),
            JsonValue::Object(undo),
        ],
    );
    let target = journal.undo_target().unwrap().unwrap();
    assert_eq!(target.g("seq").as_int(), Some(2)); // 3 is undone
    assert!(journal.is_consecutive_undo().unwrap());
    let redo = journal.redo_target().unwrap().unwrap();
    assert_eq!(redo.g("seq").as_int(), Some(3));
    let intervening = journal.intervening_commands().unwrap();
    assert!(intervening.is_empty()); // nothing since the rewind

    // A redo row removes the undone mark.
    let redo_row = JsonValue::Object(JsonObject::from([
        ("seq", JsonValue::Int(5)),
        ("ts", JsonValue::from(T0)),
        ("kind", JsonValue::from("redo")),
        ("target_seq", JsonValue::Int(3)),
        ("summary", JsonValue::from("redo: tagged")),
    ]));
    let mut all = journal.entries().unwrap();
    all.push(redo_row);
    write_journal(&root, &all);
    assert!(journal.redo_target().unwrap().is_none());
    let target = journal.undo_target().unwrap().unwrap();
    assert_eq!(target.g("seq").as_int(), Some(3)); // back on the table
}

#[test]
fn journal_history_windows_after_the_limit() {
    let root = temp_store("histwin");
    let journal = JournalReader::new(&root);
    // 12 rows: the newest two are within the window; the rest are old.
    let mut rows = Vec::new();
    for seq in 1..=10 {
        rows.push(journal_row(
            seq,
            "2026-01-01T00:00:00.000Z",
            "command",
            Some("save"),
            &format!("old {seq}"),
            heads_snapshot(&[("main", Some("aa"))]),
            JsonValue::Null,
        ));
    }
    rows.push(journal_row(
        11,
        "2026-08-19T00:00:00.000Z",
        "command",
        Some("save"),
        "new 11",
        heads_snapshot(&[("main", Some("bb"))]),
        JsonValue::Null,
    ));
    rows.push(journal_row(
        12,
        "2026-08-20T00:00:00.000Z",
        "command",
        Some("save"),
        "new 12",
        heads_snapshot(&[("main", Some("cc"))]),
        JsonValue::Null,
    ));
    write_journal(&root, &rows);

    let now = parse_iso("2026-08-20T02:00:00.000Z");
    // The default page is the LAST 10 (8 old + 2 new); the window hides the
    // 8 old AFTER that selection — the announced count is what --all reveals.
    let view = journal.history(None, false, now).unwrap();
    assert_eq!(view.entries.len(), 2);
    assert_eq!(view.window.considered, 10);
    assert_eq!(view.window.hidden, 8);
    // Newest first.
    assert_eq!(view.entries[0].g("seq").as_int(), Some(12));
    // history rows carry command ?? null and the reversible/rewind flags.
    assert_eq!(view.entries[0].g("command").as_str(), Some("save"));
    assert_eq!(view.entries[0].g("reversible").as_bool(), Some(true));
    assert_eq!(view.entries[0].g("rewind").as_bool(), Some(false));
    // --all shows the full selection and still reports the cut.
    let view = journal.history(None, true, now).unwrap();
    assert_eq!(view.entries.len(), 10);
    assert_eq!(view.window.hidden, 8);

    // The picker is NOT windowed: old commands stay choosable.
    let picker = journal.picker(None).unwrap();
    assert_eq!(picker.len(), 10);
    assert_eq!(picker[0].g("seq").as_int(), Some(12));
}

// Epoch ms for the fixed test clock (`Date.parse` of the ISO string; the
// crate's strict-ISO parser is crate-private, so the test pins the literal).
fn parse_iso(text: &str) -> f64 {
    match text {
        "2026-08-20T00:00:00.000Z" => 1_787_184_000_000.0,
        "2026-08-20T02:00:00.000Z" => 1_787_191_200_000.0,
        other => panic!("test clock only knows 2026-08-20T00:00 / T02:00, got {other}"),
    }
}

// --------------------------------------------------------------------------
// graph
// --------------------------------------------------------------------------

#[test]
fn fork_point_classifies_all_six_relationships() {
    let root = temp_store("forks");
    let paths = paths_of(&root);
    let records = RecordStoreReader::new(&paths.records_dir);

    let trunk = mint_chain(&paths, 3, "trunk");
    let branch = mint_record(&paths, T0, &[&trunk[1].id], JsonObject::new(), "branch");
    let other_root = mint_chain(&paths, 1, "other");

    let field = |v: &JsonValue, key: &str| {
        v.as_object()
            .and_then(|o| o.get(key))
            .cloned()
            .unwrap_or(JsonValue::Null)
    };

    // same
    let fp = find_fork_point(&records, &trunk[2].id, &trunk[2].id, None).unwrap();
    assert_eq!(field(&fp, "relationship").as_str(), Some("same"));
    assert_eq!(field(&fp, "base").as_str(), Some(trunk[2].id.as_str()));

    // descendant: a (the tip) sits BELOW b — the relationship is named from A
    // to B (`parent === b` → a descends from b).
    let fp = find_fork_point(&records, &trunk[2].id, &trunk[0].id, None).unwrap();
    assert_eq!(field(&fp, "relationship").as_str(), Some("descendant"));
    assert_eq!(field(&fp, "base").as_str(), Some(trunk[0].id.as_str()));
    assert_eq!(field(&fp, "distance_a").as_int(), Some(2));
    assert_eq!(field(&fp, "distance_b").as_int(), Some(0));

    // ancestor: a (the root) sits ABOVE b.
    let fp = find_fork_point(&records, &trunk[0].id, &trunk[2].id, None).unwrap();
    assert_eq!(field(&fp, "relationship").as_str(), Some("ancestor"));

    // parted: a shared ancestor below both tips.
    let fp = find_fork_point(&records, &trunk[2].id, &branch.id, None).unwrap();
    assert_eq!(field(&fp, "relationship").as_str(), Some("parted"));
    assert_eq!(field(&fp, "base").as_str(), Some(trunk[1].id.as_str()));
    assert_eq!(field(&fp, "distance_a").as_int(), Some(1));
    assert_eq!(field(&fp, "distance_b").as_int(), Some(1));

    // unrelated: no common ancestor at all.
    let fp = find_fork_point(&records, &trunk[2].id, &other_root[0].id, None).unwrap();
    assert_eq!(field(&fp, "relationship").as_str(), Some("unrelated"));
    assert_eq!(field(&fp, "base"), JsonValue::Null);

    // cannot-tell: a pruned parent truncates the walk.
    std::fs::remove_file(
        paths
            .records_dir
            .join(&trunk[0].id[..2])
            .join(format!("{}.json", trunk[0].id)),
    )
    .unwrap();
    let fp = find_fork_point(&records, &trunk[2].id, &other_root[0].id, None).unwrap();
    assert_eq!(field(&fp, "relationship").as_str(), Some("cannot-tell"));
}

#[test]
fn read_graph_smoke_and_budget() {
    let root = temp_store("graph");
    let paths = paths_of(&root);
    let chain = mint_chain(&paths, 4, "graph");
    let records = RecordStoreReader::new(&paths.records_dir);
    let heads = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    write_head(&paths, "main", &chain[3].id, false, None, T0);
    write_head(&paths, "dev", &chain[1].id, true, Some("main"), T0);
    write_current(&paths, "main", T0);
    let now = parse_iso("2026-08-20T00:00:00.000Z");

    let graph = read_graph(&records, &heads, now, "full", 64 * 1024).unwrap();
    let summary = graph.g("summary");
    assert_eq!(summary.g("checkpoints").as_int(), Some(4));
    assert_eq!(summary.g("heads").as_int(), Some(2));
    assert_eq!(summary.g("lines").as_int(), Some(2));
    assert_eq!(graph.g("current").as_str(), Some("main"));
    // Nodes newest-first (ts ties break by id localeCompare — every fixture
    // record shares T0, so assert the SET plus the state, not the order).
    let nodes = graph.g("nodes").as_array().unwrap();
    assert_eq!(nodes.len(), 4);
    let mut node_ids: Vec<&str> = nodes.iter().map(|n| n.g("id").as_str().unwrap()).collect();
    node_ids.sort();
    let mut want: Vec<&str> = chain.iter().map(|m| m.id.as_str()).collect();
    want.sort();
    assert_eq!(node_ids, want);
    assert!(nodes
        .iter()
        .all(|n| n.g("state").as_str() == Some("present")));
    // The promoted head's line is marked.
    let lines = graph.g("lines").as_array().unwrap();
    let dev = lines
        .iter()
        .find(|l| l.g("name").as_str() == Some("dev"))
        .unwrap();
    assert_eq!(dev.g("promoted").as_bool(), Some(true));
    let main = lines
        .iter()
        .find(|l| l.g("name").as_str() == Some("main"))
        .unwrap();
    assert_eq!(main.g("current").as_bool(), Some(true));

    // detail=lines withholds the node ROWS: the key ships as an empty array.
    let graph = read_graph(&records, &heads, now, "lines", 64 * 1024).unwrap();
    assert_eq!(graph.g("nodes").as_array().unwrap().len(), 0);
    assert_eq!(graph.g("detail_applied").as_str(), Some("lines"));

    // A budget too small for anything is NOT a refusal: the floor ships and
    // the receipt says met: false (the budget is reported, not enforced by
    // throwing).
    let graph = read_graph(&records, &heads, now, "full", 10).unwrap();
    assert_eq!(graph.g("budget").g("met").as_bool(), Some(false));
    assert_eq!(graph.g("budget").g("requested_bytes").as_int(), Some(10));
    assert!(graph.g("budget").g("actual_bytes").as_int().unwrap() > 10);
    // Zero budget is the one refusal (<= 0 or non-finite).
    let err = read_graph(&records, &heads, now, "full", 0).unwrap_err();
    assert_eq!(err.code_string(), "graph/bad-budget");
    let err = read_graph(&records, &heads, now, "bogus", 64 * 1024).unwrap_err();
    assert_eq!(err.code_string(), "graph/bad-detail");
}

// --------------------------------------------------------------------------
// reachability + store composition
// --------------------------------------------------------------------------

#[test]
fn roots_and_reachability_account_everything() {
    let root = temp_store("reach");
    let paths = paths_of(&root);
    let blob = write_blob(&paths, b"hello blob");
    let manifest = write_manifest(&paths, "files", 1, files_payload(&[("src/a.txt", &blob)]));
    let manifest_hash = manifest.g("manifest_hash").as_str().unwrap().to_string();
    let lanes = JsonObject::from([("files", manifest)]);
    let chain = {
        let first = mint_record(&paths, T0, &[], lanes.clone(), "r0");
        let second = mint_record(&paths, T0, &[&first.id], lanes, "r1");
        vec![first, second]
    };
    write_head(&paths, "main", &chain[1].id, true, None, T0);
    write_current(&paths, "main", T0);

    let store = StoreReader::new(&root);
    let now = parse_iso("2026-08-20T00:00:00.000Z");
    let outcome = store.roots(now).unwrap();
    let WalkOutcome::Complete(collected) = &outcome else {
        panic!("roots must be complete: {outcome:?}");
    };
    // head + promoted pin + current-head, all for main at the tip.
    assert!(collected
        .roots
        .iter()
        .any(|r| r.kind == RootKind::Head && r.name == "main"));
    assert!(collected.roots.iter().any(|r| r.kind == RootKind::Promoted));
    assert!(collected.roots.iter().any(|r| r.kind == RootKind::Current));
    // The applied horizon is carried beside the count.
    assert_eq!(
        collected.journal.g("horizon_ms").as_int(),
        Some(JOURNAL_HORIZON_MS as i64)
    );

    let outcome = store.reachable(&collected.roots).unwrap();
    let WalkOutcome::Complete(set) = &outcome else {
        panic!("walk must be complete: {outcome:?}");
    };
    assert_eq!(set.records, 2);
    // 2 record files + 1 manifest blob + 1 content blob.
    assert_eq!(set.objects.len(), 4);
    let expected_labels: Vec<_> = collected
        .roots
        .iter()
        .rev()
        .map(|root| format!("{}:{}", root.kind.as_str(), root.name))
        .collect();
    assert_eq!(
        set.objects
            .iter()
            .map(|object| object.id.as_str())
            .collect::<Vec<_>>(),
        [
            chain[1].id.as_str(),
            manifest_hash.as_str(),
            blob.as_str(),
            chain[0].id.as_str(),
        ]
    );
    assert!(set
        .objects
        .iter()
        .all(|object| object.roots == expected_labels));
    assert!(set
        .objects
        .iter()
        .any(|o| o.kind == ObjectKind::Blob && o.id == blob && o.bytes == 10));
    let total = total_bytes(&outcome).unwrap();
    assert_eq!(total, set.objects.iter().map(|o| o.bytes).sum::<u64>());

    // A journal snapshot makes an OTHERWISE-UNREFERENCED record a root.
    let orphan = mint_record(&paths, T0, &[], JsonObject::new(), "orphan");
    let rows = vec![journal_row(
        1,
        "2026-08-19T00:00:00.000Z",
        "command",
        Some("save"),
        "overwrite of main",
        heads_snapshot(&[("main", Some(&orphan.id))]),
        JsonValue::Null,
    )];
    write_journal(&root, &rows);
    let outcome = store.roots(now).unwrap();
    let WalkOutcome::Complete(collected) = &outcome else {
        panic!("roots must be complete");
    };
    assert!(collected
        .roots
        .iter()
        .any(|r| r.kind == RootKind::Journal && r.checkpoint_id == orphan.id));
    let outcome = store.reachable(&collected.roots).unwrap();
    let WalkOutcome::Complete(set) = &outcome else {
        panic!("walk must be complete");
    };
    assert_eq!(set.records, 3);

    // Retire a journal root beyond the 90-day horizon. The row must be one
    // the product no longer OFFERS — an undo row (commands are what undoTarget
    // and the picker offer; a lone undo row's redo pointer finds nothing).
    let ancient = vec![JsonValue::Object(JsonObject::from([
        ("seq", JsonValue::Int(1)),
        ("ts", JsonValue::from("2020-01-01T00:00:00.000Z")),
        ("kind", JsonValue::from("undo")),
        ("target_seq", JsonValue::Int(99)),
        ("summary", JsonValue::from("undo: ancient")),
        ("inverse", heads_snapshot(&[("main", Some(&orphan.id))])),
        ("forward", JsonValue::Null),
    ]))];
    write_journal(&root, &ancient);
    let outcome = store.roots(now).unwrap();
    let WalkOutcome::Complete(collected) = &outcome else {
        panic!("roots must be complete");
    };
    assert!(!collected
        .roots
        .iter()
        .any(|r| r.kind == RootKind::Journal && r.checkpoint_id == orphan.id));
    assert_eq!(collected.journal.g("beyond_horizon").as_int(), Some(1));
}

#[test]
fn reachability_refuses_rather_than_guessing() {
    let root = temp_store("reach-fail");
    let paths = paths_of(&root);
    let chain = mint_chain(&paths, 2, "rf");
    write_head(&paths, "main", &chain[1].id, false, None, T0);
    let store = StoreReader::new(&root);
    let now = parse_iso("2026-08-20T00:00:00.000Z");

    // Prune the parent record: the walk cannot tell.
    std::fs::remove_file(
        paths
            .records_dir
            .join(&chain[0].id[..2])
            .join(format!("{}.json", chain[0].id)),
    )
    .unwrap();
    let outcome = store.roots(now).unwrap();
    let WalkOutcome::Complete(collected) = &outcome else {
        panic!("roots must be complete");
    };
    let outcome = store.reachable(&collected.roots).unwrap();
    let WalkOutcome::CannotTell { reason, detail } = &outcome else {
        panic!("expected cannot-tell, got {outcome:?}");
    };
    assert_eq!(reason, "record-pruned-or-absent");
    assert_eq!(detail.g("id").as_str(), Some(chain[0].id.as_str()));
    let mut roots = collected.roots.clone();
    roots.push(checkpoint_history::Root {
        name: "second".into(),
        ..roots[0].clone()
    });
    let WalkOutcome::Complete(lenient) = store.reachable_lenient(&roots).unwrap() else {
        panic!("lenient walk must report the missing parent");
    };
    assert_eq!(lenient.set.records, 1);
    assert_eq!(lenient.set.objects[0].roots, ["head:second", "head:main"]);
    assert_eq!(lenient.set.objects[1].roots, ["head:second"]);
    assert_eq!(
        lenient.referrers[&format!("record:{}", chain[0].id)],
        chain[1].id
    );
    assert_eq!(
        lenient.unwalked,
        vec![format!("what record {} names", chain[0].id); 2],
    );

    // And total_bytes refuses to total it.
    assert_eq!(
        total_bytes(&outcome).unwrap_err().code_string(),
        "gc/incomplete-mark"
    );
}

#[test]
fn incomplete_head_makes_other_heads_exclusive_storage_unknown() {
    let root = temp_store("head-storage-incomplete");
    let paths = paths_of(&root);
    let chain = mint_chain(&paths, 2, "head-storage");
    write_head(&paths, "intact", &chain[0].id, false, None, T0);
    write_head(&paths, "partial", &chain[1].id, false, None, T0);
    let store = StoreReader::new(&root);

    let complete = head_storage(&store).unwrap();
    assert_eq!(complete[0].name, "intact");
    assert_eq!(complete[0].exclusive_bytes, Some(0));
    assert_eq!(complete[1].name, "partial");
    assert!(complete[1].exclusive_bytes.is_some_and(|bytes| bytes > 0));

    std::fs::remove_file(
        paths
            .records_dir
            .join(&chain[1].id[..2])
            .join(format!("{}.json", chain[1].id)),
    )
    .unwrap();

    let incomplete = head_storage(&store).unwrap();
    assert_eq!(incomplete[0].retained_bytes, complete[0].retained_bytes);
    assert_eq!(incomplete[0].checkpoints, Some(1));
    assert_eq!(incomplete[0].exclusive_bytes, None);
    assert_eq!(incomplete[1].retained_bytes, None);
    assert_eq!(incomplete[1].checkpoints, None);
    assert_eq!(incomplete[1].exclusive_bytes, None);
}

#[test]
fn store_resolve_and_log() {
    let root = temp_store("store");
    let paths = paths_of(&root);
    let chain = mint_chain(&paths, 3, "store");
    write_head(&paths, "main", &chain[2].id, false, None, T0);
    write_current(&paths, "main", T0);
    let store = StoreReader::new(&root);
    let now = parse_iso("2026-08-20T00:00:00.000Z");

    // resolve: no reference → the current head; a head name; an id prefix.
    let resolved = store.resolve(None).unwrap();
    assert_eq!(resolved.kind, ResolutionKind::Head);
    assert_eq!(resolved.head.as_deref(), Some("main"));
    assert_eq!(resolved.id, chain[2].id);
    let resolved = store.resolve(Some(&chain[1].id[..8])).unwrap();
    assert_eq!(resolved.kind, ResolutionKind::Checkpoint);
    assert_eq!(resolved.id, chain[1].id);

    // An empty store refuses rather than inventing a starting point.
    let empty_root = temp_store("empty");
    let empty = StoreReader::new(&empty_root);
    let err = empty.resolve(None).unwrap_err();
    assert_eq!(err.code_string(), "store/empty");

    // log: newest-first rows with the window receipt and stop_reason.
    let log = store.log(Some("main"), None, false, now).unwrap();
    let entries = log.g("entries").as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].g("id").as_str(), Some(chain[2].id.as_str()));
    assert_eq!(log.g("stop_reason").as_str(), Some("end"));
    assert_eq!(log.g("complete").as_bool(), Some(true));
    // limit=2 truncates with stop_reason "limit".
    let log = store.log(Some("main"), Some(2), false, now).unwrap();
    assert_eq!(log.g("stop_reason").as_str(), Some("limit"));
    assert_eq!(log.g("complete").as_bool(), Some(false));
    assert_eq!(log.g("entries").as_array().unwrap().len(), 2);
}

#[test]
fn horizon_floor_keeps_offered_entries_at_any_age() {
    let root = temp_store("horizon");
    let paths = paths_of(&root);
    let chain = mint_chain(&paths, 1, "hz");
    write_head(&paths, "main", &chain[0].id, false, None, T0);
    // One ANCIENT command that is still the undo target — and whose inverse
    // snapshot still points at a real checkpoint, so it is a live journal root.
    let rows = vec![journal_row(
        1,
        "2020-01-01T00:00:00.000Z",
        "command",
        Some("save"),
        "ancient but offered",
        heads_snapshot(&[("main", Some(chain[0].id.as_str()))]),
        JsonValue::Null,
    )];
    write_journal(&root, &rows);

    let journal = JournalReader::new(&root);
    let now = parse_iso("2026-08-20T00:00:00.000Z");
    let horizon = JournalHorizon::for_journal(&journal, now, None).unwrap();
    let entry = &journal.entries().unwrap()[0];
    assert_eq!(
        horizon.classify(entry).unwrap(),
        checkpoint_history::KeptClass::Offered
    );
    assert!(horizon.keeps(entry).unwrap());

    // collect_roots with NO horizon (null) roots everything.
    let records = RecordStoreReader::new(&paths.records_dir);
    let heads = HeadStoreReader::new(&paths.heads_dir, &paths.current_file);
    let blobs = checkpoint_cas::BlobReader::new(&paths);
    let registry = LaneRegistryReader::engine_lanes();
    let stores = checkpoint_history::WalkStores {
        records: &records,
        heads: &heads,
        journal: &journal,
        blobs: &blobs,
        registry: &registry,
        records_dir: paths.records_dir.clone(),
    };
    let outcome = collect_roots(&stores, None, None, &[]).unwrap();
    let WalkOutcome::Complete(collected) = &outcome else {
        panic!("complete expected");
    };
    assert_eq!(collected.journal.g("horizoned").as_bool(), Some(false));
    assert!(collected.roots.iter().any(|r| r.kind == RootKind::Journal));

    let outcome = reachable_objects(&stores, &collected.roots).unwrap();
    assert!(outcome.is_complete());
}

#[test]
fn cas_read_all_missing_hash_reports_undefined() {
    // A `{kind: "whole"}` descriptor with NO `hash` key is `undefined`,
    // and `String(undefined)` renders "undefined" — checkpoint-cas
    // spells the `cas/bad-hash` message that way (it must not say "null"). This pins the
    // CORRECTED byte. (Unreachable through `read_manifest`, which always
    // sets the key.)
    let root = temp_store("cas-undefined");
    let paths = paths_of(&root);
    let blobs = checkpoint_cas::BlobReader::new(&paths);
    let descriptor = JsonValue::Object(JsonObject::from([("kind", JsonValue::from("whole"))]));
    let err = blobs.read_all(&descriptor).unwrap_err();
    assert_eq!(err.code, "cas/bad-hash");
    assert_eq!(err.message, "not a sha256 hex address: undefined");
    // `undefined` is unrepresentable in JsonValue; the detail carries null.
    assert_eq!(err.detail.get("hash"), Some(&JsonValue::Null));
}

#[test]
fn existing_overlong_head_name_remains_readable_when_opening_store() {
    let root = temp_store("overlong-head");
    let paths = paths_of(&root);
    let chain = mint_chain(&paths, 1, "main");
    write_head(&paths, "main", &chain[0].id, false, None, T0);
    write_current(&paths, "main", T0);

    let overlong = format!("pre-{}-0817", "a".repeat(130));
    assert!(overlong.len() > 128);
    let head = JsonObject::from([
        ("name", JsonValue::from(overlong.as_str())),
        ("checkpoint_id", JsonValue::from(chain[0].id.as_str())),
        ("promoted", JsonValue::Bool(false)),
        ("forked_from", JsonValue::from("main")),
        ("created_at", JsonValue::from(T0)),
        ("updated_at", JsonValue::from(T0)),
        ("rescue", JsonValue::Bool(true)),
    ]);
    std::fs::write(
        paths.heads_dir.join(format!("{overlong}.json")),
        checkpoint_format::canonicalize(&JsonValue::Object(head)).unwrap(),
    )
    .unwrap();

    let store = StoreReader::new(&root);
    let listed = store.heads.list().unwrap();
    assert!(listed
        .iter()
        .any(|h| h.g("name").as_str() == Some(overlong.as_str())));
    let now = parse_iso("2026-08-20T00:00:00.000Z");
    assert!(store.graph(now, "lines", 1024 * 1024).is_ok());
    let WalkOutcome::Complete(collected) = store.roots(now).unwrap() else {
        panic!("expected complete root collection");
    };
    assert!(collected.roots.iter().any(|r| r.name == overlong));
}
