//! What a command says when it finds no store because it runs inside a
//! workspace: the store of a workspace is its project's, which is beside the
//! tree, not above it. `run ckpt init` is the wrong advice there: it makes a
//! second store, inside the workspace, that no `ckpt ws` command reads.

use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::{shell_quote, JsonObject, JsonValue};
use checkpoint_history::store::StoreReader;
use checkpoint_reconcile::restore_command::{
    fenced, render, with_recovery_store, Destination, Root,
};
use checkpoint_workspace::reclaim::{save_command, selector, status_command};
use checkpoint_workspace::registry::{unknown_id, Record};
use checkpoint_workspace::{tree_marker, TreeMarker};

use crate::args::ParsedArgs;
use crate::discover::{self, NotFound};
use crate::render::is_hidden_or_control;
use crate::store::{CliError, DEFAULT_STORE_DIR};

/// The refusal for a search that found no store.
pub(crate) fn not_found_refusal(flags: &ParsedArgs, not_found: &NotFound) -> CliError {
    refusal_in(flags, not_found.workspace_tree.as_deref()).unwrap_or_else(|| no_store(not_found))
}

/// What to say instead of "no store here" when the working directory is in
/// `tree`, which has a workspace marker. `None`: it is no workspace.
pub(crate) fn refusal_in(flags: &ParsedArgs, tree: Option<&Path>) -> Option<CliError> {
    let tree = tree?;
    match tree_marker(tree) {
        Ok(TreeMarker::Workspace { store, record }) => {
            let code = if flags.command == "save" {
                "save/workspace-tree"
            } else {
                "cli/workspace-tree"
            };
            let advice = advice(flags, tree, &store, &record);
            Some(in_workspace(code, tree, &store, &record, &advice))
        }
        Ok(TreeMarker::None | TreeMarker::Unlisted { .. }) => None,
        Err(err) => Some(err.into()),
    }
}

/// The refusal for a search that found nothing.
fn no_store(not_found: &NotFound) -> CliError {
    let NotFound { start, stopped, .. } = not_found;
    let copied = start.ancestors().find_map(unknown_id);
    let copied = copied.map_or(String::new(), |file| {
        format!(
            ". {} is from another project's store, which does not have this worktree: this looks \
             like a copy of that project, so nothing was looked for there",
            file.display()
        )
    });
    refusal(
        "cli/no-project",
        format!(
            "no store found in {} or the directories above it (the search stopped at {}) \
             — run `ckpt init --project <id>` in the project directory first, or pass --store <dir>{copied}",
            start.display(),
            stopped.describe()
        ),
        JsonObject::from([
            ("searched_from", JsonValue::from(start.display().to_string())),
            ("store", JsonValue::from(start.join(DEFAULT_STORE_DIR).display().to_string())),
        ]),
    )
    .into()
}

/// `ckpt init` in a workspace, or in a folder of one. A store that is there
/// already is `init`'s as before, and `--store` says where on purpose.
pub(crate) fn refuse_init(flags: &ParsedArgs) -> Result<(), CliError> {
    if flags.flag("store").is_some() {
        return Ok(());
    }
    let cwd = std::env::current_dir()?;
    let search = discover::search(&cwd, &discover::home_dirs())?;
    let Some(tree) = search.workspace() else {
        return Ok(());
    };
    match tree_marker(tree)? {
        TreeMarker::Workspace { store, record } => Err(in_workspace(
            "cli/workspace-tree",
            tree,
            &store,
            &record,
            &format!(
                "It has a store, so it needs no `ckpt init`: {}. For a separate project in this \
                 folder, say where its store goes with --store",
                saves(&store, &record)
            ),
        )),
        TreeMarker::None | TreeMarker::Unlisted { .. } => Ok(()),
    }
}

fn in_workspace(
    code: &'static str,
    tree: &Path,
    store: &Path,
    record: &Record,
    advice: &str,
) -> CliError {
    let text = |path: &Path| JsonValue::from(path.display().to_string());
    refusal(
        code,
        format!(
            "{} is the workspace {} of the project whose store is {}. Nothing was done. {advice}.",
            tree.display(),
            record.name,
            store.display()
        ),
        JsonObject::from([
            ("tree", text(tree)),
            ("store", text(store)),
            ("workspace", JsonValue::from(record.name.as_str())),
            (
                "workspace_id",
                JsonValue::from(record.workspace_id.as_str()),
            ),
        ]),
    )
    .into()
}

/// How the workspace `record` is saved, as the end of a sentence.
fn saves(store: &Path, record: &Record) -> String {
    if cfg!(target_os = "macos") {
        return "saving to a workspace's own head is unavailable on macOS".to_string();
    }
    format!(
        "{} saves this tree onto the workspace's own head",
        save_command(store, selector(record))
    )
}

/// The command to run instead, for the verb that was asked for.
fn advice(flags: &ParsedArgs, tree: &Path, store: &Path, record: &Record) -> String {
    let verb = flags.command.as_str();
    if verb == "save" {
        return format!("Here {}", saves(store, record));
    }
    let given = flags.positional.first().map(String::as_str);
    // The workspace's saves are on a head that has its id for a name.
    let head = record.workspace_id.as_str();
    let command = |verb: &str, flags: &[&str], on_tree: bool| {
        with_recovery_store(store, || {
            let destination = Destination {
                root: on_tree.then_some(Root::Explicit(tree)),
                ..Destination::default()
            };
            render(verb, Some(given.unwrap_or(head)), None, flags, destination)
        })
    };
    let unsaved = given.is_none() && StoreReader::new(store).heads.read(head).is_err();
    let on_head = format!("its saves are on the head {head}");
    match verb {
        "log" | "show" | "diff" | "take" | "load" | "restore-files" if unsaved => format!(
            "Nothing is saved on its own head yet: {}, and {} shows what is not saved",
            saves(store, record),
            status_command(store, &tree.to_string_lossy())
        ),
        "log" | "show" => {
            command(verb, &[], false).describe(|code| format!("Use {code}: {on_head}"))
        }
        "diff" if flags.positional.len() < 2 => {
            command(verb, &[], true).describe(|code| format!("Use {code}: {on_head}"))
        }
        "take" => {
            let command = command(verb, &["--dry-run"], true);
            let Some(shell) = command.copyable() else {
                return command.plain();
            };
            let hidden = |path: &String| path.contains(|c| c == '\n' || is_hidden_or_control(c));
            // `take` needs paths, and one that a terminal acts on is not repeated.
            let paths = if flags.rest.is_empty() || flags.rest.iter().any(hidden) {
                "<path>...".to_string()
            } else {
                let quoted: Vec<String> = flags.rest.iter().map(|path| shell_quote(path)).collect();
                quoted.join(" ")
            };
            format!("Use {}", fenced(&format!("{shell} -- {paths}")))
        }
        // `load` moves the head that the project's own saves go to.
        "load" | "restore-files" => command("restore-files", &["--dry-run"], true)
            .describe(|code| format!("Use {code}: it changes this tree, and moves no head")),
        _ => format!(
            "Run {} in the project's directory, or add {} to it",
            fenced(&format!("ckpt {verb}")),
            fenced(&format!(
                "--store={}",
                shell_quote(&store.to_string_lossy())
            ))
        ),
    }
}
