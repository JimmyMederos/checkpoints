//! Where a new workspace goes: the default slot, the target and its parent,
//! and the git facts a plan checks first (umask, revisions, the new branch).

use super::*;

/// The workspaces directory beside the project: `<project parent>/<project
/// name>.ws`.
pub fn workspaces_dir(project_root: &Path) -> Option<PathBuf> {
    let base = project_root.file_name()?.to_str()?;
    Some(project_root.with_file_name(format!("{base}.ws")))
}

/// The prefix of a neutral slot folder: `slot-01`, `slot-02`, ...
pub const SLOT_PREFIX: &str = "slot-";

/// The default target: the lowest free neutral slot,
/// `<project parent>/<project name>.ws/slot-NN` (two digits at least). A
/// slot is free when nothing is at its path, no live record names it (as
/// its path or a restore's target) and git has no worktree registered
/// there. The workspace's name lives only in the
/// registry (`ckpt ws path <name>` prints the folder), so a later workspace
/// can take the same folder over, warm build output and all (`ws new
/// --recycle`): build tools tie their output to the absolute path.
pub fn default_target(
    project_root: &Path,
    common_dir: &Path,
    listing: &crate::registry::Listing,
) -> Option<PathBuf> {
    let dir = workspaces_dir(project_root)?;
    let real_dir = checkpoint_fs::ntfs::real_path(&dir).unwrap_or_else(|_| dir.clone());
    let same = checkpoint_fs::ntfs::same_path;
    let claimed = |path: &Path| {
        listing.records.iter().any(|r| {
            !crate::registry::is_history(&r.state)
                && (same(Path::new(&r.path), path)
                    || r.restore
                        .as_ref()
                        .is_some_and(|op| op.in_progress() && same(Path::new(&op.target), path)))
        })
    };
    // A registration git still has (a locked one whose tree was deleted by
    // hand) would take a tree attached there over: skipped, its `gitdir`
    // resolved as `registration_of` resolves it, relative ones too (review
    // round 5, finding 2), compared ignoring case when the repository says
    // its filesystem does (review round 6, finding 7c).
    let registered = crate::restore::git::registrations(common_dir);
    let ignorecase = !registered.is_empty() && crate::git::ignorecase(common_dir);
    let registered: Vec<_> = registered
        .iter()
        .map(|r| crate::restore::git::Place::of(&r.tree, ignorecase))
        .collect();
    let held = |path: &Path| {
        claimed(path)
            || (!registered.is_empty() && {
                let here = crate::restore::git::Place::of(path, ignorecase);
                registered.iter().any(|r| r.is(&here))
            })
    };
    (1..10_000u32)
        .map(|n| format!("{SLOT_PREFIX}{n:02}"))
        .find(|slot| {
            let at = dir.join(slot);
            std::fs::symlink_metadata(&at).is_err() && !held(&at) && !held(&real_dir.join(slot))
        })
        .map(|slot| dir.join(slot))
}

/// The parent must be a directory other users cannot rename entries in.
pub(crate) fn refuse_unsafe_parent(parent: &Path) -> Result<(), CheckpointError> {
    let meta = std::fs::metadata(parent).map_err(|err| {
        fail(
            "ws/new-no-parent",
            format!(
                "{} does not exist or cannot be read ({err}); ws new creates only the \
                 workspace directory itself (and the default <project>.ws directory)",
                parent.display()
            ),
        )
    })?;
    if !meta.is_dir() {
        return Err(fail(
            "ws/new-no-parent",
            format!("{} is not a directory", parent.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.mode();
        let me = checkpoint_fs::account::effective_uid();
        let foreign_owner = me.is_some_and(|me| meta.uid() != me && meta.uid() != 0);
        let world_renames = mode & 0o002 != 0 && mode & 0o1000 == 0;
        if foreign_owner || world_renames {
            return Err(fail(
                "ws/new-parent-unsafe",
                format!(
                    "{} is {}, so another user could rename the new tree or its staging \
                     directory while it is written; choose a directory only you control",
                    parent.display(),
                    if foreign_owner {
                        "owned by another user"
                    } else {
                        "writable by everyone without the sticky bit"
                    }
                ),
            ));
        }
    }
    // The Windows form (HAZARDS W28): an owner, or an allow entry (one only
    // new entries inherit included), that lets someone other than this user,
    // the administrators or the system delete or rename its entries.
    #[cfg(windows)]
    {
        let shared = checkpoint_fs::windows_directory_shared_with(parent).map_err(|err| {
            fail(
                "ws/new-parent-unsafe",
                format!(
                    "cannot read who may change {} ({err}); choose a directory only you control",
                    parent.display()
                ),
            )
        })?;
        if let Some(how) = shared {
            return Err(fail(
                "ws/new-parent-unsafe",
                format!(
                    "{} is {how}, so another user could rename the new tree or its staging \
                     directory while it is written; choose a directory only you control \
                     ({} lists who may change it)",
                    parent.display(),
                    shown_by("icacls", parent)
                ),
            ));
        }
    }
    Ok(())
}

/// [`refuse_unsafe_parent`] for a workspace, and on Windows the volume and
/// folder rules too ([`refuse_unadmitted_volume`]).
pub(crate) fn admit_parent(parent: &Path) -> Result<(), CheckpointError> {
    refuse_unsafe_parent(parent)?;
    #[cfg(windows)]
    refuse_unadmitted_volume(parent)?;
    Ok(())
}

/// A workspace lives only in a folder of a local, fixed NTFS volume that
/// compares names as NTFS usually does (not a case-sensitive folder, D7)
/// and that no cloud sync client keeps (D9): see
/// `checkpoint_fs::windows_workspace_admission`. A new tree inherits its
/// parent's case sensitivity, so the parent decides.
#[cfg(windows)]
pub(crate) fn refuse_unadmitted_volume(parent: &Path) -> Result<(), CheckpointError> {
    unadmitted(parent, checkpoint_fs::windows_workspace_admission(parent))
}

/// `command` about the folder `path`, between backticks.
#[cfg(windows)]
fn shown_by(command: &str, path: &Path) -> String {
    let path = checkpoint_format::shell_quote(&path.to_string_lossy());
    crate::reclaim::advice::code(&format!("{command} {path}"))
}

/// The refusal for what [`checkpoint_fs::windows_workspace_admission`]
/// answered about `parent`.
#[cfg(windows)]
fn unadmitted(
    parent: &Path,
    answer: std::io::Result<Option<checkpoint_fs::Unadmitted>>,
) -> Result<(), CheckpointError> {
    use checkpoint_fs::Unadmitted;
    let shown = parent.display();
    match answer {
        Ok(None) => Ok(()),
        Ok(Some(Unadmitted::Volume(what))) => Err(fail(
            "ws/new-volume-unsupported",
            format!(
                "{shown} is on {what}; workspaces need a local, fixed NTFS volume. Choose a \
                 folder on one with --path"
            ),
        )),
        Ok(Some(Unadmitted::CaseSensitive)) => Err(fail(
            "ws/new-case-sensitive",
            format!(
                "{shown} is a case-sensitive folder, and a workspace made in it would be one \
                 too; workspaces assume NTFS's case-insensitive names. Choose another folder \
                 with --path ({} shows the flag)",
                shown_by("fsutil file queryCaseSensitiveInfo", parent)
            ),
        )),
        Ok(Some(Unadmitted::CloudSync(how))) => Err(fail(
            "ws/new-cloud-sync",
            format!(
                "{how}: a sync client uploads what a workspace writes, deletes in the cloud what \
                 a reclaim removes, and downloads what a rescue reads. Choose a folder outside \
                 OneDrive (or any other sync client) with --path"
            ),
        )),
        Err(err) => Err(fail(
            "ws/new-volume-unsupported",
            format!(
                "cannot tell which volume {shown} is on, or whether a sync client keeps it \
                 ({err}); choose a folder on a local NTFS volume with --path"
            ),
        )),
    }
}

/// `<raw>` absolute, its parent's symlinks resolved, its own name kept.
pub(super) fn resolve_target(raw: &Path) -> Result<(PathBuf, bool), CheckpointError> {
    let absolute = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| fail("ws/new-target-invalid", e.to_string()))?
            .join(raw)
    };
    let lexical = lexical_resolve(&absolute);
    let (Some(parent), Some(name)) = (lexical.parent(), lexical.file_name()) else {
        return Err(fail(
            "ws/new-target-invalid",
            format!("{} names no new directory", raw.display()),
        ));
    };
    let Some(name_text) = name.to_str() else {
        return Err(fail(
            "ws/new-target-invalid",
            format!("{} is not valid UTF-8", raw.display()),
        ));
    };
    // Win32 would make another name of it (`odd.` is created as `odd`).
    if cfg!(windows) {
        if let Some(why) = checkpoint_fs::ntfs::unwritable_reason(name_text) {
            return Err(fail(
                "ws/new-target-invalid",
                format!("{} cannot be created on Windows: {why}", raw.display()),
            ));
        }
    }
    match checkpoint_fs::ntfs::canonicalize_plain(parent) {
        Ok(real) => Ok((real.join(name), false)),
        Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => Err(fail(
            "ws/new-target-invalid",
            format!(
                "the new workspace cannot go under {}: {err}",
                parent.display()
            ),
        )),
        Err(_) => {
            // The default `.ws` directory may not exist yet: its own parent
            // must.
            let grand = parent
                .parent()
                .and_then(|g| checkpoint_fs::ntfs::canonicalize_plain(g).ok());
            let dir_ok = !cfg!(windows)
                || parent
                    .file_name()
                    .and_then(|d| d.to_str())
                    .is_some_and(|d| checkpoint_fs::ntfs::unwritable_reason(d).is_none());
            match (grand.filter(|_| dir_ok), parent.file_name()) {
                (Some(grand), Some(dir)) => Ok((grand.join(dir).join(name), true)),
                _ => Err(fail(
                    "ws/new-no-parent",
                    format!("{} does not exist", parent.display()),
                )),
            }
        }
    }
}

/// The current process umask (git applies it to every file it creates).
pub(crate) fn umask() -> u32 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(value) = line.strip_prefix("Umask:") {
                    if let Ok(mask) = u32::from_str_radix(value.trim(), 8) {
                        return mask & 0o777;
                    }
                }
            }
        }
    }
    0o022
}

/// `git rev-parse` for what the in-process reader does not evaluate.
pub(crate) fn rev_parse(root: &Path, rev: &str) -> Result<Option<String>, CheckpointError> {
    let spec = format!("{rev}^{{commit}}");
    match git_run(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
    ) {
        Ok(out) => {
            let text = git_text(out);
            // SHA-1 (40) or SHA-256 (64) object ids.
            if (text.len() == 40 || text.len() == 64) && text.bytes().all(|c| c.is_ascii_hexdigit())
            {
                Ok(Some(text))
            } else {
                Ok(None)
            }
        }
        Err(crate::git::GitError::Failed { .. }) => Ok(None),
        Err(err) => Err(fail(
            "ws/new-git-unavailable",
            format!("git could not resolve {rev:?}: {}", err.reason()),
        )),
    }
}

/// What to do with a branch that has the name of the new one: on Windows, where
/// it is most often the one that a `ws new --abandon` kept.
#[cfg(windows)]
fn use_or_remove(project: &Path, branch: &str) -> String {
    use crate::reclaim::advice::{code, quoted};
    let Some(remove) = remove_branch(project, branch) else {
        return ". No command here can name it, because Windows PowerShell 5.1 passes no double \
                quote on to a program"
            .to_string();
    };
    let shown = quoted(branch);
    format!(
        ". To work on the one that is there, make the workspace with {}, then run {} in it. \
         {remove} removes it, unless Git finds commits in it alone",
        code(&format!("--detach --rev {shown}")),
        code(&format!("git switch {shown}"))
    )
}

#[cfg(not(windows))]
fn use_or_remove(_: &Path, _: &str) -> &'static str {
    ""
}

/// What removes `branch` of the repository of `project`, as a command between
/// backticks: one that Git refuses while a worktree has it, or while it has
/// commits that the project has nowhere else. `None`: no command can say it. A
/// control character is not shown as it is, a path that is not UTF-8 cannot be,
/// and Windows PowerShell 5.1 passes no `"` on to a program.
pub(super) fn remove_branch(project: &Path, branch: &str) -> Option<String> {
    use crate::reclaim::advice::{code, quoted};
    let project = project.to_str()?;
    let shown = !project.chars().chain(branch.chars()).any(char::is_control);
    (shown && !(cfg!(windows) && branch.contains('"'))).then(|| {
        code(&format!(
            "git -C {} branch -d {}",
            quoted(project),
            quoted(branch)
        ))
    })
}

/// Refuse a new branch `git worktree add -b` would refuse; see the plan.
pub(crate) fn check_new_branch(project: &Path, branch: &str) -> Result<(), CheckpointError> {
    let refuse = |code: &'static str, why: String| {
        refusal(
            code,
            why,
            JsonObject::from([("branch", JsonValue::from(branch))]),
        )
    };
    match git_run(project, &["check-ref-format", "--branch", branch]) {
        Ok(out) if String::from_utf8_lossy(&out).trim() == branch => {}
        Ok(_) | Err(crate::git::GitError::Failed { .. }) => {
            return Err(refuse(
                "ws/new-bad-branch",
                format!(
                    "{branch:?} is not a branch name git accepts as written; name one with \
                     --branch, or use --detach"
                ),
            ))
        }
        Err(err) => {
            return Err(fail(
                "ws/new-git-unavailable",
                format!("git could not check the branch name: {}", err.reason()),
            ))
        }
    }
    // The branch itself and every ref below it (`for-each-ref` matches a
    // pattern and everything under it), and each of its ancestors.
    let full = format!("refs/heads/{branch}");
    let mut patterns = vec![full.clone()];
    let mut at = full.as_str();
    while let Some((up, _)) = at.rsplit_once('/') {
        if up == "refs/heads" {
            break;
        }
        patterns.push(up.to_string());
        at = up;
    }
    let mut args = vec!["for-each-ref", "--format=%(refname)"];
    args.extend(patterns.iter().map(String::as_str));
    let out = git_run(project, &args).map_err(|err| {
        fail(
            "ws/new-git-unavailable",
            format!("git could not list the branches: {}", err.reason()),
        )
    })?;
    for line in git_text(out).lines() {
        if line == full {
            return Err(refuse(
                "ws/new-branch-exists",
                format!(
                    "branch {branch} already exists; name a new one with --branch <name>, or \
                     use --detach{}",
                    use_or_remove(project, branch)
                ),
            ));
        }
        if line.starts_with(&format!("{full}/")) || full.starts_with(&format!("{line}/")) {
            return Err(refuse(
                "ws/new-branch-conflict",
                format!(
                    "branch {branch} cannot be created next to the existing ref {line} (one \
                     would have to be a directory of the other); name another with --branch, \
                     or use --detach"
                ),
            ));
        }
    }
    let out = git_run(project, &["worktree", "list", "--porcelain"]).map_err(|err| {
        fail(
            "ws/new-git-unavailable",
            format!("git could not list the worktrees: {}", err.reason()),
        )
    })?;
    if git_text(out)
        .lines()
        .any(|l| l.strip_prefix("branch ") == Some(full.as_str()))
    {
        return Err(refuse(
            "ws/new-branch-exists",
            format!("branch {branch} is checked out (unborn) in another worktree"),
        ));
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use checkpoint_fs::Unadmitted;

    /// Each refusal reads as one line of prose: no line break, no run of
    /// spaces where a source line was continued.
    #[test]
    fn each_admission_refusal_reads_as_one_line() {
        let parent = Path::new(r"C:\work");
        for (answer, code) in [
            (
                Ok(Some(Unadmitted::Volume("a network share".into()))),
                "ws/new-volume-unsupported",
            ),
            (Ok(Some(Unadmitted::CaseSensitive)), "ws/new-case-sensitive"),
            (
                Ok(Some(Unadmitted::CloudSync(
                    r"C:\work carries Offline".into(),
                ))),
                "ws/new-cloud-sync",
            ),
            (
                Err(std::io::Error::other("no answer")),
                "ws/new-volume-unsupported",
            ),
        ] {
            let err = unadmitted(parent, answer).unwrap_err();
            assert_eq!(err.code, code);
            assert!(
                !err.message.contains("  ") && !err.message.contains('\n'),
                "{:?}",
                err.message
            );
        }
        assert!(unadmitted(parent, Ok(None)).is_ok());
    }
}

/// The names ckpt writes at the root of a new tree: the marker, and the
/// gitfile's temporary (`register::admin::write_gitfile`). A commit that
/// tracks one would have that file overwritten or removed, so `ws new`
/// refuses it while planning, before anything is recorded or written.
/// Compared exactly, or under the NTFS fold where the new tree's
/// filesystem folds case (NTFS opens `.CHECKPOINT-WORKSPACE` for the
/// marker; a case-sensitive Linux tree holds both).
pub(super) fn refuse_tracked_reserved(
    project: &Path,
    commit: &str,
    case_insensitive: bool,
) -> Result<(), CheckpointError> {
    let reserved = [
        crate::registry::MARKER_FILE,
        crate::register::admin::GITFILE_TEMP,
    ];
    // `--full-tree`: the commit's root, whatever directory of the
    // repository the project (and so git's working directory) is.
    let out = git_run(
        project,
        &["ls-tree", "-z", "--name-only", "--full-tree", commit],
    )
    .map_err(|e| {
        fail(
            "ws/new-not-git",
            format!(
                "listing the root of commit {commit} failed ({})",
                e.reason()
            ),
        )
    })?;
    for raw in out.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        let name = String::from_utf8_lossy(raw);
        let hit = reserved.iter().find(|r| {
            if case_insensitive {
                checkpoint_fs::ntfs::same_name_any_case(&name, r)
            } else {
                name == **r
            }
        });
        if let Some(hit) = hit {
            return Err(fail(
                "ws/new-marker-tracked",
                format!(
                    "commit {} tracks {name}, a name ckpt writes at the root of every new \
                     workspace ({hit}); registering a worktree of it would overwrite or remove \
                     a tracked file; nothing was changed",
                    short(commit)
                ),
            ));
        }
    }
    Ok(())
}
