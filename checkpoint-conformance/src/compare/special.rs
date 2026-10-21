use checkpoint_format::value::{JsonObject, JsonValue};

use super::records::{at, field, field_str, NULL};
use super::structural::{first_mismatch, looks_like_errno, mismatches, snippet};
use super::Verdict;

/// Compare reachability while classifying raw runtime parser text.
pub(super) fn compare_reachability(expected: &JsonValue, actual: &JsonValue) -> Verdict {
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
pub(super) fn compare_prove_copy(expected: &JsonValue, actual: &JsonValue, key: &str) -> Verdict {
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
pub(super) fn compare_corrupt_cause(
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
    let Some(actual_prefix) =
        actual_message.strip_suffix("; not quarantined (this was a read-only check)")
    else {
        return Verdict::Failed(format!(
            "{path}.detail.cause.message: Rust side lost its read-only-check suffix: {}",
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
         vs `; not quarantined (this was a read-only check)`",
        snippet(&expected_quarantined)
    ))
}

/// The `{thrown}` rule. `expected_info`/`actual_info` are the
/// `{code, message, detail?}` objects.
pub(super) fn compare_thrown(
    expected_info: &JsonValue,
    actual_info: &JsonValue,
    path: &str,
) -> Verdict {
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
pub(super) fn compare_writer_lanes_state_window(
    expected: &JsonValue,
    actual: &JsonValue,
) -> Verdict {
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
pub(super) fn compare_writer_config(expected: &JsonValue, actual: &JsonValue) -> Verdict {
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
