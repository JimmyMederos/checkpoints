//! Stable handle-relative content measurement.

use checkpoint_format::JsonValue;

/// Why measuring one target failed. Only CONTENT uncertainty may become a
/// divergent overwrite; structural failures refuse the write outright.
#[derive(Debug, Clone)]
pub enum MeasurementFailure {
    Content(checkpoint_format::CheckpointError),
    Structural(checkpoint_format::CheckpointError),
    /// The leaf VANISHED between lstat and open, confirmed by
    /// re-observation: nothing is at risk and there is nothing to write
    /// over — the entry is a FreshCreate (frozen verdict.state === "gone"
    /// parity; Wave 2 reclassifies immediately before execution).
    Vanished,
}

/// THE STABLE-OBSERVATION PRIMITIVE (re-review #4): digest one regular
/// file, and on ANY failure RE-OBSERVE through the handle before deciding
/// what the failure was. A parent swapped to a symlink between the initial
/// lstat and the open surfaces as fs/type-mismatch during hashing — that
/// is STRUCTURAL. A leaf removed before its open surfaces as Ok(None)
/// from hash_file_streaming (checkpoint-fs rooted.rs:817) — that is
/// VANISHED, never a manufactured budget error and never writable-content
/// uncertainty. Only a still-regular file at the same relative path keeps
/// the content verdict.
pub fn measure_content(
    rooted: &checkpoint_fs::PlatformRootedDir,
    path: &str,
    expected_digest: &str,
) -> Result<bool, MeasurementFailure> {
    use checkpoint_fs::backend::EntryKind;
    let outcome =
        rooted.hash_file_streaming(path, checkpoint_fs::budget::ByteBudget::FILES_CONTENT);
    match outcome {
        Ok(Some((_, hex))) => Ok(hex.eq_ignore_ascii_case(expected_digest)),
        // THE LAW IS "ON ANY FAILURE RE-OBSERVE" — including Ok(None):
        // per checkpoint-fs it means absent/vanished before opening, so
        // routing it into Content here would bypass re-observation and
        // fabricate bytes-at-risk from stale metadata (re-review #5).
        Ok(None) | Err(_) => match rooted.metadata(path) {
            // Confirmed gone under this relative path: a FreshCreate,
            // not content loss, not a refusal.
            Ok(None) => Err(MeasurementFailure::Vanished),
            // Still a regular file: the loss is in its bytes, not in the
            // path's shape — genuine content uncertainty (the original
            // error carried through verbatim when there was one).
            Ok(Some(meta)) if meta.kind == EntryKind::File => {
                Err(MeasurementFailure::Content(
                    outcome.err().unwrap_or_else(|| {
                        checkpoint_format::error::refusal(
                            "restore/content-unmeasurable",
                            "no content could be read for an observed regular file",
                            checkpoint_format::JsonObject::from([(
                                "path",
                                JsonValue::from(path),
                            )]),
                        )
                    }),
                ))
            }
            // Symlink / directory / refused: the PATH went structural.
            // Rooted execution would refuse here.
            Ok(Some(_)) => Err(MeasurementFailure::Structural(
                outcome.err().unwrap_or_else(|| {
                    checkpoint_format::error::refusal(
                        "fs/type-mismatch",
                        format!(
                            "{path:?} changed shape between observation and measurement; rooted execution refuses to write through an unstable path"
                        ),
                        checkpoint_format::JsonObject::from([("path", JsonValue::from(path))]),
                    )
                }),
            )),
            Err(e2) => Err(MeasurementFailure::Structural(e2)),
        },
    }
}
