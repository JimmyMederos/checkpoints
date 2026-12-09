use checkpoint_format::{JsonObject, JsonValue};

use super::plan::CollectionPlan;

fn number(value: f64) -> String {
    checkpoint_format::parse::js_number_to_string(value)
}

pub(crate) fn collection(plan: &CollectionPlan) -> Vec<String> {
    let mut lines = vec![
        format!(
            "This collection would FREE {} object(s), {} bytes.",
            plan.collectable.len(),
            number(plan.collectable_bytes)
        ),
        format!(
            "Keeping {} object(s), {} bytes, reachable from {} root(s) across {} checkpoint(s).",
            plan.kept_objects,
            number(plan.kept_bytes),
            plan.roots.len(),
            plan.records_walked
        ),
    ];
    for row in plan.collectable.iter().take(10) {
        let prefix: String = row.id.chars().take(16).collect();
        lines.push(format!(
            "  collect {} {} ({} bytes, unreferenced, {}s old)",
            row.kind.as_str(),
            prefix,
            number(row.bytes as f64),
            (row.age_ms / 1000.0).floor()
        ));
    }
    if plan.collectable.len() > 10 {
        lines.push(format!("  ...and {} more", plan.collectable.len() - 10));
    }
    if !plan.withheld.is_empty() {
        lines.push(format!(
            "-- {} unreferenced object(s), {} bytes, are WITHIN THE GRACE WINDOW ({}ms) and will not be collected: a save in flight writes objects before anything references them.",
            plan.withheld.len(), number(plan.withheld_bytes), number(plan.grace_ms)
        ));
    }
    lines.extend(plan.horizon_lines());
    for key in &plan.missing {
        lines.push(format!(
            "!! {key} is REACHABLE BUT ALREADY MISSING from this store — something destroyed data that is still referenced"
        ));
    }
    lines.push(if plan.swept {
        "The sweep RAN.".to_string()
    } else {
        "Nothing was deleted: this was only a preview.".to_string()
    });
    lines
}

pub(crate) fn sweep(outcome: &JsonObject) -> Vec<String> {
    let number = |key: &str| {
        outcome.get(key).map_or_else(
            || "0".to_string(),
            |value| match value {
                JsonValue::Int(value) => value.to_string(),
                JsonValue::ApiNumber(value) => {
                    checkpoint_format::parse::js_number_to_string(value.get())
                }
                _ => "0".to_string(),
            },
        )
    };
    let count = |key: &str| {
        outcome
            .get(key)
            .and_then(JsonValue::as_int)
            .unwrap_or_default()
    };
    let mut lines = vec![format!(
        "COLLECTED {} object(s), {} bytes.",
        number("swept_objects"),
        number("swept_bytes")
    )];
    if count("swept_objects") != count("announced_objects") {
        let absent = outcome
            .get("already_absent")
            .and_then(JsonValue::as_array)
            .map_or(0, |rows| rows.len());
        lines.push(format!(
            "-- announced {} object(s), {} bytes; {} were ALREADY GONE when the sweep reached them (a previous interrupted run had taken them).",
            number("announced_objects"), number("announced_bytes"), absent
        ));
    }
    if count("deferred_objects") > 0 {
        lines.push(format!(
            "{} object(s) were deferred to keep the receipts readable. Run `ckpt gc --yes` again to continue.",
            number("deferred_objects")
        ));
    }
    if let Some(rows) = outcome.get("resurrected").and_then(JsonValue::as_array) {
        for row in rows {
            let Some(row) = row.as_object() else { continue };
            let string = |key: &str| row.get(key).and_then(JsonValue::as_str).unwrap_or_default();
            let prefix: String = string("id").chars().take(16).collect();
            lines.push(format!(
                "!! {} {} was judged collectable by interrupted run {} and IS REACHABLE NOW — identical content was stored again, so replaying that run would have deleted live data. It was re-marked, not replayed.",
                string("kind"), prefix, string("run")
            ));
        }
    }
    if let Some(receipts) = outcome.get("receipts").and_then(JsonValue::as_str) {
        lines.push(format!("Receipts: {receipts}"));
    }
    lines
}

/// One loud line per stranded pack recovery could not restore whole: what
/// was salvaged as loose objects, and the objects no copy held intact.
pub(super) fn pack_salvage(rows: &[JsonValue]) -> Vec<String> {
    let mut lines = Vec::new();
    for row in rows {
        let Some(row) = row.as_object() else { continue };
        let count = |key: &str| {
            row.get(key)
                .and_then(JsonValue::as_array)
                .map_or(0, |ids| ids.len())
        };
        let ids = |key: &str| {
            row.get(key)
                .and_then(JsonValue::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(JsonValue::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
        };
        let pack = row.get("pack").and_then(JsonValue::as_str).unwrap_or("?");
        let mut line = format!(
            "WARNING: no stranded copy of pack {pack} was intact; {} object(s) were salvaged as loose objects",
            count("salvaged")
        );
        if count("unrecoverable") > 0 {
            line.push_str(&format!(
                ", and {} could not be recovered: {} (`ckpt verify` says whether anything still needs them)",
                count("unrecoverable"),
                ids("unrecoverable")
            ));
        }
        line.push_str(". The copies were left in place under gc/<run>/removals/.");
        lines.push(line);
    }
    lines
}
