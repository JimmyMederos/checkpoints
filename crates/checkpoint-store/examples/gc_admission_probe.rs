//! Manual admission experiment: call the public GC library exactly once.
//!
//! Usage is deliberately fixed:
//! gc_admission_probe --store ABSOLUTE_PATH --project conformance/project
//!
//! This example does not prepare fixtures, change permissions/configuration,
//! set a clock, invoke a shell, or fall back to another implementation. Its
//! only store effects are those of the real, consented public GC call. The
//! supervising harness owns identity changes, the clock and natural outcomes.
//! Keep this example compatible with the exact legacy source overlay too.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use checkpoint_format::error::refusal;
use checkpoint_format::{stringify_api_json, CheckpointError, JsonObject, JsonValue};
use checkpoint_store::{garbage_collect, GcRequest};

const PROJECT: &str = "conformance/project";
const API: &str = "checkpoint_store::garbage_collect";

fn root_from_args(args: &[OsString]) -> Result<PathBuf, CheckpointError> {
    let usage = || {
        refusal(
            "probe/usage",
            "expected exactly --store ABSOLUTE_PATH --project conformance/project",
            JsonObject::new(),
        )
    };
    if args.len() != 4 || args[0] != "--store" || args[2] != "--project" || args[3] != PROJECT {
        return Err(usage());
    }
    let root = PathBuf::from(&args[1]);
    if !root.is_absolute() {
        return Err(usage());
    }
    Ok(root)
}

fn envelope(invoked: bool) -> JsonObject {
    JsonObject::from([
        ("api", JsonValue::from(API)),
        ("invoked", JsonValue::Bool(invoked)),
        ("consented", JsonValue::Bool(invoked)),
        ("project_id", JsonValue::from(PROJECT)),
    ])
}

fn error_payload(error: CheckpointError, invoked: bool) -> JsonObject {
    let mut payload = envelope(invoked);
    payload.set("ok", JsonValue::Bool(false));
    payload.set("kind", JsonValue::from(error.kind.js_class_name()));
    payload.set("code", JsonValue::from(error.code));
    payload.set("message", JsonValue::from(error.message));
    payload.set("detail", JsonValue::Object(error.detail));
    payload
}

/// A serialization/transport failure has its own non-GC status. Never replace
/// the library verdict with a fallback collection or manufacture a GC answer.
fn emit(payload: JsonObject, status: u8) -> ExitCode {
    let text = match stringify_api_json(&JsonValue::Object(payload)) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("probe/output-serialization: {error}");
            return ExitCode::from(3);
        }
    };
    let mut stdout = io::stdout().lock();
    if let Err(error) = writeln!(stdout, "{text}") {
        eprintln!("probe/output-write: {error}");
        return ExitCode::from(3);
    }
    if let Err(error) = stdout.flush() {
        eprintln!("probe/output-flush: {error}");
        return ExitCode::from(3);
    }
    ExitCode::from(status)
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let root = match root_from_args(&args) {
        Ok(root) => root,
        Err(error) => return emit(error_payload(error, false), 2),
    };
    match garbage_collect(GcRequest {
        root,
        consented: true,
        project_id: Some(PROJECT.to_owned()),
    }) {
        Ok(outcome) => {
            let mut payload = envelope(true);
            payload.set("ok", JsonValue::Bool(true));
            payload.set("outcome", JsonValue::Object(outcome.payload));
            emit(payload, 0)
        }
        Err(error) => emit(error_payload(error, true), 1),
    }
}
