use crate::{stringify_json, CheckpointError, JsonValue};

/// Fixed point of the serialized byte length of a JSON value containing its
/// own length. Four rounds is the frozen backstop; real payloads settle in
/// two.
pub fn exact_bytes(build: impl Fn(i64) -> JsonValue) -> Result<i64, CheckpointError> {
    let mut guess = 0;
    for _ in 0..4 {
        let size = stringify_json(&build(guess))?.len() as i64;
        if size == guess {
            return Ok(guess);
        }
        guess = size;
    }
    Ok(guess)
}
