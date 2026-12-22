//! Validation for optional widened recovery spellings recorded alongside
//! `intent.lineage.scope`.

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::ntfs::fold_for_ntfs;

use super::VERB_TAKE;

/// `intent.lineage.current_ignore`; a record without it named nothing.
pub(super) fn parse_current_ignore(obj: &JsonObject) -> Result<Vec<String>, String> {
    let Some(value) = obj.get("current_ignore") else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .map(|row| row.as_str().map(str::to_string))
                .collect()
        })
        .ok_or_else(|| "intent.lineage.current_ignore is not an array of strings".to_string())
}

pub(super) fn parse_resolved_scope(
    obj: &JsonObject,
    scope: Option<&[String]>,
    verb: &str,
) -> Result<Option<Vec<String>>, String> {
    let Some(value) = obj.get("resolved_scope") else {
        return Ok(None);
    };
    if matches!(value, JsonValue::Null) {
        return Ok(None);
    }
    if verb == VERB_TAKE {
        return Err("intent.lineage.resolved_scope is not valid for take".to_string());
    }
    let Some(base) = scope else {
        return Err("intent.lineage.resolved_scope requires intent.lineage.scope".to_string());
    };
    let rows = value
        .as_array()
        .ok_or_else(|| "intent.lineage.resolved_scope is not an array".to_string())?;
    let paths = rows
        .iter()
        .map(|row| {
            row.as_str()
                .map(str::to_string)
                .ok_or_else(|| "intent.lineage.resolved_scope holds a non-string".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let normalized = checkpoint_history::normalize_scope_selectors(Some(value.clone()))
        .map_err(|error| format!("intent.lineage.resolved_scope is invalid: {error}"))?;
    if normalized.as_ref() != Some(&paths) {
        return Err("intent.lineage.resolved_scope is not normalized".to_string());
    }
    let folded_base: Vec<String> = base.iter().map(|path| fold_for_ntfs(path)).collect();
    let folded_paths: Vec<String> = paths.iter().map(|path| fold_for_ntfs(path)).collect();
    if !folded_paths.iter().all(|path| folded_base.contains(path))
        || !folded_base.iter().all(|path| folded_paths.contains(path))
    {
        return Err(
            "intent.lineage.resolved_scope does not match intent.lineage.scope".to_string(),
        );
    }
    Ok(Some(paths))
}
