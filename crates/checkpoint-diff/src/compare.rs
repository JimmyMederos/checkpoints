//! Manifest comparison and fork-side classification.

use std::collections::HashMap;

use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::RecordId;
use checkpoint_history::error::{refusal, Error};
use checkpoint_history::lanes::{read_manifest, FILES_LANE};
use checkpoint_history::store::{Resolution, StoreReader};
use checkpoint_integrity::receipts::StoreFs;
use checkpoint_integrity::receipts::{explain_missing_object, why_it_is_gone};

use crate::config::{STATUS_ADDED, STATUS_CHANGED, STATUS_MODE_ONLY, STATUS_REMOVED};
use crate::content::{is_checkpoint_code, read_files_lane};
use crate::model::{entry_side, two_way_row, Holder, ManifestMap, Row, RowBody, SideEntry};

/// The name to print: caller text, current head, or resolved id.
pub(crate) fn display_label(typed: Option<&str>, resolved: &Resolution) -> String {
    typed
        .map(str::to_string)
        .or_else(|| resolved.head.clone())
        .unwrap_or_else(|| resolved.id.clone())
}

// ---------------------------------------------------------------------------
// Sides assembly
// ---------------------------------------------------------------------------

pub(crate) struct Sides {
    pub(crate) rows: Vec<Row>,
    pub(crate) to: JsonValue,
    pub(crate) fork: Option<JsonValue>,
    pub(crate) known: Vec<String>,
    pub(crate) from_paths: Vec<String>,
}

/// Two manifests, set arithmetic, NOT ONE BYTE OF CONTENT READ
/// (`compareManifests`, diff-verb.mjs:451-475). SHARED WITH THE FORK FORM ON
/// PURPOSE: that form asks this same question twice, base against each tip.
fn compare_manifests(before: &ManifestMap, after: &ManifestMap) -> Vec<Row> {
    let mut rows = Vec::new();
    for path in &before.order {
        let entry = entry_side(before.entries[path.as_str()]);
        let Some(other) = after.get(path) else {
            rows.push(two_way_row(STATUS_REMOVED, path, entry, SideEntry::Absent));
            continue;
        };
        let other = entry_side(other);
        // KIND FIRST (diff-verb.mjs:459-465): a file that became a symlink is
        // ONE `changed` row, never split. Null-normalized target comparison —
        // undefined !== undefined is false in the JS.
        // MUTANT:manifest-diff-ignores-the-hash
        if entry.kind_str() != other.kind_str()
            || entry.hash_str() != other.hash_str()
            || entry.target_str() != other.target_str()
        {
            rows.push(two_way_row(STATUS_CHANGED, path, entry, other));
            continue;
        }
        if entry.mode_int() != other.mode_int() {
            // MUTANT:manifest-diff-ignores-mode
            rows.push(two_way_row(STATUS_MODE_ONLY, path, entry, other));
        }
    }
    for path in &after.order {
        if !before.contains(path) {
            let entry = entry_side(after.entries[path.as_str()]);
            rows.push(two_way_row(STATUS_ADDED, path, SideEntry::Absent, entry));
        }
    }
    rows
}

/// `againstCheckpoint` (diff-verb.mjs:483-502).
pub(crate) fn against_checkpoint(
    store: &StoreReader,
    _from_ref: &Resolution,
    from_payload: &JsonValue,
    to: &str,
) -> Result<Sides, Error> {
    let to_ref = store.resolve(Some(to))?;
    let to_payload = read_files_lane(store, &to_ref, to)?;
    let before = ManifestMap::new(from_payload);
    let after = ManifestMap::new(&to_payload);
    let rows = compare_manifests(&before, &after);

    // Descriptor shape per diff-verb.mjs:492.
    let mut to_descriptor = JsonObject::new();
    to_descriptor.set("kind", JsonValue::from(to_ref.kind.as_str()));
    to_descriptor.set("ref", JsonValue::from(to));
    to_descriptor.set("id", JsonValue::from(to_ref.id.as_str()));
    to_descriptor.set(
        "head",
        to_ref
            .head
            .as_deref()
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
    );

    // EVERY PATH EITHER SIDE HOLDS (diff-verb.mjs:494).
    let mut known: Vec<String> = Vec::new();
    known.extend(before.order.iter().cloned());
    for path in &after.order {
        if !known.contains(path) {
            known.push(path.clone());
        }
    }

    Ok(Sides {
        rows,
        to: JsonValue::Object(to_descriptor),
        fork: None,
        known,
        from_paths: before.order.clone(),
    })
}

/// `againstFork` (diff-verb.mjs:534-619) — the three-way detection picture,
/// built out of two ordinary two-way diffs against the base.
pub(crate) fn against_fork(
    store: &StoreReader,
    from_ref: &Resolution,
    from_label: &str,
    from_payload: &JsonValue,
    to: Option<&str>,
    notices: &mut Vec<JsonObject>,
) -> Result<Sides, Error> {
    let to_ref = store.resolve(to)?;
    let to_label = display_label(to, &to_ref);
    let to_payload = read_files_lane(store, &to_ref, &to_label)?;

    // REUSED from the history crate's port of graph.mjs findForkPoint — the
    // same interleaved first-parent walk the graph verb assigns lines by.
    let fork = checkpoint_history::find_fork_point(
        &store.records,
        from_ref.id.as_str(),
        to_ref.id.as_str(),
        None,
    )?;
    let fork_obj = fork.as_object().expect("find_fork_point wire object");
    let relationship = fork_obj.get("relationship").and_then(JsonValue::as_str);
    let reads = fork_obj
        .get("reads")
        .and_then(JsonValue::as_int)
        .unwrap_or(0);

    if relationship == Some("unrelated") {
        return Err(refusal(
            "diff/no-fork-point",
            format!(
                "\"{from_label}\" and \"{to_label}\" share no history at all — both chains were read to their roots and never met, so there is no fork point to measure either line from"
            ),
            JsonObject::from([
                ("a", JsonValue::from(from_ref.id.as_str())),
                ("b", JsonValue::from(to_ref.id.as_str())),
                ("reads", JsonValue::Int(reads)),
                (
                    "recover",
                    JsonValue::from(format!(
                        "`checkpoint diff {from_label} {to_label}` compares the two directly, which is the only honest answer for two lines with no common ancestor"
                    )),
                ),
            ]),
        ));
    }
    if relationship == Some("cannot-tell") {
        // NOT "unrelated": a chain that ran out of readable records cannot
        // report absence. Naming the record that stopped it is what turns this
        // from a shrug into something actionable (diff-verb.mjs:547-555).
        let unreadable = fork_obj
            .get("unreadable")
            .cloned()
            .unwrap_or(JsonValue::Null);
        let stops = js_slice_12_list(&unreadable);
        return Err(refusal(
            "diff/fork-point-unreadable",
            format!(
                "whether \"{from_label}\" and \"{to_label}\" ever shared history CANNOT BE TOLD from this store: the history stops at {stops}, which {} pointed at and not here. They may well have a fork point above it.",
                if unreadable.as_array().is_some_and(|a| a.len() == 1) { "is" } else { "are" }
            ),
            JsonObject::from([
                ("a", JsonValue::from(from_ref.id.as_str())),
                ("b", JsonValue::from(to_ref.id.as_str())),
                ("unreadable", unreadable),
                ("reads", JsonValue::Int(reads)),
                (
                    "recover",
                    JsonValue::from(
                        "`checkpoint gc` reports what this store has collected; `checkpoint graph` shows which lines stop at a PRUNED record",
                    ),
                ),
            ]),
        )); // MUTANT:fork-unreadable-history-reads-as-no-fork
    }

    let base_id = fork_obj
        .get("base")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();

    // THE BASE MANIFEST IS OFTEN ONE OF THE TWO WE ALREADY HOLD
    // (diff-verb.mjs:557-564).
    let base_payload = if base_id == from_ref.id.as_str() {
        from_payload.clone()
    } else if base_id == to_ref.id.as_str() {
        to_payload.clone()
    } else {
        read_fork_base(store, base_id, from_label, &to_label)?
    };

    let base = ManifestMap::new(&base_payload);
    let a_map = ManifestMap::new(from_payload);
    let b_map = ManifestMap::new(&to_payload);
    let a_rows = compare_manifests(&base, &a_map);
    let b_rows = compare_manifests(&base, &b_map);

    // Union in a-then-b insertion order (JS Set iteration, diff-verb.mjs:571).
    // MUTANT:fork-lists-nothing
    let mut order: Vec<String> = Vec::new();
    for row in a_rows.iter().chain(b_rows.iter()) {
        if !order.contains(&row.path) {
            order.push(row.path.clone());
        }
    }
    let a_by_path: HashMap<&str, &Row> =
        a_rows.iter().map(|row| (row.path.as_str(), row)).collect();
    let b_by_path: HashMap<&str, &Row> =
        b_rows.iter().map(|row| (row.path.as_str(), row)).collect();

    let mut rows: Vec<Row> = Vec::with_capacity(order.len());
    for path in &order {
        let on_a = a_by_path.get(path.as_str()).copied();
        let on_b = b_by_path.get(path.as_str()).copied();
        // BOTH SIDES ENDED UP THE SAME is decided from the manifests
        // (diff-verb.mjs:574-578). Two lines that both DELETED it are equal
        // here too: null and null. MUTANT:fork-same-edit-counts-as-a-conflict
        let identical_change = match (on_a, on_b) {
            (Some(a), Some(b)) => {
                let (_, _, a_to) = a.two_way_parts().expect("compared rows are two-way");
                let (_, _, b_to) = b.two_way_parts().expect("compared rows are two-way");
                Some(SideEntry::same_outcome(a_to, b_to))
            }
            _ => None,
        };
        // changed_on: ["a","b"] is the raw fact; diverged is the judgement
        // (diff-verb.mjs:517-525). MUTANT:fork-never-diverges
        let mut changed_on: Vec<&'static str> = Vec::new();
        if on_a.is_some() {
            changed_on.push("a");
        }
        if on_b.is_some() {
            changed_on.push("b");
        }
        let diverged = on_a.is_some() && on_b.is_some() && identical_change != Some(true);
        let base_side = match (on_a, on_b) {
            (Some(a), _) => a.two_way_parts().expect("two-way").1.clone(),
            (None, Some(b)) => b.two_way_parts().expect("two-way").1.clone(),
            (None, None) => SideEntry::Absent,
        };
        let fork_side_holder = |row: Option<&Row>| {
            row.map(|row| {
                let (status, _, to) = row.two_way_parts().expect("two-way");
                Holder::new_fork_side(status, to.clone())
            })
        };
        rows.push(Row {
            path: path.clone(),
            body: RowBody::Fork {
                diverged,
                changed_on,
                identical_change,
                base: base_side,
                a: fork_side_holder(on_a),
                b: fork_side_holder(on_b),
            },
        });
    }

    if fork_obj.get("complete").and_then(JsonValue::as_bool) != Some(true) {
        // A BASE WAS FOUND AND THE WALK STILL COULD NOT BE FINISHED
        // (diff-verb.mjs:590-596). MUTANT:fork-incomplete-walk-is-silent
        let unreadable = fork_obj
            .get("unreadable")
            .cloned()
            .unwrap_or(JsonValue::Null);
        let mut notice = JsonObject::new();
        notice.set("level", JsonValue::from("loud"));
        notice.set(
            "message",
            JsonValue::from(format!(
                "one of these two histories stops at a record that is not in this store ({}). A fork point WAS found below it and everything above is measured from it, but this store cannot show you the whole of both lines.",
                js_slice_12_list(&unreadable)
            )),
        );
        notices.push(notice);
    }

    // Fork block, renamed `reads` -> `records_read` (diff-verb.mjs:601-609;
    // GATE2-INTERFACES.md §Diff pins — do NOT unify with fork_point_*).
    let mut fork_block = JsonObject::new();
    fork_block.set(
        "relationship",
        fork_obj
            .get("relationship")
            .cloned()
            .unwrap_or(JsonValue::Null),
    );
    fork_block.set(
        "base",
        fork_obj.get("base").cloned().unwrap_or(JsonValue::Null),
    );
    fork_block.set(
        "distance_a",
        fork_obj
            .get("distance_a")
            .cloned()
            .unwrap_or(JsonValue::Null),
    );
    fork_block.set(
        "distance_b",
        fork_obj
            .get("distance_b")
            .cloned()
            .unwrap_or(JsonValue::Null),
    );
    fork_block.set(
        "complete",
        fork_obj
            .get("complete")
            .cloned()
            .unwrap_or(JsonValue::Bool(false)),
    );
    fork_block.set(
        "unreadable",
        fork_obj
            .get("unreadable")
            .cloned()
            .unwrap_or(JsonValue::Null),
    );
    fork_block.set("records_read", JsonValue::Int(reads));

    // Descriptor shape per diff-verb.mjs:600.
    let mut to_descriptor = JsonObject::new();
    to_descriptor.set("kind", JsonValue::from(to_ref.kind.as_str()));
    to_descriptor.set("ref", JsonValue::from(to_label.as_str()));
    to_descriptor.set("id", JsonValue::from(to_ref.id.as_str()));
    to_descriptor.set(
        "head",
        to_ref
            .head
            .as_deref()
            .map(JsonValue::from)
            .unwrap_or(JsonValue::Null),
    );

    let mut known: Vec<String> = Vec::new();
    known.extend(base.order.iter().cloned());
    for row in a_rows.iter().chain(b_rows.iter()) {
        if !known.contains(&row.path) {
            known.push(row.path.clone());
        }
    }

    Ok(Sides {
        rows,
        to: JsonValue::Object(to_descriptor),
        fork: Some(JsonValue::Object(fork_block)),
        known,
        from_paths: base.order.clone(),
    })
}

/// `String(id).slice(0, 12)` over an unreadable-id list, ", "-joined.
fn js_slice_12_list(value: &JsonValue) -> String {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(|text| text.get(..12).unwrap_or(text).to_string())
                        .unwrap_or_else(|| "?".to_string())
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// The fork point's manifest — and the two ways it can fail to have one
/// (`readForkBase`, diff-verb.mjs:635-654). FOUND IS NOT READ: the walk
/// locates the base by following a PARENT POINTER onto it, so a base whose
/// record the collector has taken is found perfectly and then cannot be read.
fn read_fork_base(
    store: &StoreReader,
    base_id: &str,
    a_label: &str,
    b_label: &str,
) -> Result<JsonValue, Error> {
    let pair = format!(
        "`checkpoint diff {a_label} {b_label}` compares the two tips directly — that form reads two manifests and no history at all"
    );
    let record_id = RecordId::new(base_id.to_string())?;
    let record = store.records.read(&record_id)?;
    match read_manifest(&store.blobs, &store.registry, &record, FILES_LANE) {
        Ok(payload) => Ok(payload),
        Err(error) => {
            // MUTANT:fork-base-without-files-leaks-a-lane-absent
            if is_checkpoint_code(&error, "lane/absent") {
                return Err(refusal(
                    "diff/fork-point-has-no-files",
                    format!(
                        "\"{a_label}\" and \"{b_label}\" parted at {}, and THAT checkpoint carries no files lane — there is no common baseline to measure either line's file changes against",
                        base_id.get(..12).unwrap_or(base_id)
                    ),
                    JsonObject::from([
                        ("base", JsonValue::from(base_id)),
                        ("recover", JsonValue::from(pair)),
                    ]),
                ));
            }
            // HANDLER: rethrows — only a record that is NOT THERE is
            // translated. An unreadable one, or one that failed its integrity
            // hash, propagates with its own code.
            // MUTANT:fork-base-gone-leaks-a-raw-record-missing
            if is_checkpoint_code(&error, "record/missing") {
                let fs = StoreFs::open(&store.paths.root);
                let gone = explain_missing_object(&fs, &store.paths.root, "record", base_id);
                return Err(refusal(
                    "diff/fork-point-gone",
                    format!(
                        "\"{a_label}\" and \"{b_label}\" parted at {}, and THAT checkpoint is no longer in this store — both lines still point at it, so the fork point was found, but there is nothing left to measure either line against. {}",
                        base_id.get(..12).unwrap_or(base_id),
                        why_it_is_gone(&gone)
                    ),
                    JsonObject::from([
                        ("base", JsonValue::from(base_id)),
                        ("gone", JsonValue::from(gone.state)),
                        ("recover", JsonValue::from(pair)),
                    ]),
                ));
            }
            Err(error)
        }
    }
}

// ---------------------------------------------------------------------------
