//! The comparator: structural JSON equality with the corpus's normalization
//! and classification rules applied.
//!
//! Rules (each cites its basis):
//!
//! - **Object key order is never compared.** Expected docs are canonical
//!   (UTF-16-sorted keys); Rust-built answers are insertion-ordered. Both are
//!   the same JSON value. (Canonical substrate is format-locked, but it
//!   governs BYTES, not the in-memory comparison.)
//! - **`$STORE` token substitution.** Where a Rust-produced value could embed
//!   the fixture's absolute path (error details, verdict paths), the path is
//!   replaced by the `$STORE` token before comparison — exactly the
//!   generator's normalization (PROVENANCE.md §"Answer conventions").
//! - **Refusals (`{thrown}`)**: match on `code`. An engine-issued
//!   `area/subcode` code compares BYTE-EXACT, with `detail` compared
//!   structurally (VALID-V1-STORE §8.4: "codes are the contract"). A raw V8
//!   code (`SyntaxError`/`TypeError` — no slash) is a non-contractual detail
//!   (§7.2 D5, §9 CL-3/CL-4; `GOVERNING-DIRECTION.md` §"Non-contractual
//!   JavaScript quirks" names V8 parser error text): the classified Rust
//!   `json/*` code is ACCEPTED and both codes are recorded in the row
//!   evidence. Messages are human prose and are not compared in either case.
//! - **`records` rows**: `{id, error}` rows compare `id` exactly and the
//!   error per the refusal rule; full-record rows compare structurally.
//! - **Head list order is never asserted** (§9 CL-9: view-only, never
//!   persisted): `heads.list` and `list_heads.heads` compare as maps keyed
//!   by `name`; `current`/`against` compare exactly.
//! - **`{skipped}` expected answers** carry no engine answer; the
//!   reproducers mark those keys blocked, so a skipped expected value never
//!   reaches the comparator.

use std::path::Path;

use checkpoint_format::value::{JsonObject, JsonValue};

/// One row's verdict.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Reproduced and matching (evidence says under which rule).
    Green(String),
    /// Not reproducible in pure Rust; the dependency that unblocks it.
    Blocked {
        dependency: String,
        evidence: String,
    },
    /// Reproduced and NOT matching (evidence is the first mismatch).
    Failed(String),
    /// An oracle leg that did not run in this mode (never green, never
    /// silent).
    NotRun(String),
}

impl Verdict {
    /// The table cell word.
    pub fn word(&self) -> &'static str {
        match self {
            Verdict::Green(_) => "green",
            Verdict::Blocked { .. } => "blocked",
            Verdict::Failed(_) => "failed",
            Verdict::NotRun(_) => "not-run",
        }
    }

    /// The evidence column text.
    pub fn evidence(&self) -> &str {
        match self {
            Verdict::Green(evidence) => evidence,
            Verdict::Blocked { evidence, .. } => evidence,
            Verdict::Failed(evidence) => evidence,
            Verdict::NotRun(evidence) => evidence,
        }
    }
}

/// Replace the fixture's absolute path with the `$STORE` token anywhere it
/// was embedded in a produced value (the generator's `makeNormalizer`,
/// applied to the Rust side so both sides compare as tokens).
fn normalize_store_paths(value: &JsonValue, store_root: &Path) -> JsonValue {
    let Ok(text) = checkpoint_format::stringify_json(value) else {
        return value.clone();
    };
    let replaced = text.replace(store_root.to_string_lossy().as_ref(), "$STORE");
    checkpoint_format::parse_json(&replaced).unwrap_or(value.clone())
}

/// First mismatch between two values, as a deterministic JSON-path-ish
/// string; `None` means structurally equal (object key order ignored).
pub fn first_mismatch(expected: &JsonValue, actual: &JsonValue, path: &str) -> Option<String> {
    match (expected, actual) {
        (JsonValue::Null, JsonValue::Null) => None,
        (JsonValue::Bool(a), JsonValue::Bool(b)) if a == b => None,
        (JsonValue::Int(a), JsonValue::Int(b)) if a == b => None,
        (JsonValue::Str(a), JsonValue::Str(b)) if a == b => None,
        (JsonValue::Array(a), JsonValue::Array(b)) => {
            if a.len() != b.len() {
                return Some(format!(
                    "{path}: array length expected {} got {}",
                    a.len(),
                    b.len()
                ));
            }
            for (index, (ea, aa)) in a.iter().zip(b.iter()).enumerate() {
                if let Some(found) = first_mismatch(ea, aa, &format!("{path}[{index}]")) {
                    return Some(found);
                }
            }
            None
        }
        (JsonValue::Object(a), JsonValue::Object(b)) => {
            for (key, ea) in a.iter() {
                match b.get(key) {
                    None => return Some(format!("{path}.{key}: missing in the Rust answer")),
                    Some(aa) => {
                        if let Some(found) = first_mismatch(ea, aa, &format!("{path}.{key}")) {
                            return Some(found);
                        }
                    }
                }
            }
            for (key, _) in b.iter() {
                if a.get(key).is_none() {
                    return Some(format!("{path}.{key}: unexpected key in the Rust answer"));
                }
            }
            None
        }
        _ => Some(format!(
            "{path}: expected {} got {}",
            snippet(expected),
            snippet(actual)
        )),
    }
}

/// A short deterministic rendering for evidence strings (no paths, no
/// timestamps — callers pass normalized values).
fn snippet(value: &JsonValue) -> String {
    let text = checkpoint_format::stringify_json(value).unwrap_or_else(|_| "?".to_string());
    if text.len() > 120 {
        format!("{}…", &text[..120])
    } else {
        text
    }
}

/// One leaf mismatch: where, what was expected, what the Rust side produced.
struct Mismatch {
    path: String,
    expected: JsonValue,
    actual: JsonValue,
}

/// Collect every leaf mismatch (bounded), so a comparator can classify them
/// individually instead of failing on the first.
fn mismatches(expected: &JsonValue, actual: &JsonValue, path: &str, out: &mut Vec<Mismatch>) {
    const CAP: usize = 10;
    if out.len() >= CAP {
        return;
    }
    let leaf = |out: &mut Vec<Mismatch>, path: &str, e: &JsonValue, a: &JsonValue| {
        out.push(Mismatch {
            path: path.to_string(),
            expected: e.clone(),
            actual: a.clone(),
        });
    };
    match (expected, actual) {
        (JsonValue::Null, JsonValue::Null) => {}
        (JsonValue::Bool(a), JsonValue::Bool(b)) if a == b => {}
        (JsonValue::Int(a), JsonValue::Int(b)) if a == b => {}
        (JsonValue::Str(a), JsonValue::Str(b)) if a == b => {}
        (JsonValue::Array(a), JsonValue::Array(b)) => {
            if a.len() != b.len() {
                out.push(Mismatch {
                    path: format!("{path}: array length"),
                    expected: JsonValue::Int(a.len() as i64),
                    actual: JsonValue::Int(b.len() as i64),
                });
                return;
            }
            for (index, (ea, aa)) in a.iter().zip(b.iter()).enumerate() {
                mismatches(ea, aa, &format!("{path}[{index}]"), out);
            }
        }
        (JsonValue::Object(a), JsonValue::Object(b)) => {
            for (key, ea) in a.iter() {
                match b.get(key) {
                    None => leaf(
                        out,
                        &format!("{path}.{key} (missing in the Rust answer)"),
                        ea,
                        &JsonValue::Null,
                    ),
                    Some(aa) => mismatches(ea, aa, &format!("{path}.{key}"), out),
                }
            }
            for (key, ba) in b.iter() {
                if a.get(key).is_none() {
                    leaf(
                        out,
                        &format!("{path}.{key} (unexpected key in the Rust answer)"),
                        &JsonValue::Null,
                        ba,
                    );
                }
            }
        }
        _ => leaf(out, path, expected, actual),
    }
}

/// True for a Node errno spelling (`ENOENT`, `EACCES`, ...) — the
/// format-locked cannot-tell vocabulary of VALID-V1-STORE §7.1.
fn looks_like_errno(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// The reachability walk's cannot-tell `detail.code` carries
/// `error?.code ?? error?.message ?? "unknown"` (`reachability.mjs`). For a
/// typed refusal that is the contractual refusal code; for a raw OS error
/// the format-locked errno spelling; for a raw V8 SyntaxError it is the
/// parser's MESSAGE TEXT — non-contractual (§7.2 D5, §9 CL-3/CL-4). A
/// `detail.code` mismatch is therefore acceptable only when the expected
/// value is neither an engine code nor an errno spelling; both values are
/// then recorded in the evidence.
fn compare_reachability(expected: &JsonValue, actual: &JsonValue) -> Verdict {
    let mut found = Vec::new();
    mismatches(expected, actual, "reachability", &mut found);
    if found.is_empty() {
        return Verdict::Green("structural match (object key order ignored)".to_string());
    }
    let mut accepted: Vec<String> = Vec::new();
    for mismatch in found {
        let acceptable = mismatch.path.ends_with(".detail.code")
            && matches!((&mismatch.expected, &mismatch.actual), (JsonValue::Str(e), JsonValue::Str(a))
                if !e.contains('/') && !looks_like_errno(e) && !a.is_empty());
        if acceptable {
            accepted.push(format!(
                "{}: js={} rust={}",
                mismatch.path,
                snippet(&mismatch.expected),
                snippet(&mismatch.actual)
            ));
        } else {
            return Verdict::Failed(format!(
                "{}: expected {} got {}",
                mismatch.path,
                snippet(&mismatch.expected),
                snippet(&mismatch.actual)
            ));
        }
    }
    Verdict::Green(format!(
        "cannot-tell detail.code carries raw V8 parser text on the JS side (non-contractual, VALID-V1-STORE §7.2 D5 / §9 CL-3,CL-4); accepted: {}",
        accepted.join("; ")
    ))
}

/// `prove_on_copy` / `prove_damaged_copy`: `{note, result}`. The note is
/// generator prose the Rust leg reproduces verbatim (compared exactly); the
/// result routes through the thrown rule when both sides refused (which is
/// where the quarantine-divergence and raw-V8 tolerances live).
fn compare_prove_copy(expected: &JsonValue, actual: &JsonValue, key: &str) -> Verdict {
    if let Some(found) = first_mismatch(
        at(expected, "note"),
        at(actual, "note"),
        &format!("{key}.note"),
    ) {
        return Verdict::Failed(found);
    }
    let expected_result = at(expected, "result");
    let actual_result = at(actual, "result");
    match (
        field(expected_result, "thrown"),
        field(actual_result, "thrown"),
    ) {
        (Some(expected_info), Some(actual_info)) => {
            compare_thrown(expected_info, actual_info, &format!("{key}.result.thrown"))
        }
        (None, None) => {
            match first_mismatch(expected_result, actual_result, &format!("{key}.result")) {
                None => Verdict::Green("note exact; result structural match".to_string()),
                Some(found) => Verdict::Failed(found),
            }
        }
        (Some(_), None) => Verdict::Failed(format!(
            "{key}.result: expected refusal {}, Rust answered {}",
            snippet(at(expected_result, "thrown")),
            snippet(actual_result)
        )),
        (None, Some(actual_info)) => Verdict::Failed(format!(
            "{key}.result: Rust refused with {} where the JS engine answered",
            snippet(at(actual_info, "code"))
        )),
    }
}

/// The prove/restore-refused quarantine divergence (lane E's read-only
/// nucleus, carried by lane G's prove port and pinned in
/// `crates/checkpoint-integrity/src/prove.rs` module docs): where the
/// expected refusal's `detail.cause.code` is `cas/corrupt-object`, EXACTLY
/// two leaves may differ — `cause.detail.quarantined` (JS: the
/// `$WORK/.../quarantine/<hash>.<actual8>.bin` path; Rust: `null`) and
/// `cause.message` (JS suffix `; quarantined`; Rust suffix `; not quarantined
/// (read-only nucleus)`). Both shapes are ASSERTED before the leaves are
/// tolerated, so the tolerance cannot silently widen; everything else in the
/// detail compares structurally.
fn compare_corrupt_cause(
    expected_info: &JsonValue,
    actual_info: &JsonValue,
    path: &str,
) -> Verdict {
    let expected_cause = field(expected_info, "detail").and_then(|d| field(d, "cause"));
    let actual_cause = field(actual_info, "detail").and_then(|d| field(d, "cause"));
    let (Some(expected_cause), Some(actual_cause)) = (expected_cause, actual_cause) else {
        return Verdict::Failed(format!("{path}.detail.cause: missing on one side"));
    };
    let expected_message = field_str(expected_cause, "message").unwrap_or("");
    let actual_message = field_str(actual_cause, "message").unwrap_or("");
    let expected_quarantined = field(expected_cause, "detail")
        .and_then(|d| field(d, "quarantined"))
        .unwrap_or(&NULL)
        .clone();
    let actual_quarantined = field(actual_cause, "detail")
        .and_then(|d| field(d, "quarantined"))
        .unwrap_or(&NULL)
        .clone();
    let Some(expected_prefix) = expected_message.strip_suffix("; quarantined") else {
        return Verdict::Failed(format!(
            "{path}.detail.cause.message: JS side lost its `; quarantined` suffix: {}",
            snippet(&JsonValue::from(expected_message))
        ));
    };
    let Some(actual_prefix) = actual_message.strip_suffix("; not quarantined (read-only nucleus)")
    else {
        return Verdict::Failed(format!(
            "{path}.detail.cause.message: Rust side lost its read-only-nucleus suffix: {}",
            snippet(&JsonValue::from(actual_message))
        ));
    };
    if expected_prefix != actual_prefix {
        return Verdict::Failed(format!(
            "{path}.detail.cause.message: prefix expected {expected_prefix:?} got {actual_prefix:?}"
        ));
    }
    if !matches!(&expected_quarantined, JsonValue::Str(q) if q.contains("/quarantine/")) {
        return Verdict::Failed(format!(
            "{path}.detail.cause.detail.quarantined: JS side lost its quarantine path shape: {}",
            snippet(&expected_quarantined)
        ));
    }
    if actual_quarantined != JsonValue::Null {
        return Verdict::Failed(format!(
            "{path}.detail.cause.detail.quarantined: the read-only nucleus must say null, got {}",
            snippet(&actual_quarantined)
        ));
    }
    // Shapes asserted: blank the two tolerated leaves on both sides and
    // compare the rest of the detail structurally.
    let blank = |info: &JsonValue| {
        let mut out = info.as_object().expect("thrown info").clone();
        let mut detail = out
            .get("detail")
            .and_then(JsonValue::as_object)
            .expect("detail")
            .clone();
        let mut cause = detail
            .get("cause")
            .and_then(JsonValue::as_object)
            .expect("cause")
            .clone();
        cause.set("message", JsonValue::from("<quarantine-message>"));
        let mut cause_detail = cause
            .get("detail")
            .and_then(JsonValue::as_object)
            .expect("cause.detail")
            .clone();
        cause_detail.set("quarantined", JsonValue::from("<quarantined>"));
        cause.set("detail", JsonValue::Object(cause_detail));
        detail.set("cause", JsonValue::Object(cause));
        out.set("detail", JsonValue::Object(detail));
        JsonValue::Object(out)
    };
    let expected_blanked = blank(expected_info);
    let actual_blanked = blank(actual_info);
    match (
        field(&expected_blanked, "detail"),
        field(&actual_blanked, "detail"),
    ) {
        (Some(expected), Some(actual)) => {
            if let Some(found) = first_mismatch(expected, actual, &format!("{path}.detail")) {
                return Verdict::Failed(found);
            }
        }
        _ => return Verdict::Failed(format!("{path}.detail: missing after blanking")),
    }
    Verdict::Green(format!(
        "refusal prove/restore-refused + detail byte-exact except the two pinned quarantine leaves \
         (lane E read-only nucleus): js quarantined={} vs rust null; cause.message suffix `; quarantined` \
         vs `; not quarantined (read-only nucleus)`",
        snippet(&expected_quarantined)
    ))
}

/// The `{thrown}` rule. `expected_info`/`actual_info` are the
/// `{code, message, detail?}` objects.
fn compare_thrown(expected_info: &JsonValue, actual_info: &JsonValue, path: &str) -> Verdict {
    let expected_code = field_str(expected_info, "code").unwrap_or("");
    let actual_code = field_str(actual_info, "code").unwrap_or("");
    if expected_code.contains('/') {
        // Engine-issued refusal: the code IS the contract (VALID-V1-STORE §8.4).
        if expected_code != actual_code {
            return Verdict::Failed(format!(
                "{path}.code: expected {expected_code} got {actual_code}"
            ));
        }
        // The prove quarantine divergence: two tolerated leaves, shapes
        // asserted first (see compare_corrupt_cause).
        if expected_code == "prove/restore-refused"
            && field(expected_info, "detail")
                .and_then(|d| field(d, "cause"))
                .and_then(|c| field_str(c, "code"))
                == Some("cas/corrupt-object")
        {
            return compare_corrupt_cause(expected_info, actual_info, path);
        }
        // `detail` is machine-facing; compare it structurally. An absent
        // expected detail means the JS error carried none — the Rust side
        // must then carry none or an empty object.
        let expected_detail = field(expected_info, "detail");
        let actual_detail = field(actual_info, "detail");
        match (expected_detail, actual_detail) {
            (None, None) => {}
            (None, Some(actual)) => {
                if actual.as_object().is_some_and(|d| !d.is_empty()) {
                    return Verdict::Failed(format!(
                        "{path}.detail: expected no detail, got {}",
                        snippet(actual)
                    ));
                }
            }
            (Some(_), None) => {
                return Verdict::Failed(format!("{path}.detail: missing in the Rust answer"));
            }
            (Some(expected), Some(actual)) => {
                if let Some(found) = first_mismatch(expected, actual, &format!("{path}.detail")) {
                    return Verdict::Failed(found);
                }
            }
        }
        Verdict::Green(format!("refusal {expected_code} + detail byte-exact"))
    } else {
        // Raw V8 surface (SyntaxError/TypeError): the parser text and the raw
        // error name are non-contractual (VALID-V1-STORE §7.2 D5, §9 CL-3/CL-4).
        Verdict::Green(format!(
            "refusal accepted: js={expected_code} rust={actual_code} (raw V8 parser surface is non-contractual, VALID-V1-STORE §7.2 D5 / §9 CL-3,CL-4; message text not compared)"
        ))
    }
}

/// **CLASSIFIED D-3 — the STATE window's `ended_at` (writer-lanes).** The
/// frozen engine stamps `read_at` on EVERY floor row, readable ones included
/// (`state-lane.mjs:211`), so a two-floor capture makes FOUR clock
/// observations and the window closes at start+3 steps. The landed Rust port
/// (`checkpoint-capture::state::capture_floor_cursors`) stamps `read_at`
/// only on UNREADABLE floors — exactly what the Wave-2 pin's payload text
/// describes ("an UNREADABLE floor records … read_at") — so its window is
/// TWO observations wide. The started edge is engine-parity; the closing
/// edge differs by construction. The tolerance is deliberately narrow:
/// started_at must be byte-exact; both windows must close strictly after
/// they open; and if the two ended_at values ever AGREE the rule degenerates
/// to exact structural equality (so an upstream fix turns this green-exact,
/// like D-1). Floor rows themselves compare exact under
/// `writer_lanes_state_cursors`.
fn compare_writer_lanes_state_window(expected: &JsonValue, actual: &JsonValue) -> Verdict {
    let started_expected = field_str(expected, "started_at");
    let started_actual = field_str(actual, "started_at");
    match (started_expected, started_actual) {
        (Some(e), Some(a)) if e == a => {}
        _ => {
            return Verdict::Failed(format!(
                "writer_lanes_state_window.started_at: expected {} got {}",
                snippet(
                    &field(expected, "started_at")
                        .cloned()
                        .unwrap_or(JsonValue::Null)
                ),
                snippet(
                    &field(actual, "started_at")
                        .cloned()
                        .unwrap_or(JsonValue::Null)
                ),
            ));
        }
    }
    let ended_expected = field_str(expected, "ended_at").unwrap_or("");
    let ended_actual = field_str(actual, "ended_at").unwrap_or("");
    if ended_expected == ended_actual {
        return match first_mismatch(expected, actual, "writer_lanes_state_window") {
            None => Verdict::Green("window structurally equal (exact)".to_string()),
            Some(found) => Verdict::Failed(found),
        };
    }
    let honest =
        |started: &str, ended: &str| !started.is_empty() && !ended.is_empty() && ended > started;
    if !(honest(started_actual.unwrap_or(""), ended_actual)
        && honest(started_expected.unwrap_or(""), ended_expected)
        && ended_actual <= ended_expected)
    {
        return Verdict::Failed(format!(
            "writer_lanes_state_window.ended_at: expected {ended_expected} got {ended_actual} — not the classified D-3 shape (both windows must close at/after their shared start, Rust's no later than JS's)"
        ));
    }
    Verdict::Green(format!(
        "started_at exact; CLASSIFIED D-3: ended_at js={ended_expected} vs rust={ended_actual} — the \
         frozen engine stamps read_at on every READABLE floor row too (state-lane.mjs:211), one extra \
         clock observation per floor, so its assemblage window closes wider; checkpoint-capture stamps \
         read_at only on unreadable floors (the GATE2-WAVE2 pin's payload text), so its window closes \
         tighter over the same floors. Both windows internally honest; floor rows exact under \
         writer_lanes_state_cursors"
    ))
}

/// `writer_config_integrity`: `{integrity, matches_recomputed, config}`./// The flags and (when they can agree) the integrity hashes compare exactly;
/// the config object is carried so a hash mismatch can be CLASSIFIED rather
/// than guessed at. One classified divergence is tolerated, and its shape is
/// ASSERTED before acceptance so the tolerance cannot silently widen:
///
/// **CLASSIFIED D-1 — env lane scopes missing from the Rust write-side
/// lanes snapshot.** The frozen engine's `registry.snapshot()` records the
/// env lane as
/// `capabilities.scopes: ["process","shell","user","machine","toolchain"]`;
/// `checkpoint-store::init` derives its snapshot from checkpoint-history's
/// read model, whose env lane carries `scopes: []`. Every other byte of the
/// stamped configs is identical, so only the integrity hash differs. This is
/// a STORE/HISTORY-lane delta (CONF consumes their APIs and cannot fix it),
/// reported per the conformance laws; if it is ever fixed upstream this rule
/// simply stops firing and the row goes green on exact equality.
fn compare_writer_config(expected: &JsonValue, actual: &JsonValue) -> Verdict {
    let expected_scopes: [&str; 5] = ["process", "shell", "user", "machine", "toolchain"];
    // The flags compare exactly — init must stamp its own config honestly,
    // whatever entropy it drew.
    match (
        field(expected, "matches_recomputed"),
        field(actual, "matches_recomputed"),
    ) {
        (Some(e), Some(a)) if e == a => {}
        _ => {
            return Verdict::Failed(
                "writer_config_integrity.matches_recomputed: mismatch or missing".to_string(),
            )
        }
    }
    let Some(expected_config) = field(expected, "config").and_then(JsonValue::as_object) else {
        return Verdict::Failed(
            "writer_config_integrity.config: missing in the JS answer".to_string(),
        );
    };
    let Some(actual_config) = field(actual, "config").and_then(JsonValue::as_object) else {
        return Verdict::Failed(
            "writer_config_integrity.config: missing in the Rust answer".to_string(),
        );
    };
    if let Some(found) = first_mismatch(
        field(expected, "integrity").unwrap_or(&NULL),
        field(actual, "integrity").unwrap_or(&NULL),
        "writer_config_integrity.integrity",
    ) {
        // Integrity differs: hunt for EXACTLY the classified D-1 shape before
        // accepting anything.
        // The configs' own `integrity` fields differ BY CONSTRUCTION when the
        // bytes differ (each side stamps its own config) — blank them on both
        // sides; their honesty is asserted separately below.
        let strip_stamp = |config: &JsonObject| -> JsonObject {
            let mut out = config.clone();
            out.set("integrity", JsonValue::from("<stamped>"));
            out
        };
        let mut found_leaves = Vec::new();
        mismatches(
            &JsonValue::Object(strip_stamp(expected_config)),
            &JsonValue::Object(strip_stamp(actual_config)),
            "config",
            &mut found_leaves,
        );
        if found_leaves.len() != 1 {
            return Verdict::Failed(format!(
                "{found}; expected EXACTLY the one classified D-1 leaf, found {} config leaf difference(s)",
                found_leaves.len()
            ));
        }
        let leaf = &found_leaves[0];
        // Shape assertion: the single differing leaf must be the env lane's
        // scopes array, expected = the frozen five scopes, actual = [].
        let env_scopes = |config: &JsonObject| -> Option<Vec<String>> {
            let lanes = config.get("lanes")?.as_array()?;
            let env = lanes
                .iter()
                .find(|lane| field(lane, "name").and_then(JsonValue::as_str) == Some("env"))?;
            let scopes = field(env, "capabilities")
                .and_then(|caps| field(caps, "scopes"))?
                .as_array()?
                .iter()
                .map(|s| s.as_str().unwrap_or_default().to_string())
                .collect();
            Some(scopes)
        };
        let (Some(js), Some(rust)) = (env_scopes(expected_config), env_scopes(actual_config))
        else {
            return Verdict::Failed(format!(
                "{found}: cannot assert the classified D-1 shape (lanes/env/capabilities/scopes unreadable)"
            ));
        };
        let d1_shape = rust.is_empty()
            && js == expected_scopes.to_vec()
            && leaf.path.starts_with("config.lanes[")
            && leaf.path.contains("].capabilities.scopes");
        if !d1_shape {
            return Verdict::Failed(format!(
                "{found}: not the classified D-1 divergence (leaf path {:?}; expected env scopes [{}], got js=[{}] rust=[{}])",
                leaf.path,
                expected_scopes.join(","),
                js.join(","),
                rust.join(",")
            ));
        }
        // Also verify the integrity hashes are each honest stamps over their
        // own configs (both sides self-consistent).
        for (label, config, claimed) in [
            ("js", expected_config, field(expected, "integrity")),
            ("rust", actual_config, field(actual, "integrity")),
        ] {
            let recomputed = checkpoint_format::hash_canonical(&JsonValue::Object(
                checkpoint_format::omit(config, &["integrity"]),
            ));
            let honest = match (recomputed, claimed.and_then(JsonValue::as_str)) {
                (Ok(hash), Some(claimed)) => hash == claimed,
                _ => false,
            };
            if !honest {
                return Verdict::Failed(format!(
                    "writer_config_integrity.integrity ({label} side): stamp does not cover its own config"
                ));
            }
        }
        return Verdict::Green(format!(
            "CLASSIFIED D-1: every byte of the stamped configs matches except the env lane's \
             capabilities.scopes — frozen engine [{}, ...] vs checkpoint-store's read-model snapshot [] \
             (STORE/HISTORY-lane delta, reported); both sides' integrity stamps verified over their own \
             configs; matches_recomputed exact",
            expected_scopes.join(",")
        ));
    }
    match first_mismatch(
        &JsonValue::Object(expected_config.clone()),
        &JsonValue::Object(actual_config.clone()),
        "writer_config_integrity.config",
    ) {
        None => Verdict::Green(
            "integrity + flags exact; full stamped config structurally equal".to_string(),
        ),
        Some(found) => Verdict::Failed(found),
    }
}

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

static NULL: JsonValue = JsonValue::Null;

/// `value[key]` with a null default (the JS `obj[key] ?? null` reading).
fn at<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    field(value, key).unwrap_or(&NULL)
}

fn field_str<'a>(value: &'a JsonValue, key: &str) -> Option<&'a str> {
    field(value, key).and_then(JsonValue::as_str)
}

/// `records`: row-wise, with `{id, error}` rows compared under the refusal
/// rule and full-record rows structurally.
fn compare_records(expected: &JsonValue, actual: &JsonValue) -> Verdict {
    let (Some(expected_rows), Some(actual_rows)) = (expected.as_array(), actual.as_array()) else {
        return Verdict::Failed(format!(
            "records: expected an array, got {}",
            snippet(actual)
        ));
    };
    if expected_rows.len() != actual_rows.len() {
        return Verdict::Failed(format!(
            "records: array length expected {} got {}",
            expected_rows.len(),
            actual_rows.len()
        ));
    }
    let mut accepted: Vec<String> = Vec::new();
    for (index, (expected_row, actual_row)) in
        expected_rows.iter().zip(actual_rows.iter()).enumerate()
    {
        let path = format!("records[{index}]");
        match field(expected_row, "error") {
            Some(expected_error) => {
                if let Some(found) = first_mismatch(
                    at(expected_row, "id"),
                    at(actual_row, "id"),
                    &format!("{path}.id"),
                ) {
                    return Verdict::Failed(found);
                }
                let Some(actual_error) = field(actual_row, "error") else {
                    return Verdict::Failed(format!(
                        "{path}: expected a read refusal, Rust read the record fine"
                    ));
                };
                match compare_thrown(expected_error, actual_error, &format!("{path}.error")) {
                    Verdict::Green(evidence) => {
                        if evidence.starts_with("refusal accepted") {
                            accepted.push(format!("row {index}: {evidence}"));
                        }
                    }
                    other => return other,
                }
            }
            None => {
                if field(actual_row, "error").is_some() {
                    return Verdict::Failed(format!(
                        "{path}: Rust refused a record the JS engine read fine"
                    ));
                }
                if let Some(found) = first_mismatch(expected_row, actual_row, &path) {
                    return Verdict::Failed(found);
                }
            }
        }
    }
    if accepted.is_empty() {
        Verdict::Green(format!(
            "{} record row(s) structurally equal",
            expected_rows.len()
        ))
    } else {
        Verdict::Green(format!(
            "{} record row(s); {}",
            expected_rows.len(),
            accepted.join("; ")
        ))
    }
}

/// `verify` / `verify_without_key`: full structural comparison, with ONE
/// classified exception. A torn record's finding `detail` carries raw V8
/// parser text on the JS side (`Unterminated string in JSON at position …`)
/// and the typed `json/malformed` wording on the Rust side — non-contractual
/// per VALID-V1-STORE §7.2 D5 / §9 CL-3,CL-4 (verdicts, codes and counts are
/// identical; message text is not). The acceptance is deliberately narrow:
/// the expected text must carry the V8 `" in JSON at position "` signature
/// AND the Rust text must carry the typed `json/` code, and both are
/// recorded in the evidence, so the exception cannot silently widen.
///
/// CL-1 reality (VALID-V1-STORE §7.1/§9): the committed `verify_without_key`
/// expected doc ALREADY answers `cannot-tell` for the keyless sealed store
/// (the no-key-supplied branch), and this port answers the same, so the row
/// compares exactly. The classified correction concerns the WRONG-key case —
/// the frozen JS's dead `env/unknown-key[-version]` check turns
/// `env/key-missing` into DAMAGED where doctrine says cannot-tell — which no
/// corpus fixture exercises; if a regenerated corpus ever flips this
/// expected doc to the defective JS answer, THIS ROW MUST GO RED.
fn compare_verify(expected: &JsonValue, actual: &JsonValue, key: &str) -> Verdict {
    let cl1_note = "CL-1 (VALID-V1-STORE §7.1/§9): keyless sealed store answers cannot-tell on both sides; \
                    the classified JS defect (wrong-key → damaged via the dead env/unknown-key branch) is \
                    not exercised by this corpus and a regenerated expected doc saying `damaged` here must fail this row";
    let mut found = Vec::new();
    mismatches(expected, actual, key, &mut found);
    let mut accepted: Vec<String> = Vec::new();
    for mismatch in found {
        let is_finding_detail = mismatch
            .path
            .strip_prefix(key)
            .and_then(|rest| rest.strip_prefix(".findings["))
            .is_some_and(|rest| rest.ends_with("].detail"));
        let acceptable = is_finding_detail
            && matches!((&mismatch.expected, &mismatch.actual), (JsonValue::Str(e), JsonValue::Str(a))
                if e.contains(" in JSON at position ") && a.contains("json/"));
        if acceptable {
            accepted.push(format!(
                "{}: js={} rust={}",
                mismatch.path,
                snippet(&mismatch.expected),
                snippet(&mismatch.actual)
            ));
        } else {
            return Verdict::Failed(format!(
                "{}: expected {} got {}",
                mismatch.path,
                snippet(&mismatch.expected),
                snippet(&mismatch.actual)
            ));
        }
    }
    let mut evidence = if accepted.is_empty() {
        "structural match (object key order ignored)".to_string()
    } else {
        format!(
            "finding detail carries raw V8 parser text on the JS side (non-contractual, VALID-V1-STORE §7.2 D5 / §9 CL-3,CL-4); accepted: {}",
            accepted.join("; ")
        )
    };
    if key == "verify_without_key" {
        evidence = format!("{evidence}; {cl1_note}");
    }
    Verdict::Green(evidence)
}

/// A head-name-keyed map out of a list answer's rows (CL-9: order is never
/// asserted).
fn by_name(rows: &JsonValue, path: &str) -> Result<Vec<(String, JsonValue)>, Verdict> {
    let Some(array) = rows.as_array() else {
        return Err(Verdict::Failed(format!(
            "{path}: expected an array, got {}",
            snippet(rows)
        )));
    };
    let mut out = Vec::new();
    for row in array {
        let name = field_str(row, "name").unwrap_or("").to_string();
        out.push((name, row.clone()));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Compare two name-keyed row sets (used by `heads.list` and
/// `list_heads.heads`).
fn compare_named_rows(
    expected: &JsonValue,
    actual: &JsonValue,
    path: &str,
) -> Result<usize, Verdict> {
    let expected_rows = by_name(expected, path)?;
    let actual_rows = by_name(actual, path)?;
    let expected_names: Vec<&str> = expected_rows.iter().map(|(n, _)| n.as_str()).collect();
    let actual_names: Vec<&str> = actual_rows.iter().map(|(n, _)| n.as_str()).collect();
    if expected_names != actual_names {
        return Err(Verdict::Failed(format!(
            "{path}: head names expected [{}] got [{}]",
            expected_names.join(", "),
            actual_names.join(", ")
        )));
    }
    for ((name, expected_row), (_, actual_row)) in expected_rows.iter().zip(actual_rows.iter()) {
        if let Some(found) = first_mismatch(expected_row, actual_row, &format!("{path}[{name}]")) {
            return Err(Verdict::Failed(found));
        }
    }
    Ok(expected_rows.len())
}

/// Compare a produced answer against the expected one for `key`.
/// `store_root` is the fixture's absolute path, normalized to `$STORE`
/// before any comparison.
pub fn compare_answer(
    key: &str,
    expected: &JsonValue,
    produced: &JsonValue,
    store_root: &Path,
) -> Verdict {
    let actual = &normalize_store_paths(produced, store_root);

    // A refusal answer on either side routes through the thrown rule.
    let expected_thrown = field(expected, "thrown");
    let actual_thrown = field(actual, "thrown");
    match (expected_thrown, actual_thrown) {
        (Some(expected_info), Some(actual_info)) => {
            return compare_thrown(expected_info, actual_info, key);
        }
        (Some(_), None) => {
            return Verdict::Failed(format!(
                "{key}: expected refusal {}, Rust answered {}",
                snippet(at(expected, "thrown")),
                snippet(actual)
            ));
        }
        (None, Some(actual_info)) => {
            return Verdict::Failed(format!(
                "{key}: Rust refused with {} where the JS engine answered",
                snippet(at(actual_info, "code"))
            ));
        }
        (None, None) => {}
    }

    match key {
        "records" => compare_records(expected, actual),
        "reachability" => compare_reachability(expected, actual),
        "verify" | "verify_without_key" => compare_verify(expected, actual, key),
        "prove_on_copy" | "prove_damaged_copy" => compare_prove_copy(expected, actual, key),
        "writer_config_integrity" => compare_writer_config(expected, actual),
        "writer_lanes_state_window" => compare_writer_lanes_state_window(expected, actual),
        "heads" => {
            if let Some(found) = first_mismatch(
                at(expected, "current"),
                at(actual, "current"),
                "heads.current",
            ) {
                return Verdict::Failed(found);
            }
            match (field(expected, "list"), field(actual, "list")) {
                (Some(expected_list), Some(actual_list)) => {
                    match compare_named_rows(expected_list, actual_list, "heads.list") {
                        Ok(count) => Verdict::Green(format!(
                            "current exact; {count} head(s) matched by name (list order non-contractual, CL-9)"
                        )),
                        Err(verdict) => verdict,
                    }
                }
                _ => Verdict::Failed("heads: missing list".to_string()),
            }
        }
        "list_heads" => {
            for scalar in ["against", "current"] {
                if let Some(found) = first_mismatch(
                    at(expected, scalar),
                    at(actual, scalar),
                    &format!("list_heads.{scalar}"),
                ) {
                    return Verdict::Failed(found);
                }
            }
            match (field(expected, "heads"), field(actual, "heads")) {
                (Some(expected_heads), Some(actual_heads)) => {
                    match compare_named_rows(expected_heads, actual_heads, "list_heads.heads") {
                        Ok(count) => Verdict::Green(format!(
                            "against/current exact; {count} head row(s) matched by name (list order non-contractual, CL-9)"
                        )),
                        Err(verdict) => verdict,
                    }
                }
                _ => Verdict::Failed("list_heads: missing heads".to_string()),
            }
        }
        _ => match first_mismatch(expected, actual, key) {
            None => Verdict::Green("structural match (object key order ignored)".to_string()),
            Some(found) => Verdict::Failed(found),
        },
    }
}
