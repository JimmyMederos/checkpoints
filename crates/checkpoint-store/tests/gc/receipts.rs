use checkpoint_format::{parse_json, stringify_plain_json, JsonObject, JsonValue};
use checkpoint_store::{garbage_collect, GcRequest};

use super::support::{add_orphans, fixture, with_clock};

fn current_record(root: &std::path::Path) -> String {
    let head_path = std::fs::read_dir(root.join("heads"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    parse_json(&std::fs::read_to_string(head_path).unwrap())
        .unwrap()
        .as_object()
        .unwrap()
        .get("checkpoint_id")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string()
}

#[test]
fn pending_decision_is_re_marked_and_reachable_content_is_announced_not_replayed() {
    let root = fixture();
    let id = current_record(&root);
    let old = root.join("gc/old-run");
    std::fs::create_dir_all(&old).unwrap();
    let row = JsonValue::Object(JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-decision")),
        ("run", JsonValue::from("old-run")),
        ("kind", JsonValue::from("record")),
        ("id", JsonValue::from(id.as_str())),
        ("bytes", JsonValue::Int(1)),
        ("age_ms", JsonValue::Int(4_000_000)),
        ("verdict", JsonValue::from("collectable")),
        ("reason", JsonValue::from("old decision")),
        ("swept", JsonValue::Bool(false)),
    ]));
    std::fs::write(
        old.join("decisions.jsonl"),
        format!("{}\n", stringify_plain_json(&row).unwrap()),
    )
    .unwrap();
    let record_path = root
        .join("records")
        .join(&id[..2])
        .join(format!("{id}.json"));
    let before = std::fs::read(&record_path).unwrap();
    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
        })
        .unwrap()
    });
    assert_eq!(std::fs::read(record_path).unwrap(), before);
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    let resurrected = sweep.get("resurrected").unwrap().as_array().unwrap();
    assert!(resurrected.iter().any(|row| {
        row.as_object()
            .and_then(|row| row.get("id"))
            .and_then(JsonValue::as_str)
            == Some(id.as_str())
    }));
    let done = std::fs::read_to_string(old.join("done.json")).unwrap();
    assert!(done.contains("\"superseded_by\""));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn resurrection_preserves_bytes_presence_value_and_key_order() {
    let root = fixture();
    let id = current_record(&root);
    let old = root.join("gc/old-shapes");
    std::fs::create_dir_all(&old).unwrap();
    let mut rows = Vec::new();
    for bytes in [
        None,
        Some(JsonValue::Null),
        Some(checkpoint_format::parse_plain_json("1.5").unwrap()),
        Some(checkpoint_format::parse_plain_json("9007199254740992").unwrap()),
    ] {
        let mut row = JsonObject::from([
            ("verdict", JsonValue::from("collectable")),
            ("kind", JsonValue::from("record")),
            ("id", JsonValue::from(id.as_str())),
        ]);
        if let Some(bytes) = bytes {
            row.set("bytes", bytes);
        }
        rows.extend_from_slice(
            format!(
                "{}\n",
                stringify_plain_json(&JsonValue::Object(row)).unwrap()
            )
            .as_bytes(),
        );
    }
    std::fs::write(old.join("decisions.jsonl"), rows).unwrap();
    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
        })
        .unwrap()
    });
    let resurrected = outcome
        .payload
        .get("sweep")
        .unwrap()
        .as_object()
        .unwrap()
        .get("resurrected")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(resurrected.len(), 4);
    assert_eq!(
        resurrected[0]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        vec!["run", "kind", "id"]
    );
    for row in &resurrected[1..] {
        assert_eq!(
            row.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["run", "kind", "id", "bytes"]
        );
    }
    assert_eq!(
        resurrected[1].as_object().unwrap().get("bytes"),
        Some(&JsonValue::Null)
    );
    assert_eq!(
        stringify_plain_json(resurrected[2].as_object().unwrap().get("bytes").unwrap()).unwrap(),
        "1.5"
    );
    assert_eq!(
        stringify_plain_json(resurrected[3].as_object().unwrap().get("bytes").unwrap()).unwrap(),
        "9007199254740992"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn receipt_rows_keep_exact_field_order_and_done_discriminator() {
    let root = fixture();
    add_orphans(&root);
    let outcome = with_clock("4102444800000", || {
        garbage_collect(GcRequest {
            root: root.clone(),
            consented: true,
        })
        .unwrap()
    });
    let sweep = outcome.payload.get("sweep").unwrap().as_object().unwrap();
    let run = sweep.get("run").unwrap().as_str().unwrap();
    let run_dir = root.join("gc").join(run);
    let first_decision = std::fs::read_to_string(run_dir.join("decisions.jsonl"))
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_string();
    let decision = checkpoint_format::parse_plain_json(&first_decision).unwrap();
    assert_eq!(
        decision.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec![
            "record_type",
            "run",
            "kind",
            "id",
            "bytes",
            "age_ms",
            "verdict",
            "reason",
            "swept"
        ]
    );
    let done = checkpoint_format::parse_plain_json(
        std::fs::read_to_string(run_dir.join("done.json"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(
        done.as_object()
            .unwrap()
            .get("record_type")
            .and_then(JsonValue::as_str),
        Some("checkpoint-gc-run")
    );
    std::fs::remove_dir_all(root).unwrap();
}
