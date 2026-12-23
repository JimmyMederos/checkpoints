//! Private `gc` argv and presentation adapter.

use std::cell::RefCell;
use std::io::Write;
use std::path::Path;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_store::{garbage_collect_with, GcRequest, Workspaces};
use checkpoint_verbs::restore_guard::RestoreGuard;
use checkpoint_workspace::reclaim::keep_command;
use checkpoint_workspace::registry::{Expiring, Registry};

use crate::args::ParsedArgs;
use crate::emit::emit;
use crate::store::{now_ms, CliError};
use crate::ws_registry_verbs::public_record;

/// `gc`: report unless `--yes` is truthy; the engine owns every
/// reachability, receipt, locking, deletion, recovery, and rendering fact, and the
/// registry says which worktrees are past their time, and which workspaces are not
/// reclaimed.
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
    let registry = Registry::open(&opened.root);
    let found = RefCell::new(Vec::new());
    let ask = |now| {
        let all = registry.expiring(now)?;
        let expired = all.iter().map(|gone| gone.heads.clone()).collect();
        found.replace(all);
        Ok(Workspaces {
            expired,
            not_reclaimed: registry.not_reclaimed()?,
        })
    };
    let request = GcRequest {
        root: opened.root.clone(),
        consented,
        project_id: parsed.flag("project").map(str::to_string),
    };
    let mut outcome = garbage_collect_with(request, &ask)?;
    if consented {
        registry.drop_expired(now_ms())?;
    }
    // What is said is what is done: something else can need one of them.
    let which = if consented { "closed" } else { "will_close" };
    let closed = names(&outcome.payload, which);
    let mut gone = found.into_inner();
    gone.iter_mut()
        .for_each(|gone| gone.heads.retain(|head| closed.contains(head)));
    gone.retain(|gone| !gone.heads.is_empty());
    let rows = gone.iter().map(row).collect();
    outcome
        .payload
        .set("removed_worktrees", JsonValue::Array(rows));
    if !gone.is_empty() {
        let at = usize::from(!consented);
        let said = said(&opened.root, &gone, consented);
        outcome.lines.splice(at..at, said);
    }
    emit(
        parsed,
        &JsonValue::Object(outcome.payload),
        &outcome.lines,
        stdout,
    )?;
    Ok(0)
}

/// The names in the list `which` of the payload's `rescue_heads`.
fn names(payload: &JsonObject, which: &str) -> Vec<String> {
    let heads = payload.get("rescue_heads").and_then(JsonValue::as_object);
    let rows = heads.and_then(|heads| heads.get(which)?.as_array());
    let rows = rows.into_iter().flatten().filter_map(JsonValue::as_object);
    rows.filter_map(|row| Some(row.get("name")?.as_str()?.to_owned()))
        .collect()
}

fn row(gone: &Expiring) -> JsonValue {
    let (id, at) = gone.last_save.clone().unwrap_or_default();
    let heads = gone.heads.iter().map(|head| JsonValue::from(head.as_str()));
    JsonValue::Object(JsonObject::from([
        ("workspace", JsonValue::Object(public_record(&gone.record))),
        ("checkpoint", JsonValue::from(id)),
        ("last_save_at", JsonValue::from(at)),
        ("heads", JsonValue::Array(heads.collect())),
    ]))
}

/// What is said of the worktrees `gone`: before it is done, how to keep each.
fn said(store: &Path, gone: &[Expiring], consented: bool) -> Vec<String> {
    let does = match consented {
        true => "LET GO of",
        false => "`ckpt gc --yes` would let go of",
    };
    let count = gone.len();
    let mut lines = vec![format!(
        "{does} the saves of {count} worktree(s) that Git removed long ago:"
    )];
    for gone in gone {
        let day = |at: Option<&str>| at.and_then(|at| at.get(..10)).unwrap_or("?").to_owned();
        let worktree = gone.record.worktree.as_ref();
        let (id, at) = gone.last_save.clone().unwrap_or_default();
        lines.push(format!(
            "  {} (branch {}), removed {}, last saved {}",
            gone.record.path,
            worktree.and_then(|w| w.branch.as_deref()).unwrap_or("?"),
            day(worktree.and_then(|w| w.removed_at.as_deref())),
            day(Some(&at))
        ));
        if !consented {
            lines.push(format!("      {} keeps them", keep_command(store, &id)));
        }
    }
    let set = "`ckpt protect --keep-removed <days|never>`";
    lines.push(format!(
        "  {set} says how long they are kept; undo history can need their files longer"
    ));
    lines
}
