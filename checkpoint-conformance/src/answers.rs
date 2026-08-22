//! Answer reproducers — the pure-Rust re-computation of every expected
//! answer key the landed crates can express.
//!
//! Each reproducer reads the committed fixture store through
//! `checkpoint-history`'s read-only facade and renders the same wire shape
//! the generator captured (`gen/generate.mjs` is the specification of what
//! ran; `PROVENANCE.md` §"Answer conventions" is the shape law). A verb that
//! REFUSES is an answer too: errors are caught into `{thrown: {code, message,
//! detail?}}` exactly like the generator's `attempt`/`errorInfo`, and the
//! comparator ([`crate::compare`]) owns the matching rule.
//!
//! Keys the landed crates cannot express are [`Produced::Blocked`] with the
//! dependency that unblocks them — never faked, never silently skipped.
//!
//! Ported here (the read-side crates deliberately do not carry them):
//!
//! - `capture_provenance` — `store.mjs:captureProvenance`, needed because
//!   `full-lanes` `show_first` carries a NON-null capture. Ported verbatim
//!   over `RecordStoreReader`/`read_manifest`; the algorithm's evidence is
//!   the records themselves, so a read-only port loses nothing.
//! - `list_heads_answer` — `store.mjs:listHeads` over `headStorage`, composed
//!   from `reachable_objects` (the same walk the collector uses) plus
//!   `divergence`, exactly as the JS composes them.

use std::path::Path;

use checkpoint_diff::{diff_checkpoints, diff_since_fork, Detail, DiffOptions};
use checkpoint_format::value::{JsonObject, JsonValue};
use checkpoint_format::{ContentHash, RecordId};
use checkpoint_history::error::Error;
use checkpoint_history::lanes::{PlanRestore, FILES_LANE};
use checkpoint_history::records::EntryState;
use checkpoint_history::store::StoreReader;
use checkpoint_history::{
    classify_journal_entry, find_fork_point, name_is_current, offered_seqs, plan_restore,
    reachable_objects, read_manifest, CurrentHead, JournalRow, ReachableSet, Root, RootKind,
    WalkOutcome, WalkStores, DEFAULT_GRAPH_BUDGET_BYTES,
};
use checkpoint_integrity::envelope::{KeyProvider, StaticKeyProvider};
use checkpoint_integrity::prove::prove_checkpoint;
use checkpoint_integrity::verify::verify_store;
use checkpoint_store::{init_store, save_prefix, SaveArgs};

use crate::expected::ExpectedDoc;
use crate::inventory::Fixture;

/// Dependency strings named on blocked rows (the CONFORMANCE.md legend).
pub const DEP_GENERATOR_SKIPPED: &str =
    "no Rust gap — the generator deliberately never ran this verb against this fixture";
pub const DEP_UNMAPPED: &str =
    "no reproducer registered for this answer key — investigate before it can gate";

/// What a reproducer produced for one answer key.
#[derive(Debug, Clone)]
pub enum Produced {
    /// A computed answer (including `{thrown: ...}` — a refusal is data).
    Answer(JsonValue),
    /// Not reproducible in pure Rust yet; the dependency that unblocks it.
    Blocked {
        dependency: &'static str,
        note: String,
    },
}

/// The generator's `errorInfo`: `{code, message, detail?}`. The code a JS
/// consumer sees on the caught error is the refusal code for typed errors
/// and the Node errno spelling for raw OS errors — `Error::code_string`
/// already reproduces exactly that. Typed refusals always carry `detail`
/// (possibly empty); raw OS errors never do.
fn thrown(err: &Error) -> JsonValue {
    let mut info = JsonObject::from([
        ("code", JsonValue::from(err.code_string())),
        ("message", JsonValue::from(err.to_string())),
    ]);
    if let Error::Checkpoint(checkpoint) = err {
        info.set("detail", JsonValue::Object(checkpoint.detail.clone()));
    }
    JsonValue::Object(JsonObject::from([("thrown", JsonValue::Object(info))]))
}

/// The generator's `attempt`: a refused verb is captured, not fatal.
fn attempt(
    store: &StoreReader,
    run: impl FnOnce(&StoreReader) -> Result<JsonValue, Error>,
) -> Produced {
    match run(store) {
        Ok(value) => Produced::Answer(value),
        Err(err) => Produced::Answer(thrown(&err)),
    }
}

/// Produce the Rust answer for one (fixture, key). Every key found in an
/// expected doc lands here; unknown keys are blocked, never skipped.
///
/// `work` is a fresh per-fixture scratch dir (the prove legs stage their
/// `into`/copy trees in it, under the generator's exact directory names, so
/// the `$WORK` token normalization reproduces the expected paths). Fixture
/// stores are NEVER written: prove-on-damaged runs against a throwaway copy
/// under `work`, exactly like the generator's `.work` discipline.
pub fn produce(fixture: &Fixture, key: &str, expected: &ExpectedDoc, work: &Path) -> Produced {
    let now = match expected.answer_now_ms() {
        Ok(now) => now,
        Err(reason) => {
            return Produced::Blocked {
                dependency: DEP_UNMAPPED,
                note: reason,
            }
        }
    };
    // A `{skipped}` whole answer is the generator saying it never ran this
    // verb against this fixture. That is corpus design, not a Rust gap — but
    // since audit correction 6 the corpus carries NO skipped gate-1 answers
    // (the damaged-store prove answers are captured through a throwaway
    // copy), so this branch firing on a gate-1-required key now FAILS the
    // gate instead of silently blocking it.
    if let Some(reason) = expected
        .answers()
        .ok()
        .and_then(|answers| answers.get(key))
        .and_then(|answer| answer.as_object())
        .and_then(|answer| answer.get("skipped"))
        .and_then(JsonValue::as_str)
    {
        return Produced::Blocked {
            dependency: DEP_GENERATOR_SKIPPED,
            note: format!(
                "the generator deliberately did not run this verb against the fixture: {reason}"
            ),
        };
    }
    let store = StoreReader::new(&fixture.store_dir);
    match key {
        "records" => attempt(&store, records_answer),
        "heads" => attempt(&store, heads_answer),
        "list_heads" => attempt(&store, list_heads_answer),
        "log" => attempt(&store, |s| log_answer(s, None, false, now)),
        "log_all" => attempt(&store, |s| log_answer(s, None, true, now)),
        "log_experiment" => attempt(&store, |s| log_answer(s, Some("experiment"), false, now)),
        "journal_history" => attempt(&store, |s| journal_history_answer(s, false, now)),
        "journal_history_all" => attempt(&store, |s| journal_history_answer(s, true, now)),
        "journal_horizon" => attempt(&store, |s| journal_horizon_answer(s, now)),
        "graph" => attempt(&store, |s| graph_answer(s, now)),
        "reachability" => attempt(&store, |s| reachability_answer(s, now)),
        "fork_point_c1_vs_c2" => attempt(&store, fork_point_c1_vs_c2_answer),
        "fork_point_main_vs_side" => attempt(&store, fork_point_main_vs_side_answer),
        "show" => attempt(&store, |s| show_answer(s, None)),
        "show_first" => attempt(&store, show_first_answer),
        "read_lane_future" => attempt(&store, read_lane_future_answer),
        "writer_config_integrity" => writer_config_integrity_answer(expected, work),
        "writer_blob_hashes" => writer_blob_hashes_answer(expected, work),
        "writer_manifest_hash" => writer_manifest_hash_answer(expected, work),
        "writer_record_id" | "writer_record_serial" | "writer_record_integrity" => {
            writer_record_answer(key, expected, work)
        }
        "diff_c1_to_c2_files" => attempt(&store, |s| diff_c1_to_c2(s, Detail::Files)),
        "diff_c1_to_c2_hunks" => attempt(&store, |s| diff_c1_to_c2(s, Detail::Hunks)),
        "diff_since_fork" => attempt(&store, |s| {
            // The generator called `diffCheckpoints({from: "side", to: "main",
            // sinceFork: true, detail: FILES})` — head-name refs, files detail.
            let options = DiffOptions {
                detail: Detail::Files,
                ..DiffOptions::default()
            };
            diff_since_fork(s, Some("side"), Some("main"), &options)
        }),
        "verify" => attempt(&store, |s| verify_answer(s, expected, true, now)),
        "verify_without_key" => attempt(&store, |s| verify_answer(s, expected, false, now)),
        "prove" | "prove_no_files_lane" => prove_answer(&store, &fixture.name, work, now),
        "prove_on_copy" => prove_on_copy_answer(fixture, work, now),
        "prove_damaged_copy" => prove_damaged_copy_answer(fixture, work, now),
        other => Produced::Blocked {
            dependency: DEP_UNMAPPED,
            note: format!("answer key {other:?} is not in the conformance mapping"),
        },
    }
}

// ---- small JS-semantics helpers --------------------------------------------

/// `js_field` for the plain-object case: `obj[key]`, undefined when absent or
/// the value is no object.
fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// JS truthiness (`Boolean(x)`).
fn truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::Int(n) => *n != 0,
        JsonValue::Str(s) => !s.is_empty(),
        JsonValue::Array(_) | JsonValue::Object(_) => true,
    }
}

/// JS `===` for the values this gate compares (primitives compare by value;
/// arrays/objects are reference-distinct across parses, hence never equal).
fn strict_eq(a: &JsonValue, b: &JsonValue) -> bool {
    match (a, b) {
        (JsonValue::Null, JsonValue::Null) => true,
        (JsonValue::Bool(x), JsonValue::Bool(y)) => x == y,
        (JsonValue::Int(x), JsonValue::Int(y)) => x == y,
        (JsonValue::Str(x), JsonValue::Str(y)) => x == y,
        _ => false,
    }
}

/// UTF-16 code-unit order (the JS default string comparator).
fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// `new Date(x).getTime()` for the strict ISO-8601 form the corpus pins
/// (`YYYY-MM-DDTHH:MM:SS.sssZ`). Anything else is NaN, which `JSON.stringify`
/// renders as `null` — the caller maps `None` to `JsonValue::Null`.
fn iso_ms(value: &JsonValue) -> Option<f64> {
    let text = value.as_str()?;
    // Strict subset: exactly the fixed-width shape the corpus mints.
    if text.len() != 24 || !text.ends_with('Z') {
        return None;
    }
    let bytes = text.as_bytes();
    if !(bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes[13] == b':'
        && bytes[16] == b':'
        && bytes[19] == b'.')
    {
        return None;
    }
    let take = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        if part.bytes().any(|b| !b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let year = take(0..4)?;
    let month = take(5..7)?;
    let day = take(8..10)?;
    let hour = take(11..13)?;
    let minute = take(14..16)?;
    let second = take(17..19)?;
    let millis = take(20..23)?;
    let days = days_since_epoch(year, month, day)?;
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) as f64 * 1000.0 + millis as f64)
}

/// Days since 1970-01-01 (proleptic Gregorian, the ECMA-262 calendar).
fn days_since_epoch(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's days-from-civil algorithm.
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year.rem_euclid(400);
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146097 + day_of_era - 719468)
}

// ---- records / heads --------------------------------------------------------

/// `answers.records`: every record id, read; a torn record's refusal IS its
/// row (`{id, error}`), exactly as the generator captures it.
fn records_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let mut rows = Vec::new();
    for id in store.records.list_ids()? {
        let row = match store.records.read(&RecordId::new(id.as_str())?) {
            Ok(record) => JsonValue::Object(record.value().clone()),
            Err(err) => {
                let mut info = JsonObject::from([
                    ("code", JsonValue::from(err.code_string())),
                    ("message", JsonValue::from(err.to_string())),
                ]);
                if let Error::Checkpoint(checkpoint) = &err {
                    info.set("detail", JsonValue::Object(checkpoint.detail.clone()));
                }
                JsonValue::Object(JsonObject::from([
                    ("id", JsonValue::from(id.as_str())),
                    ("error", JsonValue::Object(info)),
                ]))
            }
        };
        rows.push(row);
    }
    Ok(JsonValue::Array(rows))
}

/// `heads.current()` as the generator sees it: the name value, or `null` for
/// an absent file. A nameless file (JS `undefined`, key omitted downstream)
/// never occurs in the corpus; it is an internal error here rather than a
/// guessed answer.
fn current_json(store: &StoreReader) -> Result<JsonValue, Error> {
    match store.heads.current()? {
        CurrentHead::Absent => Ok(JsonValue::Null),
        CurrentHead::Name(value) => Ok(value),
        CurrentHead::NoName => Err(checkpoint_history::error::refusal(
            "conformance/current-head-nameless",
            "current-head.json parsed but carried no name (JS undefined; the corpus never produces it)",
            JsonObject::new(),
        )),
    }
}

/// `answers.heads`: `{list, current}`.
fn heads_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    Ok(JsonValue::Object(JsonObject::from([
        ("list", JsonValue::Array(store.heads.list()?)),
        ("current", current_json(store)?),
    ])))
}

/// `store.mjs:headStorage` — one reachability walk per head, the SAME walk
/// the collector uses. An incomplete walk totals nothing.
fn list_heads_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let heads = store.heads.list()?;
    let current = store.heads.current()?;
    let against = "main";
    let baseline = heads
        .iter()
        .find(|head| field(head, "name").and_then(JsonValue::as_str) == Some(against))
        .cloned();

    let walk_stores = WalkStores {
        records: &store.records,
        heads: &store.heads,
        journal: &store.journal,
        blobs: &store.blobs,
        registry: &store.registry,
        records_dir: store.paths.records_dir.clone(),
    };

    // One walk per head, in list order.
    let mut walks: Vec<WalkOutcome<ReachableSet>> = Vec::new();
    for head in &heads {
        let name = field(head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let checkpoint_id = field(head, "checkpoint_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        walks.push(reachable_objects(
            &walk_stores,
            &[Root {
                kind: RootKind::Head,
                name: name.to_string(),
                checkpoint_id: checkpoint_id.to_string(),
            }],
        )?);
    }

    let object_keys = |set: &ReachableSet| -> Vec<String> {
        set.objects
            .iter()
            .map(|object| format!("{}:{}", object.kind.as_str(), object.id))
            .collect()
    };

    let mut rows = Vec::new();
    for (index, head) in heads.iter().enumerate() {
        let name = field(head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let checkpoint_id = field(head, "checkpoint_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let (retained_bytes, exclusive_bytes, checkpoints) = match &walks[index] {
            WalkOutcome::CannotTell { .. } => (JsonValue::Null, JsonValue::Null, JsonValue::Null),
            WalkOutcome::Complete(mine) => {
                let mine_keys = object_keys(mine);
                let retained: u64 = mine.objects.iter().map(|object| object.bytes).sum();
                let mut exclusive: u64 = 0;
                for (key_at, object) in mine.objects.iter().enumerate() {
                    let shared = heads.iter().enumerate().any(|(other_at, _)| {
                        other_at != index
                            && match &walks[other_at] {
                                WalkOutcome::Complete(other) => {
                                    object_keys(other).contains(&mine_keys[key_at])
                                }
                                WalkOutcome::CannotTell { .. } => false,
                            }
                    });
                    if !shared {
                        exclusive += object.bytes;
                    }
                }
                (
                    JsonValue::Int(retained as i64),
                    JsonValue::Int(exclusive as i64),
                    JsonValue::Int(mine.records),
                )
            }
        };
        let tip = store
            .records
            .read_if_present(&RecordId::new(checkpoint_id.to_string())?)?;
        let (short_serial, ts) = match tip.state {
            EntryState::Present => {
                let record = tip.record.as_ref().expect("present entry");
                (
                    record
                        .value()
                        .get("short_serial")
                        .cloned()
                        .unwrap_or(JsonValue::Null),
                    record.value().get("ts").cloned().unwrap_or(JsonValue::Null),
                )
            }
            EntryState::Pruned => (JsonValue::Null, JsonValue::Null),
        };
        let divergence = match &baseline {
            Some(base) if field(base, "name").and_then(JsonValue::as_str) != Some(name) => {
                let base_id = field(base, "checkpoint_id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                store.divergence(checkpoint_id, base_id, None)?.to_json()
            }
            _ => JsonValue::Null,
        };
        rows.push(JsonValue::Object(JsonObject::from([
            ("retained_bytes", retained_bytes),
            ("exclusive_bytes", exclusive_bytes),
            ("checkpoints", checkpoints),
            ("name", JsonValue::from(name)),
            (
                "current",
                JsonValue::Bool(name_is_current(&JsonValue::from(name), &current)),
            ),
            (
                "promoted",
                JsonValue::Bool(field(head, "promoted").is_some_and(truthy)),
            ),
            (
                "forked_from",
                field(head, "forked_from")
                    .cloned()
                    .unwrap_or(JsonValue::Null),
            ),
            ("checkpoint_id", JsonValue::from(checkpoint_id)),
            ("short_serial", short_serial),
            ("tip_state", JsonValue::from(tip.state.as_str())),
            ("ts", ts),
            ("divergence", divergence),
        ])));
    }

    Ok(JsonValue::Object(JsonObject::from([
        ("heads", JsonValue::Array(rows)),
        ("current", current_json(store)?),
        ("against", JsonValue::from(against)),
    ])))
}

// ---- log / journal / graph ---------------------------------------------------

/// `answers.log` / `log_all` / `log_experiment`: `store.log(reference, {all,
/// now})` — the reference and flags the generator used per key.
fn log_answer(
    store: &StoreReader,
    reference: Option<&str>,
    all: bool,
    now: f64,
) -> Result<JsonValue, Error> {
    store.log(reference, None, all, now)
}

/// `answers.journal_history` / `journal_history_all`:
/// `store.journal.history({all, now})`.
fn journal_history_answer(store: &StoreReader, all: bool, now: f64) -> Result<JsonValue, Error> {
    let history = store.journal.history(None, all, now)?;
    Ok(JsonValue::Object(JsonObject::from([
        ("entries", JsonValue::Array(history.entries)),
        ("window", history.window.to_json()),
    ])))
}

/// `answers.journal_horizon`: `offeredSeqs` (a Set, serialized sorted) plus
/// every entry classified by `classifyJournalEntry` against the pinned clock.
fn journal_horizon_answer(store: &StoreReader, now: f64) -> Result<JsonValue, Error> {
    let offered = offered_seqs(&store.journal)?;
    let mut entries = Vec::new();
    for entry in store.journal.entries()? {
        let row = JournalRow::of(&entry);
        let class = classify_journal_entry(Some(&entry), now, None, &offered)?;
        let mut rendered = JsonObject::new();
        if let Some(seq) = row.seq() {
            rendered.set("seq", seq.clone());
        }
        if let Some(ts) = row.ts() {
            rendered.set("ts", ts.clone());
        }
        if let Some(kind) = row.kind_raw() {
            rendered.set("kind", kind.clone());
        }
        rendered.set("class", JsonValue::from(class.as_str()));
        entries.push(JsonValue::Object(rendered));
    }
    let mut offered_sorted: Vec<i64> = offered.into_iter().collect();
    offered_sorted.sort();
    Ok(JsonValue::Object(JsonObject::from([
        (
            "offered_seqs",
            JsonValue::Array(offered_sorted.into_iter().map(JsonValue::Int).collect()),
        ),
        ("entries", JsonValue::Array(entries)),
    ])))
}

/// `answers.graph`: `store.graph({now})` at the pinned defaults (full
/// detail, 64 KiB budget).
fn graph_answer(store: &StoreReader, now: f64) -> Result<JsonValue, Error> {
    store.graph(now, "full", DEFAULT_GRAPH_BUDGET_BYTES)
}

// ---- verify ---------------------------------------------------------------

/// `answers.verify` / `answers.verify_without_key`: the generator ran
/// `verifyStore({store, registry, keyProvider, readData: true, now})` with the
/// pinned conformance key provider, and again with `keyProvider: null`.
///
/// The key MATERIAL (32 bytes of 0x03) is a corpus constant pinned by
/// `gen/generate.mjs` and never recorded in the expected docs (secrets are
/// not corpus data); the key id/version come from the doc's own `constants`
/// block so a regenerated corpus cannot drift from this arm.
///
/// The walk is read-only (checkpoint-integrity hashes objects itself and
/// never quarantines), so it runs against the fixture IN PLACE — the hash
/// gate's before/after bracket is the tripwire that would catch a violation.
fn verify_answer(
    store: &StoreReader,
    expected: &ExpectedDoc,
    with_key: bool,
    now: f64,
) -> Result<JsonValue, Error> {
    let key_id = expected
        .constant_str("key_id")
        .unwrap_or_else(|_| "conformance-key".to_string());
    let key_version = expected
        .constant_str("key_version")
        .unwrap_or_else(|_| "1".to_string());
    let provider =
        with_key.then(|| StaticKeyProvider::new().insert(&key_id, &key_version, &[0x03; 32]));
    verify_store(
        store,
        provider.as_ref().map(|p| p as &dyn KeyProvider),
        true,
        || now,
    )
}

// ---- prove ------------------------------------------------------------------

/// The `note` strings are part of the wire shape: the generator wrote them
/// (`gen/generate.mjs` `proveOnCopy` / the prove-recovery spec), so the Rust
/// legs emit them verbatim.
const PROVE_ON_COPY_NOTE: &str = "run against a throwaway fs.cp copy of the fixture under .work (deleted afterwards): prove reads through the CAS, which quarantines a corrupt blob, so it must never run against the fixture itself";
const PROVE_DAMAGED_COPY_NOTE: &str = "one content blob overwritten in a throwaway fs.cp copy under .work (deleted afterwards); the copy's CAS quarantined it on read";

/// Replace the scratch `work` path with the generator's `$WORK` token
/// everywhere it was embedded (verdict `target`, refusal `detail.target`,
/// quarantine paths) — the same normalization the generator's
/// `makeNormalizer` applied on the JS side.
fn normalize_work(value: &JsonValue, work: &Path) -> JsonValue {
    let Ok(text) = checkpoint_format::stringify_json(value) else {
        return value.clone();
    };
    let replaced = text.replace(work.to_string_lossy().as_ref(), "$WORK");
    checkpoint_format::parse_json(&replaced).unwrap_or(value.clone())
}

/// A verb result — success or refusal — with `$WORK` normalization applied
/// either way (a refusal's detail embeds the same scratch paths).
fn prove_attempt(result: Result<JsonValue, Error>, work: &Path) -> Produced {
    let value = match result {
        Ok(value) => value,
        Err(err) => thrown(&err),
    };
    Produced::Answer(normalize_work(&value, work))
}

/// Recursive directory copy for the throwaway fixture copies (the JS
/// generator's `fs.cp(..., {recursive: true})`).
fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("prove scratch mkdir");
    for entry in std::fs::read_dir(from).expect("prove scratch readdir") {
        let entry = entry.expect("prove scratch readdir entry");
        let dest = to.join(entry.file_name());
        if entry.file_type().expect("prove scratch file_type").is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), &dest).expect("prove scratch copy");
        }
    }
}

/// `answers.prove` / `answers.prove_no_files_lane`: `proveCheckpoint({store,
/// ref: null, into, now})` with `into` at the generator's `$WORK/prove-<name>`
/// (`gen/generate.mjs` `proveAnswer`). Read-only against the fixture on every
/// store shape: the rehearsal writes only under `into`, and the read-only
/// nucleus never quarantines — on a damaged store Rust REFUSES where the JS
/// engine quarantined (the `compare_corrupt_cause` tolerance pins that
/// divergence). The hash gate's before/after bracket is the tripwire. The
/// generator captures the same answer through a throwaway copy
/// (`proveDamagedAnswer`) because the JS engine's capture WOULD quarantine.
fn prove_answer(store: &StoreReader, name: &str, work: &Path, now: f64) -> Produced {
    let into = work.join(format!("prove-{name}"));
    prove_attempt(
        prove_checkpoint(store, None, Some(&into), false, None, || now),
        work,
    )
}

/// `answers.prove_on_copy` (`gen/generate.mjs` `proveOnCopy`): the fixture is
/// deliberately damaged, so the rehearsal runs against a throwaway copy at
/// `$WORK/prove-copy-<name>/store` — the committed fixture is never touched.
fn prove_on_copy_answer(fixture: &Fixture, work: &Path, now: f64) -> Produced {
    let scratch = work.join(format!("prove-copy-{}", fixture.name));
    let copy_root = scratch.join("store");
    copy_dir(&fixture.store_dir, &copy_root);
    let copy = StoreReader::new(&copy_root);
    let into = scratch.join("into");
    let result = prove_checkpoint(&copy, None, Some(&into), false, None, || now);
    let wrapped = JsonValue::Object(JsonObject::from([
        ("note", JsonValue::from(PROVE_ON_COPY_NOTE)),
        (
            "result",
            match result {
                Ok(value) => value,
                Err(err) => thrown(&err),
            },
        ),
    ]));
    Produced::Answer(normalize_work(&wrapped, work))
}

/// `answers.prove_damaged_copy` (the prove-recovery spec): one content blob —
/// hello.txt's, from the tip record's files manifest — overwritten with same-
/// length 0x58 bytes in a throwaway copy at `$WORK/prove-recovery-damaged`,
/// then proved. The refusal (`prove/restore-refused` over `cas/corrupt-object`)
/// IS the pinned recovery path.
fn prove_damaged_copy_answer(fixture: &Fixture, work: &Path, now: f64) -> Produced {
    let scratch = work.join("prove-recovery-damaged");
    let copy_root = scratch.join("store");
    copy_dir(&fixture.store_dir, &copy_root);
    let copy = StoreReader::new(&copy_root);
    let head = copy.heads.read("main").expect("prove-recovery head main");
    let id = field(&head, "checkpoint_id")
        .and_then(JsonValue::as_str)
        .expect("prove-recovery head carries checkpoint_id");
    let record = copy
        .records
        .read(&RecordId::new(id).expect("prove-recovery tip id"))
        .expect("prove-recovery tip record");
    let payload = read_manifest(&copy.blobs, &copy.registry, &record, FILES_LANE)
        .expect("prove-recovery files manifest");
    let hash = field(&payload, "entries")
        .and_then(JsonValue::as_array)
        .expect("files manifest carries entries")
        .iter()
        .filter(|entry| field(entry, "path").and_then(JsonValue::as_str) == Some("hello.txt"))
        .find_map(|entry| field(entry, "hash").and_then(JsonValue::as_str))
        .expect("hello.txt carries a hash")
        .to_string();
    let hash = ContentHash::new(hash).expect("hello.txt hash is an address");
    let blob = copy.blobs.path_for(&hash);
    let size = std::fs::metadata(&blob).expect("blob stat").len();
    std::fs::write(&blob, vec![0x58u8; size as usize]).expect("damage the copy's blob");

    let into = scratch.join("into");
    let result = prove_checkpoint(&copy, None, Some(&into), false, None, || now);
    let wrapped = JsonValue::Object(JsonObject::from([
        ("note", JsonValue::from(PROVE_DAMAGED_COPY_NOTE)),
        (
            "result",
            match result {
                Ok(value) => value,
                Err(err) => thrown(&err),
            },
        ),
    ]));
    Produced::Answer(normalize_work(&wrapped, work))
}

// ---- reachability -------------------------------------------------------------

/// The generator's `serializeMarked`: the engine's Map as a key-sorted array
/// of `{key, kind, id, bytes, roots}` with each object's root labels sorted.
/// Keys are `blob:<hex>`/`record:<hex>` and labels are ASCII on the corpus;
/// both sorts are UTF-16 code-unit order, which [`utf16_cmp`] reproduces.
fn serialize_marked(set: &ReachableSet) -> JsonValue {
    let mut objects: Vec<JsonValue> = set
        .objects
        .iter()
        .map(|object| {
            let key = format!("{}:{}", object.kind.as_str(), object.id);
            let mut roots = object.roots.clone();
            roots.sort_by(|a, b| utf16_cmp(a, b));
            JsonValue::Object(JsonObject::from([
                ("key", JsonValue::from(key.clone())),
                ("kind", JsonValue::from(object.kind.as_str())),
                ("id", JsonValue::from(object.id.as_str())),
                ("bytes", JsonValue::Int(object.bytes as i64)),
                (
                    "roots",
                    JsonValue::Array(roots.iter().map(|r| JsonValue::from(r.as_str())).collect()),
                ),
            ]))
        })
        .collect();
    objects.sort_by(|a, b| {
        utf16_cmp(
            field(a, "key").and_then(JsonValue::as_str).unwrap_or(""),
            field(b, "key").and_then(JsonValue::as_str).unwrap_or(""),
        )
    });
    JsonValue::Object(JsonObject::from([
        ("complete", JsonValue::Bool(true)),
        ("records", JsonValue::Int(set.records)),
        (
            "roots",
            JsonValue::Array(set.roots.iter().map(|r| r.to_json()).collect()),
        ),
        ("objects", JsonValue::Array(objects)),
    ]))
}

fn cannot_tell_json(reason: &str, detail: &JsonObject) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("complete", JsonValue::Bool(false)),
        ("reason", JsonValue::from(reason)),
        ("detail", JsonValue::Object(detail.clone())),
    ]))
}

/// `answers.reachability`: `{roots, reachable}` — roots with the RULED
/// horizon wired in; an incomplete root set skips the walk exactly as the
/// generator does (`{skipped: "root set incomplete"}`).
fn reachability_answer(store: &StoreReader, now: f64) -> Result<JsonValue, Error> {
    let roots_outcome = store.roots(now)?;
    let (roots_json, roots_for_walk) = match &roots_outcome {
        WalkOutcome::Complete(collected) => (
            JsonValue::Object(JsonObject::from([
                ("complete", JsonValue::Bool(true)),
                (
                    "roots",
                    JsonValue::Array(collected.roots.iter().map(|r| r.to_json()).collect()),
                ),
                ("journal", JsonValue::Object(collected.journal.clone())),
            ])),
            Some(collected.roots.clone()),
        ),
        WalkOutcome::CannotTell { reason, detail } => (cannot_tell_json(reason, detail), None),
    };
    let reachable_json = match roots_for_walk {
        None => JsonValue::Object(JsonObject::from([(
            "skipped",
            JsonValue::from("root set incomplete"),
        )])),
        Some(roots) => match store.reachable(&roots)? {
            WalkOutcome::Complete(set) => serialize_marked(&set),
            WalkOutcome::CannotTell { reason, detail } => cannot_tell_json(&reason, &detail),
        },
    };
    Ok(JsonValue::Object(JsonObject::from([
        ("roots", roots_json),
        ("reachable", reachable_json),
    ])))
}

// ---- fork points ---------------------------------------------------------------

/// The ids the generator derived from the committed store: c2 is main's tip,
/// side's tip is the side head, c1 is c2's only parent.
fn diff_fixture_ids(store: &StoreReader) -> Result<(String, String, String), Error> {
    let heads = store.heads.list()?;
    let tip_of = |name: &str| -> Result<String, Error> {
        heads
            .iter()
            .find(|head| field(head, "name").and_then(JsonValue::as_str) == Some(name))
            .and_then(|head| field(head, "checkpoint_id"))
            .and_then(JsonValue::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                checkpoint_history::error::refusal(
                    "conformance/no-such-head",
                    format!("fixture carries no {name} head"),
                    JsonObject::from([("head", JsonValue::from(name))]),
                )
            })
    };
    let c2 = tip_of("main")?;
    let side = tip_of("side")?;
    let c2_record = store.records.read(&RecordId::new(c2.clone())?)?;
    let c1 = c2_record
        .parents()
        .and_then(|parents| parents.first())
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            checkpoint_history::error::refusal(
                "conformance/no-parent",
                "main's tip carries no parent (expected c1)",
                JsonObject::new(),
            )
        })?
        .to_string();
    Ok((c1, c2, side))
}

fn fork_point_c1_vs_c2_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let (c1, c2, _) = diff_fixture_ids(store)?;
    find_fork_point(&store.records, &c1, &c2, None)
}

fn fork_point_main_vs_side_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let (_, c2, side) = diff_fixture_ids(store)?;
    find_fork_point(&store.records, &c2, &side, None)
}

/// `answers.diff_c1_to_c2_{files,hunks}`:
/// `diffCheckpoints({from: c1Id, to: c2Id, detail})` — full-id refs derived
/// from the committed store exactly like the generator's.
fn diff_c1_to_c2(store: &StoreReader, detail: Detail) -> Result<JsonValue, Error> {
    let (c1, c2, _) = diff_fixture_ids(store)?;
    let options = DiffOptions {
        detail,
        ..DiffOptions::default()
    };
    diff_checkpoints(store, Some(&c1), &c2, &options)
}

// ---- show ----------------------------------------------------------------------

/// `planRestore`'s wire shape (the history crate keeps the plan typed; the
/// serialization boundary is the show answer's).
fn plan_restore_json(plan: &PlanRestore) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        (
            "apply",
            JsonValue::Array(
                plan.apply
                    .iter()
                    .map(|apply| {
                        JsonValue::Object(JsonObject::from([
                            ("lane", JsonValue::from(apply.lane.as_str())),
                            ("entry", apply.entry.clone()),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "excluded",
            JsonValue::Array(
                plan.excluded
                    .iter()
                    .map(|excluded| {
                        JsonValue::Object(JsonObject::from([
                            ("lane", JsonValue::from(excluded.lane.as_str())),
                            ("reason", JsonValue::from(excluded.reason.as_str())),
                            ("entry", excluded.entry.clone()),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "notices",
            JsonValue::Array(
                plan.notices
                    .iter()
                    .map(|notice| {
                        JsonValue::Object(JsonObject::from([
                            ("level", JsonValue::from(notice.level.as_str())),
                            ("code", JsonValue::from(notice.code)),
                            ("lane", JsonValue::from(notice.lane.as_str())),
                            ("message", JsonValue::from(notice.message.as_str())),
                        ]))
                    })
                    .collect(),
            ),
        ),
    ]))
}

/// `store.mjs:captureProvenance`, ported verbatim over the read-side
/// primitives. The answer derives from the self-verifying records
/// themselves, never from a side file — that property survives the port
/// intact. Only `full-lanes` carries an ENV lane, so the reuse machinery is
/// exercised there and only there; the rest answer `null` because the record
/// has no `env` entry.
fn capture_provenance(
    store: &StoreReader,
    record: &checkpoint_format::records::CheckpointRecord,
) -> Result<JsonValue, Error> {
    let entry = record.lanes().and_then(|lanes| lanes.get("env")).cloned();
    let Some(entry) = entry else {
        return Ok(JsonValue::Null);
    };
    if !store.registry.has("env") {
        return Ok(JsonValue::Null);
    }

    // Display-only read: an unreadable manifest must NOT silence the check.
    let payload = read_manifest(&store.blobs, &store.registry, record, "env").ok();
    let capture_id = payload
        .as_ref()
        .and_then(|p| field(p, "capture_id"))
        .cloned()
        .unwrap_or(JsonValue::Null);
    let captured_at = payload
        .as_ref()
        .and_then(|p| field(p, "captured_at"))
        .cloned()
        .unwrap_or(JsonValue::Null);
    // `new Date(record.ts).getTime() - new Date(captured_at).getTime()`;
    // NaN anywhere renders as null downstream.
    let age_at_checkpoint_ms = if truthy(&captured_at) {
        match (
            iso_ms(record.value().get("ts").unwrap_or(&JsonValue::Null)),
            iso_ms(&captured_at),
        ) {
            (Some(at), Some(captured)) => JsonValue::Int((at - captured) as i64),
            _ => JsonValue::Null,
        }
    } else {
        JsonValue::Null
    };

    let mut notices: Vec<JsonValue> = Vec::new();
    if payload.is_none() {
        notices.push(JsonValue::Object(JsonObject::from([
            ("level", JsonValue::from("loud")),
            ("code", JsonValue::from("env/capture-unreadable")),
            (
                "message",
                JsonValue::from(
                    "this checkpoint's ENV manifest could not be read, so its capture identity is unknown. Reuse cannot be ruled out.",
                ),
            ),
        ])));
    }

    // The reuse evidence comes from the records: every one read through the
    // verifying read path. Two checkpoints carrying the SAME capture carry
    // the same manifest_hash.
    let entry_hash = field(&entry, "manifest_hash")
        .cloned()
        .unwrap_or(JsonValue::Null);
    let mut carriers: Vec<JsonObject> = Vec::new();
    let mut present: Vec<String> = Vec::new();
    let mut referenced: Vec<String> = Vec::new();
    let mut child_ts: Vec<(String, String)> = Vec::new(); // parent → earliest child ts
    let mut parents_by_id: Vec<(String, Vec<String>)> = Vec::new();
    for id in store.records.list_ids()? {
        let other = store.records.read_if_present(&RecordId::new(id.clone())?)?;
        if other.state != EntryState::Present {
            continue;
        }
        let other_record = other.record.as_ref().expect("present entry");
        present.push(id.clone());
        let parents: Vec<String> = other_record
            .parents()
            .map(|parents| {
                parents
                    .iter()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        parents_by_id.push((id.clone(), parents.clone()));
        let other_ts = other_record
            .value()
            .get("ts")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        for parent in &parents {
            if !referenced.contains(parent) {
                referenced.push(parent.clone());
            }
            let known = child_ts
                .iter()
                .find(|(p, _)| p == parent)
                .map(|(_, ts)| ts.clone());
            if known.as_deref().is_none_or(|known| other_ts < known) {
                child_ts.retain(|(p, _)| p != parent);
                child_ts.push((parent.clone(), other_ts.to_string()));
            }
        }
        if id == record.id().as_str() {
            continue;
        }
        let other_hash = other_record
            .lanes()
            .and_then(|lanes| lanes.get("env"))
            .and_then(|env| field(env, "manifest_hash"))
            .cloned()
            .unwrap_or(JsonValue::Null);
        if strict_eq(&other_hash, &entry_hash) {
            carriers.push(other_record.value().clone());
        }
    }

    let ancestor_of = |ancestor_id: &str, start_id: &str| -> bool {
        let mut seen: Vec<&str> = Vec::new();
        let mut queue: Vec<&str> = parents_by_id
            .iter()
            .find(|(id, _)| id == start_id)
            .map(|(_, parents)| parents.iter().map(String::as_str).collect())
            .unwrap_or_default();
        while let Some(current) = queue.first().copied() {
            queue.remove(0);
            if current == ancestor_id {
                return true;
            }
            if seen.contains(&current) {
                continue;
            }
            seen.push(current);
            if let Some((_, parents)) = parents_by_id.iter().find(|(id, _)| id == current) {
                queue.extend(parents.iter().map(String::as_str));
            }
        }
        false
    };

    // A reuse carried ONLY by a pruned checkpoint is undetectable — say so,
    // but ONLY where it could change the answer (a pruned record bounded by a
    // child older than the capture cannot have carried it).
    let captured_at_str = captured_at.as_str().unwrap_or("0000");
    let relevant_pruned: Vec<&String> = referenced
        .iter()
        .filter(|id| {
            !present.contains(id)
                && child_ts
                    .iter()
                    .find(|(p, _)| p == *id)
                    .map(|(_, ts)| ts.as_str())
                    .unwrap_or("9999")
                    > captured_at_str
        })
        .collect();
    let pruned_count = relevant_pruned.len();
    let evidence_complete = pruned_count == 0;
    if pruned_count > 0 {
        notices.push(JsonValue::Object(JsonObject::from([
            ("level", JsonValue::from("notice")),
            ("code", JsonValue::from("env/evidence-pruned")),
            (
                "message",
                JsonValue::from(format!(
                    "{pruned_count} pruned checkpoint{} could have carried this capture but cannot be examined. \"Not reused\" here means \"no reuse found among the records that still exist\".",
                    if pruned_count == 1 { "" } else { "s" }
                )),
            ),
        ])));
    }

    let record_ts = record
        .value()
        .get("ts")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let carrier_field = |carrier: &JsonObject, key: &str| -> JsonValue {
        carrier.get(key).cloned().unwrap_or(JsonValue::Null)
    };
    let mut earlier: Vec<&JsonObject> = carriers
        .iter()
        .filter(|carrier| carrier_field(carrier, "ts").as_str().unwrap_or("") < record_ts)
        .collect();
    earlier.sort_by(|a, b| {
        utf16_cmp(
            carrier_field(a, "ts").as_str().unwrap_or(""),
            carrier_field(b, "ts").as_str().unwrap_or(""),
        )
    });
    let tied: Vec<&JsonObject> = carriers
        .iter()
        .filter(|carrier| carrier_field(carrier, "ts").as_str().unwrap_or("") == record_ts)
        .collect();
    let carrier_id = |carrier: &JsonObject| -> String {
        carrier_field(carrier, "id")
            .as_str()
            .unwrap_or("")
            .to_string()
    };
    let by_ancestry: Vec<&&JsonObject> = tied
        .iter()
        .filter(|carrier| ancestor_of(&carrier_id(carrier), record.id().as_str()))
        .collect();
    let ambiguous: Vec<&&JsonObject> = tied
        .iter()
        .filter(|carrier| {
            !ancestor_of(&carrier_id(carrier), record.id().as_str())
                && !ancestor_of(record.id().as_str(), &carrier_id(carrier))
        })
        .collect();
    let earlier = earlier
        .first()
        .copied()
        .or(by_ancestry.first().copied().copied());

    let mut reused_from = JsonValue::Null;
    let mut shared_with: Option<JsonValue> = None;
    if earlier.is_none() && !ambiguous.is_empty() {
        let serials: Vec<String> = ambiguous
            .iter()
            .map(|carrier| {
                carrier_field(carrier, "short_serial")
                    .as_str()
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        notices.push(JsonValue::Object(JsonObject::from([
            ("level", JsonValue::from("loud")),
            ("code", JsonValue::from("env/capture-shared-ambiguous-order")),
            (
                "message",
                JsonValue::from(format!(
                    "this checkpoint shares its ENV capture with {}, stamped at the same instant and on unrelated lines — the records cannot say which came first. One of them is a replay of the other.",
                    serials.join(", ")
                )),
            ),
        ])));
        shared_with = Some(JsonValue::Array(
            ambiguous
                .iter()
                .map(|carrier| {
                    JsonValue::Object(JsonObject::from([
                        ("id", carrier_field(carrier, "id")),
                        ("short_serial", carrier_field(carrier, "short_serial")),
                        ("ts", carrier_field(carrier, "ts")),
                    ]))
                })
                .collect(),
        ));
    }
    if let Some(earlier) = earlier {
        let reused = JsonValue::Object(JsonObject::from([
            ("id", carrier_field(earlier, "id")),
            ("short_serial", carrier_field(earlier, "short_serial")),
            ("ts", carrier_field(earlier, "ts")),
        ]));
        let serial = carrier_field(earlier, "short_serial")
            .as_str()
            .unwrap_or("")
            .to_string();
        reused_from = reused;
        notices.push(JsonValue::Object(JsonObject::from([
            ("level", JsonValue::from("loud")),
            ("code", JsonValue::from("env/capture-reused")),
            (
                "message",
                JsonValue::from(format!(
                    "this checkpoint's ENV lane REUSES the capture first carried by {serial} at {}. It is not a fresh reading of this machine's environment — any value rotated since then is the OLD one.",
                    captured_at.as_str().unwrap_or("null")
                )),
            ),
        ])));
    }

    let mut provenance = JsonObject::from([
        ("capture_id", capture_id),
        ("captured_at", captured_at),
        ("age_at_checkpoint_ms", age_at_checkpoint_ms),
        ("reused_from", reused_from),
        ("scope", JsonValue::from("store-wide")),
        ("evidence_complete", JsonValue::Bool(evidence_complete)),
        ("notices", JsonValue::Array(notices)),
    ]);
    // JS sets `shared_with` only in the ambiguous branch; the key is absent
    // otherwise (and canonicalize would refuse an undefined).
    if let Some(shared_with) = shared_with {
        provenance.set("shared_with", shared_with);
    }
    Ok(JsonValue::Object(provenance))
}

/// `answers.show` / `show_first`: resolve + record + `planRestore` +
/// `captureProvenance` (`store.mjs:show`).
fn show_answer(store: &StoreReader, reference: Option<&str>) -> Result<JsonValue, Error> {
    let from = store.resolve(reference)?;
    let record = store.records.read(&RecordId::new(from.id.clone())?)?;
    let restore_plan = plan_restore(&record, &store.registry, None)?;
    let capture = capture_provenance(store, &record)?;
    Ok(JsonValue::Object(JsonObject::from([
        ("from", from.to_json()),
        ("record", JsonValue::Object(record.value().clone())),
        ("restore_plan", plan_restore_json(&restore_plan)),
        ("capture", capture),
    ])))
}

/// The generator's `rootRecordId`: the one record no parent points from.
fn show_first_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let mut root: Option<String> = None;
    for id in store.records.list_ids()? {
        let record = store.records.read(&RecordId::new(id.clone())?)?;
        if record
            .parents()
            .map(|parents| parents.is_empty())
            .unwrap_or(true)
        {
            root = Some(id);
            break;
        }
    }
    let root = root.ok_or_else(|| {
        checkpoint_history::error::refusal(
            "conformance/no-root-record",
            "no parentless record in this store",
            JsonObject::new(),
        )
    })?;
    show_answer(store, Some(&root))
}

/// `answers.read_lane_future`: `store.readLane(null, "future")` — the tip's
/// carried-forward unknown lane refuses `lane/unknown` from the standard
/// registry.
fn read_lane_future_answer(store: &StoreReader) -> Result<JsonValue, Error> {
    let from = store.resolve(None)?;
    let record = store.records.read(&RecordId::new(from.id.clone())?)?;
    read_manifest(&store.blobs, &store.registry, &record, "future")
}

// ---- Gate-2 writer journey (writer-basics) ------------------------------------
//
// The Rust half of the writer-basics fixture: drive `checkpoint-store`'s
// landed Gate-2 write path — disposable init (`init_store`), immutable object
// publication (`publish_bytes`), lane-manifest publication and record mint
// (`save_prefix`, the save ordering law's prefix: manifests → record, no head
// movement, no journal) — over the SAME seeded logical inputs the JS mint used,
// inside a throwaway store under `work`, then answer from what was written.
//
// ENTROPY NOTE: `init_store` mints its own KDF salt; the corpus pins the JS
// salt in constants.kdf_salt_b64 precisely so this arm can substitute it and
// compare stamps. The substitution is asserted, never silent: every arm below
// first verifies that init stamped ITS OWN config honestly before comparing
// anything against the expected doc.

/// The seeded content blobs of writer-basics — EXACT mirrors of `WRITER_SEEDS`
/// in `gen/generate.mjs` (the JS mint is the source of truth; changing either
/// side without the other is a corpus defect the certify gate turns red).
const WRITER_SEEDS: [(&str, &str, u32); 2] = [
    ("bin/run.sh", "#!/bin/sh\necho writer-basics\n", 0o755),
    ("hello.txt", "hello, writer journey\n", 0o644),
];

/// Everything one full writer journey produced, plus the facts the arms need.
struct WriterJourney {
    root: std::path::PathBuf,
    /// `(path, hash, size)` per seeded blob, localeCompare-sorted by path.
    blobs: Vec<(String, String, u64)>,
    manifest_hash: String,
    codec_version: i64,
    entry_count: usize,
    record_id: String,
    record_serial: String,
    record_integrity: String,
}

/// Drive the whole Gate-2 prefix over the fixture's pinned inputs into a
/// disposable temp store. Panics are infrastructure failures (a broken crate),
/// not answer mismatches — those flow through the comparator as verdicts.
fn run_writer_journey(expected: &ExpectedDoc, work: &Path) -> WriterJourney {
    let root = work.join("writer-journey");
    let project_id = expected
        .constant_str("project_id")
        .expect("constants.project_id");
    let root_id = expected.constant_str("root_id").expect("constants.root_id");
    let files_root_id = expected
        .constant_str("files_root_id")
        .expect("writer-basics carries constants.files_root_id");
    let epoch_ms: i64 = expected
        .constant_str("epoch_ms")
        .expect("expected doc carries constants.epoch_ms")
        .parse()
        .expect("epoch_ms is an integer");
    let producer = expected
        .constant("producer")
        .expect("constants.producer")
        .clone();
    let producer_app = field(&producer, "app")
        .and_then(JsonValue::as_str)
        .expect("producer.app")
        .to_string();
    let producer_version = field(&producer, "version")
        .and_then(JsonValue::as_str)
        .expect("producer.version")
        .to_string();

    // INIT — disposable store bootstrap (idempotent openStore analog). Each
    // answer arm runs its own journey, so any previous scratch store in this
    // per-key slot is swept first.
    let _ = std::fs::remove_dir_all(&root);
    let outcome = init_store(&root, &project_id, &root_id, || epoch_ms as u64)
        .expect("writer journey: init_store");
    debug_assert!(
        outcome.created,
        "writer journey: the scratch store must be fresh"
    );

    // OBJECTS — BlobStore.putBytes over the seeded contents.
    let publisher = outcome.store.publisher();
    let mut blobs: Vec<(String, String, u64)> = Vec::new();
    for (path, text, _mode) in WRITER_SEEDS.iter() {
        let bytes = text.as_bytes();
        let receipt = publisher
            .publish_bytes("blob", bytes)
            .expect("writer journey: publish_bytes");
        blobs.push((
            path.to_string(),
            receipt.hash.as_str().to_string(),
            receipt.size,
        ));
    }

    // MANIFEST + RECORD — the save prefix over a hand-built files payload of
    // exactly the entries the JS mint built (whole-root capture, empty ignore
    // set, mode recorded off-win32 masked).
    let captured_at = checkpoint_store::iso_ms_utc(epoch_ms);
    let ts = captured_at.clone();
    let mut entries = Vec::new();
    for (path, hash, size) in &blobs {
        let mode = WRITER_SEEDS
            .iter()
            .find(|(seed_path, _, _)| seed_path == path)
            .map(|(_, _, m)| *m as i64)
            .expect("seed row");
        entries.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(path.as_str())),
            ("kind", JsonValue::from("file")),
            ("size", JsonValue::Int(*size as i64)),
            ("hash", JsonValue::from(hash.as_str())),
            ("mode", JsonValue::Int(mode)),
        ])));
    }
    let payload = JsonObject::from([
        ("root_id", JsonValue::from(files_root_id.as_str())),
        ("captured_at", JsonValue::from(captured_at.as_str())),
        (
            "ignore",
            JsonValue::Object(JsonObject::from([
                ("source", JsonValue::Null),
                ("patterns", JsonValue::Array(Vec::new())),
            ])),
        ),
        ("entries", JsonValue::Array(entries.clone())),
        ("skipped", JsonValue::Array(Vec::new())),
    ]);
    let args = SaveArgs {
        producer_app: &producer_app,
        producer_version: &producer_version,
        ..SaveArgs::new(vec![("files".to_string(), JsonValue::Object(payload))], &ts)
    };
    let checkpoint_store::SaveReceipt {
        record,
        entries: lane_entries,
        ..
    } = save_prefix(publisher, &project_id, &root_id, &args).expect("writer journey: save_prefix");

    let files_entry = lane_entries.get("files").expect("files lane entry").clone();
    let manifest_hash = field(&files_entry, "manifest_hash")
        .and_then(JsonValue::as_str)
        .expect("entry.manifest_hash")
        .to_string();
    let codec_version = field(&files_entry, "codec_version")
        .and_then(JsonValue::as_int)
        .expect("entry.codec_version");

    WriterJourney {
        root,
        blobs,
        manifest_hash,
        codec_version,
        entry_count: entries.len(),
        record_id: record.id().as_str().to_string(),
        record_serial: record.short_serial().unwrap().to_string(),
        record_integrity: record
            .value()
            .get("integrity")
            .and_then(JsonValue::as_str)
            .expect("record.integrity")
            .to_string(),
    }
}

/// Read back the scratch store's stamped config as a raw object.
fn writer_config_object(journey: &WriterJourney) -> JsonObject {
    use checkpoint_format::config::STORE_FILE;
    let bytes = std::fs::read(journey.root.join(STORE_FILE)).expect("scratch store.json readable");
    checkpoint_format::parse_json_bytes(&bytes)
        .expect("scratch store.json parses")
        .into_object()
        .expect("store.json is an object")
}

/// `answers.writer_config_integrity`: the stamped store.json's integrity stamp.
///
/// The Rust init runs with its own entropy, so the comparison proceeds in two
/// asserted steps: (1) the config `init_store` ACTUALLY wrote must carry an
/// honest self-stamp (`matches_recomputed`, compared against the expected
/// doc's same flag); (2) with the fixture's PINNED KDF salt substituted and
/// the stamp recomputed over config − ["integrity"], the resulting integrity
/// hash must equal the JS engine's — which structurally pins every other byte
/// of the config (schema versions, created_at, project/root ids, lanes
/// snapshot, scrypt settings) through the hash itself.
fn writer_config_integrity_answer(expected: &ExpectedDoc, work: &Path) -> Produced {
    use checkpoint_format::{hash_canonical, omit};

    let journey = run_writer_journey(expected, work);
    let config = writer_config_object(&journey);
    let recomputed = hash_canonical(&JsonValue::Object(omit(&config, &["integrity"])))
        .expect("config re-stamp hashes");
    let stamped_honestly = matches!(config.get("integrity"), Some(actual) if actual.as_str() == Some(recomputed.as_str()));

    // Substitute the pinned entropy and restamp — what init would have written
    // given the fixture's salt. (JsonObject is insertion-ordered without
    // get_mut, so the settings block is rebuilt in place.)
    let kdf_salt = expected
        .constant_str("kdf_salt_b64")
        .expect("writer-basics carries constants.kdf_salt_b64");
    let mut substituted = config;
    {
        let mut settings = substituted
            .remove("settings")
            .and_then(JsonValue::into_object)
            .expect("config.settings");
        let mut kdf = settings
            .remove("env_key_kdf")
            .and_then(JsonValue::into_object)
            .expect("settings.env_key_kdf");
        kdf.set("salt", JsonValue::from(kdf_salt.as_str()));
        settings.set("env_key_kdf", JsonValue::Object(kdf));
        substituted.set("settings", JsonValue::Object(settings));
    }
    let integrity = hash_canonical(&JsonValue::Object(omit(&substituted, &["integrity"])))
        .expect("substituted config hashes");
    // The reported config is the stamped, salt-substituted one — the exact
    // object whose integrity hash is reported, so the comparator can pin
    // every other byte structurally.
    substituted.set("integrity", JsonValue::from(integrity.as_str()));

    Produced::Answer(JsonValue::Object(JsonObject::from([
        ("integrity", JsonValue::from(integrity.as_str())),
        ("matches_recomputed", JsonValue::Bool(stamped_honestly)),
        ("config", JsonValue::Object(substituted)),
    ])))
}

/// `answers.writer_blob_hashes`: each seeded content blob read back from its
/// CAS address and re-hashed independently.
fn writer_blob_hashes_answer(expected: &ExpectedDoc, work: &Path) -> Produced {
    let journey = run_writer_journey(expected, work);
    let mut rows = Vec::new();
    for (path, hash, size) in &journey.blobs {
        let rel = format!("objects/{}/{}", &hash[..2], hash);
        let bytes = std::fs::read(journey.root.join(&rel)).expect("published blob readable");
        rows.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(path.as_str())),
            ("hash", JsonValue::from(hash.as_str())),
            ("size", JsonValue::Int(*size as i64)),
            (
                "verified",
                JsonValue::Bool(checkpoint_format::sha256_hex(&bytes) == *hash),
            ),
        ])));
    }
    Produced::Answer(JsonValue::Array(rows))
}

/// `answers.writer_manifest_hash`: the record-facing files-lane entry.
fn writer_manifest_hash_answer(expected: &ExpectedDoc, work: &Path) -> Produced {
    let journey = run_writer_journey(expected, work);
    Produced::Answer(JsonValue::Object(JsonObject::from([
        (
            "manifest_hash",
            JsonValue::from(journey.manifest_hash.as_str()),
        ),
        ("codec_version", JsonValue::Int(journey.codec_version)),
        ("entries", JsonValue::Int(journey.entry_count as i64)),
    ])))
}

/// `answers.writer_record_{id,serial,integrity}`: the minted record's identity.
fn writer_record_answer(key: &str, expected: &ExpectedDoc, work: &Path) -> Produced {
    let journey = run_writer_journey(expected, work);
    let value = match key {
        "writer_record_id" => journey.record_id,
        "writer_record_serial" => journey.record_serial,
        "writer_record_integrity" => journey.record_integrity,
        other => unreachable!("produce routes only the three record keys here, got {other}"),
    };
    Produced::Answer(JsonValue::from(value.as_str()))
}
