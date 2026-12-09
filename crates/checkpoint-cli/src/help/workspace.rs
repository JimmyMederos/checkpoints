//! Workspace help paragraphs.

pub(super) const STATUS_ABOUT: &str = "\
Classifies a working tree: project data, git-tracked, ignored (.ckptignore)
and cannot-tell. Reports git facts and whether the workspace's save head
already holds the tree. An unmanaged tree compares the current project head.
<path> defaults to here. The store defaults to the root's valid workspace
marker, then <path>/.checkpoints. Marker and registry identity must agree
for a registered tree. Checkpoints skips stat cache updates and disables Git's
optional index refresh. Configured Git clean or process filters may run and
write when Git rechecks files.
On macOS, Checkpoints skips and reports mounted volumes inside the tree,
including under ignored paths.";

pub(super) const LIST_ABOUT: &str = "\
Lists registered workspaces with a cheap health check (path present, marker
agrees). A vanished tree stays listed as MISSING. --status adds the full
`ckpt ws status` of each present tree. Configured Git clean or process
filters may run and write when Git rechecks files.";

/// macOS selects a workspace to release only by exact name or id (#79).
pub(super) const RELEASE_USAGE: &str = if cfg!(target_os = "macos") {
    "ckpt ws release <name|id> [--undo] [--store <dir>] [--json]"
} else {
    "ckpt ws release <name|id|path> [--undo] [--store <dir>] [--json]"
};

pub(super) const RELEASE_ABOUT: &str = if cfg!(target_os = "macos") {
    "\
Records that a ready workspace is no longer in use. Stale reclaim treats
release as activity evidence and still checks idleness and process use.
--undo takes the release back. On macOS these modes update only the APFS
registry. Git worktree locks stay in place. Undo preserves imported
systemd sessions and records the user's intent to keep the workspace."
} else {
    "\
Records that the agent or person that owns a workspace is done with it.
`ckpt ws reclaim --stale` treats that as the strongest sign the tree may be
cleaned up; it still checks that the tree is idle and that no process uses
it. --undo takes the release back. Only a ready workspace can be released.
Changes the registry record only, never the tree."
};
