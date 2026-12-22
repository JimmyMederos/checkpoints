//! The commands a reclaim tells its user to run, where Windows needs another
//! one than Linux: a verb this build refuses there is never advised, and a
//! shell command is PowerShell's.

use std::path::Path;

use checkpoint_fs::ntfs::same_path;
use checkpoint_reconcile::restore_command::RestoreCommand;

use crate::registry::{is_history, is_record_file, Record, STATE_RECYCLED, STATE_RECYCLING};

/// `text` as one argument of the shell the advice is for.
pub(crate) fn quoted(text: &str) -> String {
    checkpoint_format::shell_quote(text)
}

/// The shell command `shell` between backticks: more of them than a path in it
/// has in a row.
pub(crate) fn code(shell: &str) -> String {
    checkpoint_reconcile::restore_command::fenced(shell)
}

/// `text` as [`move_back`] takes it where it has always been quoted: for a
/// POSIX shell here, by `move_back` itself on Windows.
pub(super) fn posix(text: &str) -> String {
    if cfg!(windows) {
        text.to_string()
    } else {
        quoted(text)
    }
}

/// Move the tree `from` back to `to`.
pub(super) fn move_back(from: &str, to: &str) -> String {
    if cfg!(windows) {
        format!(
            "Move-Item -LiteralPath {} -Destination {}",
            quoted(from),
            quoted(to)
        )
    } else {
        format!("mv {from} {to}")
    }
}

/// Remove the folder `path` with everything in it.
pub(crate) fn remove_folder(path: &str) -> String {
    if cfg!(windows) {
        format!("Remove-Item -Recurse -Force -LiteralPath {}", quoted(path))
    } else {
        format!("rm -rf -- {}", quoted(path))
    }
}

/// Remove the file `path`.
pub(crate) fn remove_file(path: &str) -> String {
    if cfg!(windows) {
        format!("[IO.File]::Delete({})", quoted(path))
    } else {
        format!("rm -- {}", quoted(path))
    }
}

/// Remove the repository `path`, which is the owner's and could not be
/// compared: on Windows no command, because nothing has proven what is in it.
pub(super) fn remove_repository(path: &str) -> String {
    if cfg!(windows) {
        format!("delete the folder {path} yourself")
    } else {
        format!("remove it by hand ({})", code(&remove_folder(path)))
    }
}

/// The tree is not where its record says.
pub(super) fn tree_moved(recorded: &str) -> String {
    if cfg!(windows) {
        format!("if it moved, move it back to {recorded}, or run `ws adopt` with its new path")
    } else {
        "if it moved, `ckpt ws adopt <new path>` follows it".to_string()
    }
}

/// The recorded path leads to a tree at `now`.
pub(super) fn path_resolves_elsewhere(store: &Path, recorded: &str, now: &Path) -> String {
    let shown = now.display();
    if cfg!(windows) {
        format!(
            "{recorded} now resolves to {shown} (a link or a moved folder on the way to it), so \
             nothing was changed; put the workspace back at its registered path first, or \
             register where it is now with {}",
            adopt_command(store, &now.to_string_lossy())
        )
    } else {
        format!(
            "{recorded} now resolves to {shown}, not the registered {recorded}; `ckpt ws adopt` \
             the new location first"
        )
    }
}

/// The tree at `path` has lost its marker.
pub(super) fn marker_missing(store: &Path, path: &str) -> String {
    format!("{} repairs it", adopt_command(store, path))
}

/// What registers the folder at `path`, as a command between backticks.
pub(crate) fn adopt_command(store: &Path, path: &str) -> String {
    command(store, "ws adopt", Some(path), &[])
}

/// What drops this store's record of the workspace `id`, which is another
/// project's, or of all such (`None` with `--all-foreign`), as a command between
/// backticks. Without `--yes` it only shows.
pub fn forget_command(store: &Path, id: Option<&str>, flags: &[&str]) -> String {
    command(store, "ws forget", id, flags)
}

/// `sentence` around [`forget_command`], or what to do by hand where that cannot be
/// printed.
pub fn describe_forget(
    store: &Path,
    id: Option<&str>,
    flags: &[&str],
    sentence: impl FnOnce(&str) -> String,
) -> String {
    rendered(store, "ws forget", id, flags).describe(sentence)
}

/// `ws new` of the workspace `name` with `flag`, as a command between
/// backticks.
pub fn new_command(store: &Path, name: &str, flag: &str) -> String {
    if cfg!(windows) && name.contains('"') {
        // A record of another system can have such a name.
        format!(
            "`ws new` of it with {flag} (from another system: Windows PowerShell 5.1 passes no \
             double quote on to a program, so no command here can name it)"
        )
    } else {
        command(store, "ws new", Some(name), &[flag])
    }
}

/// How the unfinished `ws new` of `record` is ended. One that
/// recycles a tree has the same two commands.
pub fn unfinished_new(store: &Path, record: &Record) -> String {
    unfinished(store, &record.name)
}

fn unfinished(store: &Path, name: &str) -> String {
    format!(
        "{} finishes it, {} lets go of it",
        new_command(store, name, "--continue"),
        new_command(store, name, "--abandon")
    )
}

/// Where the tree of `record` went, when a recycle takes or took it: the
/// refusal's code, and what to say. `None` for any other record.
pub fn recycled(store: &Path, record: &Record) -> Option<(&'static str, String)> {
    let into = record.recycle.as_ref();
    let into = into.map_or("?", |info| info.into_name.as_str());
    let name = &record.name;
    match record.state.as_str() {
        STATE_RECYCLING if cfg!(windows) => Some((
            "ws/recycling",
            format!(
                "{name}'s tree is being recycled into workspace `{into}`: {}",
                unfinished(store, into)
            ),
        )),
        STATE_RECYCLING => Some((
            "ws/recycling",
            format!(
                "{name}'s tree is being recycled into workspace `{into}`; finish that with {} (or \
                 `--abandon`)",
                new_command(store, into, "--continue")
            ),
        )),
        STATE_RECYCLED => Some((
            "ws/recycled",
            format!(
                "{name}'s tree was recycled into workspace `{into}`, which has it now; there is \
                 no tree of {name} to reclaim. Its rescue comes back elsewhere with {}",
                restore_elsewhere(store, &record.workspace_id)
            ),
        )),
        _ => None,
    }
}

/// What restores the workspace `id` into another folder than its own, which is
/// another workspace's by now.
pub fn restore_elsewhere(store: &Path, id: &str) -> String {
    if cfg!(windows) {
        // A `<placeholder>` is a redirection in PowerShell.
        format!(
            "{}, and `--to=` with the path of a new folder",
            command(store, "ws restore", Some(id), &[])
        )
    } else {
        command(store, "ws restore", Some(id), &["--to <dir>"])
    }
}

/// How an unfinished `ws new` is ended before its workspace is reclaimed.
pub(super) fn unfinished_new_first(store: &Path, record: &Record) -> String {
    if cfg!(windows) {
        unfinished_new(store, record)
    } else {
        format!(
            "finish it with {} (or undo it with `--abandon`) before reclaiming it",
            new_command(store, &record.name, "--continue")
        )
    }
}

/// A command of ckpt's, quoted and between backticks. On Windows with the store it
/// is for, elsewhere only with a `--store` that this command was given.
fn command(store: &Path, verb: &str, name: Option<&str>, flags: &[&str]) -> String {
    let command = rendered(store, verb, name, flags);
    command.code().unwrap_or_else(|| command.plain())
}

fn rendered(store: &Path, verb: &str, name: Option<&str>, flags: &[&str]) -> RestoreCommand {
    use checkpoint_reconcile::restore_command::{render, with_recovery_store};
    let said = || render(verb, name, None, flags, Default::default());
    if cfg!(windows) {
        with_recovery_store(store, said)
    } else {
        said()
    }
}

/// What lists the checkpoints of `head`, as a command between backticks.
pub(crate) fn log_command(store: &Path, head: &str) -> String {
    command(store, "log", Some(head), &[])
}

/// What checks every file of the workspace `selector`, as a command between
/// backticks.
pub fn verify_command(store: &Path, selector: &str) -> String {
    command(store, "ws verify", Some(selector), &[])
}

/// What looks at the tree at `path` by itself, as a command between backticks.
pub fn status_command(store: &Path, path: &str) -> String {
    command(store, "ws status", Some(path), &[])
}

/// The stale reclaim that acts, as a command between backticks.
pub fn sweep_command(store: &Path) -> String {
    command(store, "ws reclaim", None, &["--stale", "--yes"])
}

/// What names the workspace `record` in a command: its name. Its id where the
/// name cannot be given (Windows PowerShell 5.1 passes no `"` on to a program), and
/// where it reads as an id, which another workspace can have.
pub fn selector(record: &Record) -> &str {
    let reads_as_id = is_record_file(&format!("{}.json", record.name)).is_some();
    if reads_as_id || (cfg!(windows) && record.name.contains('"')) {
        &record.workspace_id
    } else {
        &record.name
    }
}

/// What returns the quarantined or held tree of `name`, as a command between
/// backticks.
pub fn move_back_command(store: &Path, name: &str) -> String {
    named_command(store, name, "--move-back")
}

/// What takes the one workspace `name` with its unpushed commits kept on
/// their branch, as a command between backticks.
pub fn keep_branch_command(store: &Path, name: &str) -> String {
    named_command(store, name, "--keep-branch")
}

/// `ws reclaim` of the one workspace `name`, with `flag`, as a command between
/// backticks.
pub fn named_command(store: &Path, name: &str, flag: &str) -> String {
    command(store, "ws reclaim", Some(name), &[flag])
}

/// `ws restore` of `record` with `flags`, as a command between backticks.
///
/// By its id where its name may be another's by now: a workspace that is gone
/// gives its name back, and one that comes back under a new name does so
/// because the old one is taken.
pub fn restore_command(store: &Path, record: &Record, flags: &[&str]) -> String {
    let renamed = record
        .restore
        .as_ref()
        .is_some_and(|op| op.in_progress() && op.name != record.name);
    let selector = if renamed || is_history(&record.state) {
        &record.workspace_id
    } else {
        self::selector(record)
    };
    command(store, "ws restore", Some(selector), flags)
}

/// [`restore_command`] of the workspace `id`, with `flag`.
pub(crate) fn restore_by_id_command(store: &Path, id: &str, flag: &str) -> String {
    command(store, "ws restore", Some(id), &[flag])
}

/// How an unfinished restore of `record` is ended.
pub fn unfinished_restore(store: &Path, record: &Record) -> String {
    format!(
        "{} finishes it, {} lets go of it",
        restore_command(store, record, &["--yes"]),
        restore_command(store, record, &["--abandon"])
    )
}

/// [`restore_command`] into the folder `target`, with `flag`.
pub(crate) fn restore_to_command(
    store: &Path,
    record: &Record,
    target: &str,
    flag: &str,
) -> String {
    let to = format!("--to={}", quoted(target));
    command(
        store,
        "ws restore",
        Some(&record.workspace_id),
        &[&to, flag],
    )
}

/// What saves the workspace `selector` onto its own head, as a command between
/// backticks.
pub fn save_command(store: &Path, selector: &str) -> String {
    command(store, "ws save", Some(selector), &[])
}

/// The commands that bring back the files of a workspace whose folder is gone:
/// of its last save, and of the one before where that has more. Each between
/// backticks, with the store, for they are run from anywhere. Empty: nothing was
/// saved of it.
pub fn recover_commands(store: &Path, record: &Record) -> Vec<String> {
    use checkpoint_reconcile::restore_command::{render, with_recovery_store};
    let tree = Path::new(&record.path);
    let name = tree.file_name().unwrap_or_default().to_string_lossy();
    // The folder above can be gone with it: then beside the project.
    let above = tree.parent().filter(|above| above.is_dir());
    let above = above.or_else(|| store.parent()?.parent());
    let above = above.unwrap_or(tree);
    let fuller = record
        .worktree
        .as_ref()
        .and_then(|w| w.fuller_save.as_deref());
    let saves = record.rescue_head.as_deref().into_iter().chain(fuller);
    let command = |(at, save): (usize, &str)| {
        let suffix = ["", "-before"][at];
        let into = above.join(format!("{name}-recovered{suffix}"));
        let into = quoted(&into.to_string_lossy());
        let said = || {
            render(
                "materialize",
                Some(save),
                None,
                &[&into],
                Default::default(),
            )
        };
        let command = with_recovery_store(store, said);
        command.code().unwrap_or_else(|| command.plain())
    };
    saves.enumerate().map(command).collect()
}

/// What to say of a workspace whose worktree Git no longer has; `None` in any
/// other state.
pub fn if_removed(store: &Path, record: &Record) -> Option<String> {
    if record.state != crate::registry::STATE_REMOVED {
        return None;
    }
    let gone = record
        .worktree
        .as_ref()
        .and_then(|w| w.removed_at.as_deref());
    let gone = format!(
        "Git no longer has this worktree (seen {})",
        gone.unwrap_or("?")
    );
    let unread = record
        .worktree
        .as_ref()
        .and_then(|w| w.unread_save.as_deref());
    let unread = unread.map_or(String::new(), |save| {
        format!(
            ". Whether the save before the last one has files that the last one has not is not \
             known: {save} cannot be read"
        )
    });
    Some(match &recover_commands(store, record)[..] {
        [] => format!("{gone}, and nothing was saved of it"),
        [last] => format!("{gone}: {last} brings its files back{unread}"),
        [last, fuller, ..] => format!(
            "{gone}: {last} brings its files back as last saved. The save before that one has \
             files that it has not, which were deleted, perhaps with the worktree: {fuller} \
             brings that one back"
        ),
    })
}

/// [`if_removed`] as the end of a refusal.
pub(crate) fn and_if_removed(store: &Path, record: &Record) -> String {
    if_removed(store, record).map_or(String::new(), |said| format!(". {said}"))
}

/// What releases the workspace `name`, as a command between backticks.
pub fn release_command(store: &Path, name: &str) -> String {
    command(store, "ws release", Some(name), &[])
}

/// How the project of `store` is saved for the first time.
pub(crate) fn first_project_save(store: &Path) -> String {
    if !cfg!(windows) {
        "run `ckpt save` in the project directory".to_string()
    } else if store
        .file_name()
        .is_some_and(|name| same_path(Path::new(name), Path::new(".checkpoints")))
    {
        format!("run {}", command(store, "save", None, &[]))
    } else {
        format!(
            "with `ckpt save`, whose --root names the project's folder and whose --store names {}",
            store.display()
        )
    }
}

/// Remove the empty folder `path`, and no other: where something landed in it
/// meanwhile the command fails. (`Remove-Item` asks whether to delete all of
/// it, and Enter means yes.)
pub(crate) fn remove_empty_folder(path: &str) -> String {
    if cfg!(windows) {
        format!("[IO.Directory]::Delete({})", quoted(path))
    } else {
        format!("rmdir -- {}", quoted(path))
    }
}

/// What makes a branch at `at` (nothing: at HEAD) in the worktree `tree`, as a
/// command; the name is the owner's to choose.
pub(crate) fn branch_command(tree: &Path, at: &str) -> String {
    let tree = quoted(&tree.to_string_lossy());
    let at = if at.is_empty() {
        String::new()
    } else {
        format!(" {at}")
    };
    if cfg!(windows) {
        // A `<placeholder>` is a redirection in PowerShell.
        code(&format!("git -C {tree} branch NAME{at}"))
    } else {
        format!("`git -C {tree} branch <name>{at}`")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_is_told_powershell_commands_and_no_verb_it_refuses() {
        assert_eq!(quoted(r"C:\it's"), r"'C:\it''s'");
        // Each names the store, so it works from any folder.
        let store = Path::new(r"C:\my store");
        assert_eq!(
            sweep_command(store),
            r"`ckpt ws reclaim --store='C:\my store' --stale --yes`"
        );
        assert_eq!(
            move_back_command(store, "it's"),
            r"`ckpt ws reclaim 'it''s' --store='C:\my store' --move-back`"
        );
        for (name, word) in [
            ("agent-5.x_y", "agent-5.x_y"),
            ("O'Brien & x", "'O''Brien & x'"),
            ("@a", "'@a'"),
            ("a@b", "a@b"),
            ("-x", "'-x'"),
        ] {
            let said = named_command(Path::new(r"C:\s"), name, "--yes");
            assert_eq!(
                said,
                format!(r"`ckpt ws reclaim {word} --store='C:\s' --yes`")
            );
        }
        assert_eq!(
            marker_missing(store, r"C:\it's"),
            r"`ckpt ws adopt 'C:\it''s' --store='C:\my store'` repairs it"
        );
        for name in [".checkpoints", ".CHECKPOINTS"] {
            let store = Path::new(r"C:\p").join(name);
            let said = format!(r"run `ckpt save --store='C:\p\{name}'`");
            assert_eq!(first_project_save(&store), said);
        }
        assert_eq!(
            new_command(store, "it's", "--continue"),
            r"`ckpt ws new 'it''s' --store='C:\my store' --continue`"
        );
        assert!(!new_command(store, "a\"b", "--continue").contains("`ckpt"));
        assert_eq!(
            verify_command(store, r"C:\it's"),
            r"`ckpt ws verify 'C:\it''s' --store='C:\my store'`"
        );
        assert_eq!(
            status_command(store, r"C:\it's"),
            r"`ckpt ws status 'C:\it''s' --store='C:\my store'`"
        );
        // More backticks around a command than a path in it has.
        assert_eq!(code("x 'C:\\a`b'"), "``x 'C:\\a`b'``");
        assert_eq!(
            remove_empty_folder(r"C:\it's"),
            r"[IO.Directory]::Delete('C:\it''s')"
        );
        let all = [
            move_back(r"C:\a b", r"C:\c"),
            remove_folder(r"C:\a b"),
            remove_empty_folder(r"C:\a b"),
            tree_moved(r"C:\a"),
            path_resolves_elsewhere(store, r"C:\a", Path::new(r"C:\b")),
            marker_missing(store, r"C:\a"),
        ];
        for text in all {
            for refused in [
                "adopt <",
                "`ckpt ws new",
                "`ckpt ws restore",
                "mv ",
                "rm ",
                "rmdir",
            ] {
                assert!(!text.contains(refused), "{text}");
            }
        }
    }

    /// A `creating` record of a recycle.
    #[cfg(not(windows))]
    fn recycled(name: &str) -> Record {
        let record = format!(
            r#"{{"schema":2,"workspace_id":"ws-00ff","name":"{name}","path":"/w",
            "backend":"created","state":"creating","created_at":"t","last_seen_at":"t",
            "marker_nonce":"n","recycled_from":{{"workspace_id":"ws-0aa0","name":"a","op":"o"}}}}"#
        );
        Record::from_json(&checkpoint_format::parse_json(&record).unwrap()).unwrap()
    }

    #[cfg(not(windows))]
    #[test]
    fn an_own_recycle_that_stopped_is_ended_here() {
        let record = recycled("next");
        assert!(record.recycled_from.is_some());
        assert_eq!(
            unfinished_new(Path::new("/s"), &record),
            "`ckpt ws new next --continue` finishes it, `ckpt ws new next --abandon` lets go of it"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn a_name_that_reads_as_an_id_is_not_used() {
        for (name, is) in [
            ("ws-0aa0", "ws-00ff"),
            ("ws-AB", "ws-00ff"),
            ("ws-next", "ws-next"),
            ("ws-", "ws-"),
            ("agent", "agent"),
        ] {
            assert_eq!(selector(&recycled(name)), is, "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_cannot_be_printed_is_no_part_of_a_sentence() {
        use checkpoint_reconcile::restore_command::with_invocation;
        let given = std::ffi::OsStr::new("/a\nb");
        let said = with_invocation(Some(given), false, true, || {
            let flags = ["--all-foreign", "--yes"];
            describe_forget(Path::new("/a\nb"), None, &flags, |code| {
                format!("{code} drops them")
            })
        });
        assert!(said.starts_with("Run the ws forget verb"), "{said}");
        assert!(!said.contains("drops them"), "{said}");
    }

    #[cfg(not(windows))]
    #[test]
    fn a_name_is_one_argument_of_every_command() {
        let store = Path::new("/my store");
        let name = "it's `$(id)`";
        let quoted = r"'it'\''s `$(id)`'";
        for (command, said) in [
            (log_command(store, name), "log NAME"),
            (verify_command(store, name), "ws verify NAME"),
            (status_command(store, name), "ws status NAME"),
            (save_command(store, name), "ws save NAME"),
            (release_command(store, name), "ws release NAME"),
            (adopt_command(store, name), "ws adopt NAME"),
            (
                move_back_command(store, name),
                "ws reclaim NAME --move-back",
            ),
            (
                keep_branch_command(store, name),
                "ws reclaim NAME --keep-branch",
            ),
            (
                forget_command(store, Some(name), &["--yes"]),
                "ws forget NAME --yes",
            ),
        ] {
            let said = said.replace("NAME", quoted);
            assert_eq!(command, format!("``ckpt {said}``"));
        }
        // With the store that this command was given, if it was.
        use checkpoint_reconcile::restore_command::with_invocation;
        let given = std::ffi::OsStr::new("/my store");
        with_invocation(Some(given), false, true, || {
            assert_eq!(
                save_command(store, "a"),
                "`ckpt ws save a --store='/my store'`"
            );
            assert_eq!(
                sweep_command(store),
                "`ckpt ws reclaim --store='/my store' --stale --yes`"
            );
        });
    }

    #[cfg(not(windows))]
    #[test]
    fn the_other_platforms_keep_their_words() {
        assert_eq!(move_back("/t/x", "/w"), "mv /t/x /w");
        let store = Path::new("/my store");
        assert_eq!(sweep_command(store), "`ckpt ws reclaim --stale --yes`");
        assert_eq!(
            move_back_command(store, "a b"),
            "`ckpt ws reclaim 'a b' --move-back`"
        );
        assert_eq!(
            named_command(store, "@a", "--yes"),
            "`ckpt ws reclaim @a --yes`"
        );
        assert_eq!(remove_folder("/a b"), "rm -rf -- '/a b'");
        // More backticks around a command than a path in it has.
        assert_eq!(
            remove_repository("/a`b"),
            "remove it by hand (``rm -rf -- '/a`b'``)"
        );
        assert_eq!(remove_empty_folder("/a'b"), r"rmdir -- '/a'\''b'");
        assert_eq!(
            marker_missing(store, "/a b"),
            "`ckpt ws adopt '/a b'` repairs it"
        );
        assert_eq!(
            new_command(store, "it's `so`", "--abandon"),
            r"``ckpt ws new 'it'\''s `so`' --abandon``"
        );
        assert_eq!(
            path_resolves_elsewhere(store, "/a", Path::new("/b")),
            "/a now resolves to /b, not the registered /a; `ckpt ws adopt` the new location first"
        );
    }
}
