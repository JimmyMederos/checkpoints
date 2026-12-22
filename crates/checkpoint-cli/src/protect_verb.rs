//! `ckpt protect`: know and save every Git worktree of a project, whichever
//! program made it (`checkpoint_workspace::protect`).
//!
//! ```text
//! ckpt protect                       set the project up, then do one run
//! ckpt protect --run [--path <dir>]  one run, or a look at one worktree
//! ckpt protect status                what is protected, and what is not
//! ```
//!
//! Exit 0 when every worktree is protected or left to another command, 1 when
//! one is not, or on a refusal. The `--json` document:
//!
//! ```text
//! { "schema": 1, "store": "<dir>", "project": "<dir>",
//!   "changes": [ "<what setting up did>" ],
//!   "last_run_at": "<time>" | null,           // of a run over all of them
//!   "worktrees": [ { "path", "state": "protected" | "not_protected" | "left_alone",
//!       "reason", "name", "workspace_id", "checkpoint", "saved_at",
//!       "left_out": [ "<what the save has not>" ], "detached_at", "commit_held": true | false | null } ],
//!   "removed": [ { "workspace": { <registry record> }, "recover": [ "ckpt ..." ] } ],
//!   "registered": n, "saved": n,              // by this run
//!   "protected": n, "not_protected": n, "left_alone": n }
//! ```

use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{shell_quote, JsonObject, JsonValue};
use checkpoint_fs::ntfs::{real_path, same_path};
use checkpoint_reconcile::restore_command::fenced;
use checkpoint_workspace::protect::{self, Done, Project, Row, RowState, Run};
use checkpoint_workspace::reclaim::{if_removed, require_project_head};
use checkpoint_workspace::registry::{git_ignores, is_history, Record, Registry, STATE_REMOVED};
use checkpoint_workspace::starter;

use crate::args::{FlagValue, ParsedArgs};
use crate::emit::{bytes, emit};
use crate::log_view::age;
use crate::store::{
    explicit_store_root, has_default_name, now_ms, resolve_store, CliError, OpenedStore,
    DEFAULT_STORE_DIR,
};
use crate::ws_registry_verbs::{public_record, recover_json};

const SCHEMA: i64 = 1;
/// Of how many removed worktrees `status` shows what brings them back.
const REMOVED_SHOWN: usize = 5;
/// From here on the plan says of a folder that much will be saved of it.
const MUCH: f64 = 1024.0 * 1024.0 * 1024.0;

fn refused(code: &'static str, message: String) -> CliError {
    refusal(code, message, JsonObject::new()).into()
}

pub(crate) fn cmd_protect(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    let run = parsed.flag_bool("run");
    let status = parsed.positional == ["status"];
    if (!status && !parsed.positional.is_empty())
        || !parsed.rest.is_empty()
        || (status && run)
        || (parsed.flag("path").is_some() && !run)
    {
        return Err(refused(
            "cli/usage",
            "one of `ckpt protect`, `ckpt protect --run [--path <folder>]` and `ckpt protect status`"
                .to_string(),
        ));
    }
    let cwd = std::env::current_dir()?;
    let only = parsed.flag("path").map(|path| cwd.join(path));
    let only = only.map(|path| real_path(&path).unwrap_or(path));
    let at = only.as_deref().unwrap_or(&cwd);
    let found = find(parsed, at)?;
    if status || run {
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
        let registry = Registry::open(&opened.root);
        if status {
            let look = Run {
                registry: &registry,
                project: &project,
                project_id: opened.config.project_id(),
                save: None,
            };
            return show_status(parsed, &registry, &project, &look.go(None)?, stdout);
        }
        require_project_head(&opened.root)?;
        let done = one_run(&registry, &opened, &project, only.as_deref())?;
        return show_run(parsed, &registry, &project, None, &done, stdout);
    }
    let (opened, project, changes) = set_up(parsed, &cwd, found, stdout)?;
    let registry = Registry::open(&opened.root);
    let done = one_run(&registry, &opened, &project, None)?;
    show_run(parsed, &registry, &project, Some(&changes), &done, stdout)
}

fn one_run(
    registry: &Registry,
    opened: &OpenedStore,
    project: &Project,
    only: Option<&Path>,
) -> Result<Done, CliError> {
    let run = Run {
        registry,
        project,
        project_id: opened.config.project_id(),
        save: Some(&|record| crate::ws_reclaim_verbs::save_one(registry, &opened.config, record)),
    };
    let done = run.go(only)?;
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
    Ok(done)
}

/// `parsed` as another command: with this store, this root, and as text.
fn as_command(parsed: &ParsedArgs, command: &str, store: &Path, root: &Path) -> ParsedArgs {
    let kept = ["project", "key-file", "lock-timeout"];
    let kept = parsed
        .flags
        .iter()
        .filter(|(flag, _)| kept.contains(&flag.as_str()));
    let text = |path: &Path| FlagValue::Value(path.to_string_lossy().into_owned());
    let mut flags: Vec<_> = kept.cloned().collect();
    flags.push(("store".to_string(), text(store)));
    flags.push(("root".to_string(), text(root)));
    ParsedArgs {
        command: command.to_string(),
        flags,
        ..ParsedArgs::default()
    }
}

/// The store and the project of the repository that `at` is in, or that `--store`
/// names. A store above `at` that is another repository's (of a submodule's
/// parent, say) is not it.
fn find(parsed: &ParsedArgs, at: &Path) -> Result<Option<(OpenedStore, Project)>, CliError> {
    let here = protect::repository(at)?.map(|(common, _)| common);
    let store = if parsed.flag("store").is_some() {
        Some(explicit_store_root(parsed)?).filter(|store| store.exists())
    } else {
        let Some(common) = &here else {
            return Err(no_git(at));
        };
        let whose = |store: &PathBuf| store.parent().and_then(|dir| protect::repository(dir).ok());
        let above = at.ancestors().chain(common.parent());
        let mut stores = above
            .map(|dir| dir.join(DEFAULT_STORE_DIR))
            .filter(|dir| dir.is_dir());
        let is_ours = |store: &PathBuf| matches!(whose(store), Some(Some((theirs, _))) if same_path(&theirs, common));
        // The id of one that a run registered names a store that is beside
        // the repository: a bare one's, or a submodule's.
        let marked = || {
            let named = protect::registered_in(at);
            named.filter(|store| is_ours(store) || matches!(whose(store), Some(None)))
        };
        stores.find(is_ours).or_else(marked)
    };
    let Some(store) = store else {
        return Ok(None);
    };
    let dir = store.parent().filter(|_| has_default_name(&store));
    let Some(dir) = dir.map(Path::to_path_buf) else {
        return Err(refused(
            "protect/store-elsewhere",
            format!(
                "{} is not named {DEFAULT_STORE_DIR}, so which folder is its project cannot be \
                 told from it",
                store.display()
            ),
        ));
    };
    // One beside a bare repository is in none: then what `at` is in was meant.
    let theirs = protect::repository(&dir)?.map(|(common, _)| common);
    let common = theirs.or(here).ok_or_else(|| no_git(&dir))?;
    let opened = resolve_store(&as_command(parsed, "protect", &store, &dir))?;
    Ok(Some((opened, Project { dir, common })))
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
        None if parsed.flag("store").is_some() => explicit_store_root(parsed)?,
        None => project.dir.join(DEFAULT_STORE_DIR),
    };
    let saved = found.is_some() && require_project_head(&store).is_ok();
    let bare = protect::top(&project.dir).is_none();
    if bare && !saved {
        return Err(bare_repository(&project));
    }
    let open_to = found.as_ref().and_then(|_| open_to_others(&store));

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
    if let Some(Openness::Loose(mode)) = &open_to {
        plan.push(format!(
            "let only your account open the store (its mode is {mode:04o} now)"
        ));
    }
    if !matches!(git_ignores(&store), Ok(true)) {
        plan.push("hide the store from Git, with a line in the repository's info/exclude".into());
    }
    if !saved {
        plan.push(format!(
            "save {} once, with files that Git ignores, such as .env: {}",
            project.dir.display(),
            how_much(&project, std::slice::from_ref(&project.dir))
        ));
    }
    let listed = protect::worktrees(&project)?;
    plan.push(format!(
        "register each worktree that Git lists ({} now) and ckpt does not know yet, with an id \
         in Git's own folder of it. Nothing is written in the worktree itself",
        listed.len()
    ));
    let records = Registry::open(&store).list()?.records;
    let is_saved = |tree: &PathBuf| {
        let mut saved = records.iter().filter(|r| r.rescue_head.is_some());
        saved.any(|r| !is_history(&r.state) && same_path(Path::new(&r.path), tree))
    };
    let unsaved = listed.into_iter().filter_map(|at| at.path);
    let unsaved: Vec<PathBuf> = unsaved.filter(|tree| !is_saved(tree)).collect();
    plan.push(format!(
        "save each of them, with files that Git ignores. Not saved yet: {}, {}",
        unsaved.len(),
        how_much(&project, &unsaved)
    ));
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
        let args = as_command(parsed, "protect", &store, &project.dir);
        changes.extend(said(|out| crate::mutations::cmd_init(&args, out))?);
        // Before anything of the project is in it.
        make_private(&store)?;
    } else {
        crate::store_exclude::keep_from_git(&store, &mut JsonValue::Null, &mut changes);
        match open_to {
            Some(Openness::Loose(mode)) => {
                make_private(&store)?;
                changes.push(format!(
                    "only your account can open the store now; {} takes that back",
                    fenced(&format!(
                        "chmod {mode:04o} {}",
                        shell_quote(&store.to_string_lossy())
                    ))
                ));
            }
            Some(Openness::Shared(why)) => {
                changes.push(format!(
                "warning: other accounts can read what is saved, .env files too. The store looks \
                 shared on purpose ({why}), so that was left; {} ends it",
                fenced(&format!("chmod 700 {}", shell_quote(&store.to_string_lossy())))
            ))
            }
            None => {}
        }
    }
    if !saved {
        let args = as_command(parsed, "save", &store, &project.dir);
        changes.extend(said(|out| crate::mutations::cmd_save(&args, out))?);
    }
    let opened = resolve_store(&as_command(parsed, "protect", &store, &project.dir))?;
    Ok((opened, project, changes))
}

/// How much the first save of each of `trees` has, together, and which have
/// [`MUCH`]. What two of them both have is in the store once.
fn how_much(project: &Project, trees: &[PathBuf]) -> String {
    let (mut all, mut large, mut unknown) = (0.0, String::new(), 0);
    for tree in trees {
        let Ok(size) = protect::size_of(&project.dir, tree) else {
            unknown += 1;
            continue;
        };
        all += size.bytes;
        if size.bytes >= MUCH {
            let (at, most) = size.most.unwrap_or_default();
            large += &format!(
                "\n      {} has {}, {} of it in {at}: what .ckptignore names is not saved",
                tree.display(),
                bytes(size.bytes),
                bytes(most)
            );
        }
    }
    let unknown = match unknown {
        0 => String::new(),
        n => format!(" (and {n} that could not be looked at)"),
    };
    format!("{} at most{unknown}{large}", bytes(all))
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
fn new_project(parsed: &ParsedArgs, cwd: &Path) -> Result<Project, CliError> {
    crate::in_workspace::refuse_init(parsed)?;
    let (common, is_linked) = protect::repository(cwd)?.ok_or_else(|| no_git(cwd))?;
    let cwd = real_path(cwd)?;
    let project = |dir: &Path| Project {
        dir: dir.to_path_buf(),
        common: common.clone(),
    };
    let top = if is_linked {
        common.parent().and_then(protect::top)
    } else {
        protect::top(&cwd)
    };
    let Some(top) = top else {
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

/// Who but its owner can open a store.
#[cfg_attr(not(unix), allow(dead_code))]
enum Openness {
    /// Whoever the default mode lets in.
    Loose(u32),
    /// Those it was opened to, and how that shows.
    Shared(&'static str),
}

/// Does the store let other accounts in? The mode of its own folder alone
/// decides that, for nobody gets to what is in it past that one.
#[cfg(unix)]
fn open_to_others(store: &Path) -> Option<Openness> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(store).ok()?;
    let mode = meta.mode() & 0o7777;
    if mode & 0o077 == 0 {
        return None;
    }
    let entries = std::fs::read_dir(store).ok()?.flatten();
    let mut owners = entries
        .filter_map(|entry| entry.metadata().ok())
        .map(|meta| meta.uid());
    Some(if mode & 0o2000 != 0 {
        Openness::Shared("new files in it get its group")
    } else if owners.any(|uid| uid != meta.uid()) {
        Openness::Shared("another account has files in it")
    } else if mode & 0o007 == 0 {
        Openness::Shared("its mode lets in its group and nobody else")
    } else {
        Openness::Loose(mode)
    })
}

#[cfg(not(unix))]
fn open_to_others(_store: &Path) -> Option<Openness> {
    None
}

fn make_private(store: &Path) -> Result<(), CliError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(store, std::fs::Permissions::from_mode(0o700)).map_err(|err| {
            refused(
                "protect/store-open",
                format!(
                    "{} could not be closed to other accounts, and nothing was saved into it: {err}",
                    store.display()
                ),
            )
        })?;
    }
    #[cfg(not(unix))]
    let _ = store;
    Ok(())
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

fn show_run(
    parsed: &ParsedArgs,
    registry: &Registry,
    project: &Project,
    set_up: Option<&[String]>,
    done: &Done,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let store = registry.store();
    let mut doc = document(store, project, &done.rows, &done.removed);
    let changes = set_up.unwrap_or_default();
    let all_changes = changes.iter().map(|line| JsonValue::from(line.as_str()));
    doc.set("changes", JsonValue::Array(all_changes.collect()));
    doc.set("registered", int(done.registered));
    doc.set("saved", int(done.saved));

    let mut lines = changes.to_vec();
    lines.push(summary(&done.rows));
    lines.push(format!(
        "  {} newly registered, {} saved now",
        done.registered, done.saved
    ));
    for row in &done.rows {
        if row.state == RowState::NotProtected {
            lines.extend(row_lines(row));
        } else {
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
        lines.push(
            "nothing repeats this by itself: run `ckpt protect --run` to save what changes from \
             here on"
                .to_string(),
        );
    }
    emit(parsed, &JsonValue::Object(doc), &lines, stdout)?;
    Ok(exit_code(&done.rows))
}

fn summary(rows: &[Row]) -> String {
    let left = count(rows, RowState::LeftAlone);
    format!(
        "{} worktree(s): {} protected, {} NOT PROTECTED{}",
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

fn row_lines(row: &Row) -> Vec<String> {
    let saved = match &row.saved_at {
        Some(at) if row.state == RowState::Protected => {
            format!("saved {}, nothing changed since", age(Some(at), now_ms()))
        }
        Some(at) => format!("last saved {}", age(Some(at), now_ms())),
        None => "never saved".to_string(),
    };
    let word = match row.state {
        RowState::Protected => "protected",
        RowState::NotProtected => "NOT PROTECTED",
        RowState::LeftAlone => "left alone",
    };
    let mut lines = vec![format!("  {word:<13}  {}  ({saved})", row.path)];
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
    lines.extend(if_removed(store, record).map(|said| format!("      {said}")));
    lines
}

fn show_status(
    parsed: &ParsedArgs,
    registry: &Registry,
    project: &Project,
    seen: &Done,
    stdout: &mut impl Write,
) -> Result<i32, CliError> {
    let store = registry.store();
    let records = registry.list()?.records;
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

    let last = last.map_or("never".to_string(), |at| age(Some(at), now_ms()));
    let mut lines = vec![format!("{}; last full run: {last}", summary(&seen.rows))];
    lines.extend(seen.rows.iter().flat_map(row_lines));
    let newest = removed.iter().take(REMOVED_SHOWN);
    lines.extend(newest.flat_map(|record| removed_lines(store, record)));
    if removed.len() > REMOVED_SHOWN {
        lines.push(format!(
            "  removed        +{} older; `ckpt ws list --all` lists them",
            removed.len() - REMOVED_SHOWN
        ));
    }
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
    emit(parsed, &JsonValue::Object(doc), &lines, stdout)?;
    Ok(exit_code(&seen.rows))
}
