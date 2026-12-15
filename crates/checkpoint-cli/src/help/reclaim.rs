//! The page of `ckpt help ws reclaim`.

use super::{Group, Verb};

pub(super) const RECLAIM: Verb = Verb {
    name: "ws reclaim",
    group: Group::Workspaces,
    summary: "delete a workspace's tree (experimental; see known limits)",
    usage: USAGE,
    about: ABOUT,
    flags: FLAGS,
    exit: "3 when something could not be read or compared.",
    examples: EXAMPLES,
};

const USAGE: &[&str] = if cfg!(windows) {
    &["ckpt ws reclaim <name|id|path> [--dry-run | --yes] [--keep-branch]"]
} else {
    &[
        "ckpt ws reclaim <name|id|path> [--dry-run | --yes] [--keep-branch]",
        "ckpt ws reclaim --stale [--dry-run | --yes [--purge-only]] [--idle <age>] [--grace <age>]",
        "    [--released-only] [--sudo-scan]",
        "ckpt ws reclaim <name|id|path> --move-back",
    ]
};

const ABOUT: &str = if cfg!(windows) {
    "\
Deletes a workspace's whole tree. First its project data is saved on the
workspace's rescue head and verified (every object read back and hashed,
the tree compared again) BEFORE anything is deleted. What .ckptignore names
(build output) is freed without a rescue and its size is printed first.
--dry-run prints the plan; without --yes it is printed and refused. It
refuses on unreadable paths (exit 3), unpushed commits (push, or
--keep-branch for a linked worktree), stashes, a merge or rebase, nested
repositories. The tree is renamed into a trash area beside it, then
deleted; rerun to finish a reclaim that stopped.

Windows does not move or delete a folder that a program uses. The programs
in the way are named, and nothing is changed until they are closed: a
terminal or editor opened in the workspace counts. It also refuses a tree
in OneDrive or another sync folder, and one with a cloud placeholder, a
case-sensitive folder or a bind link in it. Named data streams (alternate
data) are not saved; the plan counts them.

The files come back with `ckpt restore-files <rescue head> --root=<empty
dir> --accept-different-root`, which the output prints for PowerShell. `ws
restore`, --stale and --move-back do not run on Windows yet."
} else {
    "\
Deletes a workspace's whole tree. First its project data is saved on the
workspace's rescue head and verified (every object read back and hashed,
the tree compared again) BEFORE anything is deleted. What .ckptignore names
(build output) is freed without a rescue and its size is printed first.
--dry-run prints the plan; without --yes it is printed and refused. It
refuses on unreadable paths (exit 3), unpushed commits (push, or
--keep-branch for a linked worktree), stashes, a merge or rebase, nested
repositories. The tree is renamed into a trash area beside it, then
deleted; rerun to finish a reclaim that stopped.

--stale works on every workspace. A ready one is taken when it is idle
(no change for --idle, 24h), no process uses it, all of it is yours (and,
with --released-only, it was `ws release`d): rescued, moved into
quarantine, looked at again, its build output freed. After --grace (24h)
a run compares every remaining file with the rescue and deletes the tree
only if it matches; otherwise it is held. --move-back returns a
quarantined or held tree. Uninspectable processes of yours mean
cannot-tell unless --sudo-scan reads them through sudo -n."
};

const NOT_ON_WINDOWS: &str = "not on Windows yet";

const FLAGS: &[(&str, &str)] = if cfg!(windows) {
    &[
        ("--dry-run", "print the plan and change nothing"),
        ("--yes", "go ahead (after reading the plan)"),
        (
            "--keep-branch",
            "leave the branch of a linked git worktree in the shared repository",
        ),
        ("--stale", NOT_ON_WINDOWS),
        ("--idle <age>", NOT_ON_WINDOWS),
        ("--grace <age>", NOT_ON_WINDOWS),
        ("--released-only", NOT_ON_WINDOWS),
        ("--sudo-scan", NOT_ON_WINDOWS),
        ("--move-back", NOT_ON_WINDOWS),
        ("--purge-only", NOT_ON_WINDOWS),
    ]
} else {
    &[
        ("--dry-run", "print the plan and change nothing"),
        ("--yes", "go ahead (after reading the plan)"),
        (
            "--keep-branch",
            "leave the branch of a linked git worktree in the shared repository",
        ),
        (
            "--stale",
            "every workspace: quarantine the stale, purge the due",
        ),
        (
            "--idle <age>",
            "with --stale: no change for this long (24h, 90m, 7d)",
        ),
        (
            "--grace <age>",
            "with --stale: how long quarantine lasts (24h)",
        ),
        (
            "--released-only",
            "with --stale: only workspaces marked `ws release`",
        ),
        (
            "--sudo-scan",
            "with --stale: read uninspectable processes (sudo -n; on by CKPT_SUDO_SCAN=1)",
        ),
        (
            "--move-back",
            "return a quarantined or held tree to its path",
        ),
        (
            "--purge-only",
            "with --stale --yes: only purge due quarantines (for a timer)",
        ),
    ]
};

const EXAMPLES: &[&str] = if cfg!(windows) {
    &[
        "ckpt ws reclaim agent-2 --dry-run",
        "ckpt ws reclaim agent-2 --yes",
    ]
} else {
    &[
        "ckpt ws reclaim agent-2 --dry-run",
        "ckpt ws reclaim agent-2 --yes",
        "ckpt ws reclaim --stale --dry-run --idle 48h",
        "ckpt ws reclaim --stale --yes --sudo-scan",
    ]
};
