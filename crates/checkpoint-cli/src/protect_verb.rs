//! `ckpt protect`: know and save every Git worktree of a project, whichever
//! program made it (`checkpoint_workspace::protect`).
//!
//! ```text
//! ckpt protect                       set the project up, then do one run
//! ckpt protect --run [--path <dir>]  one run, or a look at one worktree
//! ckpt protect status [--verify]     up-to-date saves, optionally read back
//! ckpt protect --keep-removed <n>    how many days gc keeps the saves of a removed one
//! ckpt protect --auto                let systemd do a run every 2 minutes
//! ckpt protect off                   end that
//! ```
//!
//! Exit 0 when every worktree is protected or left to another command, 1 when
//! one is not, or on a refusal. With `--verify`, a worktree left alone also
//! gives 1. In `--json`, "protected" is freshness, "verification" is read-back:
//!
//! ```text
//! { "schema": 1, "store": "<dir>", "project": "<dir>",
//!   "changes": [ "<what setting up did>" ],
//!   "last_run_at": "<time>" | null,           // the end of a full run that saved one, or had none to save
//!   "worktrees": [ { "path", "state": "protected" | "not_protected" | "left_alone",
//!       "reason", "name", "workspace_id", "checkpoint", "saved_at",
//!       "verification": "not_checked" | "verified" | "failed", "verified_at": "<time>" | null,
//!       "left_out": [ "<what the save has not>" ], "detached_at", "commit_held": true | false | null } ],
//!   "removed": [ { "workspace": { <registry record> }, "recover": "ckpt ..." | null } ],
//!   "keep_removed_days": n | null,            // `status` alone; null: for ever
//!   "by_itself": true | false | null,         // `status` alone; null: it cannot be told
//!   "by_itself_said": "<text>",
//!   "registered": n, "saved": n,              // by this run
//!   "protected": n, "not_protected": n, "left_alone": n }
//! ```
//!
//! That of `--auto` and `off`:
//! `{ "schema": 1, "store", "timer": true | false, "files": [ "<path>" ] }`: whether the
//! timer is on, and which of its files are there now.

use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_format::config::{MAX_WORKSPACE_RESCUE_DAYS_CEILING, NEVER};
use checkpoint_format::error::refusal;
use checkpoint_format::{shell_quote, JsonObject, JsonValue};
use checkpoint_fs::ntfs::{real_path, same_path};
use checkpoint_reconcile::restore_command::fenced;
use checkpoint_workspace::protect::{self, Done, Project, Row, RowState, Run, Verification};
use checkpoint_workspace::reclaim::{if_removed, require_project_head};
use checkpoint_workspace::registry::{git_ignores, is_history, Record, Registry, STATE_REMOVED};
use checkpoint_workspace::starter;

use crate::args::{FlagValue, ParsedArgs};
use crate::emit::emit;
use crate::log_view::age;
use crate::protect_timer;
use crate::store::{
    explicit_store_root, has_default_name, now_ms, resolve_store, CliError, OpenedStore,
    DEFAULT_STORE_DIR,
};
use crate::ws_registry_verbs::{public_record, recover_json};

const SCHEMA: i64 = 1;
/// Of how many removed worktrees `status` shows what brings them back.
const REMOVED_SHOWN: usize = 5;

pub(crate) fn refused(code: &'static str, message: String) -> CliError {
    refusal(code, message, JsonObject::new()).into()
}

pub(crate) fn cmd_protect(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let run = parsed.flag_bool("run");
    let auto = parsed.flag_bool("auto");
    let status = parsed.positional == ["status"];
    let off = parsed.positional == ["off"];
    let keep = parsed.flag("keep-removed");
    let forms = [run, auto, status, off, keep.is_some()];
    if (!status && !off && !parsed.positional.is_empty())
        || !parsed.rest.is_empty()
        || forms.iter().filter(|form| **form).count() > 1
        || (parsed.flag("path").is_some() && !run)
        || (parsed.flag_bool("verify") && !status)
    {
        return Err(refused(
            "cli/usage",
            "one of `ckpt protect`, `ckpt protect --run [--path <folder>]`, `ckpt protect status [--verify]`, \
             `ckpt protect --auto`, `ckpt protect off` and `ckpt protect --keep-removed \
             <days|never>`"
                .to_string(),
        ));
    }
    let cwd = std::env::current_dir()?;
    if off {
        let project = project_of_off(parsed, &cwd)?;
        return protect_timer::switch(parsed, &project, stdout);
    }
    let only = parsed.flag("path").map(|path| cwd.join(path));
    let only = only.map(|path| real_path(&path).unwrap_or(path));
    let at = only.as_deref().unwrap_or(&cwd);
    let found = find(parsed, at)?;
    // Refuse before setup changes Git's excludes, makes a first save or
    // registers any worktree. Reading status and turning the timer off stay safe.
    if let Some((opened, _)) = &found {
        if !status && !opened.config.allows_protection() {
            return Err(refused(
                "protect/upgrade-required",
                format!(
                    "protection needs store schema 3.0 because older ckpt can undo automatic saves. \
                     Stop all writers, back up the store and update every copy of ckpt, then run \
                     `ckpt upgrade --store {}`",
                    shell_quote(&opened.root.to_string_lossy())
                ),
            ));
        }
    }
    if status || run || auto || keep.is_some() {
        let Some((opened, project)) = found else {
            return Err(refused(
                "protect/not-set-up",
                format!(
                    "no store is known of the project that {} is in: run `ckpt protect` in the \
                     project's folder first, or name its store with --store",
                    at.display()
                ),
            ));
        };
        if status {
            return show_status(parsed, &opened, &project, stdout);
        }
        if let Some(keep) = keep {
            return keep_removed(parsed, &opened, keep, stdout);
        }
        require_project_head(&opened.root)?;
        if auto {
            // Its store can be that of several repositories.
            if protect::repository(&project.dir)?.is_none() {
                let dir = project.dir.display();
                let why = "is in no repository itself, so a timer could save one of several";
                return Err(refused(
                    "protect/bare",
                    format!("{dir} {why}. None was made"),
                ));
            }
            return protect_timer::switch(parsed, &project.dir, stdout);
        }
        return show_run(parsed, &opened, &project, only.as_deref(), None, stdout);
    }
    let (opened, project, changes) = set_up(parsed, &cwd, found, stdout)?;
    show_run(parsed, &opened, &project, None, Some(&changes), stdout)
}

/// How long `gc` keeps the saves of a removed worktree, as JSON and in words.
fn kept_for(opened: &OpenedStore) -> Result<(JsonValue, String), CliError> {
    let root = opened.root.to_string_lossy();
    let (days, said) = match opened.config.removed_worktree_days(&root)? {
        Some(days) => (
            int(usize::try_from(days).unwrap_or(usize::MAX)),
            format!("for {days} day(s), and then until the next `ckpt gc --yes`"),
        ),
        None => (JsonValue::Null, "for ever".to_string()),
    };
    let set = "`ckpt protect --keep-removed <days|never>`";
    let said = format!("the saves of a removed worktree are kept {said} ({set})");
    Ok((days, said))
}

/// `--keep-removed`: write the setting, and say what is in force.
fn keep_removed(
    parsed: &ParsedArgs,
    opened: &OpenedStore,
    keep: &str,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let days = keep.parse::<i64>().ok().map(JsonValue::Int);
    let days = days.unwrap_or(JsonValue::from(keep));
    let max = MAX_WORKSPACE_RESCUE_DAYS_CEILING;
    let is_good = |n: i64| u64::try_from(n).is_ok_and(|n| (1..=max).contains(&n));
    if !days.as_int().map_or(keep == NEVER, is_good) {
        let what = format!("a number of days from 1 to {max}, or `{NEVER}`, not `{keep}`");
        let message = format!("--keep-removed takes {what}");
        return Err(refused("cli/usage", message));
    }
    checkpoint_store::keep_removed_worktrees(&opened.root, days)?;
    let dir = opened.root.parent().unwrap_or(&opened.root);
    let (days, said) = kept_for(&resolve_store(&as_command(parsed, &opened.root, dir))?)?;
    let doc = JsonObject::from([
        ("schema", JsonValue::Int(SCHEMA)),
        ("keep_removed_days", days),
    ]);
    emit(parsed, &JsonValue::Object(doc), &[said], stdout)?;
    Ok(0)
}

/// Which project `off` is about: neither that nor its store need be there.
fn project_of_off(parsed: &ParsedArgs, cwd: &Path) -> Result<PathBuf, CliError> {
    let dir = if parsed.flag("store").is_some() {
        let store = explicit_store_root(parsed)?;
        let dir = store.parent().filter(|_| has_default_name(&store));
        dir.ok_or_else(|| store_elsewhere(&store))?.to_path_buf()
    } else {
        let (common, is_linked) = protect::repository(cwd)?.ok_or_else(|| no_git(cwd))?;
        main_folder(cwd, &common, is_linked).ok_or_else(|| {
            let what = "which project is meant cannot be told here: name its store with --store";
            refused("protect/not-set-up", what.to_string())
        })?
    };
    // Without the links on the way to it, also when it is gone.
    let real = |at: &Path| Some(real_path(at).ok()?.join(dir.strip_prefix(at).ok()?));
    let project = dir.ancestors().find_map(real);
    // Without the `/` that joining nothing leaves.
    Ok(project.as_ref().unwrap_or(&dir).components().collect())
}

/// One run, or only a look.
fn go(
    opened: &OpenedStore,
    project: &Project,
    only: Option<&Path>,
    saves: bool,
) -> Result<Done, CliError> {
    let registry = &Registry::open(&opened.root).leaving_trees_alone();
    let by = checkpoint_workspace::reclaim::SavedBy::Run;
    let save =
        |record: &Record| crate::ws_reclaim_verbs::save_one(registry, &opened.config, record, by);
    let run = Run {
        registry,
        project,
        project_id: opened.config.project_id(),
        save: if saves { Some(&save) } else { None },
    };
    Ok(run.go(only)?)
}

/// `parsed` for another command, with this store and this root, and as text.
pub(crate) fn as_command(parsed: &ParsedArgs, store: &Path, root: &Path) -> ParsedArgs {
    let mut args = parsed.clone();
    let kept = ["project", "lock-timeout"];
    args.flags.retain(|(flag, _)| kept.contains(&flag.as_str()));
    for (flag, path) in [("store", store), ("root", root)] {
        let path = FlagValue::Value(path.to_string_lossy().into_owned());
        args.flags.push((flag.to_string(), path));
    }
    args
}

/// The folder of the main worktree of the repository `common`, which `at` is in.
/// `None`: Git has none, or for a linked worktree of a submodule does not say it.
fn main_folder(at: &Path, common: &Path, is_linked: bool) -> Option<PathBuf> {
    if !is_linked {
        return protect::top(at);
    }
    let main = protect::top(common.parent()?)?;
    same_path(&main.join(".git"), common).then_some(main)
}

/// The store in the main folder of the repository that `at` is in, or the one that
/// `--store` names, and its project.
fn find(parsed: &ParsedArgs, at: &Path) -> Result<Option<(OpenedStore, Project)>, CliError> {
    let here = protect::repository(at)?;
    let store = if parsed.flag("store").is_some() {
        Some(explicit_store_root(parsed)?)
    } else {
        let (common, is_linked) = here.as_ref().ok_or_else(|| no_git(at))?;
        main_folder(at, common, *is_linked).map(|main| main.join(DEFAULT_STORE_DIR))
    };
    // Of a run that was stopped there can be the empty folder.
    let is_store = |dir: &PathBuf| std::fs::read_dir(dir).is_ok_and(|mut all| all.next().is_some());
    let Some(store) = store.filter(is_store) else {
        return Ok(None);
    };
    let dir = store.parent().filter(|_| has_default_name(&store));
    // As Git says its folders, which `dir` is compared with.
    let Some(dir) = dir.map(|dir| real_path(dir).unwrap_or(dir.to_path_buf())) else {
        return Err(store_elsewhere(&store));
    };
    let theirs = protect::repository(&dir)?;
    // A store in a worktree goes with it, and one in a subfolder is of that folder.
    let is_part =
        |is_linked| is_linked || protect::top(&dir).is_some_and(|top| !same_path(&top, &dir));
    if theirs
        .as_ref()
        .is_some_and(|(_, is_linked)| is_part(*is_linked))
    {
        return Err(store_elsewhere(&store));
    }
    // One beside a bare repository is in none: then what `at` is in was meant.
    let (common, _) = theirs.or(here).ok_or_else(|| no_git(&dir))?;
    let opened = resolve_store(&as_command(parsed, &store, &dir))?;
    Ok(Some((opened, Project { dir, common })))
}

fn store_elsewhere(store: &Path) -> CliError {
    refused(
        "protect/store-elsewhere",
        format!(
            "{} is not the {DEFAULT_STORE_DIR} of its project's own folder. `ckpt protect` tells \
             from that which project a store is for, and one in a worktree would go with it",
            store.display()
        ),
    )
}

fn no_git(at: &Path) -> CliError {
    refused(
        "protect/no-git",
        format!(
            "{} is in no Git repository. `ckpt protect` saves the worktrees that Git lists; \
             `ckpt save` saves a folder without Git",
            at.display()
        ),
    )
}

type SetUp = (OpenedStore, Project, Vec<String>);

/// Say what setting up will change, then do it. What is there stays, so again
/// is harmless.
fn set_up(
    parsed: &ParsedArgs,
    cwd: &Path,
    found: Option<(OpenedStore, Project)>,
    stdout: &mut impl Write,
) -> Result<SetUp, CliError> {
    let project = match &found {
        Some((_, project)) => project.clone(),
        None => new_project(parsed, cwd)?,
    };
    let store = match &found {
        Some((opened, _)) => opened.root.clone(),
        None => {
            let store = project.dir.join(DEFAULT_STORE_DIR);
            let asked = explicit_store_root(parsed)?;
            let above = asked.parent().and_then(|dir| real_path(dir).ok());
            let is_it =
                has_default_name(&asked) && above.is_some_and(|dir| same_path(&dir, &project.dir));
            if parsed.flag("store").is_some() && !is_it {
                return Err(store_elsewhere(&asked));
            }
            store
        }
    };
    let saved = found.is_some() && require_project_head(&store).is_ok();
    let bare = protect::top(&project.dir).is_none();
    if bare && !saved {
        return Err(bare_repository(&project));
    }

    let mut plan: Vec<String> = Vec::new();
    if found.is_none() {
        plan.push(format!(
            "make a store, {}, that only your account can open",
            store.display()
        ));
        let no_rules = std::fs::symlink_metadata(project.dir.join(".ckptignore")).is_err();
        let found = starter::detect(&starter::root_names(&project.dir));
        if no_rules && starter::leaves_no_mark(&found) {
            plan.push(format!(
                "write a .ckptignore, so that no save has {}",
                starter::patterns_of(&found).join(" ")
            ));
        }
    }
    if !matches!(git_ignores(&store), Ok(true)) {
        plan.push("hide the store from Git, with a line in the repository's info/exclude".into());
    }
    if !saved {
        plan.push(format!(
            "save {} once, with files that Git ignores, such as .env",
            project.dir.display()
        ));
    }
    let listed = protect::worktrees(&project)?;
    plan.push(format!(
        "register each worktree that Git lists ({} now) and ckpt does not know yet, with an id \
         in Git's own folder of it. Nothing is written in the worktree itself",
        listed.len()
    ));
    plan.push("save each in which something changed, with files that Git ignores".to_string());
    if !parsed.flag_bool("json") {
        writeln!(stdout, "ckpt protect, for {}, will", project.dir.display())?;
        for step in &plan {
            writeln!(stdout, "  - {step}")?;
        }
        writeln!(stdout)?;
        stdout.flush()?;
    }

    let mut changes: Vec<String> = Vec::new();
    if found.is_none() {
        // Nobody else can open it, from the first moment on.
        make_private(&store)?;
        let args = as_command(parsed, &store, &project.dir);
        changes.extend(said(|out| crate::mutations::cmd_init(&args, out))?);
    } else {
        crate::store_exclude::keep_from_git(&store, &mut JsonValue::Null, &mut changes);
    }
    if is_open_to_others(&store) {
        changes.push(format!(
            "warning: the store's mode lets other accounts read what is saved, .env files too. {} \
             closes it to them",
            fenced(&format!(
                "chmod go-rwx {}",
                shell_quote(&store.to_string_lossy())
            ))
        ));
    }
    if !saved {
        let args = as_command(parsed, &store, &project.dir);
        changes.extend(said(|out| crate::mutations::cmd_save(&args, out))?);
    }
    let opened = resolve_store(&as_command(parsed, &store, &project.dir))?;
    Ok((opened, project, changes))
}

/// The lines that another command of ckpt's says.
fn said(run: impl FnOnce(&mut Vec<u8>) -> Result<i32, CliError>) -> Result<Vec<String>, CliError> {
    let mut out = Vec::new();
    run(&mut out)?;
    let text = String::from_utf8_lossy(&out);
    Ok(text.lines().map(str::to_owned).collect())
}

/// The project to make a store for: the folder `cwd`, when that is the whole
/// main worktree of a repository.
pub(crate) fn new_project(parsed: &ParsedArgs, cwd: &Path) -> Result<Project, CliError> {
    crate::in_workspace::refuse_init(parsed)?;
    let (common, is_linked) = protect::repository(cwd)?.ok_or_else(|| no_git(cwd))?;
    let cwd = real_path(cwd)?;
    let project = |dir: &Path| Project {
        dir: dir.to_path_buf(),
        common: common.clone(),
    };
    let Some(top) = main_folder(&cwd, &common, is_linked) else {
        return Err(bare_repository(&project(&cwd)));
    };
    if crate::discover::home_dirs()
        .iter()
        .any(|home| same_path(&home.path, &top))
    {
        return Err(refused(
            "protect/home",
            format!(
                "{} is a home folder, and `ckpt protect` would save all of it. `ckpt init` makes a \
                 store there, if that is what you want",
                top.display()
            ),
        ));
    }
    if !same_path(&top, &cwd) {
        return Err(refused(
            "protect/not-the-project",
            format!(
                "{} is not the project's own folder, which gets the store: {}",
                cwd.display(),
                fenced(&format!(
                    "cd {} && ckpt protect",
                    shell_quote(&top.to_string_lossy())
                ))
            ),
        ));
    }
    Ok(project(&top))
}

fn bare_repository(project: &Project) -> CliError {
    refused(
        "protect/bare",
        format!(
            "{} is a bare repository, with no files of its own to save first, and `ckpt protect` \
             does not set one up. In the folder above its worktrees, name what is not to be saved \
             in .ckptignore (the repository, for one), run `ckpt init` and `ckpt save`, and then \
             `ckpt protect --run --store <that folder>/{DEFAULT_STORE_DIR}` in a worktree",
            project.common.display()
        ),
    )
}

/// Does the mode of the store let other accounts in? That of its own folder alone
/// says so, for nobody gets to what is in it past that one.
fn is_open_to_others(store: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(store).is_ok_and(|meta| meta.permissions().mode() & 0o077 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = store;
        false
    }
}

/// Make the folder of a new store. One that is there already, of a run that was
/// stopped, stays as it is.
fn make_private(store: &Path) -> Result<(), CliError> {
    let make = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let make = {
        let mut make = make;
        std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
        make
    };
    match make.create(store) {
        Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => Err(refused(
            "protect/no-store",
            format!("{} cannot be made: {err}", store.display()),
        )),
        _ => Ok(()),
    }
}

fn count(rows: &[Row], state: RowState) -> usize {
    rows.iter().filter(|row| row.state == state).count()
}

fn int(value: usize) -> JsonValue {
    JsonValue::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

fn document(store: &Path, project: &Project, rows: &[Row], removed: &[Record]) -> JsonObject {
    let removed = removed.iter().map(|record| {
        JsonValue::Object(JsonObject::from([
            ("workspace", JsonValue::Object(public_record(record))),
            ("recover", recover_json(store, record)),
        ]))
    });
    JsonObject::from([
        ("schema", JsonValue::Int(SCHEMA)),
        ("store", JsonValue::from(store.to_string_lossy().as_ref())),
        (
            "project",
            JsonValue::from(project.dir.to_string_lossy().as_ref()),
        ),
        (
            "worktrees",
            JsonValue::Array(
                rows.iter()
                    .map(|row| JsonValue::Object(row.to_json()))
                    .collect(),
            ),
        ),
        ("removed", JsonValue::Array(removed.collect())),
        ("protected", int(count(rows, RowState::Protected))),
        ("not_protected", int(count(rows, RowState::NotProtected))),
        ("left_alone", int(count(rows, RowState::LeftAlone))),
    ])
}

fn exit_code(rows: &[Row]) -> i32 {
    i32::from(count(rows, RowState::NotProtected) > 0)
}

/// One run, and what it did. `set_up`: what was changed before.
fn show_run(
    parsed: &ParsedArgs,
    opened: &OpenedStore,
    project: &Project,
    only: Option<&Path>,
    set_up: Option<&[String]>,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let done = go(opened, project, only, true)?;
    if let Some(only) = only.filter(|_| done.rows.is_empty()) {
        return Err(refused(
            "protect/no-worktree",
            format!(
                "Git has no linked worktree of {} at {}. (The project's own folder is saved by \
                 `ckpt save`.)",
                project.dir.display(),
                only.display()
            ),
        ));
    }
    let store = &opened.root;
    let mut doc = document(store, project, &done.rows, &done.removed);
    let changes = set_up.unwrap_or_default();
    let all_changes = changes.iter().map(|line| JsonValue::from(line.as_str()));
    doc.set("changes", JsonValue::Array(all_changes.collect()));
    doc.set("registered", int(done.registered));
    doc.set("saved", int(done.saved));

    let mut lines = changes.to_vec();
    lines.push(summary(&done.rows));
    lines.extend(verification_hint(&done.rows));
    lines.push(format!(
        "  {} newly registered, {} saved now",
        done.registered, done.saved
    ));
    for row in &done.rows {
        if row.state == RowState::Protected {
            lines.extend(left_out_line(row).map(|line| format!("  {}\n{line}", row.path)));
            lines.extend(commit_line(row));
        }
    }
    lines.extend(
        done.removed
            .iter()
            .flat_map(|record| removed_lines(store, record)),
    );
    if set_up.is_some() {
        lines.push(protect_timer::by_itself(&project.dir, done.last_run_at.as_deref()).1);
    }
    emit(parsed, &JsonValue::Object(doc), &lines, stdout)?;
    if !parsed.flag_bool("json") {
        // The journal has only stderr of what the timer runs.
        stdout.flush()?;
        for row in &done.rows {
            if row.state != RowState::Protected {
                eprintln!("{}", row_lines(row).join("\n"));
            }
        }
    }
    Ok(exit_code(&done.rows))
}

fn summary(rows: &[Row]) -> String {
    let left = count(rows, RowState::LeftAlone);
    format!(
        "{} worktree(s): {} up to date, {} NOT PROTECTED{}",
        rows.len(),
        count(rows, RowState::Protected),
        count(rows, RowState::NotProtected),
        if left > 0 {
            format!(", {left} left to other commands")
        } else {
            String::new()
        }
    )
}

fn verification_hint(rows: &[Row]) -> Option<String> {
    rows.iter()
        .any(|row| row.state == RowState::Protected && row.verification == Verification::NotChecked)
        .then(|| {
            "Stored files not checked. Run `ckpt protect status --verify` to read them back."
                .to_string()
        })
}

fn row_lines(row: &Row) -> Vec<String> {
    let saved = match &row.saved_at {
        Some(at) if row.state == RowState::Protected => {
            format!(
                "saved {}, no changes detected since",
                age(Some(at), now_ms())
            )
        }
        Some(at) => format!("last saved {}", age(Some(at), now_ms())),
        None => "no known save".to_string(),
    };
    let word = match row.state {
        RowState::Protected => "up to date",
        RowState::NotProtected => "NOT PROTECTED",
        RowState::LeftAlone => "left alone",
    };
    let mut lines = vec![format!("  {word:<13}  {}  ({saved})", row.path)];
    if let Verification::Verified(at) = &row.verification {
        lines.push(format!("      stored files verified at {at}"));
    }
    lines.extend(row.reason.iter().map(|why| format!("      {why}")));
    lines.extend(left_out_line(row));
    lines.extend(commit_line(row));
    lines
}

fn left_out_line(row: &Row) -> Option<String> {
    let what = Some(row.left_out.join("; ")).filter(|what| !what.is_empty())?;
    Some(format!("      not in its save: {what}"))
}

/// What to say of a detached HEAD: ckpt saves files, not commits.
fn commit_line(row: &Row) -> Option<String> {
    let commit = row
        .detached_at
        .as_deref()
        .filter(|_| row.held != Some(true))?;
    let short = commit.get(..12).unwrap_or(commit);
    let keep = format!(
        "git -C {} branch kept-{short} {short}",
        shell_quote(&row.path)
    );
    Some(if row.held.is_none() {
        format!(
            "      whether a branch has its commit {short} cannot be told; {} makes one that has",
            fenced(&keep)
        )
    } else {
        format!(
            "      {}: no branch or tag has its commit {short}, and Git drops that some time after \
             the worktree is gone; {} keeps it",
            row.path,
            fenced(&keep)
        )
    })
}

fn removed_lines(store: &Path, record: &Record) -> Vec<String> {
    let mut lines = vec![format!("  removed        {}", record.path)];
    let said = if_removed(store, record).unwrap_or_default();
    lines.extend(said.lines().map(|line| format!("      {line}")));
    lines
}

fn show_status(
    parsed: &ParsedArgs,
    opened: &OpenedStore,
    project: &Project,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let store = &opened.root;
    let mut seen = go(opened, project, None, false)?;
    let verify = parsed.flag_bool("verify");
    if verify {
        seen.verify(store);
    }
    let records = Registry::open(store).list()?.records;
    let (mut removed, others): (Vec<_>, Vec<_>) = records
        .into_iter()
        .partition(|record| record.state == STATE_REMOVED);
    // The newest first.
    let at = |record: &Record| record.worktree.as_ref().and_then(|w| w.removed_at.clone());
    removed.sort_by_key(|record| std::cmp::Reverse(at(record)));
    let is_shown = |record: &Record| {
        let mut ids = seen.rows.iter().map(|row| row.workspace_id.as_deref());
        ids.any(|id| id == Some(&record.workspace_id))
    };
    let others = others.iter().filter(|record| !is_history(&record.state));
    let others = others.filter(|record| !is_shown(record)).count();

    let mut doc = document(store, project, &seen.rows, &removed);
    let last = seen.last_run_at.as_deref();
    doc.set("last_run_at", last.map_or(JsonValue::Null, JsonValue::from));
    let (days, kept) = kept_for(opened)?;
    doc.set("keep_removed_days", days);

    let (by_itself, said) = protect_timer::by_itself(&project.dir, last);
    doc.set(
        "by_itself",
        by_itself.map_or(JsonValue::Null, JsonValue::Bool),
    );
    doc.set("by_itself_said", JsonValue::from(said.as_str()));

    let last = last.map_or("never".to_string(), |at| age(Some(at), now_ms()));
    let mut lines = vec![said];
    lines.push(format!("{}; last full run: {last}", summary(&seen.rows)));
    if verify {
        let unchecked = seen
            .rows
            .iter()
            .filter(|r| r.verification == Verification::NotChecked)
            .count();
        if unchecked > 0 {
            lines.push(format!(
                "Stored files not checked for {unchecked} worktree(s) without a current scan."
            ));
        }
    } else {
        lines.extend(verification_hint(&seen.rows));
    }
    lines.extend(seen.rows.iter().flat_map(row_lines));
    let newest = removed.iter().take(REMOVED_SHOWN);
    lines.extend(newest.flat_map(|record| removed_lines(store, record)));
    if removed.len() > REMOVED_SHOWN {
        lines.push(format!(
            "  removed        +{} older; `ckpt ws list --all` lists them",
            removed.len() - REMOVED_SHOWN
        ));
    }
    lines.push(kept);
    if others > 0 {
        lines.push(format!(
            "{others} other workspace(s) of this store are no worktrees of the project, and are \
             not looked at here: `ckpt ws list`"
        ));
    }
    lines.push(format!(
        "{} itself is not looked at here: `ckpt save` saves it",
        project.dir.display()
    ));
    lines.extend(protect_timer::strays());
    emit(parsed, &JsonValue::Object(doc), &lines, stdout)?;
    if verify && count(&seen.rows, RowState::LeftAlone) > 0 {
        return Ok(1);
    }
    Ok(exit_code(&seen.rows))
}
