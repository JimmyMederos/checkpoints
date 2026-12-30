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

const USAGE: &[&str] = &[
    "ckpt ws reclaim <name|id|path> [--dry-run | --yes] [--keep-branch]",
    "ckpt ws reclaim --stale [--dry-run | --yes [--purge-only]] [--idle <age>] [--grace <age>]",
    "    [--released-only] [--sudo-scan]",
    #[cfg(target_os = "linux")]
    "ckpt ws reclaim --stale --purge-only [--pick <id,...>] [--grace <age>] [--dry-run | --yes]",
    "ckpt ws reclaim <name|id|path> --move-back",
];

const ABOUT: &str = if cfg!(windows) {
    "\
Deletes a workspace's whole tree, after its project data is saved on its
rescue head and verified. What .ckptignore names (build output), or with
none the build output ckpt detects (see ws status), is freed without a
rescue. --dry-run prints the plan; without --yes it is printed and
refused. It refuses on unreadable paths (exit 3), unpushed commits (push, or
--keep-branch for a linked worktree), stashes, a merge or rebase, nested
repositories. Rerun to finish a reclaim that stopped.

A tree that a program uses (a terminal opened in it counts) is left as it is
and the programs are named. So is one in a sync folder (OneDrive), or with a
cloud placeholder, a case-sensitive folder or a bind link. Named data streams
are not saved; the plan counts them. `ckpt ws restore` brings it back.

--stale takes every workspace that is idle (no change for --idle, 24h), used
by no program and all yours (with --released-only, also `ws release`d). It is
rescued, moved into quarantine and its build output freed; after --grace (24h)
a run deletes it if it matches the rescue, and holds it if not. --move-back
returns it. What is not certain is left alone. Idle must also show in the
volume's change journal, since `ws new`, `ws release` or a --stale --yes. One
with named data streams is never taken."
} else {
    "\
Deletes a workspace's whole tree. First its project data is saved on the
workspace's rescue head and verified (every object read back and hashed,
the tree compared again) BEFORE anything is deleted. What .ckptignore names
(build output), or with none the build output ckpt detects (see ws status),
is freed without a rescue and its size is printed first.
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

const FLAGS: &[(&str, &str)] = &[
    ("--dry-run", "print the plan and change nothing"),
    ("--yes", "go ahead (after reading the plan)"),
    (
        "--keep-branch",
        "keep the linked worktree branch in the shared repo",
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
        if cfg!(target_os = "linux") {
            "quarantine time (24h) or a longer minimum to purge"
        } else {
            "how long a new quarantine lasts (24h)"
        },
    ),
    (
        "--released-only",
        "with --stale: only workspaces marked `ws release`",
    ),
    (
        "--sudo-scan",
        if cfg!(windows) {
            "does nothing on Windows, which does not need it"
        } else {
            "retry via sudo -n (also enabled by CKPT_SUDO_SCAN=1)"
        },
    ),
    (
        "--move-back",
        "return a quarantined or held tree to its path",
    ),
    (
        "--purge-only",
        if cfg!(target_os = "linux") {
            "purge due trees in the entire store unless scoped"
        } else {
            "with --stale --yes, purge due trees in the whole store"
        },
    ),
    #[cfg(target_os = "linux")]
    (
        "--pick <id,...>",
        "only purge these preview IDs. Keep --pick with --yes",
    ),
];

const EXAMPLES: &[&str] = if cfg!(windows) {
    &[
        "ckpt ws reclaim agent-2 --dry-run",
        "ckpt ws reclaim agent-2 --yes",
        "ckpt ws reclaim --stale --dry-run --idle 48h",
        "ckpt ws reclaim --stale --yes",
    ]
} else {
    &[
        "ckpt ws reclaim agent-2 --dry-run",
        "ckpt ws reclaim agent-2 --yes",
        "ckpt ws reclaim --stale --dry-run --idle 48h",
        #[cfg(target_os = "linux")]
        "ckpt ws reclaim --stale --purge-only --dry-run --grace 7d",
    ]
};
