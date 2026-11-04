//! `ckpt --help`, `ckpt help <command>` and `ckpt <command> --help`.
//!
//! One table describes every command: its usage lines, what it does, its
//! flags, and examples. The overview and every page are rendered from it, and
//! the tests at the bottom keep it honest: a command in the dispatcher with
//! no entry, a flag a command's source reads that its page does not name, or a
//! flag in the allow-lists that no page documents, fails the build.

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};

use crate::store::CliError;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Inspect,
    Travel,
    Workspaces,
    Maintenance,
}

impl Group {
    const ALL: [Group; 4] = [
        Group::Inspect,
        Group::Travel,
        Group::Workspaces,
        Group::Maintenance,
    ];

    fn title(self) -> &'static str {
        match self {
            Group::Inspect => "Save and inspect",
            Group::Travel => "Travel and restore",
            Group::Workspaces => "Workspaces (many working trees, one store)",
            Group::Maintenance => "Store maintenance",
        }
    }
}

/// One command's page.
pub(crate) struct Verb {
    /// `save`, or `ws save` for a workspace subcommand.
    pub name: &'static str,
    pub group: Group,
    /// One line, for the overview and for the page's heading.
    pub summary: &'static str,
    pub usage: &'static [&'static str],
    /// A paragraph or two; lines are already wrapped.
    pub about: &'static str,
    /// (left column, description). Every `--name` in the left column is a
    /// flag the command accepts.
    pub flags: &'static [(&'static str, &'static str)],
    /// Exit codes worth knowing beyond the usual 0 / 1 / 2.
    pub exit: &'static str,
    pub examples: &'static [&'static str],
}

/// Flags every command that opens a store accepts. Named on each page and
/// explained once, by `ckpt help options`.
pub(crate) const COMMON_FLAGS: [&str; 5] = ["store", "json", "lock-timeout", "project", "key-file"];

const COMMON_LINE: &str = "Common options (`ckpt help options`):
  --store <dir>  --json  --lock-timeout <secs>  --project <id>  --key-file <path>";

pub(crate) const VERBS: &[Verb] = &[
    // ---------------------------------------------------------------- inspect
    Verb {
        name: "init",
        group: Group::Inspect,
        summary: "create a store for this project",
        usage: &["ckpt init [--project <id>] [--store <dir>] [--root <dir>]"],
        about: "\
Creates the store (a .checkpoints directory) that holds this project's
checkpoints. It does not save anything yet; run `ckpt save` for that.
The project name is --project, else the name already in the store, else the
name of the current directory. Running it again on an existing store is safe.

When the project directory has no .ckptignore and ckpt recognises a toolchain
there (Cargo.toml: target/, package.json: node_modules/, ...), init writes a
starter .ckptignore naming the build output. It never overwrites one.
Everything not named in .ckptignore is saved.",
        flags: &[
            (
                "--project <id>",
                "the project name (default: the current directory's name)",
            ),
            (
                "--store <dir>",
                "where to create the store (default: .checkpoints here)",
            ),
            (
                "--root <dir>",
                "the project directory the starter .ckptignore goes in (default: here)",
            ),
            (
                "--key-file <path>",
                "key for sealing environment values (or CHECKPOINT_ENV_KEY)",
            ),
        ],
        exit: "",
        examples: &["ckpt init", "ckpt init --project webapp"],
    },
    Verb {
        name: "save",
        group: Group::Inspect,
        summary: "save the project directory as a new checkpoint",
        usage: &["ckpt save [-m <message>] [--allow-unchanged] [--root <dir>] [--store <dir>]"],
        about: "\
Saves the project directory, as it is now, as a new checkpoint on the current
head (main, unless you moved to another). Nothing needs to be named: like git
finds .git, ckpt walks up from the current directory to the nearest directory
holding a .checkpoints store. It does not cross into another filesystem and
does not look above your home directory. The first line it prints names the
root and the head it saved.

It refuses, and saves nothing, when the directory it found is not the one the
store's last save was captured from (the project was moved or copied), when
you are inside a workspace tree (use `ckpt ws save <name>`), or when no store
is found. A tree identical to the head's tip writes nothing unless you pass
--allow-unchanged. What .ckptignore names is not saved.",
        flags: &[
            (
                "-m, --message <text>",
                "a note stored on the checkpoint; shown by `ckpt log` and `ckpt show`",
            ),
            (
                "--allow-unchanged",
                "write a checkpoint even when nothing changed",
            ),
            (
                "--root <dir>",
                "save this directory instead of the one found (it must match the store's project)",
            ),
            (
                "--store <dir>",
                "use this store instead of the nearest .checkpoints",
            ),
            (
                "--files",
                "accepted for older scripts; saving the files is the default",
            ),
        ],
        exit: "",
        examples: &[
            "ckpt save",
            "ckpt save -m \"before the refactor\"",
            "ckpt save --root ~/work/app --store ~/work/app/.checkpoints",
        ],
    },
    Verb {
        name: "heads",
        group: Group::Inspect,
        summary: "list the named lines (heads) and what each holds",
        usage: &["ckpt heads [--against <name>] [--all]"],
        about: "\
A head is a name that points at a checkpoint; the starred one is current.
Each row shows the head, its latest checkpoint, how far it has diverged from
--against (default main), and how much space it keeps alive.

Safety heads that ckpt creates before it overwrites something (pre-load-*,
pre-take-*, pre-restore-* and workspace rescue heads) are hidden by default;
a line says how many. They are never removed by hiding: `ckpt heads --all`
lists them, and `ckpt gc` keeps or closes them by its own retention rules.
A workspace head shows the workspace's name beside its ws-... id.",
        flags: &[
            (
                "--against <name>",
                "measure divergence from this head (default: main)",
            ),
            ("--all", "also list the hidden safety heads"),
        ],
        exit: "",
        examples: &["ckpt heads", "ckpt heads --all --json"],
    },
    Verb {
        name: "log",
        group: Group::Inspect,
        summary: "the history of a head, newest first",
        usage: &["ckpt log [<ref>] [--limit <n>] [--all]"],
        about: "\
Lists checkpoints from <ref> (a head name, a checkpoint id or a short id;
default: the current head) back toward the first one. Each line shows the
short id, how long ago, the head it was saved on, how many files changed
and the message given to `ckpt save -m`. The default is the newest 20
entries; entries older than 30 days are hidden unless you pass --all, and
--limit cuts the list short and says so. File counts are worked out for
the newest 100 lines only.",
        flags: &[
            ("--limit <n>", "show at most n entries"),
            ("--all", "include entries older than 30 days"),
        ],
        exit: "",
        examples: &["ckpt log", "ckpt log feature-x --limit 5"],
    },
    Verb {
        name: "show",
        group: Group::Inspect,
        summary: "what one checkpoint holds",
        usage: &["ckpt show [<ref>]"],
        about: "\
Prints one checkpoint: its id, when it was saved, its parent, its message
and the lanes (kinds of content) it holds, plus notices a restore of it
would raise. <ref> is a head name, a checkpoint id or a short id; the
default is the current head.",
        flags: &[],
        exit: "",
        examples: &["ckpt show", "ckpt show 3fa9c1d2"],
    },
    Verb {
        name: "diff",
        group: Group::Inspect,
        summary: "compare checkpoints, or a checkpoint with the working tree",
        usage: &[
            "ckpt diff [<from>] [--detail files|hunks] [--budget <bytes>] [--context <lines>]",
            "    [--root <dir>] [--] <paths>...",
            "ckpt diff <from> <to> [--detail files|hunks] [--] <paths>...",
            "ckpt diff [<from>] <to> --since-fork",
        ],
        about: "\
With one reference (or none: the current head) it compares that checkpoint
with the working tree. With two it compares the two checkpoints. With
--since-fork it shows what changed on a line since it forked from another.
Files that both sides changed differently are reported as DIVERGED; diff
never merges anything. Paths after -- limit the comparison. Writes nothing.",
        flags: &[
            (
                "--detail files|hunks",
                "file names only, or the changed lines (default: hunks)",
            ),
            (
                "--budget <bytes>",
                "stop printing line detail after this many bytes",
            ),
            (
                "--context <lines>",
                "lines of context around each change (default: 3)",
            ),
            (
                "--root <dir>",
                "the working tree to compare with (default: here)",
            ),
            (
                "--since-fork",
                "compare a line with the point it forked from",
            ),
        ],
        exit: "",
        examples: &[
            "ckpt diff",
            "ckpt diff main feature-x",
            "ckpt diff main -- src/lib.rs",
        ],
    },
    Verb {
        name: "graph",
        group: Group::Inspect,
        summary: "the shape of the history: lines, forks, unnamed checkpoints",
        usage: &["ckpt graph [--detail lines|full] [--budget <bytes>]"],
        about: "\
Draws every head as a line, where lines forked from each other, and lists
checkpoints that no head reaches (they can be given a name again with
`ckpt fork`). Records that retention has collected are marked PRUNED.",
        flags: &[
            (
                "--detail lines|full",
                "one row per line, or every checkpoint (default: full)",
            ),
            ("--budget <bytes>", "the most output to build"),
        ],
        exit: "",
        examples: &["ckpt graph", "ckpt graph --detail lines"],
    },
    Verb {
        name: "journal",
        group: Group::Inspect,
        summary: "what ckpt has done to your heads, with undo points",
        usage: &["ckpt journal [--limit <n>] [--all]"],
        about: "\
The record of every command that moved or created a head, newest last. A
REWIND marks a head moved backward; the checkpoints it passed over still
exist and can be given a name again with `ckpt fork <id> <name> --yes`.
`ckpt undo` and `ckpt redo` walk this list. Entries older than 30 days are
hidden unless you pass --all.",
        flags: &[
            ("--limit <n>", "show at most n entries"),
            ("--all", "include entries older than 30 days"),
        ],
        exit: "",
        examples: &["ckpt journal", "ckpt journal --all --limit 50"],
    },
    Verb {
        name: "size-report",
        group: Group::Inspect,
        summary: "where the bytes are, and what you may want to ignore",
        usage: &["ckpt size-report [--root <dir>] [--store <dir>] [--limit <n>]"],
        about: "\
Measures the working tree the way a save would see it and lists the largest
top-level directories. It suggests .ckptignore lines only for directories
that look like build output (target/, node_modules/, dist/, ...), and says
why for each. It writes nothing; add the lines yourself if you agree.",
        flags: &[
            ("--root <dir>", "the directory to measure (default: here)"),
            ("--limit <n>", "how many directories to list (default: 10)"),
        ],
        exit: "",
        examples: &["ckpt size-report", "ckpt size-report --limit 20"],
    },
    // ----------------------------------------------------------------- travel
    Verb {
        name: "load",
        group: Group::Travel,
        summary: "switch to a head and restore its files",
        usage: &[
            "ckpt load <head> [--at <serial>] [--root <dir>] --dry-run   # ALWAYS FIRST",
            "ckpt load <head> [--at <serial>] [--root <dir>] --yes [--confirm-unusual]",
            "    [--accept-different-root]",
            "ckpt load --continue | --abort [--dry-run | --yes [--confirm-unusual]]",
        ],
        about: "\
Makes <head> current and makes the working tree match it. THIS DELETES FILES
that are not in that checkpoint and overwrites files that differ. Before
anything is deleted the current tree is saved on its own pre-load-* head, so
nothing is lost, and your other heads do not move.

Always look first: --dry-run prints exactly what would be deleted and
overwritten and changes nothing. Without --yes the command prints the same
plan and refuses. A delete of work no checkpoint ever captured needs
--confirm-unusual as well. A directory other than the one the checkpoint
was saved from needs --accept-different-root.

If a load stops part way (a file was read-only or held open, the machine
died), the tree is half one checkpoint and half the other and ckpt refuses
`save` and every restore until you decide. `ckpt load --continue` finishes
the move to the checkpoint that load was going to; `ckpt load --abort` puts
the files back as they were before it began. Neither replays the old plan: each
looks at the files as they are now, shows what it would do (--dry-run), asks
for --yes, and saves what it would replace on a new rescue head first, so
changes you made since the stop are kept. They take no <head> and no --root:
the record says which.",
        flags: &[
            ("--at <serial>", "load an earlier checkpoint on that head"),
            (
                "--continue",
                "finish an interrupted load (no <head>, no --root)",
            ),
            (
                "--abort",
                "put the files back as they were before the interrupted load",
            ),
            ("--root <dir>", "the directory to change (default: here)"),
            ("--dry-run", "print the plan and change nothing"),
            ("--yes", "go ahead (after reading the plan)"),
            (
                "--confirm-unusual",
                "also allow a delete of work no checkpoint ever captured",
            ),
            (
                "--accept-different-root",
                "allow a directory other than the one the checkpoint came from",
            ),
        ],
        exit: "",
        examples: &[
            "ckpt load main --dry-run",
            "ckpt load main --yes",
            "ckpt load --continue --dry-run",
            "ckpt load --abort --yes",
        ],
    },
    Verb {
        name: "take",
        group: Group::Travel,
        summary: "copy chosen paths out of a checkpoint into the working tree",
        usage: &[
            "ckpt take <ref> [--root <dir>] --dry-run -- <paths>...   # ALWAYS FIRST",
            "ckpt take <ref> [--root <dir>] --yes [--confirm-unusual]",
            "    [--accept-different-root] -- <paths>...",
            "ckpt take --continue | --abort [--dry-run | --yes [--confirm-unusual]]",
        ],
        about: "\
Copies the named files or directories from a checkpoint into the working
tree and touches nothing else. Files that differ are OVERWRITTEN; the
current versions are saved first on a pre-take-* head. The -- before the
paths is required: it is what makes a path a path and never a flag.

--dry-run prints the whole plan and changes nothing; without --yes the
command prints the plan and refuses.

If a take stops part way, ckpt refuses `save` and every restore until you
decide. `ckpt take --continue` finishes taking the same paths from the same
checkpoint; `ckpt take --abort` takes the same paths back from the rescue copy
made before the take began (a file the take created, which the rescue copy
does not hold, is left where it is and named: a take never deletes). Neither
replays the old plan: each looks at the files as they are now, shows what it
would do (--dry-run), asks for --yes and saves what it would overwrite on a new
rescue head first. They take no <ref>, no paths and no --root.",
        flags: &[
            ("--root <dir>", "the directory to change (default: here)"),
            (
                "--continue",
                "finish an interrupted take (no <ref>, no paths, no --root)",
            ),
            (
                "--abort",
                "take the same paths back from the rescue copy made before the take",
            ),
            ("--dry-run", "print the plan and change nothing"),
            ("--yes", "go ahead (after reading the plan)"),
            (
                "--confirm-unusual",
                "also allow overwriting work no checkpoint ever captured",
            ),
            (
                "--accept-different-root",
                "allow a directory other than the one the checkpoint came from",
            ),
        ],
        exit: "",
        examples: &[
            "ckpt take main --dry-run -- src/lib.rs",
            "ckpt take 3fa9c1d2 --yes -- docs/",
            "ckpt take --continue --dry-run",
            "ckpt take --abort --yes",
        ],
    },
    Verb {
        name: "restore-files",
        group: Group::Travel,
        summary: "make a directory match a checkpoint (deletes extra files)",
        usage: &[
            "ckpt restore-files [<ref>] [--root <dir>] --dry-run   # ALWAYS FIRST",
            "ckpt restore-files [<ref>] [--root <dir>] --yes [--confirm-unusual]",
            "    [--accept-different-root]",
            "ckpt restore-files --continue | --abort [--dry-run | --yes [--confirm-unusual]]",
        ],
        about: "\
Makes the directory match the checkpoint exactly: files not in the
checkpoint are DELETED, files that differ are OVERWRITTEN. The tree as it
was is first saved on a pre-restore-* head, and your current head does not
move. A directory that was empty has nothing to save, and no head is made.

--dry-run FIRST: it prints the measured delete set and changes nothing.
Without --yes the command prints the same plan and refuses. A delete of
work no checkpoint ever captured needs --confirm-unusual as well. This is
also how a deleted workspace is brought back from its rescue head:
`ckpt restore-files <rescue head> --root <empty dir> --yes`.

If a restore-files stops part way, ckpt refuses `save` and every restore until
you decide. `ckpt restore-files --continue` finishes the move to the checkpoint
it was going to; `ckpt restore-files --abort` puts the files back as they were
before it began. Neither replays the old plan: each looks at the files as they
are now, shows what it would do (--dry-run), asks for --yes and saves what it
would replace on a new rescue head first. They take no <ref> and no --root.",
        flags: &[
            ("--root <dir>", "the directory to change (default: here)"),
            (
                "--continue",
                "finish an interrupted restore (no <ref>, no --root)",
            ),
            (
                "--abort",
                "put the files back as they were before the interrupted restore",
            ),
            ("--dry-run", "print the plan and change nothing"),
            ("--yes", "go ahead (after reading the plan)"),
            (
                "--confirm-unusual",
                "also allow a delete of work no checkpoint ever captured",
            ),
            (
                "--accept-different-root",
                "allow a directory other than the one the checkpoint came from",
            ),
        ],
        exit: "",
        examples: &[
            "ckpt restore-files main --dry-run",
            "ckpt restore-files 3fa9c1d2 --yes",
            "ckpt restore-files --continue --dry-run",
            "ckpt restore-files --abort --yes",
        ],
    },
    Verb {
        name: "materialize",
        group: Group::Travel,
        summary: "write a checkpoint out as a NEW directory (fast; never overwrites)",
        usage: &["ckpt materialize <ref> <new-dir> [--no-sync] [--threads <n>]"],
        about: "\
Writes the files of a checkpoint into <new-dir>, which must not exist (its
parent must). Nothing that exists is written, replaced or deleted, and no
head moves: the tree is built in a private .ckpt-materialize-* directory
beside <new-dir>, every file checked against its hash as it is read, and
moved into place with one rename that never replaces anything. A damaged
object, or anything appearing at <new-dir> meanwhile, stops it with
nothing placed. This is how a second working tree (an agent's) is made;
it is as fast as `git worktree add`.

The tree is synced to disk before it is placed. --no-sync skips that: for
a tree you can make again from the store (a power loss right after can
lose or tear files in it). Like a restore, what the checkpoint holds
inside .git, the store or another protected name is not written, and it
says so.",
        flags: &[
            (
                "--no-sync",
                "do not sync the tree to disk (it can be made again from the store)",
            ),
            (
                "--threads <n>",
                "writer threads, 1 to 64 (default: the machine's cores, at most 8)",
            ),
        ],
        exit: "",
        examples: &[
            "ckpt materialize main ../agent-1",
            "ckpt materialize 3fa9c1d2 /work/review --no-sync",
        ],
    },
    Verb {
        name: "restore",
        group: Group::Travel,
        summary: "re-apply the saved environment values of a checkpoint",
        usage: &["ckpt restore [<ref>] [--scopes <csv>] [--lanes <csv>] [--dry-run]"],
        about: "\
Applies the environment (ENV) lane of a checkpoint. It never touches files:
for those use `ckpt restore-files` or `ckpt load`. Values are sealed with the
store's key (--key-file or CHECKPOINT_ENV_KEY) and are never printed.",
        flags: &[
            ("--scopes <csv>", "only these scopes, comma separated"),
            ("--lanes <csv>", "only these lanes, comma separated"),
            ("--dry-run", "say what would be applied and apply nothing"),
        ],
        exit: "",
        examples: &["ckpt restore --dry-run"],
    },
    Verb {
        name: "fork",
        group: Group::Travel,
        summary: "give a checkpoint a head name",
        usage: &["ckpt fork [<checkpoint-or-head>] [<new-head>] [--load] --yes"],
        about: "\
Creates a new head pointing at a checkpoint (default: the current head's).
Without a name, ckpt makes one from the checkpoint's serial and date. This
is how a checkpoint that no head reaches is kept. No files change. With
--load the new head also becomes current.",
        flags: &[
            ("--load", "make the new head current"),
            ("--yes", "required: confirm creating the head"),
        ],
        exit: "",
        examples: &["ckpt fork 3fa9c1d2 experiment --yes"],
    },
    Verb {
        name: "overwrite",
        group: Group::Travel,
        summary: "point a head at a different checkpoint",
        usage: &["ckpt overwrite <head> <checkpoint-or-head> --yes"],
        about: "\
Moves <head> to the given checkpoint. The checkpoint it pointed at stays
reachable: ckpt first makes a new pre-... head for it. No files change.
Without --yes it refuses and says what would move.",
        flags: &[("--yes", "required: confirm moving the head")],
        exit: "",
        examples: &["ckpt overwrite main 3fa9c1d2 --yes"],
    },
    Verb {
        name: "delete",
        group: Group::Travel,
        summary: "remove a head name",
        usage: &["ckpt delete <head> [--force]"],
        about: "\
Removes a head. Its checkpoints stay until nothing else reaches them and
`ckpt gc --yes` runs; the command says how many bytes that would free.
It refuses to delete the current head, a pinned head, or the last head
unless you pass --force. `ckpt undo` restores a deleted head.",
        flags: &[("--force", "delete the current, a pinned, or the last head")],
        exit: "",
        examples: &["ckpt delete experiment"],
    },
    Verb {
        name: "undo",
        group: Group::Travel,
        summary: "reverse the last command that moved a head",
        usage: &["ckpt undo [--escalate]"],
        about: "Reverses the last command that created, moved or deleted a head (one step:
a safety net, not history navigation). Undoing twice in a row refuses and
shows `ckpt journal` so you choose deliberately; --escalate undoes anyway.
A command the journal marks (not reversible) cannot be undone.",
        flags: &[(
            "--escalate",
            "undo again even though the last entry was already an undo",
        )],
        exit: "",
        examples: &["ckpt undo"],
    },
    Verb {
        name: "redo",
        group: Group::Travel,
        summary: "re-apply what `ckpt undo` reversed",
        usage: &["ckpt redo"],
        about: "Re-applies the entry the last `ckpt undo` reversed.",
        flags: &[],
        exit: "",
        examples: &["ckpt redo"],
    },
    // ------------------------------------------------------------- workspaces
    Verb {
        name: "ws status",
        group: Group::Workspaces,
        summary: "what is valuable in a working tree, and is it saved",
        usage: &["ckpt ws status [<path>] [--store <dir>] [--json]"],
        about: "\
Classifies a working tree: project data (saved), git-tracked, ignored
(.ckptignore) and cannot-tell, reports the git facts, and says whether the
workspace's own save head already holds the tree. An unmanaged tree compares
the current project head. <path> defaults to here. The store defaults to the
root's valid workspace marker, then <path>/.checkpoints. Marker and registry
identity must agree for a registered tree. Writes nothing to the tree.",
        flags: &[(
            "--store <dir>",
            "the store (default: workspace marker or <path>/.checkpoints)",
        )],
        exit: "3 when a path could not be read.",
        examples: &["ckpt ws status", "ckpt ws status ../app-agent-2"],
    },
    Verb {
        name: "ws new",
        group: Group::Workspaces,
        summary: "a new workspace: a git worktree from the store, faster than git",
        usage: &[
            "ckpt ws new <name> [--rev <git-rev>] [--branch <new-branch> | --detach]",
            "    [--path <dir>] [--no-sync] [--threads <n>] [--dry-run] [--store <dir>] [--json]",
            "ckpt ws new <name> --recycle [--sudo-scan] [--no-fallback] [...]",
            "ckpt ws new <name> --recycle-from <workspace|slot> [--sudo-scan] [...]",
            "ckpt ws new <name> --continue | --abandon",
        ],
        about: "\
Makes a new linked git worktree of the project's repository and registers
it, in one step. The commit (--rev, default HEAD) is written from the store
(imported once per tree) beside the target, placed with one rename, and
registered with git with an index built from what was written, so `git
status` is clean at once. When a checkout could write anything but the
committed bytes (filters, LFS, CRLF, encodings, symlinks off, sparse) git
does the checkout instead, and the output says why. A new branch (--branch,
default the name) is made at the commit; --detach makes none. The tree goes
to --path, else the lowest free slot <project>.ws/slot-NN (the name lives in
the registry: `ckpt ws path <name>`). No filter or hook runs on the fast
path. --continue finishes a run that stopped, --abandon undoes one.
--recycle takes over a RELEASED, unused workspace's tree in place (the one
whose commit differs least), keeping what .ckptignore names (target/) warm:
everything else in it is saved and proven, then removed, and tracked files
are rewritten only where they differ. `ckpt ws restore <old> --to <dir>`
brings the old files back. With nothing to recycle a fresh one is made.",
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
            (
                "--no-sync",
                "do not sync the tree to disk (a power loss can tear it)",
            ),
            ("--threads <n>", "writer threads, 1 to 64"),
            ("--dry-run", "print what would be done and change nothing"),
            (
                "--recycle",
                "take over a released workspace's tree in place (warm build output)",
            ),
            (
                "--recycle-from <workspace>",
                "recycle this workspace (or slot folder), or refuse",
            ),
            (
                "--no-fallback",
                "with --recycle: refuse instead of making a fresh workspace",
            ),
            (
                "--sudo-scan",
                "read processes the holder scan cannot inspect, through sudo -n",
            ),
            ("--continue", "finish a ws new that stopped part way"),
            (
                "--abandon",
                "undo a ws new that stopped before placing the tree",
            ),
        ],
        exit: "",
        examples: &[
            "ckpt ws new agent-5 --recycle --sudo-scan",
            "ckpt ws new agent-3",
            "ckpt ws new agent-4 --rev main --no-sync",
            "ckpt ws new review --rev v1.2 --detach",
        ],
    },
    Verb {
        name: "ws adopt",
        group: Group::Workspaces,
        summary: "register a working tree (a git worktree, an agent's clone)",
        usage: &["ckpt ws adopt <path> [--name <name>] [--store <dir>] [--json]"],
        about: "\
Registers an existing working tree in the store's workspace registry.
Nothing is moved or changed except one marker file, .checkpoint-workspace,
written in the tree. Running it again is safe; a tree that moved is
followed, a copied one gets its own identity. The path is required, and
the project directory itself is refused: a workspace is another working
tree.",
        flags: &[(
            "--name <name>",
            "the workspace's name (default: the directory's name)",
        )],
        exit: "",
        examples: &["ckpt ws adopt ../app-agent-2 --name agent-2"],
    },
    Verb {
        name: "ws list",
        group: Group::Workspaces,
        summary: "every registered workspace, with a health check",
        usage: &["ckpt ws list [--status] [--store <dir>] [--json]"],
        about: "\
Lists registered workspaces with a cheap health check (path present, marker
agrees). A vanished tree stays listed as MISSING. --status adds the full
`ckpt ws status` of each present tree, which walks every tree.",
        flags: &[
            ("--status", "include each tree's full status"),
            ("--stale", "not available yet"),
        ],
        exit: "3 when a registry file was unreadable or a status could not be completed.",
        examples: &["ckpt ws list", "ckpt ws list --status"],
    },
    Verb {
        name: "ws path",
        group: Group::Workspaces,
        summary: "the folder a workspace lives in",
        usage: &["ckpt ws path <name|id> [--store <dir>] [--json]"],
        about: "\
Prints the folder of a workspace. `ckpt ws new` puts new workspaces in
neutral slot folders (<project>.ws/slot-NN) and keeps the name in the
registry, so a later workspace can take a released folder over with its
build output (`ws new --recycle`).",
        flags: &[],
        exit: "",
        examples: &["ckpt ws path agent-2", "ckpt ws path agent-2 --json"],
    },
    Verb {
        name: "ws save",
        group: Group::Workspaces,
        summary: "save a workspace's tree onto its own head",
        usage: &["ckpt ws save <name|id|path> [--store <dir>] [--json]"],
        about: "\
Saves the workspace's project data (everything its .ckptignore does not
name: the tree's own file, else the project's) onto the workspace's own
head in the store. A tree identical to that head writes nothing. The store
must already hold a saved project (run `ckpt save` first).",
        flags: &[],
        exit: "",
        examples: &["ckpt ws save agent-2"],
    },
    Verb {
        name: "ws run",
        group: Group::Workspaces,
        summary: "run an agent (any command) in a workspace, released when it ends",
        usage: &["ckpt ws run <name|id|path> [--store <dir>] -- <command> [args...]"],
        about: "\
Runs the command in the workspace's tree inside a systemd user scope of its
own. Every process it starts stays in the scope. While any of them runs the
workspace is in session, and a stale reclaim never takes it; when systemd
no longer has the scope (the last process exited, crashed or was killed,
or the machine restarted) the workspace is released, whatever the agent
remembered to do. Releasing still waits for idle time, quarantine and the
purge's comparison. Needs a user systemd (Linux). One session at a time.
The command keeps the terminal; ckpt's own lines go to stderr, and there
is no --json (stdout is the command's; `ckpt ws list --json` shows the
session). Exits with the command's exit code.",
        flags: &[],
        exit: "the command's exit code (1 when it was killed by a signal).",
        examples: &[
            "ckpt ws run agent-2 -- codex",
            "ckpt ws run agent-2 -- claude",
        ],
    },
    Verb {
        name: "ws release",
        group: Group::Workspaces,
        summary: "say a workspace's agent is done with it",
        usage: &["ckpt ws release <name|id|path> [--undo] [--store <dir>] [--json]"],
        about: "\
Records that the agent or person that owns a workspace is done with it.
`ckpt ws reclaim --stale` treats that as the strongest sign the tree may be
cleaned up; it still checks that the tree is idle and that no process uses
it. --undo takes the release back. Only a ready workspace can be released.
Changes the registry record only, never the tree.",
        flags: &[("--undo", "the workspace is in use again: not released")],
        exit: "",
        examples: &["ckpt ws release agent-2", "ckpt ws release agent-2 --undo"],
    },
    Verb {
        name: "ws reclaim",
        group: Group::Workspaces,
        summary: "delete a workspace's tree (experimental; see known limits)",
        usage: &[
            "ckpt ws reclaim <name|id|path> [--dry-run] [--yes] [--keep-branch]",
            "ckpt ws reclaim --stale [--dry-run] [--yes] [--idle <age>] [--grace <age>]",
            "    [--released-only] [--sudo-scan] [--purge-only]",
            "ckpt ws reclaim <name|id|path> --move-back",
        ],
        about: "\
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
cannot-tell unless --sudo-scan reads them through sudo -n.",
        flags: &[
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
                "with --stale: inspect your uninspectable processes (sudo -n)",
            ),
            (
                "--move-back",
                "return a quarantined or held tree to its path",
            ),
            (
                "--purge-only",
                "with --stale --yes: only purge due quarantines (for a timer)",
            ),
        ],
        exit: "3 when something could not be read or compared.",
        examples: &[
            "ckpt ws reclaim agent-2 --dry-run",
            "ckpt ws reclaim agent-2 --yes",
            "ckpt ws reclaim --stale --dry-run --idle 48h",
            "ckpt ws reclaim --stale --yes --sudo-scan",
        ],
    },
    Verb {
        name: "ws restore",
        group: Group::Workspaces,
        summary: "bring a reclaimed workspace back from its rescue",
        usage: &[
            "ckpt ws restore <name|id|path> [--to <dir>] [--name <name>] [--dry-run] [--yes]",
            "ckpt ws restore <name|id|path> --abandon",
        ],
        about: "\
Brings a reclaimed (or purged) workspace back: the way back from
`ckpt ws reclaim`. Every object of its verified rescue is read back first;
the tree is built in a private .ckpt-restore-* directory beside the target,
compared with the checkpoint exactly, made durable and renamed into place
without replacing anything. The target (its old path, or --to) must not
exist or be an empty directory. A linked git worktree is registered again
if its branch is still where it was and free; otherwise the files come
back alone and the commands that re-attach them are printed. A standalone
clone's .git was never rescued: the re-clone commands are printed. What
.ckptignore named was never saved. A quarantined or held tree is not
restored: --move-back returns it. Rerun to finish a restore that stopped.",
        flags: &[
            ("--to <dir>", "restore here instead of the old path"),
            (
                "--name <name>",
                "the name it comes back under (if its own is taken)",
            ),
            ("--dry-run", "print the plan and change nothing"),
            ("--yes", "go ahead (after reading the plan)"),
            (
                "--abandon",
                "let go of an unfinished restore: reclaimed again, nothing deleted",
            ),
        ],
        exit: "3 when something could not be read or compared.",
        examples: &[
            "ckpt ws restore agent-2 --dry-run",
            "ckpt ws restore agent-2 --yes",
            "ckpt ws restore agent-2 --to ../agent-2-back --yes",
        ],
    },
    // ------------------------------------------------------------ maintenance
    Verb {
        name: "verify",
        group: Group::Maintenance,
        summary: "is the store intact: re-reads and re-hashes everything",
        usage: &["ckpt verify [--quick] [--key-file <path>]"],
        about: "\
Reads every record, every head and every object either references, hashes
the bytes again, and reports what it found. Three answers, never two:
INTACT, DAMAGED, CANNOT TELL. --quick checks presence only and can never
print INTACT; an object it did not read is reported as cannot-tell. Writes
nothing.",
        flags: &[
            ("--quick", "check presence only (cannot say INTACT)"),
            (
                "--key-file <path>",
                "key for opening sealed environment values (or CHECKPOINT_ENV_KEY)",
            ),
        ],
        exit: "0 INTACT, 1 DAMAGED, 3 CANNOT TELL.",
        examples: &["ckpt verify", "ckpt verify --quick"],
    },
    Verb {
        name: "prove",
        group: Group::Maintenance,
        summary: "does a checkpoint come back: rehearse a restore",
        usage: &["ckpt prove [<ref>] [--into <dir>] [--keep] [--no-tree] [--root <dir>]"],
        about: "\
Rehearses the real restore into a scratch directory (never your tree), reads
every file back off the disk and hashes it against the manifest. --into must
be empty or absent; without it a temporary directory is used and removed
(unless --keep). Your working tree is only read, for a closing comparison;
--no-tree skips even that.",
        flags: &[
            (
                "--into <dir>",
                "rehearse into this empty or absent directory",
            ),
            ("--keep", "keep the scratch directory"),
            ("--no-tree", "do not compare with the working tree"),
            (
                "--root <dir>",
                "the working tree to compare with (default: here)",
            ),
        ],
        exit: "0 PROVED, 1 NOT PROVED, 3 CANNOT TELL.",
        examples: &["ckpt prove", "ckpt prove main --no-tree"],
    },
    Verb {
        name: "gc",
        group: Group::Maintenance,
        summary: "free space held by checkpoints nothing reaches",
        usage: &["ckpt gc [--yes]"],
        about: "\
Without --yes this is a PREVIEW: its first line says so, it deletes
nothing, and its last line says how many objects and bytes `ckpt gc --yes`
would free. With --yes it deletes objects
that no head, undo history or recent save reaches. Safety heads older than
the retention bound are closed (only the name goes; their content is
collected once nothing else reaches it).",
        flags: &[
            ("--yes", "actually delete (without it, gc only previews)"),
            ("--dry-run", "the default; accepted for clarity"),
        ],
        exit: "",
        examples: &["ckpt gc", "ckpt gc --yes"],
    },
    Verb {
        name: "upgrade",
        group: Group::Maintenance,
        summary: "move an older store to the current format",
        usage: &["ckpt upgrade [--repack] [--dry-run] [--store <dir>]"],
        about: "\
Brings a schema 1.x store (loose objects only) to schema 2.0, which may
hold packs. It rewrites store.json under the store lock, durably.
--repack also moves loose objects smaller than 1 MiB into packs, deleting
each loose file only after the pack is durable and the object has been read
back from it and hashed again. Safe to interrupt and run again.

Older ckpt binaries REFUSE a 2.0 store, so upgrade every machine that opens
it first. --dry-run reports what would change and writes nothing.",
        flags: &[
            ("--repack", "also pack the small loose objects"),
            ("--dry-run", "report only"),
        ],
        exit: "1 if damaged objects were found (left where they were).",
        examples: &["ckpt upgrade --dry-run", "ckpt upgrade --repack"],
    },
    Verb {
        name: "ids",
        group: Group::Maintenance,
        summary: "every record in the store, read",
        usage: &["ckpt ids"],
        about: "\
Lists every checkpoint record in the store. A record that cannot be read
shows its refusal in place of its row, so a damaged one is visible.",
        flags: &[],
        exit: "",
        examples: &["ckpt ids --json"],
    },
    Verb {
        name: "reachability",
        group: Group::Maintenance,
        summary: "what the collector keeps, and why",
        usage: &["ckpt reachability"],
        about: "\
Shows the roots `ckpt gc` starts from (heads, undo history inside its
window) and the records and objects reachable from them. Writes nothing.",
        flags: &[],
        exit: "",
        examples: &["ckpt reachability"],
    },
];

/// The workspace subcommands, in page order.
fn ws_verbs() -> impl Iterator<Item = &'static Verb> {
    VERBS.iter().filter(|verb| verb.name.starts_with("ws "))
}

/// `ckpt ws` on its own: every workspace subcommand's summary and usage,
/// drawn from the pages themselves so the two cannot drift apart.
fn ws_overview() -> String {
    let mut out = String::from("ckpt ws - work with many working trees that share one store\n\n");
    for verb in ws_verbs() {
        let sub = verb.name.trim_start_matches("ws ");
        out.push_str(&format!("  {sub:<10}{}\n", verb.summary));
    }
    out.push_str("\nUsage:\n");
    for verb in ws_verbs() {
        for line in verb.usage {
            // The options every command takes are said once, below.
            let line = line
                .replace(" [--store <dir>]", "")
                .replace(" [--json]", "");
            out.push_str(&format!("  {line}\n"));
        }
    }
    out.push_str(
        "\nEach also takes --store <dir>, and all but `ws run` take --json (see
`ckpt help options`). Inside a workspace tree the store is the one its
marker names. `ckpt help ws <subcommand>` describes each one.",
    );
    out
}

const OPTIONS_PAGE: &str = "\
ckpt options accepted by every command that opens a store

  --store <dir>         the store. Default: the nearest .checkpoints found by
                        walking up from here, stopping at a filesystem
                        boundary and above your home directory.
  --json                print exactly one JSON document on stdout, for every
                        outcome, success or refusal (see docs/CLI.md).
  --lock-timeout <secs> how long a command that writes waits for another
                        writer to finish (default 30; 0 = do not wait; also
                        CKPT_LOCK_TIMEOUT, the flag wins).
  --project <id>        refuse unless the store belongs to this project.
  --key-file <path>     key for sealed environment values (or the variable
                        CHECKPOINT_ENV_KEY). One rule for both: exactly 32
                        bytes are the key as they are; otherwise the text,
                        trimmed of surrounding whitespace, is decoded when
                        it is strict base64 (standard alphabet, = padding,
                        nothing else) of exactly 32 bytes; anything else is
                        a passphrase, stretched with scrypt against the
                        store's own salt. A store sealed under an older
                        reading of the same key still opens, with a warning
                        (CHECKPOINT_NO_LEGACY_KEYS=1 turns that off; see
                        docs/CLI.md).
  --help                print help for the command instead of running it.

Exit codes: 0 ok, 1 refused (nothing was changed), 2 usage error, 3 cannot
tell (verify, prove, ws status: something could not be read), 4 store busy
(another writer held the lock for the whole --lock-timeout; nothing was
changed, run it again).";

/// The flags `command` (`save`, `ws list`, ...) takes: its own and the common
/// ones. `None` for a name with no page.
pub fn flags_of(command: &str) -> Option<Vec<String>> {
    let verb = lookup(command)?;
    let mut flags: Vec<String> = COMMON_FLAGS.iter().map(|f| f.to_string()).collect();
    flags.push("help".to_string());
    for (left, _) in verb.flags {
        flags.extend(flag_names(left));
    }
    Some(flags)
}

/// Every `--name` in a flags column.
fn flag_names(left: &str) -> Vec<String> {
    left.split([' ', ',', '|'])
        .filter_map(|word| word.strip_prefix("--"))
        .map(|name| name.split('=').next().unwrap_or(name).to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

/// Refuse a flag the command being run does not take, even though another
/// command does: `ckpt fork -m hi`, `ckpt delete x --dry-run` and
/// `ckpt undo --yes` would otherwise run, quietly ignoring what was asked
/// (a "dry run" that deletes). The command's page is the one list.
pub(crate) fn reject_flags_the_command_does_not_take(
    parsed: &crate::args::ParsedArgs,
) -> Result<(), CliError> {
    let name = if parsed.command == "ws" {
        match parsed.positional.first() {
            Some(sub) => format!("ws {sub}"),
            None => return Ok(()),
        }
    } else {
        parsed.command.clone()
    };
    let Some(taken) = flags_of(&name) else {
        return Ok(());
    };
    for (flag, _) in &parsed.flags {
        if !taken.iter().any(|t| t == flag) {
            return Err(refusal(
                "cli/unknown-flag",
                format!("unknown flag: --{flag} is not an option of `ckpt {name}`"),
                JsonObject::from([
                    ("flag", JsonValue::from(flag.as_str())),
                    ("command", JsonValue::from(name.as_str())),
                    (
                        "hint",
                        JsonValue::from(format!("`ckpt help {name}` lists its options")),
                    ),
                ]),
            )
            .into());
        }
    }
    Ok(())
}

/// Every command that has a page (`ws status` for a workspace subcommand).
pub fn command_names() -> Vec<&'static str> {
    VERBS.iter().map(|verb| verb.name).collect()
}

fn lookup(name: &str) -> Option<&'static Verb> {
    VERBS.iter().find(|verb| verb.name == name)
}

/// The text of `ckpt --help`: short, grouped by task.
pub(crate) fn overview() -> String {
    let mut out = String::from(
        "ckpt - save points for whole project directories

Usage: ckpt <command> [options]       ckpt help <command> for one command

",
    );
    for group in Group::ALL {
        out.push_str(group.title());
        out.push_str(":\n");
        for verb in VERBS.iter().filter(|verb| verb.group == group) {
            // `ws status` etc. share one line in the overview.
            if let Some(sub) = verb.name.strip_prefix("ws ") {
                if sub != "status" {
                    continue;
                }
                let subs: Vec<&str> = ws_verbs()
                    .map(|verb| verb.name.trim_start_matches("ws "))
                    .collect();
                out.push_str(&format!(
                    "  {:<14}{} (`ckpt help ws`)\n",
                    "ws <sub>",
                    subs.join(", ")
                ));
                continue;
            }
            out.push_str(&format!("  {:<14}{}\n", verb.name, verb.summary));
        }
        out.push('\n');
    }
    out.push_str(
        "Commands that delete or overwrite files (load, take, restore-files, ws reclaim)
print their plan first: add --dry-run to see it and change nothing, and
--yes to go ahead. A rescue head keeps what they replaced.

Options for every command: --store <dir>  --json  --lock-timeout <secs>
(`ckpt help options`). Exit codes: 0 ok, 1 refused, 2 usage, 3 cannot tell,
4 store busy. Details: docs/CLI.md in the repository.",
    );
    out
}

/// Break `text` into lines of at most `width` characters at spaces.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.len() + 1 + word.len() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

fn page(verb: &Verb) -> String {
    let mut out = format!("ckpt {} - {}\n\nUsage:\n", verb.name, verb.summary);
    for line in verb.usage {
        out.push_str(&format!("  {line}\n"));
    }
    out.push('\n');
    out.push_str(verb.about);
    out.push('\n');
    if matches!(verb.name, "ws reclaim" | "load" | "take" | "restore-files") {
        out.push_str("\nKnown Linux limits: H76/H101 include concurrent-write and namespace\nmutation hazards (both concern reclaim and restore). These\ncommands are implemented, but rescue and --dry-run do not establish concurrency\nsafety. Stop writers and namespace changes. Prefer save and independent recovery\ninto a fresh directory; see docs/SUPPORTED-WORKFLOW.md. The protected broker\nprototype is separate and is not selected by these commands.\n");
    }
    if !verb.flags.is_empty() {
        out.push_str("\nOptions:\n");
        let width = verb
            .flags
            .iter()
            .map(|(left, _)| left.len())
            .max()
            .unwrap_or(0)
            .min(26);
        let text_width = 78usize.saturating_sub(width + 4).max(30);
        for (left, text) in verb.flags {
            let mut wrapped = wrap(text, text_width).into_iter();
            if left.len() > width {
                out.push_str(&format!("  {left}\n"));
            } else {
                out.push_str(&format!(
                    "  {left:<width$}  {}\n",
                    wrapped.next().unwrap_or_default()
                ));
            }
            for line in wrapped {
                out.push_str(&format!("  {:<width$}  {line}\n", ""));
            }
        }
    }
    if !verb.exit.is_empty() {
        out.push_str(&format!("\nExit codes: {}\n", verb.exit));
    }
    if !verb.examples.is_empty() {
        out.push_str("\nExamples:\n");
        for example in verb.examples {
            out.push_str(&format!("  {example}\n"));
        }
    }
    out.push('\n');
    out.push_str(COMMON_LINE);
    out
}

/// The help text for `topic` (the words after `help`, or the command words
/// before `--help`). No topic is the overview.
pub(crate) fn help_text(topic: &[String]) -> Result<String, CliError> {
    match topic {
        [] => Ok(overview()),
        [only] if only == "options" => Ok(OPTIONS_PAGE.to_string()),
        [only] if only == "ws" => Ok(ws_overview()),
        [first, rest @ ..] => {
            let name = if first == "ws" {
                match rest.first() {
                    Some(sub) => format!("ws {sub}"),
                    None => return Ok(ws_overview()),
                }
            } else {
                first.clone()
            };
            match lookup(&name) {
                Some(verb) => Ok(page(verb)),
                None => Err(refusal(
                    "cli/unknown-command",
                    format!("unknown command: {name}"),
                    JsonObject::from([
                        ("command", JsonValue::from(name.as_str())),
                        (
                            "hint",
                            JsonValue::from("run `ckpt --help` to list the commands"),
                        ),
                    ]),
                )
                .into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{BOOLEAN_FLAGS, TAKES_VALUE};
    use std::collections::BTreeSet;

    fn names_in(left: &str) -> Vec<String> {
        flag_names(left)
    }

    fn topic(name: &str) -> Vec<String> {
        name.split(' ').map(str::to_string).collect()
    }

    /// The dispatcher's command names, read from its source.
    fn dispatched() -> BTreeSet<String> {
        let lib = include_str!("lib.rs");
        let start = lib.find("match parsed.command.as_str() {").unwrap();
        let end = lib[start..].find("other => Err(refusal(").unwrap() + start;
        let mut names = BTreeSet::new();
        for line in lib[start..end].lines() {
            let line = line.trim_start();
            if let Some(rest) = line.strip_prefix('"') {
                if let Some(name) = rest.split('"').next() {
                    if rest[name.len()..].starts_with("\" =>") {
                        names.insert(name.to_string());
                    }
                }
            }
        }
        let ws = include_str!("ws_verbs.rs");
        for line in ws.lines() {
            if let Some(rest) = line.trim_start().strip_prefix("Some(\"") {
                if let Some(name) = rest.split('"').next() {
                    names.insert(format!("ws {name}"));
                }
            }
        }
        names.remove("ws");
        names
    }

    #[test]
    fn every_command_the_dispatcher_runs_has_a_page_and_no_page_is_orphaned() {
        let have: BTreeSet<String> = VERBS.iter().map(|verb| verb.name.to_string()).collect();
        assert_eq!(have, dispatched());
    }

    #[test]
    fn every_page_renders_and_names_every_flag_in_its_table() {
        for verb in VERBS {
            let text = help_text(&topic(verb.name)).unwrap();
            assert!(
                text.starts_with(&format!("ckpt {} - ", verb.name)),
                "{}",
                verb.name
            );
            assert!(text.contains("Usage:"), "{}", verb.name);
            for (left, description) in verb.flags {
                assert!(text.contains(left), "{}: {left}", verb.name);
                assert!(!description.is_empty());
            }
            for flag in COMMON_FLAGS {
                assert!(text.contains(&format!("--{flag}")), "{}: {flag}", verb.name);
            }
            assert!(!verb.examples.is_empty(), "{} has no example", verb.name);
            assert!(verb.about.len() > 20, "{}", verb.name);
        }
    }

    #[test]
    fn the_tables_and_the_allow_lists_name_exactly_the_same_flags() {
        let mut documented: BTreeSet<String> = COMMON_FLAGS.iter().map(|f| f.to_string()).collect();
        documented.insert("help".to_string());
        for verb in VERBS {
            for (left, _) in verb.flags {
                documented.extend(names_in(left));
            }
        }
        let allowed: BTreeSet<String> = TAKES_VALUE
            .iter()
            .chain(BOOLEAN_FLAGS.iter())
            .map(|f| f.to_string())
            .collect();
        let undocumented: Vec<_> = allowed.difference(&documented).collect();
        let phantom: Vec<_> = documented.difference(&allowed).collect();
        assert!(
            undocumented.is_empty(),
            "accepted but in no page: {undocumented:?}"
        );
        assert!(
            phantom.is_empty(),
            "documented but not accepted: {phantom:?}"
        );
    }

    /// Flags a command's own source reads.
    fn flags_read(source: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        for marker in ["flag(\"", "flag_bool(\""] {
            let mut rest = source;
            while let Some(at) = rest.find(marker) {
                rest = &rest[at + marker.len()..];
                if let Some(end) = rest.find('"') {
                    found.insert(rest[..end].to_string());
                }
            }
        }
        found
    }

    /// Production code only: drop the `#[cfg(test)]` module.
    fn production(source: &str) -> &str {
        source.split("#[cfg(test)]").next().unwrap_or(source)
    }

    #[test]
    fn every_flag_a_commands_source_reads_is_on_that_commands_page() {
        // (source text, the commands that live in it)
        let sources: Vec<(&str, &[&str])> = vec![
            (include_str!("mutations.rs"), &["init", "save"]),
            (include_str!("restore_files_verb.rs"), &["restore-files"]),
            (include_str!("materialize_verb.rs"), &["materialize"]),
            (
                include_str!("file_verbs/resolve.rs"),
                &["load", "take", "restore-files"],
            ),
            (include_str!("head_verbs/fork.rs"), &["fork"]),
            (include_str!("head_verbs/delete.rs"), &["delete"]),
            (include_str!("head_verbs/overwrite.rs"), &["overwrite"]),
            (include_str!("file_verbs/load.rs"), &["load"]),
            (include_str!("file_verbs/take.rs"), &["take"]),
            (include_str!("diff_verb/command.rs"), &["diff"]),
            (include_str!("upgrade_verb.rs"), &["upgrade"]),
            (include_str!("restore_verb.rs"), &["restore"]),
            (include_str!("gc_verb.rs"), &["gc"]),
            (
                include_str!("report_verbs/size_report.rs"),
                &["size-report"],
            ),
            (include_str!("travel_verbs/undo.rs"), &["undo"]),
            (
                include_str!("ws_reclaim_verbs.rs"),
                &["ws save", "ws reclaim"],
            ),
            (
                include_str!("ws_stale_verbs.rs"),
                &["ws release", "ws reclaim", "ws run"],
            ),
            (
                include_str!("ws_registry_verbs.rs"),
                &["ws adopt", "ws list", "ws path"],
            ),
            (include_str!("ws_restore_verbs.rs"), &["ws restore"]),
            (include_str!("ws_new_verb.rs"), &["ws new"]),
            (include_str!("ws_verbs.rs"), &["ws status"]),
            (
                include_str!("lib.rs"),
                &[
                    "heads",
                    "log",
                    "journal",
                    "show",
                    "graph",
                    "verify",
                    "prove",
                    "ids",
                    "reachability",
                ],
            ),
        ];
        let global: BTreeSet<&str> = COMMON_FLAGS.iter().copied().chain(["help"]).collect();
        for (source, verbs) in sources {
            let mut page_flags = BTreeSet::new();
            for name in verbs {
                let verb = lookup(name).unwrap_or_else(|| panic!("no page for {name}"));
                for (left, _) in verb.flags {
                    page_flags.extend(names_in(left));
                }
            }
            for flag in flags_read(production(source)) {
                assert!(
                    global.contains(flag.as_str()) || page_flags.contains(&flag),
                    "{verbs:?} read --{flag} but no page of theirs documents it"
                );
            }
        }
    }

    #[test]
    fn every_example_runs_a_real_command_with_flags_that_command_accepts() {
        let allowed: BTreeSet<&str> = TAKES_VALUE
            .iter()
            .chain(BOOLEAN_FLAGS.iter())
            .copied()
            .collect();
        for verb in VERBS {
            for example in verb.examples {
                let words: Vec<&str> = example.split_whitespace().collect();
                assert_eq!(words[0], "ckpt", "{example}");
                let command = if words[1] == "ws" {
                    format!("ws {}", words[2])
                } else {
                    words[1].to_string()
                };
                assert!(
                    lookup(&command).is_some(),
                    "{example}: no command {command}"
                );
                for word in &words {
                    if let Some(flag) = word.strip_prefix("--") {
                        let flag = flag.split('=').next().unwrap_or(flag);
                        if !flag.is_empty() {
                            assert!(allowed.contains(flag), "{example}: unknown flag --{flag}");
                        }
                    }
                }
            }
            for line in verb.usage {
                for word in line.split_whitespace() {
                    let word = word.trim_matches(|c| c == '[' || c == ']');
                    if let Some(flag) = word.strip_prefix("--") {
                        let flag = flag.split('=').next().unwrap_or(flag);
                        if !flag.is_empty() && !flag.starts_with('<') {
                            assert!(
                                allowed.contains(flag),
                                "{}: usage names unknown flag --{flag}",
                                verb.name
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn the_ws_overview_names_every_ws_subcommand_and_every_flag_they_take() {
        let text = help_text(&topic("ws")).unwrap();
        let overview = overview();
        let line = overview
            .lines()
            .find(|line| line.trim_start().starts_with("ws <sub>"))
            .expect("the overview has a ws line");
        for verb in VERBS.iter().filter(|verb| verb.name.starts_with("ws ")) {
            let sub = verb.name.trim_start_matches("ws ");
            assert!(
                text.contains(&format!("ckpt {}", verb.name)),
                "{}",
                verb.name
            );
            assert!(text.contains(verb.summary), "{}", verb.name);
            assert!(line.contains(sub), "the overview's ws line omits {sub}");
            for (left, _) in verb.flags {
                for flag in names_in(left) {
                    // `ws list --stale` is a placeholder that refuses.
                    if verb.name == "ws list" && flag == "stale" {
                        continue;
                    }
                    assert!(
                        text.contains(&format!("--{flag}")),
                        "`ckpt help ws` omits {} --{flag}",
                        verb.name
                    );
                }
            }
        }
    }

    #[test]
    fn help_for_an_unknown_command_is_a_usage_refusal() {
        let err = match help_text(&topic("bogus")) {
            Err(err) => err,
            Ok(_) => panic!("unknown topic produced a page"),
        };
        assert_eq!(err.checkpoint().unwrap().code, "cli/unknown-command");
        assert!(help_text(&topic("ws bogus")).is_err());
    }

    #[test]
    fn the_overview_is_short_and_free_of_internal_vocabulary() {
        let text = overview();
        assert!(text.lines().count() <= 45, "{}", text.lines().count());
        for word in [
            "JS",
            "oracle",
            "Gate",
            "conductor",
            "campaign",
            ".mjs",
            "lane C",
            "ceremony",
            "Rust-added",
            "MUTATION",
        ] {
            assert!(!text.contains(word), "overview mentions {word}");
        }
        for verb in VERBS {
            if !verb.name.starts_with("ws ") {
                assert!(text.contains(verb.name), "overview omits {}", verb.name);
            }
        }
    }

    #[test]
    fn no_page_carries_internal_vocabulary() {
        for verb in VERBS {
            let text = help_text(&topic(verb.name)).unwrap();
            for word in [
                "JS ",
                "oracle",
                "Gate ",
                "conductor",
                "campaign",
                ".mjs",
                "lane C",
            ] {
                assert!(!text.contains(word), "{} mentions {word}", verb.name);
            }
        }
    }
}
