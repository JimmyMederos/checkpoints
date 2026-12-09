//! Workspace command help.

use super::{Group, Verb};

pub(super) const LIST_ABOUT: &str = if cfg!(target_os = "macos") {
    "\
Lists registered workspaces and checks their path and marker. A vanished
tree stays listed as MISSING. --status walks each present tree and is
unavailable on macOS."
} else {
    "\
Lists registered workspaces with a cheap health check (path present, marker
agrees). A vanished tree stays listed as MISSING. --status adds the full
`ckpt ws status` of each present tree, which walks every tree."
};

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

pub(super) const RELEASE: Verb = Verb {
    name: "ws release",
    group: Group::Workspaces,
    summary: "say a workspace's agent is done with it",
    usage: &[RELEASE_USAGE],
    about: RELEASE_ABOUT,
    flags: &[("--undo", "the workspace is in use again: not released")],
    exit: "",
    examples: &["ckpt ws release agent-2", "ckpt ws release agent-2 --undo"],
};

pub(super) const SETUP_HOLDER_SCAN: Verb = Verb {
    name: "ws setup-holder-scan",
    group: Group::Workspaces,
    summary: "show how to install and check the Linux holder-scan helper",
    usage: &["ckpt ws setup-holder-scan"],
    about: "\
Prints the commands and sudoers entry for installing the holder-scan helper
used by --sudo-scan. Checks the helper selected for scanning
(CKPT_HOLDER_SCAN when set, otherwise the default path) through sudo -n -l
and verifies passwordless invocation without using cached credentials. Run
the printed installation commands yourself.",
    flags: &[],
    exit: "3 when the helper setup could not be confirmed.",
    examples: &["ckpt ws setup-holder-scan"],
};
