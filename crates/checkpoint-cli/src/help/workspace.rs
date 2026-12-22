//! Workspace command help.

use super::{Group, Verb};

pub(super) const STATUS_ABOUT: &str = "\
Classifies a working tree: project data, git-tracked, ignored and
cannot-tell. Ignored is what the tree's .ckptignore names, else the
project's, else build output ckpt detects: a directory git ignores that
holds its toolchain's fingerprint (target/CACHEDIR.TAG, node_modules/ beside
package.json, obj/project.assets.json and bin/ beside a .csproj,
CMakeCache.txt, pyvenv.cfg). Each detected directory is listed. Reports
git facts and whether the workspace's save head already holds the tree. An
unmanaged tree compares the current project head.
<path> defaults to here. The store defaults to the root's valid workspace
marker, then <path>/.checkpoints. Marker and registry identity must agree
for a registered tree. Checkpoints skips stat cache updates and disables Git's
optional index refresh. Configured Git clean or process filters may run and
write when Git rechecks files.
On macOS, Checkpoints skips and reports mounted volumes inside the tree,
including under ignored paths.";

pub(super) const LIST_ABOUT: &str = "\
Lists registered workspaces with a cheap health check (path present, marker
agrees). A vanished tree stays listed as MISSING. Reclaimed and recycled
workspaces, and those whose worktree Git removed, are counted, not listed,
unless --all (--json lists every one).
--status adds the full `ckpt ws status` of each present tree. Configured Git clean or process
filters may run and write when Git rechecks files.";

/// macOS selects a workspace to release only by exact name or id (#79).
pub(super) const RELEASE_USAGE: &str = if cfg!(target_os = "macos") {
    "ckpt ws release <name|id> [--undo] [--store <dir>] [--json]"
} else {
    "ckpt ws release <name|id|path> [--undo] [--store <dir>] [--json]"
};

pub(super) const VERIFY_USAGE: &str = if cfg!(target_os = "macos") {
    "ckpt ws verify <name|id> [--store <dir>] [--json]"
} else {
    "ckpt ws verify <name|id|path> [--store <dir>] [--json]"
};

pub(super) const RELEASE_ABOUT: &str = if cfg!(target_os = "macos") {
    "\
Records that a ready workspace is no longer in use. Stale reclaim treats
release as activity evidence and still checks idleness and process use.
--undo takes the release back. On macOS these modes update only the APFS
registry. Git worktree locks stay in place. Undo preserves imported
systemd sessions and records the user's intent to keep the workspace."
} else if cfg!(windows) {
    "\
Records that the agent or person that owns a workspace is done with it.
`ckpt ws reclaim --stale` treats that as the strongest sign the tree may be
cleaned up; it still checks that the tree is idle and that no process uses
it. --undo takes the release back. Only a ready workspace can be released.
Changes the registry record only, never the tree. A session that `ckpt ws
run` recorded in an earlier boot of this machine cannot be told ended (a
copy of the machine could share the store): a plain release clears it on
your say-so, and says so. --undo clears only a session shown to have ended
in this boot, never an earlier boot's or one whose end cannot be told."
} else {
    "\
Records that the agent or person that owns a workspace is done with it.
`ckpt ws reclaim --stale` treats that as the strongest sign the tree may be
cleaned up; it still checks that the tree is idle and that no process uses
it. --undo takes the release back. Only a ready workspace can be released.
Changes the registry record only, never the tree."
};

pub(super) const NEW: Verb = Verb {
    name: "ws new",
    group: Group::Workspaces,
    summary: "a new workspace: a git worktree from the store, faster than git",
    usage: &[
        "ckpt ws new <name> [--rev <git-rev>] [--branch <new-branch> | --detach] [--fresh]",
        "    [--path <dir>] [--sync | --no-sync] [--sudo-scan] [--threads <n>] [--dry-run] [...]",
        "ckpt ws new <name> --recycle [--dry-run] [--sudo-scan] [--no-fallback] [--no-sync] [...]",
        "ckpt ws new <name> --recycle-from <workspace|slot> [--dry-run] [--sudo-scan] [...]",
        "ckpt ws new <name> --continue | --abandon",
    ],
    about: NEW_ABOUT,
    flags: &[
        ("--rev <git-rev>", "the commit to check out (default: HEAD)"),
        (
            "--branch <new-branch>",
            "the new branch (default: the workspace's name)",
        ),
        ("--detach", "make no branch: HEAD detached at the commit"),
        (
            "--path <dir>",
            "where the tree goes (default <project>.ws/<name>)",
        ),
        ("--sync", "sync a new tree to disk before it is placed"),
        ("--no-sync", "on a recycle: do not sync the files it places"),
        ("--threads <n>", "writer threads, 1 to 64"),
        (
            "--dry-run",
            "preview creation or recycle; Git before 2.40 uses a private temp index",
        ),
        ("--fresh", "never recycle: always a fresh tree"),
        ("--recycle", "recycle even when it does not pay off"),
        (
            "--recycle-from <workspace>",
            "recycle this workspace (or slot folder), or refuse",
        ),
        ("--no-fallback", "with --recycle: refuse, no fresh tree"),
        (
            "--sudo-scan",
            "read uninspectable processes through sudo -n (on by CKPT_SUDO_SCAN=1)",
        ),
        ("--continue", "finish a ws new that stopped part way"),
        (
            "--abandon",
            "undo a ws new that stopped before placing the tree",
        ),
    ],
    exit: "",
    examples: &[
        "ckpt ws new agent-3",
        "ckpt ws new agent-5 --sudo-scan",
        "ckpt ws new agent-4 --rev main --sync",
        "ckpt ws new review --rev v1.2 --detach",
    ],
};

pub(super) const NEW_ABOUT: &str = "\
Makes a new linked git worktree of the project's repository. The commit
(--rev, default HEAD) is written from the store (imported once per tree)
beside the target with an index built from it, registered with git, then
placed with one rename: `git status` is clean at once. When a checkout could
write anything but the committed bytes (filters, LFS, CRLF, encodings,
symlinks off, sparse) git does the checkout instead, and says why. A new
branch (--branch, default the name) is made at the commit; --detach makes
none. The tree goes to --path, else the lowest free slot <project>.ws/slot-NN
(`ckpt ws path <name>` finds it). No filter or hook runs on the fast path.
--continue finishes a stopped run, --abandon undoes it and keeps others' work.
A new tree is not synced to disk unless --sync (git has all of it); a run
resumed after a restart builds it again.
On macOS, fresh unsynced checkout needs APFS for the destination, store and
Git administration. Use `ckpt ws verify <name>` to clear the warning.
Unless --fresh or --path, a RELEASED, unused workspace's tree is recycled
in place when its build output (what its policy names: target/) should save
more than the switch costs (git config ckpt.buildSeconds, default 20); its
other files are saved and proven first (`ckpt ws restore <old> --to <dir>`).
Otherwise, or when anything stops it, the tree is fresh: `route` says which
and why. --recycle recycles whatever the estimate says.";

pub(super) const VERIFY_ABOUT: &str = "\
`ws new` does not sync a new tree by default, so a power loss soon after
can leave a file torn while git still calls it unmodified (git compares
stat data, not bytes). `ws list` and `ws status` flag such a workspace once
the machine has restarted, or always where that cannot be told. This hashes
every file git calls unmodified and watches, and compares it with the
index. All equal: their bytes are made durable and the flag is cleared. A
file that differs (torn, or written unseen by git) is named, nothing is
changed, and the advice keeps its bytes aside before restoring git's.
On macOS the workspace and registry must be on APFS. Configured Git clean
or process filters may run and write.";

pub(super) const SAVE: Verb = Verb {
    name: "ws save",
    group: Group::Workspaces,
    summary: "save a workspace's tree onto its own head",
    usage: &["ckpt ws save <name|id|path> [--store <dir>] [--json]"],
    about: "\
Saves the workspace's project data (all its policy does not name: its
.ckptignore, else the project's, else detected build output) onto its own
head in the store. A tree identical to that head writes nothing. The store
must already hold a saved project (run `ckpt save` first).",
    flags: &[],
    exit: "",
    examples: &["ckpt ws save agent-2"],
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

pub(super) const VERIFY: Verb = Verb {
    name: "ws verify",
    group: Group::Workspaces,
    summary: "check a workspace `ws new` made without a sync",
    usage: &[VERIFY_USAGE],
    about: VERIFY_ABOUT,
    flags: &[],
    exit: "0 verified or nothing to do; 1 files differ; 3 files changed while being checked.",
    examples: &["ckpt ws verify agent-2"],
};

pub(super) const FORGET: Verb = Verb {
    name: "ws forget",
    group: Group::Workspaces,
    summary: "in a copy of a project: drop the records of the first one's workspaces",
    usage: &[
        "ckpt ws forget <name|id> [--yes] [--store <dir>] [--json]",
        "ckpt ws forget --all-foreign [--yes] [--store <dir>] [--json]",
    ],
    about: "\
A copy of a project (cp -a) has the records of the first project's
workspaces, and cannot use them. This drops such a record from this store.
Nothing else is touched: not the tree, its marker, branch or registration,
not the trash, not the other project's store. What was saved here of the
workspace stays, and the output says how to get at it.
Only shows what it would do, unless --yes. A workspace of this project is
refused, and so is one of which it cannot be told whose it is.",
    flags: &[
        ("--all-foreign", "every record that is another project's"),
        ("--dry-run", "only show what it would do (the default)"),
        ("--yes", "drop the record"),
    ],
    exit: "3 when it cannot be told whose a workspace is.",
    examples: &[
        "ckpt ws forget agent-2",
        "ckpt ws forget --all-foreign --yes",
    ],
};

pub(super) const RUN: Verb = Verb {
    name: "ws run",
    group: Group::Workspaces,
    summary: "run an agent (any command) in a workspace, released when it ends",
    usage: &["ckpt ws run <name|id|path> [--wait] [--store <dir>] -- <command> [args...]"],
    about: RUN_ABOUT,
    flags: &[(
        "--wait",
        "Windows only: after the command returns, wait for what it left running instead of \
         ending it",
    )],
    exit: if cfg!(windows) {
        "the command's exit code, as Windows gives it (0xC000013A when Ctrl-C ended it)."
    } else {
        "the command's exit code (1 when it was killed by a signal)."
    },
    examples: &[
        "ckpt ws run agent-2 -- codex",
        "ckpt ws run agent-2 -- claude",
    ],
};

const RUN_ABOUT: &str = if cfg!(windows) {
    "\
Runs the command in the workspace's tree in a job object of its own: every
process it starts is in the job and cannot leave it. The workspace is in
session while `ckpt ws run` runs, and a stale reclaim never takes it. When
the command returns, what it left running is ended (with --wait, waited
for), and the workspace is released, whatever the agent remembered to do.
If ckpt itself ends (killed, the window closed) Windows ends the job too.
Releasing still waits for idle time, quarantine and the purge's comparison.
One session at a time. The command is an .exe or .com found as cmd finds it
(PATHEXT), never in the tree unless named with its folder; a .bat or .cmd
is refused: run it through `cmd /c` yourself. Ctrl-C is the command's. The
command keeps the console; ckpt's own lines go to stderr, and there is no
--json (stdout is the command's; `ckpt ws list --json` shows the session).
`ckpt ws reclaim` of the workspace is refused while the session runs: the
command cannot reclaim its own workspace, it must exit first. Exits with
the command's exit code."
} else {
    "\
Runs the command in the workspace's tree inside a systemd user scope of its
own. Every process it starts stays in the scope. While any of them runs the
workspace is in session, and a stale reclaim never takes it; when systemd
no longer has the scope (the last process exited, crashed or was killed,
or the machine restarted) the workspace is released, whatever the agent
remembered to do. Releasing still waits for idle time, quarantine and the
purge's comparison. Needs a user systemd (Linux). One session at a time.
The command keeps the terminal; ckpt's own lines go to stderr, and there
is no --json (stdout is the command's; `ckpt ws list --json` shows the
session). `ckpt ws reclaim` of the workspace is refused while the session
runs: the command cannot reclaim its own workspace, it must exit first.
Exits with the command's exit code."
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
and verifies passwordless invocation without using cached credentials,
printing each check and which one is missing. Run the printed installation
commands yourself. Once it passes, CKPT_SUDO_SCAN=1 makes --sudo-scan the
default for recycle and stale reclaim.",
    flags: &[],
    exit: "3 when the helper setup could not be confirmed.",
    examples: &["ckpt ws setup-holder-scan"],
};

pub(super) const ADOPT_ABOUT: &str = if cfg!(windows) {
    "\
Registers an existing working tree in the store's workspace registry.
Nothing is moved or changed except one marker file, .checkpoint-workspace,
written in the tree (and named in Git's info/exclude). Running it again is
safe; a tree that moved is followed, a copied one gets its own identity.
The path is required.

A reclaim may delete the folder later, so one that it must not touch is
refused, with the folder left as it is: the project itself, a home folder,
the root of a drive, one with a store or another workspace in it, a link,
one with entries of another account, or in a folder that others can change,
or that is not on a local NTFS volume or is kept by OneDrive or another
sync client."
} else {
    "\
Registers an existing working tree in the store's workspace registry.
Nothing is moved or changed except one marker file, .checkpoint-workspace,
written in the tree. Running it again is safe; a tree that moved is
followed, a copied one gets its own identity. The path is required, and
the project directory itself is refused: a workspace is another working
tree."
};
