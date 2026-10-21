use checkpoint_capture::IgnoreSet;
use checkpoint_format::{error, JsonObject, JsonValue};

#[derive(Clone, Copy)]
pub(crate) enum IgnoreContext {
    Load,
    Take,
}

impl IgnoreContext {
    fn code(self, suffix: &'static str) -> &'static str {
        match (self, suffix) {
            (Self::Load, "bad-payload") => "load/bad-payload",
            (Self::Load, _) => "load/no-ignore-set",
            (Self::Take, "bad-payload") => "take/bad-payload",
            (Self::Take, _) => "take/no-ignore-set",
        }
    }
}

/// Decode the capture-owned `{source, patterns}` shape while retaining each
/// verb's frozen refusal namespace.
pub(crate) fn ignore_set(
    payload: &JsonValue,
    context: IgnoreContext,
) -> Result<IgnoreSet, checkpoint_format::CheckpointError> {
    let Some(object) = payload.as_object() else {
        return Err(error::refusal(
            context.code("bad-payload"),
            "files lane payload is not an object",
            JsonObject::new(),
        ));
    };
    let Some(JsonValue::Object(ignore)) = object.get("ignore") else {
        return Err(error::refusal(
            context.code("no-ignore-set"),
            "files lane carries no ignore set",
            JsonObject::new(),
        ));
    };
    let source = ignore
        .get("source")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    let Some(JsonValue::Array(rows)) = ignore.get("patterns") else {
        return Err(error::refusal(
            context.code("no-ignore-set"),
            "ignore set carries no patterns array",
            JsonObject::new(),
        ));
    };
    let patterns = rows
        .iter()
        .filter_map(JsonValue::as_str)
        .map(str::to_string)
        .collect();
    Ok(IgnoreSet::explicit(source, patterns))
}
