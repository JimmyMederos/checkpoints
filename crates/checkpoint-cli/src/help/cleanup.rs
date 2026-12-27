//! Commands that work across projects without opening a store up front.
use super::{workspace, Group, Verb, COMMON_FLAGS};

pub(super) fn common(verb: &Verb) -> &'static [&'static str] {
    match verb.name {
        "cleanup" | "projects" => &[],
        name if name == workspace::SETUP_HOLDER_SCAN.name => &[],
        _ => &COMMON_FLAGS,
    }
}

pub(super) const PROJECTS: Verb = Verb {
    name: "projects",
    group: Group::Workspaces,
    summary: "remember local Git projects for cleanup (Linux)",
    usage: &[
        "ckpt projects add <directory>... [--json]",
        "ckpt projects [list] [--json]",
        "ckpt projects remove <directory>... [--json]",
    ],
    about: "A private list in $XDG_STATE_HOME/ckpt (default ~/.local/state/ckpt).
Adding a repository makes no save and starts no timer. A linked worktree
and the main checkout name the same project. Removing a project only
forgets the entry. Its worktrees and saved files stay where they are.",
    flags: &[("--json", "machine-readable project list or changes")],
    exit: "3 when a listed project could not be confirmed.",
    examples: &[
        "ckpt projects add .",
        "ckpt projects list",
        "ckpt projects remove .",
    ],
};

pub(super) const CLEANUP: Verb = Verb {
    name: "cleanup",
    group: Group::Workspaces,
    summary: "inspect agent worktrees and quarantine selected ones (Linux)",
    usage: &[
        "ckpt cleanup inventory <project> [--json]",
        "ckpt cleanup [plan] [<project>...] [--idle <age>] [--sudo-scan] [--json]",
        "ckpt cleanup -i [<project>...] [--idle <age>] [--sudo-scan] [--pick <ids>]",
        "                 [--output-only] (also for plan and apply)",
        "ckpt cleanup history [<project>...] [--find <text>] [--json]",
        "ckpt cleanup apply <id>... --yes [--handoff] [--root <project>]",
        "                   [--idle <age>] [--sudo-scan] [--json]",
    ],
    about: "Inventory measures logical bytes on Linux, Windows and macOS. It cannot
authorize cleanup. The other modes are Linux only.

Without paths, inspect registered projects or the current repository if
the list is empty. Plan and history write nothing. The main checkout
is excluded. Estimates count allocated blocks of single-link files.
A merged branch or an idle directory is only evidence for review.

Use -i at a terminal to inspect, sort and select numbered rows. Review
the full paths and exclusions before confirming. Nothing starts selected.
Use merged to show clean handoffs in the main checkout's history first.
In that order, s page marks only the visible merged handoffs for review.
Use suggest to mark released rows with output and no work to review.
Use h for recovery commands, h <text> to search, r to refresh and q to quit.

With --output-only, only the listed detected output is removed, without
a rescue. The workspace stays in place. Use the flag on both plan and
apply. Custom exclusions stay blocked.

Stop writers and review exclusions first. Apply checks the selected IDs
again. If needed it creates a private store and saves the project once.
It saves and verifies working files, quarantines the tree and removes
excluded output. Remaining files stay for at least 24 hours, until a
separate purge. Concurrent writes can still race the last check.",
    flags: &[
        (
            "-i, --interactive",
            "review and confirm selections in the terminal",
        ),
        (
            "--output-only",
            "remove only detected output and leave the tree in place",
        ),
        (
            "--pick <ids>",
            "preselect comma-separated preview IDs in -i, still requires confirmation",
        ),
        (
            "--find <text>",
            "search history for a path, branch, commit, workspace or save",
        ),
        (
            "--context <file>",
            "optional session and GitHub report, absolute path, one project",
        ),
        ("--json", "machine-readable report with recovery commands"),
        (
            "--idle <age>",
            "minimum inactivity, default 24h (e.g. 7d or 90m)",
        ),
        (
            "--sudo-scan",
            "use the installed holder helper for unreadable processes (or CKPT_SUDO_SCAN=1)",
        ),
        ("--root <project>", "limit apply to this project"),
        (
            "--handoff",
            "confirm ownership and completion of selected unreleased or external trees",
        ),
        (
            "--yes",
            "required with apply to authorize the exact selected trees",
        ),
    ],
    exit: "1 for a refused selection, 3 for incomplete inspection.",
    examples: &[
        "ckpt cleanup .",
        "ckpt cleanup -i",
        "ckpt cleanup plan --json",
        "ckpt cleanup history",
    ],
};
