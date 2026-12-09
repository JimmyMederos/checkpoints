//! The `ws` verb namespace (Workspaces v1). `status` is read-only; `adopt`
//! and `list` (in `ws_registry_verbs`) are the registry; `save` and
//! `reclaim` (in `ws_reclaim_verbs`) and `restore` (in `ws_restore_verbs`)
//! are the lifecycle.
//!
//! ```text
//! ckpt ws status [<path>] [--store <dir>] [--json]
//! ```
//!
//! `<path>` is the project root (default: the working directory). The store
//! is `--store` when given, else the valid root marker's store, else
//! `<path>/.checkpoints`. Registered trees compare their own save head.
//! Exit codes follow `verify`: 0 when the tree was
//! fully seen, 3 (`cannot tell`) when any path was unreadable or the head
//! could not be compared, 1 for a refusal. The `--json` document is specified
//! in `checkpoint_workspace::status`.

use std::io::Write;
use std::path::PathBuf;

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::lexical_resolve;
use checkpoint_workspace::saved::Saved;
use checkpoint_workspace::{workspace_status, workspace_store, Vcs, WorkspaceStatus};

use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{resolve_store_root, CliError, DEFAULT_STORE_DIR};

/// How many unreadable paths and sample paths the text view names.
const TEXT_PATHS: usize = 3;

pub(crate) fn cmd_ws(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    match parsed.positional.first().map(String::as_str) {
        Some("status") => cmd_ws_status(parsed, stdout),
        Some("adopt") => crate::ws_registry_verbs::cmd_ws_adopt(parsed, stdout),
        Some("new") => crate::ws_new_verb::cmd_ws_new(parsed, stdout),
        Some("list") => crate::ws_registry_verbs::cmd_ws_list(parsed, stdout),
        Some("path") => crate::ws_registry_verbs::cmd_ws_path(parsed, stdout),
        Some("save") => crate::ws_reclaim_verbs::cmd_ws_save(parsed, stdout),
        Some("reclaim") => crate::ws_reclaim_verbs::cmd_ws_reclaim(parsed, stdout),
        Some("restore") => crate::ws_restore_verbs::cmd_ws_restore(parsed, stdout),
        Some("release") => crate::ws_registry_verbs::cmd_ws_release(parsed, stdout),
        Some("setup-holder-scan") => cmd_ws_setup_holder_scan(parsed, stdout),
        Some("verify") => crate::ws_registry_verbs::cmd_ws_verify(parsed, stdout),
        // The command's own stdout is passed through untouched, so no single
        // JSON document could be all that stdout holds: refused, not ignored.
        Some("run") if parsed.flag_bool("json") => Err(refusal(
            "cli/usage",
            "ws run does not take --json: the command it runs owns stdout, and ckpt's \
             own lines go to stderr; read the outcome with `ckpt ws list --json`",
            JsonObject::from([("flag", JsonValue::from("json"))]),
        )
        .into()),
        Some("run") => crate::ws_stale_verbs::cmd_ws_run(parsed, stdout),
        other => Err(refusal(
            "cli/usage",
            "ws takes a subcommand: `ckpt ws status`, `new`, `adopt`, `list`, `path`, `save`, `run`, `release`, `verify`, `reclaim`, `restore` or `setup-holder-scan` (see `ckpt help ws`)",
            JsonObject::from([("subcommand", other.map_or(JsonValue::Null, JsonValue::from))]),
        )
        .into()),
    }
}

fn cmd_ws_setup_holder_scan(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    use checkpoint_workspace::activity::{check_holder_scan_setup, HOLDER_SCAN_PATH};

    if parsed.positional.len() != 1 || !parsed.rest.is_empty() {
        return Err(refusal(
            "cli/usage",
            "usage: ckpt ws setup-holder-scan",
            JsonObject::new(),
        )
        .into());
    }
    let Some(uid) = checkpoint_fs::account::effective_uid().filter(|uid| *uid != 0) else {
        return Err(refusal(
            "cli/usage",
            "run `ckpt ws setup-holder-scan` as the Linux account that will use --sudo-scan",
            JsonObject::new(),
        )
        .into());
    };
    let output = std::process::Command::new("/usr/bin/id")
        .arg("-un")
        .output()?;
    let account = std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|name| name.strip_suffix('\n'))
        .filter(|_| output.status.success())
        .and_then(sudoers_account)
        .ok_or_else(|| {
            refusal(
                "cli/usage",
                format!(
                    "could not resolve an account name for uid {uid} that can be used in sudoers"
                ),
                JsonObject::from([("uid", JsonValue::from(i64::from(uid)))]),
            )
        })?;
    let dir = std::path::Path::new(HOLDER_SCAN_PATH)
        .parent()
        .unwrap()
        .display();
    writeln!(
        stdout,
        "From the checkpoints source checkout, build and install the helper.\n\n\
         cargo build --release -p checkpoint-holder-scan --target-dir target\n\
         sudo install -d -o root -g root -m 0755 {dir}\n\
         sudo install -o root -g root -m 0755 target/release/ckpt-holder-scan {HOLDER_SCAN_PATH}\n\n\
         Open the sudoers drop-in and paste the two lines below.\n\n\
         sudo visudo -f /etc/sudoers.d/ckpt-holder-scan-{uid}\n\n\
         # Account UID: {uid}\n\
         {account} ALL=(root) NOPASSWD: {HOLDER_SCAN_PATH}\n"
    )?;
    match check_holder_scan_setup() {
        Ok(()) => {
            writeln!(
                stdout,
                "The installed helper can run through sudo without a password."
            )?;
            Ok(0)
        }
        Err(why) => {
            writeln!(
                stdout,
                "Setup check failed ({why}). Run this command again after setup."
            )?;
            Ok(3)
        }
    }
}

fn sudoers_account(name: &str) -> Option<String> {
    // Sudoers still interprets user-list prefixes inside quotes. Restrict
    // this rule to a literal account and escape quote and backslash.
    if name.is_empty()
        || name == "ALL"
        || name.starts_with(['#', '%', '+', '!'])
        || name.chars().any(char::is_control)
    {
        return None;
    }
    Some(format!(
        "\"{}\"",
        name.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

#[cfg(test)]
#[test]
fn sudoers_account_quotes_names_and_refuses_user_list_syntax() {
    assert_eq!(sudoers_account("alice").as_deref(), Some("\"alice\""));
    assert_eq!(
        sudoers_account(r#"DOMAIN\a"b"#).as_deref(),
        Some(r#""DOMAIN\\a\"b""#)
    );
    for name in ["", "ALL", "#123", "%staff", "+netgroup", "!alice", "a\nb"] {
        assert!(sudoers_account(name).is_none(), "{name:?}");
    }
}

fn cmd_ws_status(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    if parsed.positional.len() > 2 {
        return Err(refusal(
            "cli/usage",
            "ws status takes at most one path",
            JsonObject::from([("got", JsonValue::from(parsed.positional[1..].join(" ")))]),
        )
        .into());
    }
    let cwd = std::env::current_dir()?;
    let root = match parsed.positional.get(1) {
        Some(raw) => lexical_resolve(&cwd.join(raw)),
        None => lexical_resolve(&cwd),
    };
    refuse_unless_a_directory(&root)?;
    let store: PathBuf = if parsed.flag("store").is_some() {
        resolve_store_root(parsed)?
    } else {
        workspace_store(&root)?.unwrap_or_else(|| root.join(DEFAULT_STORE_DIR))
    };
    let status = workspace_status(&root, &store)?;
    emit(parsed, &status.to_json(), &status_lines(&status), stdout)?;
    Ok(if status.is_cannot_tell() { 3 } else { 0 })
}

/// A path that is not there, or not a directory, is a plain refusal naming
/// it (`ws/no-such-path`, `ws/not-a-directory`, as `ws adopt` says), not the
/// raw error of opening it. Anything else that stops a look is left to the
/// status itself, which reports it as cannot-tell.
fn refuse_unless_a_directory(root: &std::path::Path) -> Result<(), CliError> {
    let shown = root.display().to_string();
    let (code, message) = match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => ("ws/not-a-directory", format!("{shown} is not a directory")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
            "ws/no-such-path",
            format!("{shown} does not exist (ws status looks at a working tree)"),
        ),
        Err(_) => return Ok(()),
    };
    Err(refusal(
        code,
        message,
        JsonObject::from([("path", JsonValue::from(shown.as_str()))]),
    )
    .into())
}

pub(crate) fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn row(label: &str, text: String) -> String {
    format!("  {label:<13}{text}")
}

fn totals_text(files: u64, size: u64) -> String {
    format!("{files:>8} files {:>10}", bytes(size as f64))
}

/// The short, scannable view: one line per question.
fn status_lines(status: &WorkspaceStatus) -> Vec<String> {
    let class = &status.classification;
    let mut lines = vec![status.root.display().to_string()];
    if let Some(risk) = status.torn_risk {
        lines.push(risk.line(&status.root.display().to_string()));
    }
    lines.push(status.policy.describe());
    lines.extend(status.policy.warning_line());
    lines.push(row(
        "project data",
        totals_text(class.project_data.files, class.project_data.bytes),
    ));
    lines.push(row(
        "git-tracked",
        format!(
            "{}  committed, unmodified",
            totals_text(class.vcs_tracked.files, class.vcs_tracked.bytes)
        ),
    ));
    let mut ignored = format!(
        "{}  not saved",
        totals_text(class.ignored.files, class.ignored.bytes)
    );
    let largest: Vec<String> = class
        .ignored_roots
        .iter()
        .filter(|root| root.bytes > 0)
        .take(TEXT_PATHS)
        .map(|root| format!("{} {}", root.path, bytes(root.bytes as f64)))
        .collect();
    if !largest.is_empty() {
        ignored.push_str(&format!(" (largest: {})", largest.join(", ")));
    }
    lines.push(row("ignored", ignored));
    if !status.protected.is_empty() {
        lines.push(row(
            "protected",
            format!("{} (never saved)", names(&status.protected)),
        ));
    }
    if !status.mounts.is_empty() {
        lines.push(row(
            "mounts",
            format!(
                "not saved: {} {} a separate filesystem",
                names(&status.mounts),
                if status.mounts.len() == 1 {
                    "is"
                } else {
                    "are"
                }
            ),
        ));
    }
    if class.is_cannot_tell() {
        let shown: Vec<String> = class
            .cannot_tell
            .iter()
            .take(TEXT_PATHS)
            .map(|path| format!("{} ({})", path.path, path.code))
            .collect();
        let more = class.cannot_tell.len().saturating_sub(TEXT_PATHS);
        lines.push(row(
            "CANNOT TELL",
            format!(
                "{} path(s): {}{}",
                class.cannot_tell.len(),
                shown.join(", "),
                if more > 0 {
                    format!(", and {more} more (--json lists them)")
                } else {
                    String::new()
                }
            ),
        ));
    }
    lines.push(row("vcs", vcs_text(&status.vcs)));
    lines.push(row("saved", saved_text(&status.saved)));
    lines
}

fn names(paths: &[String]) -> String {
    let mut shown: Vec<&str> = paths.iter().take(TEXT_PATHS).map(String::as_str).collect();
    if paths.len() > TEXT_PATHS {
        shown.push("...");
    }
    shown.join(", ")
}

pub(crate) fn vcs_text(vcs: &Vcs) -> String {
    match vcs {
        Vcs::None => "no git repository here".to_string(),
        Vcs::Unknown { reason } => format!("unknown ({reason})"),
        Vcs::Git(git) => {
            let place = match (&git.branch, &git.head) {
                (Some(branch), Some(head)) => format!("{branch} @ {}", short(head)),
                (Some(branch), None) => format!("{branch} (no commits yet)"),
                (None, Some(head)) => format!("detached @ {}", short(head)),
                (None, None) => "no commits yet".to_string(),
            };
            let unpushed = match git.unpushed {
                Some(0) => "none unpushed".to_string(),
                Some(n) => format!("{n} unpushed"),
                None => "unpushed unknown".to_string(),
            };
            let mut text = format!(
                "git {place}: {} modified, {} untracked, {unpushed}",
                git.modified, git.untracked
            );
            if let Some(kind) = git.in_progress {
                text.push_str(&format!("; {kind} in progress"));
            }
            text
        }
    }
}

pub(crate) fn saved_text(saved: &Saved) -> String {
    let head = |name: &Option<String>, checkpoint: &str| match name {
        Some(name) => format!("head {name}"),
        None => format!("checkpoint {}", short(checkpoint)),
    };
    match saved {
        Saved::NoStore => "no store here (nothing saves this yet)".to_string(),
        Saved::NoHead => "no saved head for this tree yet (nothing saved)".to_string(),
        Saved::Saved {
            head: name,
            checkpoint,
        } => format!("yes: matches {}", head(name, checkpoint)),
        Saved::Unsaved(unsaved) => {
            let shown: Vec<&str> = unsaved
                .sample
                .iter()
                .take(TEXT_PATHS)
                .map(String::as_str)
                .collect();
            format!(
                "NO: {} path(s) differ from {} ({} added, {} changed, {} removed): {}{}",
                unsaved.paths(),
                head(&unsaved.head, &unsaved.checkpoint),
                unsaved.added,
                unsaved.modified,
                unsaved.removed,
                shown.join(", "),
                if unsaved.paths() > shown.len() as u64 {
                    format!(", and {} more", unsaved.paths() - shown.len() as u64)
                } else {
                    String::new()
                }
            )
        }
        Saved::CannotTell { reason } => format!("CANNOT TELL: {reason}"),
    }
}
