//! Private `gc` argv and presentation adapter.

use std::io::Write;

use checkpoint_store::{garbage_collect, GcRequest};
use checkpoint_verbs::restore_guard::RestoreGuard;

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::store::CliError;

/// `gc`: report unless `--yes` is truthy; the engine owns every
/// reachability, receipt, locking, deletion, recovery, and rendering fact.
pub(crate) fn cmd_gc(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let opened = crate::store::resolve_store(parsed)?;
    let consented = parsed.flag_bool("yes");
    // A restore that has begun is not in its record yet, so only its guard says
    // which head and files it still needs.
    let _no_restore = if consented {
        Some(RestoreGuard::acquire_shared(&opened.root)?)
    } else {
        None
    };
    let outcome = garbage_collect(GcRequest {
        root: opened.root,
        consented,
        project_id: parsed.flag("project").map(str::to_string),
    })?;
    emit(
        parsed,
        &checkpoint_format::JsonValue::Object(outcome.payload),
        &outcome.lines,
        stdout,
    )?;
    Ok(0)
}
