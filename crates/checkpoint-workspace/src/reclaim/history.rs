//! The refusals about history that exists nowhere else, asked by a
//! reclaim's plan, again after its move into the trash, and by a recycle.

use std::path::Path;

use super::{delete, vcs, Blocker, VcsReclaim};
use crate::git::Vcs;
use crate::status::WorkspaceStatus;

/// The refusals about HISTORY that exists nowhere else: version-control
/// metadata hidden under an ignored path, tracked files git was told not to
/// watch or that have uncommitted edits under an ignored path, untracked
/// files git does not ignore under an ignored path, and the repository's own
/// state (unpushed commits and the rest). The plan asks them before anything is written; a reclaim asks them
/// again after the tree has moved into the trash, because a commit or an edit
/// can land in between.
/// Returns the blockers and the version-control facts behind them. A
/// recycle's plan (`recycle`, which keeps the branch) does not ask how many
/// commits no remote has: no blocker of a kept branch reads it, and it is
/// reported as 0.
pub(crate) fn history_blockers(
    tree: &Path,
    status: &WorkspaceStatus,
    keep_branch: bool,
    recycle: bool,
) -> (Vec<Blocker>, VcsReclaim) {
    let mut blockers: Vec<Blocker> = Vec::new();
    // Protected metadata beneath an IGNORED path: the walk prunes the
    // directory above it, so a nested repository there is never listed and
    // would be deleted with its history. Its own refusal, naming the path.
    if !status.protected_in_ignored.is_empty() {
        blockers.push(Blocker::verdict(
            "ws/nested-vcs-ignored",
            format!(
                "version-control metadata inside an ignored directory would be deleted \
                 without rescue, and its history exists nowhere else unless you know it \
                 does: {}. The ignore policy ignores the directory above it, so it is neither \
                 saved nor looked at; push or move the repository out, or stop ignoring \
                 its directory",
                status
                    .protected_in_ignored
                    .iter()
                    .take(5)
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    // An entry left at a private aside name by a removal or a restore that
    // stopped, anywhere, ignored paths included: its original name is
    // recorded nowhere, so it can be neither rescued as itself nor deleted
    // as build output (H136).
    if !status.aside.is_empty() {
        blockers.push(Blocker::verdict(
            "ws/aside-entry",
            delete::aside_message(&status.aside, tree),
        ));
    }
    // A file git tracks, beneath an ignored path, with uncommitted changes.
    // Ignored content is removed without rescue because git (or nobody) has
    // it; a tracked file whose working copy differs from the commit is the
    // one case where the working copy is the only copy. Git status is
    // already in hand, so cross-reference it with the ignored roots.
    if let Vcs::Git(facts) = &status.vcs {
        let under_ignored = |path: &str| {
            let roots = &status.classification.ignored_roots;
            // real-path: both repo-relative, as git spells them.
            roots.iter().any(|root| {
                path == root.path
                    || path
                        .strip_prefix(root.path.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        };
        // Files git was told not to watch (skip-worktree, assume-unchanged)
        // hide their edits from `git status`, so "no modified paths" proves
        // nothing about them: under an ignored path they are refused as they
        // stand.
        let mut hidden: Vec<&str> = facts
            .hidden
            .iter()
            .map(String::as_str)
            .filter(|path| under_ignored(path))
            .collect();
        hidden.sort_unstable();
        if !hidden.is_empty() {
            blockers.push(Blocker::verdict(
                "ws/hidden-changes-ignored",
                format!(
                    "{} tracked file(s) under an ignored path are marked skip-worktree or \
                     assume-unchanged, so git cannot show whether they were edited, and \
                     the ignore policy keeps them out of the rescue: {}. Clear the flag \
                     (`git update-index --no-skip-worktree` / `--no-assume-unchanged`) and \
                     commit any edit, or stop ignoring their directory",
                    hidden.len(),
                    hidden
                        .iter()
                        .take(5)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
        let mut edited: Vec<&str> = facts
            .view
            .modified
            .iter()
            .map(String::as_str)
            .filter(|path| under_ignored(path))
            .collect();
        edited.sort_unstable();
        if !edited.is_empty() {
            blockers.push(Blocker::verdict(
                "ws/modified-tracked-ignored",
                format!(
                    "{} tracked file(s) under an ignored path have changes git does not hold, \
                     and the ignore policy keeps them out of the rescue, so deleting the tree \
                     would lose them: {}. Commit them, or stop ignoring their directory",
                    edited.len(),
                    edited
                        .iter()
                        .take(5)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
        // An untracked file git does not ignore, beneath a path `.ckptignore`
        // ignores, is in no commit and in no rescue. `.ckptignore` is looser
        // than git's rules (an unanchored name matches in any directory, and
        // a trailing `/` matches a file too), so `build/` can cover a source
        // package called `build` that git sees as new work (H123).
        let mut untracked: Vec<&str> = facts
            .untracked_paths
            .iter()
            .map(String::as_str)
            .filter(|path| under_ignored(path.trim_end_matches('/')))
            .collect();
        untracked.sort_unstable();
        if !untracked.is_empty() {
            blockers.push(Blocker::verdict(
                "ws/untracked-ignored",
                format!(
                    "{} untracked file(s) under an ignored path are in no commit, and \
                     the ignore policy keeps them out of the rescue, so deleting the tree would \
                     lose them: {}. A `.ckptignore` line matches a name in any directory, not only \
                     at the root. Commit them or move them out of the ignored path; if they \
                     are build output, add them to `.gitignore` as well",
                    untracked.len(),
                    untracked
                        .iter()
                        .take(5)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
    }
    // Version control.
    let vcs_facts = if recycle && keep_branch {
        vcs::probe_last_look(tree)
    } else {
        vcs::probe(tree)
    };
    blockers.extend(vcs::blockers(&vcs_facts, keep_branch));
    // The status's own git facts gate the checks above (H3 reads them). When
    // they could not be obtained for a tree that is, or appears to be, a
    // repository (git failing on a corrupt index, say), the tracked-and-edited
    // question is unanswered, so this is "cannot tell", not "nothing found".
    if let Vcs::Unknown { reason } = &status.vcs {
        let git_absent = reason.contains("not found");
        if (!git_absent || inside_a_repository(tree))
            && !blockers.iter().any(|b| b.code == "ws/vcs-unknown")
        {
            blockers.push(Blocker::cannot_tell(
                "ws/vcs-unknown",
                format!(
                    "the version-control state could not be read ({reason}), so edits git \
                     tracks but has not committed cannot be ruled out"
                ),
            ));
        }
    }

    (blockers, vcs_facts)
}

/// Does `tree` or any directory above it hold a `.git`? (Used only to decide
/// whether git being unavailable matters.)
fn inside_a_repository(tree: &Path) -> bool {
    tree.ancestors()
        .any(|dir| !crate::staging::gone(&dir.join(".git")))
}
