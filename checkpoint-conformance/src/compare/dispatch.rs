use std::path::Path;

use checkpoint_format::value::JsonValue;

use super::records::{at, compare_named_rows, compare_records, compare_verify, field};
use super::special::{
    compare_prove_copy, compare_reachability, compare_thrown, compare_writer_config,
    compare_writer_lanes_state_window,
};
use super::structural::{first_mismatch, normalize_store_paths, snippet};
use super::Verdict;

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
