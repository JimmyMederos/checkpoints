//! Commands that work across projects without opening a store up front.
use super::{workspace, Group, Verb, COMMON_FLAGS};

pub(super) fn common(verb: &Verb) -> &'static [&'static str] {
    match verb.name {
        "cleanup" | "projects" | "builds" | "agent" | "action" | "find" => &[],
        name if name == workspace::SETUP_HOLDER_SCAN.name => &[],
        _ => &COMMON_FLAGS,
    }
}

pub(super) const FIND: Verb = Verb {
    name: "find",
    group: Group::Workspaces,
    summary: "find saved versions of a file across local recovery sources (Linux)",
    usage: &[
        "ckpt find <name-or-relative-path> [--root <dir> | --all] [--limit <n>] [--json]",
        "          [--pick <id> [--against <id> | --into <new-directory>]]",
    ],
    about: "Match a complete filename or project-relative path, case sensitively.
Read checkpoint and rescue manifests, action history and output archive
receipts. Listing reads names only. Repeat the search with --pick to verify
and preview one file. Whole-save recovery commands remain separate.
Use --all to include deleted action roots.",
    flags: &[
        (
            "--root <dir>",
            "original checkout path, including a missing action root",
        ),
        (
            "--all",
            "registered projects and all private action histories",
        ),
        ("--limit <n>", "show 1 to 200 matches, default 25"),
        ("--pick <id>", "select a saved file from this search"),
        (
            "--against <id>",
            "compare the selection with another saved version",
        ),
        (
            "--into <new-directory>",
            "copy only the selected file, without replacing anything",
        ),
        ("--json", "include recovery argument arrays and coverage"),
    ],
    exit: "3 for unavailable sources or an incomplete search.",
    examples: &[
        "ckpt find parser.rs",
        "ckpt find src/parser.rs --all --json",
    ],
};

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
        "ckpt cleanup review [<project>...] [--idle <age>] [--sudo-scan] [--json]",
        "ckpt cleanup space [--budget <bytes>] [--idle <age>] [--sudo-scan] [--json]",
        "ckpt cleanup recommend [<project>...] [--idle <age>] [--sudo-scan]",
        "                       [--drive <path>] [--only <ids>] [--estimate]",
        "                       [-i | --pick <id> --yes [--handoff]] [--json]",
        "ckpt cleanup [plan] [<project>...] [--idle <age>] [--sudo-scan] [--json]",
        "ckpt cleanup -i [<project>...] [--idle <age>] [--sudo-scan] [--pick <ids>]",
        "                 [--output-only | --archive-output] (also plan/apply)",
        "ckpt cleanup --auto [--sudo-scan] [--json]",
        "ckpt cleanup off | status [--json]",
        "ckpt cleanup scan [--fresh] [--idle <age>] [--sudo-scan] [--json]",
        "ckpt cleanup policy <project> --idle <age> [--sudo-scan] [--yes] [--json]",
        "ckpt cleanup recover <archive-dir> <new-directory> [--json]",
        "ckpt cleanup history [<project>...] [--find <text>] [--json]",
        "ckpt cleanup apply <id>... --yes [--handoff] [--root <project>]",
        "                   [--idle <age>] [--sudo-scan] [--json]",
    ],
    about: "Inventory runs on Linux, Windows and macOS. Other modes require Linux.
Plan shows evidence. Review lists changes. Space estimates costs by device.
Recommend offers clean quarantines and recoverable archives. Main stays put.
Scan saves estimates. Status reads them. --auto schedules scans only.
Policy needs merged, released managed trees, no exclusions and 24h idle.
Stop writers first. Quarantine saves files and rechecks IDs before moving.
Excluded output is lost immediately. Purge is separate after 24h.
--output-only deletes detected output. --archive-output verifies gzip
copies first. Both keep the tree. Recover writes to a fresh directory.",
    flags: &[
        (
            "--budget <bytes>",
            "report space above this per-device storage limit",
        ),
        (
            "--drive <path>",
            "recommend only worktrees on the given device",
        ),
        (
            "--only <ids>",
            "narrow a recommendation to comma-separated tree IDs",
        ),
        (
            "--estimate",
            "price gzip and shared rescues before approval",
        ),
        ("--auto", "schedule inventory only, every 30 minutes"),
        ("--fresh", "inspect every tree during scan"),
        (
            "-i, --interactive",
            "review and confirm selections in the terminal",
        ),
        (
            "--output-only",
            "remove only detected output and leave the tree in place",
        ),
        (
            "--archive-output",
            "archive selected artifacts in private state",
        ),
        (
            "--pick <ids>",
            "mark IDs in -i or confirm one exact recommendation",
        ),
        (
            "--find <text>",
            "find a path, branch, commit, workspace or save",
        ),
        (
            "--context <file>",
            "session and GitHub report, absolute path, one project",
        ),
        ("--json", "machine-readable report with recovery commands"),
        (
            "--idle <age>",
            "minimum inactivity, default 24h (e.g. 7d or 90m)",
        ),
        (
            "--sudo-scan",
            "retry via the installed helper (or CKPT_SUDO_SCAN=1)",
        ),
        ("--root <project>", "limit apply to this project"),
        (
            "--handoff",
            "confirm you control the trees and all work is done",
        ),
        (
            "--yes",
            "authorize apply or run the specified quarantine policy",
        ),
    ],
    exit: "1 for a refused selection, 3 for incomplete inspection or stale status.",
    examples: &[
        "ckpt cleanup recommend --drive . --estimate",
        "ckpt cleanup -i",
        "ckpt cleanup plan --json",
        "ckpt cleanup history",
    ],
};

pub(super) const BUILDS: Verb = Verb {
    name: "builds",
    group: Group::Workspaces,
    summary: "inspect external Cargo output and coordinate agents (Linux)",
    usage: &[
        "ckpt builds add <project> <parent> [--allocate | --no-allocate]",
        "ckpt builds remove <parent>",
        "ckpt builds [list]",
        "ckpt builds scan [--idle <age>] [--sudo-scan]",
        "ckpt builds claim <checkout> <target> <agent>",
        "ckpt builds release <claim-id>",
        "ckpt builds plan <target> [--idle <age>] [--sudo-scan]",
        "ckpt builds apply <target> <id> --yes [--idle <age>] [--sudo-scan]",
        "ckpt builds run <checkout> <target> <agent> -- <command> [args...]",
    ],
    about: "Register the Git project with ckpt projects add first. Approve a parent
outside Git. Scan inspects its direct Cargo target directories, including
unclaimed ones. List reads the private records without scanning.

Use an existing target directory. Claim reserves it until release. Run
sets CARGO_TARGET_DIR and releases after a normal exit with no remaining
descendants. Check list after interruption. Stop writers before release.
Plan checks a released target for eligible Cargo binaries. Apply requires
a fresh ID and --yes. It verifies an archive before removing those files.
Use ckpt cleanup recover to recover copies in a new directory.",
    flags: &[
        (
            "--json",
            "structured results (put before --, child output goes to stderr)",
        ),
        (
            "--idle <age>",
            "minimum inactivity for scan, plan and apply, default 24h",
        ),
        ("--sudo-scan", "retry with the installed holder helper"),
        ("--allocate", "use this parent for automatic agent targets"),
        ("--no-allocate", "stop allocating here and keep discovery"),
        ("--yes", "authorize this exact build archive plan"),
    ],
    exit: "3 for incomplete inspection. Run returns the child exit code.",
    examples: &[
        "ckpt builds add . ~/builds",
        "ckpt builds scan --json",
        "ckpt builds run . ~/builds/ui agent-7 -- cargo check",
        "ckpt builds list --json",
    ],
};

pub(super) const AGENT: Verb = Verb {
    name: "agent",
    group: Group::Workspaces,
    summary: "reserve a checkout and optional Cargo target (Linux)",
    usage: &[
        "ckpt agent [--json]",
        "ckpt agent run [--register] [--record] [--task <text>] [<checkout>] -- <command> [args...]",
        "ckpt agent start [--register] --task <text> [<checkout>]",
        "               [--agent <name>] [--target <dir>] (also run)",
        "               [--allocate | --no-allocate] (also run)",
        "ckpt agent status [<id>]",
        "ckpt agent handoff [<id>] [--path <file>] [--json]",
        "ckpt agent list",
        "ckpt agent finish [<id>]",
    ],
    about: "Run ckpt agent to read the bundled instructions. Run wraps a command
in a session. It finishes on normal exit, including nonzero, unless
a descendant remains, ownership is uncertain or the final save is pending.
After interruption check agent list. Start and finish also work as hooks.
Handoff is a read-only summary of checkout ownership, build claim and linked actions.
Finish and run report outstanding work and cleanup blockers. For a wrapped
job use --json for the receipt or see the summary on terminal stderr.
Sessions alone save no files. Review ckpt action preview --json at the
checkout root before using run --record. Saves are unencrypted and skip
Git metadata and private names such as .env. Handoff --path checks only
the latest linked action's before save. Cleanup needs separate approval.

Run and start recognize CARGO_TARGET_DIR or CARGO_BUILD_TARGET_DIR under
approved build parents. Use builds add --allocate to set a default.
An explicit --allocate overrides Cargo variables and uses the project
default or a private cache. Only released, managed targets are reused.
Supply the session ID or CKPT_AGENT_SESSION to finish. Terminal finish
can confirm the current checkout. Sessions never expire or delete files.",
    flags: &[
        ("--register", "remember this Git project before starting"),
        ("--record", "run only. Save working files before and after a trusted command"),
        ("--path <file>", "handoff only. Verify one checkout-relative path"),
        ("--allocate", "assign a private Cargo target for this job"),
        ("--no-allocate", "skip automatic allocation for this job"),
        ("--task <text>", "describe the work in private state"),
        ("--agent <name>", "label the owner"),
        ("--target <dir>", "claim an external Cargo target too"),
        (
            "--json",
            "session details. Put before -- to send child output to stderr",
        ),
    ],
    exit: "Run returns the child exit code, or 128 plus its signal. Check release_pending.",
    examples: &[
        "ckpt agent run --register --allocate -- cargo test",
        "ckpt agent run --record -- python3 refactor.py",
        "ckpt agent handoff <id> --path notes.md --json",
        "ckpt agent start --task 'Fix parser' --json",
        "ckpt agent list",
        "ckpt agent finish <id>",
    ],
};

pub(super) const ACTION: Verb = Verb {
    name: "action",
    group: Group::Travel,
    summary: "save around a command and review selected file reversals (Linux)",
    usage: &[
        "ckpt action preview [--root <directory>] [--json]",
        "ckpt action run [--task <label>] -- <program> [arguments...]",
        "ckpt action start [--task <label>] [--path <file>]",
        "ckpt action hook --root <absolute-project>   (Claude Code Edit/Write on stdin)",
        "ckpt action finish <id> | abandon <id> --yes",
        "ckpt action history | diff <id> [-- <paths>...]",
        "ckpt action recover <id> before|after --into <new-directory>",
        "ckpt action undo|redo <id> [--pick <selection> --yes [--confirm-unusual]] [-- <paths>...]",
    ],
    about: "Experimental. Preview the files and exclusions first. Run a trusted
command in this directory, or pair start and finish around one tool call.
Each action saves working files in private account state outside the tree.
Saves are local and unencrypted. Add private paths to .ckptignore before use.
No project registration, automatic purge or backup of Git metadata.
Stop all writers before finishing a pending action or applying a review.
Abandon keeps the before save. Undo and redo preview changes unless given
exact paths and the selection printed for those paths. Checkpoints cannot
tell who edited a file during a command. Inspect the diff before acting.",
    flags: &[
        (
            "--root <directory>",
            "project and working directory (default: here)",
        ),
        (
            "--task <label>",
            "optional short description stored locally",
        ),
        (
            "--path <file>",
            "limit in-place reversal to the tool’s declared file",
        ),
        ("--into <new-directory>", "fresh destination for recovery"),
        (
            "--pick <selection>",
            "approval from the matching action preview",
        ),
        (
            "--yes",
            "confirm a reviewed reversal or abandon an unfinished action",
        ),
        (
            "--confirm-unusual",
            "also approve the large removal shown in the exact-path preview",
        ),
        (
            "--json",
            "machine output, child output redirected to stderr",
        ),
    ],
    exit: "Run preserves child errors. A successful command with a pending save exits 3.",
    examples: &[
        "ckpt action preview",
        "ckpt action run --task refactor -- python3 refactor.py",
        "ckpt action history",
        "ckpt action undo <id> -- src/parser.py",
        "ckpt action recover <id> before --into ../original",
    ],
};
