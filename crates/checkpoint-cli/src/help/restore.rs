//! The page of `ckpt help ws restore`.

use super::{Group, Verb};

pub(super) const RESTORE: Verb = Verb {
    name: "ws restore",
    group: Group::Workspaces,
    summary: "bring a reclaimed workspace back from its rescue",
    usage: &[
        "ckpt ws restore <name|id|path> [--to <dir>] [--name <name>] [--files-only] [--dry-run | --yes]",
        "ckpt ws restore <name|id|path> --abandon",
    ],
    about: ABOUT,
    flags: &[
        ("--to <dir>", "restore here instead of the old path"),
        ("--files-only", "restore the files, asking git nothing"),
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
};

const ABOUT: &str = if cfg!(windows) {
    "\
Brings a reclaimed (or purged) workspace back: the way back from `ckpt ws
reclaim`. Its verified rescue is read back first; the tree is built in a
private .ckpt-restore-* directory beside the target, compared with the
checkpoint exactly, flushed to disk and renamed into place. Nothing may be at
the target (its old path, or --to), not even an empty folder, and a workspace
must be able to live there: a local NTFS volume, a parent folder only you can
change, no folder of the system's, no sync folder (OneDrive). A linked git
worktree is registered again if its branch is where it was and free; else the
files come back alone and what git has is said in words. If git cannot say
whether the commit is there it refuses: --files-only restores the files
without git. A clone's .git and what .ckptignore named were never saved.

A rescue with symbolic links, or with names that Windows cannot have or tell
apart, is refused whole. The folder is private to you, as `ckpt ws new` makes
it. A quarantined or held tree is not restored: `ckpt ws reclaim --move-back`
returns it. Rerun to finish a restore that stopped."
} else {
    "\
Brings a reclaimed (or purged) workspace back: the way back from `ckpt ws
reclaim`. Its verified rescue is read back first; the tree is built in a
private .ckpt-restore-* directory beside the target, compared with the
checkpoint exactly, made durable and renamed into place without replacing
anything. The target (its old path, or --to) must be absent or an empty
directory. A linked git worktree is registered again if its branch is
where it was and free; else the files come back alone and what git has is
said in words. If git cannot say whether the commit is there it refuses:
--files-only restores the files without git. A clone's .git and what
.ckptignore named were never saved. A quarantined or held tree is not
restored: --move-back returns it. Rerun to finish a restore that stopped."
};
