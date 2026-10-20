use super::support::{node, rust, tree_bytes, World};

#[test]
#[ignore = "intentionally diverges from the retired JS engine: GC output carries rescue_heads and receipt retention"]
fn report_json_and_text_match_frozen_node_for_ascii_store() {
    for json in [false, true] {
        let rust_world = World::new(if json {
            "report-rust-json"
        } else {
            "report-rust-text"
        });
        let node_world = World::new(if json {
            "report-node-json"
        } else {
            "report-node-text"
        });
        rust_world.add_old_garbage();
        node_world.add_old_garbage();
        let args = if json {
            vec!["gc", "--json"]
        } else {
            vec!["gc"]
        };
        let rust_out = rust(&rust_world, &args);
        let node_out = node(&node_world, &args);
        assert_eq!(rust_out.code, node_out.code);
        assert_eq!(rust_out.stderr, node_out.stderr);
        if json {
            let rust_json = checkpoint_format::parse_plain_json(&rust_out.stdout).unwrap();
            let node_json = checkpoint_format::parse_plain_json(&node_out.stdout).unwrap();
            assert_eq!(normalize(rust_json), normalize(node_json));
        } else {
            assert_eq!(
                normalize_text(&rust_out.stdout),
                normalize_text(&node_out.stdout)
            );
        }
    }
}

#[test]
#[ignore = "intentionally diverges from the retired JS engine: GC output carries rescue_heads and receipt retention"]
fn consented_sweep_matches_complete_node_payload_text_and_durable_store_facts() {
    for json in [false, true] {
        let rust_world = World::new(if json {
            "sweep-rust-json"
        } else {
            "sweep-rust-text"
        });
        let node_world = World::new(if json {
            "sweep-node-json"
        } else {
            "sweep-node-text"
        });
        rust_world.add_old_garbage();
        node_world.add_old_garbage();
        let args = if json {
            vec!["gc", "--yes", "--json"]
        } else {
            vec!["gc", "--yes"]
        };
        let rust_out = rust(&rust_world, &args);
        let node_out = node(&node_world, &args);
        assert_eq!(rust_out.code, node_out.code);
        assert_eq!(rust_out.stderr, node_out.stderr);
        if json {
            let rust_json = checkpoint_format::parse_plain_json(&rust_out.stdout).unwrap();
            let node_json = checkpoint_format::parse_plain_json(&node_out.stdout).unwrap();
            assert_eq!(normalize(rust_json), normalize(node_json));
        } else {
            assert_eq!(
                normalize_text(&rust_out.stdout),
                normalize_text(&node_out.stdout)
            );
        }
        assert_eq!(stable_bytes(&rust_world), stable_bytes(&node_world));
        assert_eq!(receipt_facts(&rust_world), receipt_facts(&node_world));
    }
}

#[test]
#[ignore = "intentionally diverges from the retired JS engine: GC output carries rescue_heads and receipt retention"]
fn empty_report_and_empty_consented_run_match_frozen_node() {
    for args in [vec!["gc", "--json"], vec!["gc", "--yes", "--json"]] {
        let rust_world = World::new("empty-rust");
        let node_world = World::new("empty-node");
        let rust_out = rust(&rust_world, &args);
        let node_out = node(&node_world, &args);
        assert_eq!(rust_out.code, node_out.code);
        assert_eq!(rust_out.stderr, node_out.stderr);
        assert_eq!(
            normalize(checkpoint_format::parse_plain_json(&rust_out.stdout).unwrap()),
            normalize(checkpoint_format::parse_plain_json(&node_out.stdout).unwrap())
        );
        assert_eq!(stable_bytes(&rust_world), stable_bytes(&node_world));
    }
}

pub(super) fn stable_bytes(world: &World) -> Vec<(String, Vec<u8>)> {
    tree_bytes(&world.store)
        .into_iter()
        .filter(|(path, _)| {
            path == "f:current-head.json"
                || path == "f:journal.jsonl"
                || path.starts_with("f:heads/")
                || path.starts_with("f:records/")
                || path.starts_with("f:objects/")
        })
        .collect()
}

fn receipt_facts(world: &World) -> Vec<checkpoint_format::JsonValue> {
    let run = std::fs::read_dir(world.store.join("gc"))
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.path().is_dir())
        .unwrap()
        .path();
    let mut rows = Vec::new();
    for name in ["decisions.jsonl", "swept.jsonl", "done.json"] {
        let text = std::fs::read_to_string(run.join(name)).unwrap();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            rows.push(normalize(
                checkpoint_format::parse_plain_json(line).unwrap(),
            ));
        }
    }
    rows
}

pub(super) fn normalize(value: checkpoint_format::JsonValue) -> checkpoint_format::JsonValue {
    use checkpoint_format::{JsonObject, JsonValue};
    match value {
        JsonValue::Object(object) => {
            let mut out = JsonObject::new();
            for (key, value) in object.iter() {
                let value = match key {
                    "age_ms" => JsonValue::Int(0),
                    "file" => JsonValue::from("$FILE"),
                    "run" | "superseded_by" => JsonValue::from("$RUN"),
                    "receipts" => JsonValue::from("$RECEIPTS"),
                    "at" | "finished_at" => JsonValue::from("$TIME"),
                    _ => normalize(value.clone()),
                };
                out.set(key, value);
            }
            JsonValue::Object(out)
        }
        JsonValue::Array(items) => JsonValue::Array(items.into_iter().map(normalize).collect()),
        other => other,
    }
}

pub(super) fn normalize_text(text: &str) -> String {
    text.lines()
        .map(|line| {
            if line.trim_start().starts_with("collect ") {
                let mut fields = line.split_whitespace().collect::<Vec<_>>();
                if let Some(age) = fields.iter_mut().find(|field| field.ends_with("s")) {
                    *age = "0s";
                }
                format!("  {}", fields.join(" "))
            } else {
                if line.starts_with("Receipts: ") {
                    "Receipts: $RECEIPTS".to_string()
                } else {
                    line.to_string()
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}
