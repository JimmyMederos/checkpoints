//! What is put in place is what the checkpoint holds, byte for byte and name
//! for name, or the restore says why it cannot be and writes nothing. The
//! rescues here hold what only ckpt on Linux saves.

use super::*;
use checkpoint_format::{compute_id, compute_integrity, sha256_hex, JsonObject, RecordId};
use checkpoint_history::lanes::{read_manifest, LaneRegistryReader, FILES_LANE};
use checkpoint_history::records::RecordStoreReader;
use checkpoint_store::{write_manifest, LaneSpec, Publisher};

/// `gone`'s rescue becomes one that also holds `more`, as a store that came
/// from a Linux computer has it: another checkpoint, in the head and in the
/// record of the reclaim.
fn also_holds(gone: &Gone, more: Vec<JsonValue>) {
    let store = gone.sb().store();
    let publisher = Publisher::open(&store).unwrap();
    let record = gone.sb().record(&gone.w.id);
    let old = text(&record, &["reclaim", "rescue_checkpoint"]).to_string();
    let id = RecordId::from_json_field(Some(&JsonValue::from(old.as_str()))).unwrap();
    let checkpoint = RecordStoreReader::new(&publisher.paths().records_dir)
        .read(&id)
        .unwrap();
    let payload = read_manifest(
        publisher.blob_reader().unwrap(),
        &LaneRegistryReader::engine_lanes(),
        &checkpoint,
        FILES_LANE,
    )
    .unwrap();
    let mut payload = payload.into_object().unwrap();
    let mut entries = payload.get("entries").unwrap().as_array().unwrap().to_vec();
    entries.extend(more);
    entries.sort_by_key(|entry| text(entry, &["path"]).to_string());
    let sizes = entries
        .iter()
        .filter_map(|e| e.as_object()?.get("size")?.as_int());
    let (files, size) = (entries.len() as i64, sizes.sum::<i64>());
    payload.set("entries", JsonValue::Array(entries));
    let spec = LaneSpec::new(FILES_LANE, 1);
    let lane = write_manifest(&publisher, &spec, &JsonValue::Object(payload)).unwrap();

    let file = |id: &str| {
        let records = publisher.paths().records_dir.join(&id[..2]);
        std::fs::create_dir_all(&records).unwrap();
        records.join(format!("{id}.json"))
    };
    let body = std::fs::read_to_string(file(&old)).unwrap();
    let mut body = checkpoint_format::parse_json(&body)
        .unwrap()
        .into_object()
        .unwrap();
    let lanes = JsonObject::from([(FILES_LANE, JsonValue::Object(lane.entry))]);
    body.set("lanes", JsonValue::Object(lanes));
    let new = compute_id(&body).unwrap().as_str().to_string();
    body.set("id", JsonValue::from(new.as_str()));
    body.set("short_serial", JsonValue::from(&new[..8]));
    let integrity = compute_integrity(&body).unwrap();
    body.set("integrity", JsonValue::from(integrity.as_str()));
    put(&file(&new), body);

    let mut head = gone.sb().head(&gone.w.id).unwrap().into_object().unwrap();
    head.set("checkpoint_id", JsonValue::from(new.as_str()));
    let name = checkpoint_format::head_filename(&gone.w.id).unwrap();
    put(&store.join("heads").join(name), head);

    let mut record = record.into_object().unwrap();
    let mut reclaim = record
        .get("reclaim")
        .unwrap()
        .clone()
        .into_object()
        .unwrap();
    reclaim.set("rescue_checkpoint", JsonValue::from(new.as_str()));
    let parts = JsonValue::Array(vec![JsonValue::from(new.as_str())]);
    reclaim.set("rescue_checkpoints", parts);
    reclaim.set("saved_files", JsonValue::Int(files));
    reclaim.set("saved_bytes", JsonValue::Int(size));
    record.set("reclaim", JsonValue::Object(reclaim));
    put(
        &store.join("workspaces").join(format!("{}.json", gone.w.id)),
        record,
    );
}

fn put(path: &Path, doc: JsonObject) {
    let bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(doc)).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// A file of a rescue, its bytes in the store.
fn file(gone: &Gone, path: &str, body: &str, mode: i64) -> JsonValue {
    let publisher = Publisher::open(&gone.sb().store()).unwrap();
    publisher.publish_bytes("blob", body.as_bytes()).unwrap();
    JsonValue::Object(JsonObject::from([
        ("path", JsonValue::from(path)),
        ("kind", JsonValue::from("file")),
        (
            "hash",
            JsonValue::from(sha256_hex(body.as_bytes()).as_str()),
        ),
        ("size", JsonValue::Int(body.len() as i64)),
        ("mode", JsonValue::Int(mode)),
    ]))
}

fn link(path: &str, target: &str) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("path", JsonValue::from(path)),
        ("kind", JsonValue::from("link")),
        ("target", JsonValue::from(target)),
    ]))
}

/// The whole tree is refused: one without a file, or with one under another
/// name, would look like what was saved. (A name that Windows takes for a
/// device or that ends in a dot is in no checkpoint, from no system.)
#[test]
fn what_windows_cannot_hold_is_refused_whole() {
    let one = |gone: &Gone, path: &str| vec![file(gone, path, "x\n", 0o644)];
    for path in [
        "what?",
        "docs/a|b",
        "bell\u{7}",
        "SRC/other.rs",
        "Docs",
        ".GIT/config",
        "sub/.git/config",
        "git~1/config",
    ] {
        let gone = plain("contents-names");
        also_holds(&gone, one(&gone, path));
        let before = everything(&gone.sb().ws_dir());
        for run in ["--dry-run", "--yes"] {
            let out = gone.restore(&[run]);
            assert_eq!(out.code, 1, "{path}: {}{}", out.stdout, out.stderr);
        }
        let (code, message) = refusal(&gone.restore(&["--yes"]));
        let expected: &[&str] = match path {
            "what?" | "docs/a|b" | "bell\u{7}" => &["files/names-unwritable-on-windows"],
            "SRC/other.rs" | "Docs" => &["files/case-collision"],
            _ => &["ws/restore-names-protected", "files/short-name-alias"],
        };
        assert!(expected.contains(&code.as_str()), "{path:?}: {code}");
        assert!(!message.contains("  "), "{message}");
        assert!(message.contains("Nothing was written"), "{message}");
        assert!(!message.contains('\u{7}'), "{message}");
        same(&everything(&gone.sb().ws_dir()), &before);
        gone.still_gone();
    }
}

#[test]
fn symbolic_links_are_refused_and_named() {
    let gone = plain("contents-links");
    let links = vec![
        link("a-link", "src/lib.rs"),
        link("b-link", "../outside"),
        link("c-link", "/etc/passwd"),
        link("d-link", "nowhere"),
    ];
    also_holds(&gone, links);
    let said = gone.refused("ws/restore-links");
    assert!(
        said.contains("4 symbolic link(s) (a-link, b-link, c-link, and 1 more)"),
        "{said}"
    );
}

/// ckpt writes a tree's `.git` under this name first.
#[test]
fn a_file_that_has_the_name_of_ckpts_own_is_not_written_over() {
    let gone = linked("contents-gitfile");
    also_holds(&gone, vec![file(&gone, ".git.ckpt-new", "mine\n", 0o644)]);
    let said = gone.refused("ws/restore-names-protected");
    assert!(said.contains("--files-only"), "{said}");
    let out = gone.restore(&["--files-only", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let mine = std::fs::read_to_string(gone.w.tree.join(".git.ckpt-new")).unwrap();
    assert_eq!(mine, "mine\n");
}

/// Modes are not kept, and that is said; the bytes are.
#[test]
fn file_modes_are_told_and_the_bytes_come_back() {
    let gone = plain("contents-modes");
    let more = vec![
        file(&gone, "run.sh", "#!/bin/sh\r\n\0\u{feff}", 0o755),
        file(&gone, "sealed.txt", "sealed\n", 0o444),
    ];
    also_holds(&gone, more);
    let out = gone.restore(&["--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let said = notes(&json(&out));
    assert!(said.contains("1 executable and 1 read-only"), "{said}");
    let read = |name: &str| std::fs::read(gone.w.tree.join(name)).unwrap();
    assert_eq!(read("run.sh"), "#!/bin/sh\r\n\0\u{feff}".as_bytes());
    assert_eq!(read("sealed.txt"), b"sealed\n");
    // And it is a workspace like any other.
    let out = gone.sb().ckpt(&["ws", "reclaim", &gone.w.id, "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// Longer than `MAX_PATH`, and names at the edge of what Windows takes.
#[test]
fn long_and_odd_names_come_back() {
    let gone = plain("contents-long");
    let deep = format!("{}/{}/end.txt", "d".repeat(150), "e".repeat(150));
    let odd = [
        "it's [odd] $x `n.txt",
        "\u{e9}t\u{e9}.txt",
        ".hidden",
        "a..b",
    ];
    let mut more = vec![file(&gone, &deep, "deep\n", 0o644)];
    more.extend(odd.map(|name| file(&gone, name, name, 0o644)));
    also_holds(&gone, more);
    let out = gone.restore(&["--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let said = notes(&json(&out));
    assert!(said.contains("1 path(s) are longer"), "{said}");
    let there = work_in(&gone.w.tree);
    assert_eq!(there[&deep], b"deep\n");
    for name in odd {
        assert_eq!(there[name], name.as_bytes(), "{name}");
    }
    let out = gone.sb().ckpt(&["ws", "reclaim", &gone.w.id, "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!gone.w.tree.exists());
}
