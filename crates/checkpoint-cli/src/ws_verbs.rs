//! The `ws` verb namespace (Workspaces v1). `status` observes the tree.
//! Configured Git clean or process filters may run and write when Git
//! rechecks files. `adopt` and `list` (in `ws_registry_verbs`) are the
//! registry. `save` and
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
use checkpoint_workspace::registry::is_linked;
use checkpoint_workspace::saved::Saved;
use checkpoint_workspace::{
    workspace_status, workspace_store, worktree_around, Vcs, WorkspaceStatus,
};

use crate::args::ParsedArgs;
use crate::discover::Search;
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
        Some("forget") => crate::ws_forget_verb::cmd_ws_forget(parsed, stdout),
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
        Some("run") => crate::ws_stale_verbs::cmd_ws_run(parsed),
        other => Err(refusal(
            "cli/usage",
            "ws takes a subcommand: `ckpt ws status`, `new`, `adopt`, `list`, `path`, `save`, `run`, `release`, `verify`, `reclaim`, `restore`, `forget` or `setup-holder-scan` (see `ckpt help ws`)",
            JsonObject::from([("subcommand", other.map_or(JsonValue::Null, JsonValue::from))]),
        )
        .into()),
    }
}

fn cmd_ws_setup_holder_scan(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    use checkpoint_workspace::activity::{check_holder_scan_setup, holder_scan_rule_path};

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
    let resolved_name = std::process::Command::new("/usr/bin/id")
        .arg("-un")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok());
    let name = resolved_name
        .as_deref()
        .map(|out| out.strip_suffix('\n').unwrap_or(out))
        .unwrap_or("");
    // The rule must name the path sudo is handed, which honours
    // CKPT_HOLDER_SCAN. Only plain paths go into a sudoers command field
    // unescaped and are read the same way by classic sudo and sudo-rs.
    let helper_path = holder_scan_rule_path();
    let Some(helper) = helper_path
        .to_str()
        .filter(|path| is_plain_sudoers_path(path))
    else {
        return Err(refusal(
            "cli/usage",
            "the holder-scan helper path must be the absolute path of one file and use only letters, digits, `/`, `.`, `_` and `-`; set CKPT_HOLDER_SCAN to such a path or unset it",
            JsonObject::from([(
                "path",
                JsonValue::from(helper_path.to_string_lossy().into_owned()),
            )]),
        )
        .into());
    };
    let rule = sudoers_rule(name, uid, helper);
    let dir = std::path::Path::new(helper)
        .parent()
        .map_or_else(|| "/".into(), |dir| dir.display().to_string());
    writeln!(
        stdout,
        "From the checkpoints source checkout, build and install the helper.\n\n\
         cargo build --release -p checkpoint-holder-scan --target-dir target\n\
         sudo install -d -o root -g root -m 0755 {dir}\n\
         sudo install -o root -g root -m 0755 target/release/ckpt-holder-scan {helper}\n\n\
         Open the sudoers drop-in and paste the two lines below.\n\n\
         sudo visudo -f /etc/sudoers.d/ckpt-holder-scan-{uid}\n\n\
         {rule}"
    )?;
    let setup = check_holder_scan_setup();
    writeln!(stdout, "Checks:")?;
    for check in &setup.checks {
        writeln!(stdout, "  {}", setup_check_line(check, &setup.configured))?;
    }
    if setup.ready() {
        writeln!(
            stdout,
            "The installed helper can run through sudo without a password. Pass --sudo-scan, \
             or set CKPT_SUDO_SCAN=1 to make it the default for recycle and stale reclaim."
        )?;
        return Ok(0);
    }
    let why = setup
        .checks
        .iter()
        .find_map(|check| check.state.detail())
        .unwrap_or("a check did not pass");
    writeln!(
        stdout,
        "Setup check failed ({why}). Run this command again after setup."
    )?;
    Ok(3)
}

/// One line of the setup report: what was checked and how it came out.
fn setup_check_line(
    check: &checkpoint_workspace::activity::SetupCheck,
    configured: &std::path::Path,
) -> String {
    use checkpoint_workspace::activity::SetupState;
    let what = match check.name {
        "helper_installed" => format!("helper installed at {}", configured.display()),
        "helper_trusted" => {
            "helper and its directories owned by root, writable by no one else".to_string()
        }
        "sudo_listed" => "`sudo -n -l` lists the helper".to_string(),
        _ => "sudo runs the helper without a password".to_string(),
    };
    let state = match &check.state {
        SetupState::Ok => "ok".to_string(),
        SetupState::Missing(_) => "MISSING".to_string(),
        SetupState::CannotTell(why) => format!("cannot tell ({why})"),
        SetupState::Skipped => "not checked (an earlier check failed)".to_string(),
    };
    format!("{what}: {state}")
}

/// Linux `UT_NAMESIZE` / `useradd(8)` account-name bound (32 bytes), well
/// below sudo-rs's 255-byte token limit.
const MAX_SUDOERS_ACCOUNT_LEN: usize = 32;

/// Emit a literal sudoers account name only when both classic sudo and
/// sudo-rs parse and match it literally without quoting or escaping; fall
/// back to `#<uid>` for everything else.
fn sudoers_account(name: &str, uid: u32) -> String {
    if is_safe_sudoers_account(name) {
        name.to_string()
    } else {
        format!("#{uid}")
    }
}

fn is_safe_sudoers_account(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_SUDOERS_ACCOUNT_LEN {
        return false;
    }
    let stem = name.strip_suffix('$').unwrap_or(name);
    let Some(&first) = stem.as_bytes().first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    if !stem
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return false;
    }
    // Sudoers lexes unquoted `[A-Z][A-Z0-9_]*` (including `ALL` and keywords
    // such as `CHROOT`, `CWD`, `TYPE`, `ROLE`) as a User_Alias or keyword
    // rather than a literal username.
    let is_alias_shape = first.is_ascii_uppercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if is_alias_shape {
        return false;
    }
    // Unquoted directives and keywords rejected by classic sudo or sudo-rs
    // (sudo-rs matches `Defaults` as a prefix, e.g. `Defaults_1`).
    if name.starts_with("Defaults")
        || matches!(
            name,
            "User_Alias"
                | "Host_Alias"
                | "Cmnd_Alias"
                | "Cmd_Alias"
                | "Runas_Alias"
                | "sudoedit"
                | "sha224"
                | "sha256"
                | "sha384"
                | "sha512"
        )
    {
        return false;
    }
    true
}

/// An absolute path made only of characters that need no escaping in a
/// sudoers command field, for classic sudo and sudo-rs alike. It must name
/// one file: sudoers reads a command that ends in `/` as every program in
/// that directory, so an empty, `.` or `..` component is refused.
fn is_plain_sudoers_path(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|rest| {
        rest.split('/')
            .all(|component| !matches!(component, "" | "." | ".."))
    }) && path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
}

fn sudoers_rule(name: &str, uid: u32, helper: &str) -> String {
    let account = sudoers_account(name, uid);
    format!("# Account UID: {uid}\n{account} ALL=(root) NOPASSWD: {helper}\n")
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
    let mut nested = None;
    let root = match parsed.positional.get(1) {
        Some(raw) => lexical_resolve(&cwd.join(raw)),
        // In a folder of a workspace, that workspace, but for a worktree in it, or
        // in the project, that nobody registered.
        None => {
            let search = crate::discover::search(&cwd, &crate::discover::home_dirs()).ok();
            let holder = match &search {
                Some(Search::Found(found)) => Some(&found.holder),
                _ => None,
            };
            let tree = worktree_around(&cwd);
            let tree = tree.or_else(|| search.as_ref()?.workspace().cloned());
            let within = tree.as_ref().or(holder);
            let mut below = cwd.ancestors();
            nested = below.find(|dir| is_linked(dir)).filter(|dir| {
                within.is_none_or(|within| *dir != within && dir.starts_with(within))
            });
            lexical_resolve(nested.or(tree.as_deref()).unwrap_or(&cwd))
        }
    };
    refuse_unless_a_directory(&root)?;
    let store: PathBuf = if parsed.flag("store").is_some() {
        resolve_store_root(parsed)?
    } else {
        workspace_store(&root)?.unwrap_or_else(|| root.join(DEFAULT_STORE_DIR))
    };
    let status = workspace_status(&root, &store)?;
    let mut lines = status_lines(&status, &store);
    if nested.is_some() && status.saved == Saved::NoStore {
        lines.push(row(
            "workspace",
            "not registered: `ckpt ws adopt .` in its folder does that".into(),
        ));
    }
    emit(parsed, &status.to_json(), &lines, stdout)?;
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
fn status_lines(status: &WorkspaceStatus, store: &std::path::Path) -> Vec<String> {
    let class = &status.classification;
    let mut lines = vec![status.root.display().to_string()];
    if let Some(risk) = status.torn_risk {
        lines.push(risk.line(store, &status.root.display().to_string()));
    }
    lines.extend(status.policy.lines());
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

#[cfg(test)]
mod sudoers_tests {
    use super::*;

    #[test]
    fn only_plain_absolute_helper_paths_go_into_the_rule() {
        for plain in [
            "/usr/local/libexec/ckpt-holder-scan",
            "/opt/ckpt_1.0/bin/ckpt-holder-scan",
        ] {
            assert!(is_plain_sudoers_path(plain), "{plain}");
        }
        for unsafe_path in [
            "ckpt-holder-scan",
            "relative/ckpt-holder-scan",
            "/opt/my tools/ckpt-holder-scan",
            "/opt/a,b/ckpt-holder-scan",
            "/opt/a:b/ckpt-holder-scan",
            "/opt/a=b/ckpt-holder-scan",
            r"/opt/a\b/ckpt-holder-scan",
            "/opt/a*/ckpt-holder-scan",
            "/opt/caf\u{e9}/ckpt-holder-scan",
            "",
            "/",
            "/usr/local/bin/",
            "/usr/local//ckpt-holder-scan",
            "/usr/local/bin/.",
            "/usr/local/bin/..",
            "/opt/../usr/bin/ckpt-holder-scan",
        ] {
            assert!(!is_plain_sudoers_path(unsafe_path), "{unsafe_path}");
        }
        assert_eq!(
            sudoers_rule("alice", 1000, "/opt/x/ckpt-holder-scan"),
            "# Account UID: 1000\nalice ALL=(root) NOPASSWD: /opt/x/ckpt-holder-scan\n"
        );
    }

    #[test]
    fn sudoers_account_accepts_strict_subset_and_falls_back_to_numeric_uid() {
        let uid = 1000;
        let max_plain = "a".repeat(MAX_SUDOERS_ACCOUNT_LEN);
        let max_dollar = format!("{}$", "a".repeat(MAX_SUDOERS_ACCOUNT_LEN - 1));
        for safe in [
            "a",
            "_",
            "alice",
            "Alice",
            "_svc",
            "a.b-c_1",
            "host$",
            "_$",
            "A.b",
            "A-b",
            "ALL$",
            max_plain.as_str(),
            max_dollar.as_str(),
        ] {
            assert_eq!(sudoers_account(safe, uid), safe, "{safe:?}");
            assert_eq!(
                sudoers_rule(safe, uid, checkpoint_workspace::activity::HOLDER_SCAN_PATH),
                format!(
                    "# Account UID: {uid}\n{safe} ALL=(root) NOPASSWD: {}\n",
                    checkpoint_workspace::activity::HOLDER_SCAN_PATH
                ),
                "{safe:?}"
            );
        }

        let over_plain = "a".repeat(MAX_SUDOERS_ACCOUNT_LEN + 1);
        let over_dollar = format!("{}$", "a".repeat(MAX_SUDOERS_ACCOUNT_LEN));
        let over_255 = "a".repeat(256);
        let leading_rejected: Vec<String> = [
            '&', '\'', '*', '/', ';', '<', '>', '?', '@', '[', ']', '^', '`', '{', '|', '}', '~',
            '#', '%', '+', '!', '0', '.', '-',
        ]
        .into_iter()
        .map(|ch| format!("{ch}alice"))
        .collect();

        let mut rejected: Vec<&str> = vec![
            "",
            "$",
            "ALL",
            "ADMIN",
            "A",
            "CHROOT",
            "CWD",
            "TYPE",
            "ROLE",
            "Defaults",
            "Defaults_1",
            "Defaults1",
            "Defaults$",
            "User_Alias",
            "Host_Alias",
            "Cmnd_Alias",
            "Cmd_Alias",
            "Runas_Alias",
            "sudoedit",
            "sha224",
            "sha256",
            "sha384",
            "sha512",
            r#"a"b"#,
            r#""alice""#,
            r"a\",
            r"DOMAIN\alice",
            r"\alice",
            "a$b",
            "a$$",
            "$alice",
            "alice bob",
            "alice\tbob",
            "alice\u{00a0}bob",
            "alice\u{2003}bob",
            "alice\u{3000}bob",
            "a\nb",
            "a\rb",
            "a\0b",
            "alicé",
            over_plain.as_str(),
            over_dollar.as_str(),
            over_255.as_str(),
        ];
        rejected.extend(leading_rejected.iter().map(String::as_str));

        for bad in rejected {
            assert_eq!(sudoers_account(bad, uid), "#1000", "{bad:?}");
            assert_eq!(
                sudoers_rule(bad, uid, checkpoint_workspace::activity::HOLDER_SCAN_PATH),
                format!(
                    "# Account UID: {uid}\n#1000 ALL=(root) NOPASSWD: {}\n",
                    checkpoint_workspace::activity::HOLDER_SCAN_PATH
                ),
                "{bad:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    fn find_visudo() -> Option<std::path::PathBuf> {
        if let Some(path) = std::env::var_os("CKPT_TEST_VISUDO") {
            let path = std::path::PathBuf::from(path);
            assert!(
                path.is_file(),
                "CKPT_TEST_VISUDO points to missing binary: {}",
                path.display()
            );
            return Some(path);
        }
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            let candidate = dir.join("visudo");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        for fallback in ["/usr/sbin/visudo", "/sbin/visudo"] {
            let candidate = std::path::PathBuf::from(fallback);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn emitted_sudoers_rules_pass_visudo_check() {
        let Some(visudo) = find_visudo() else {
            eprintln!("SKIPPED: visudo is not available");
            return;
        };
        let max_plain = "a".repeat(MAX_SUDOERS_ACCOUNT_LEN);
        let max_dollar = format!("{}$", "a".repeat(MAX_SUDOERS_ACCOUNT_LEN - 1));
        let cases = [
            "alice",
            "Alice",
            "_svc",
            "a.b-c_1",
            "host$",
            "_$",
            "ALL$",
            max_plain.as_str(),
            max_dollar.as_str(),
            // Rejected inputs emit the `#<uid>` fallback rule, which must also pass.
            "ALL",
            "ADMIN",
            "Defaults",
            "Defaults_1",
            "User_Alias",
            "Cmd_Alias",
            "sudoedit",
            "sha256",
            r#"a"b"#,
            r"a\",
            r"DOMAIN\alice",
            "a$b",
            "&alice",
            "alice\u{00a0}bob",
            "",
        ];
        let tmp = std::env::temp_dir().join(format!(
            "ckpt-visudo-unit-{}-{}.sudoers",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _tmp_guard = checkpoint_testdir::TestDir::adopt(&tmp);
        for case in cases {
            let rule = sudoers_rule(case, 1000, checkpoint_workspace::activity::HOLDER_SCAN_PATH);
            std::fs::write(&tmp, &rule).unwrap();
            let output = std::process::Command::new(&visudo)
                // `-s` (strict) makes classic visudo reject an undefined
                // alias, so an alias-shaped account name cannot pass.
                .args(["-c", "-s", "-f"])
                .arg(&tmp)
                .output()
                .unwrap();
            let _ = std::fs::remove_file(&tmp);
            assert!(
                output.status.success(),
                "visudo ({}) rejected rule for {case:?}:\n{rule}\nstdout: {}\nstderr: {}",
                visudo.display(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
