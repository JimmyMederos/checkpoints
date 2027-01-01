//! Opt-in, project-scoped records around a single trusted operation.
//! The store owns bytes. The separately published receipt owns the pairing.
mod capture;
mod history;
mod hook;
mod review;
mod vault;

use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_format::{JsonObject, JsonValue as Value};

use crate::args::{FlagValue, ParsedArgs};
use crate::emit::emit;
use crate::store::CliError;
use history::History;
pub(crate) use history::Recording;
use vault::Vault;

fn fail(code: &'static str, message: impl Into<String>) -> CliError {
    checkpoint_format::error::refusal(code, message, JsonObject::new()).into()
}

fn usage() -> CliError {
    fail("cli/usage", "Check the arguments with ckpt action --help. Put command arguments or exact paths after --.")
}

fn text(path: &Path) -> Result<&str, CliError> {
    path.to_str()
        .ok_or_else(|| fail("action/path", "Action paths must be UTF-8."))
}

pub(crate) fn root_path(p: &ParsedArgs, offline: bool) -> Result<PathBuf, CliError> {
    let path = p.flag("root").unwrap_or(".");
    if path.is_empty() {
        return Err(usage());
    }
    let absolute = std::path::absolute(path)?;
    let path = match checkpoint_fs::ntfs::real_path(&absolute) {
        Ok(real) if real == absolute => real,
        Err(e)
            if offline
                && e.kind() == std::io::ErrorKind::NotFound
                && !absolute
                    .components()
                    .any(|c| c == std::path::Component::ParentDir) =>
        {
            // Match the key used by a live root, including completion with a trailing slash.
            absolute.components().collect()
        }
        _ => {
            return Err(fail(
                "action/root",
                "Use the real, absolute project path without symlinks or .. components.",
            ))
        }
    };
    text(&path)?;
    Ok(path)
}

pub(crate) use vault::{
    receipt_count, saved_roots, FILE as RECEIPT_FILE, HISTORIES, MAX as RECEIPT_LIMIT,
};

pub(crate) fn for_session(root: &Path, session: &str) -> Result<JsonObject, CliError> {
    let vault = match Vault::open(root, false) {
        Err(e) if e.checkpoint().is_some_and(|e| e.code == "action/missing") => {
            return Ok(JsonObject::from([
                ("linked", 0.into()),
                ("pending", 0.into()),
                ("before_only", 0.into()),
                ("recent", Value::Array(Vec::new())),
            ]))
        }
        other => other?,
    };
    Ok(History::read(&vault, root)?.for_session(session))
}

// Never create a lock file, vault or project during search. Keep the
// existing vault lock and its directory authority through the visit.
pub(crate) fn visit_saves(
    root: &Path,
    mut visit: impl FnMut(&checkpoint_history::StoreReader, &str, &str, &str) -> bool,
) -> Result<(), CliError> {
    let vault = match Vault::open(root, false) {
        Err(e) if e.checkpoint().is_some_and(|e| e.code == "action/missing") => return Ok(()),
        other => other?,
    };
    let log = History::read(&vault, root)?;
    let reader = vault.reader()?;
    let mut seen = std::collections::BTreeSet::new();
    // A selected version must never come from an ambiguous receipt.
    for row in &log.actions {
        if row.id.len() != 24
            || !row.id.bytes().all(|b| b.is_ascii_hexdigit())
            || !seen.insert(&row.id)
        {
            return Err(fail("action/receipt", "invalid action identity"));
        }
    }
    for row in log.actions.iter().rev() {
        if let Ok(after) = row.after() {
            if !visit(&reader, &row.id, "after", after) {
                break;
            }
        }
        if !visit(&reader, &row.id, "before", &row.before) {
            break;
        }
    }
    Ok(())
}

fn store_args(vault: &Vault, root: &Path, json: bool) -> Result<ParsedArgs, CliError> {
    let mut flags = vec![
        ("store".into(), FlagValue::Value(text(&vault.store)?.into())),
        ("root".into(), FlagValue::Value(text(root)?.into())),
    ];
    if json {
        flags.push(("json".into(), FlagValue::Bare));
    }
    Ok(ParsedArgs {
        flags,
        ..Default::default()
    })
}

fn validate(p: &ParsedArgs) -> Result<&str, CliError> {
    let op = p.positional.first().ok_or_else(usage)?.as_str();
    let pos = &p.positional[1..];
    let allowed: &[&str] = match op {
        "run" if pos.is_empty() && p.rest.first().is_some_and(|s| !s.is_empty()) => &["task"],
        "start" if pos.is_empty() && p.rest.is_empty() => &["task", "path"],
        "preview" | "history" if pos.is_empty() && p.rest.is_empty() => &[],
        "finish" if pos.len() == 1 && p.rest.is_empty() => &[],
        "abandon" if pos.len() == 1 && p.rest.is_empty() && p.flag_bool("yes") => &["yes"],
        "diff" if pos.len() == 1 => &[],
        "recover"
            if pos.len() == 2
                && matches!(pos[1].as_str(), "before" | "after")
                && p.rest.is_empty()
                && p.flag("into").is_some_and(|s| !s.is_empty()) =>
        {
            &["into"]
        }
        "undo" | "redo"
            if pos.len() == 1
                && p.flag_bool("yes") == p.flag("pick").is_some()
                && (!p.flag_bool("confirm-unusual") || p.flag_bool("yes"))
                && (!p.flag_bool("yes") || !p.rest.is_empty()) =>
        {
            &["pick", "yes", "confirm-unusual"]
        }
        _ => return Err(usage()),
    };
    if p.flags
        .iter()
        .any(|(s, _)| !matches!(s.as_str(), "json" | "root") && !allowed.contains(&s.as_str()))
        || p.flag("task").is_some_and(|t| {
            t.trim().is_empty() || t.len() > 160 || t.chars().any(char::is_control)
        })
    {
        return Err(usage());
    }
    Ok(op)
}

pub(crate) fn run(p: &ParsedArgs, out: &mut impl Write) -> Result<i32, CliError> {
    if p.positional.first().is_some_and(|op| op == "hook") {
        return Ok(match hook::run(p) {
            Ok(()) => 0,
            Err(e) => {
                let reason = e.checkpoint().map_or("I/O error", |err| err.code);
                let advice = if reason == "action/receipt-missing" {
                    "First setup may still be running. Check action history after setup finishes. If the receipt is still missing, preserve the entire history folder."
                } else {
                    "Check action history and preview before continuing."
                };
                crate::emit::diagnostic(format_args!(
                    "ckpt: action hook failed ({reason}). {advice}"
                ));
                2
            }
        });
    }
    let op = validate(p)?;
    let root = root_path(p, matches!(op, "history" | "diff" | "recover"))?;
    if op == "preview" {
        return capture::preview(&root, p, out);
    }
    let creating = matches!(op, "run" | "start");
    if creating {
        if let Some(path) = p.flag("path") {
            capture::check_target(&root, &root.join(path))?;
        } else {
            capture::check_root(&root)?;
        }
    }
    let vault = Vault::open(&root, creating)?;
    let mut log = History::read(&vault, &root)?;
    match op {
        "history" => log.print(p, out),
        "run" | "start" => log.start(&vault, &root, p, out),
        "finish" | "abandon" => log.close(&vault, &root, p, out),
        "undo" | "redo" => review::reverse(&vault, &root, &mut log, p, out),
        "recover" | "diff" => {
            let row = log.get(&p.positional[1])?;
            let mut args = store_args(&vault, &root, p.flag_bool("json"))?;
            // General CLI references prefer head names, even a head named
            // with a full digest. A receipt always means the record itself.
            let opened = crate::store::resolve_store(&args)?;
            let exact = |id: &str| -> Result<String, CliError> {
                if opened.store.heads.exists(id)? {
                    return Err(fail(
            "action/ambiguous",
            "A head shadows a recorded checkpoint ID. Keep both copies and inspect the action store.",
        ));
                }
                Ok(id.to_owned())
            };
            if op == "diff" {
                args.command = "diff".into();
                args.positional = vec![exact(&row.before)?, exact(row.after()?)?];
                args.rest = p.rest.clone();
                return crate::diff_verb::cmd_diff(&args, out);
            }
            let id = if p.positional[2] == "before" {
                &row.before
            } else {
                row.after()?
            };
            let into = p.flag("into").ok_or_else(usage)?;
            let dest = std::path::absolute(into)?;
            let parent = checkpoint_fs::ntfs::real_path(dest.parent().ok_or_else(usage)?)?;
            let dest = parent.join(dest.file_name().ok_or_else(usage)?);
            if dest == root
                || parent.starts_with(vault.store.parent().ok_or_else(usage)?)
                || parent.starts_with(&root)
            {
                return Err(fail(
                    "action/destination",
                    "Recover beside the project in a new directory outside its history.",
                ));
            }
            args.command = "materialize".into();
            args.flags.push(("exact-id".into(), FlagValue::Bare));
            args.positional = vec![exact(id)?, text(&dest)?.to_owned()];
            crate::materialize_verb::cmd_materialize(&args, out)
        }
        _ => Err(usage()),
    }
}
