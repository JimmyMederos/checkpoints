//! Help of `ckpt protect`.

use super::{Group, Verb};

pub(super) const PROTECT: Verb = Verb {
    name: "protect",
    group: Group::Workspaces,
    summary: "save every Git worktree of the project, whoever made it",
    usage: &[
        "ckpt protect [--store <dir>] [--json]",
        "ckpt protect --run [--path <folder>] [--store <dir>] [--json]",
        "ckpt protect status [--verify] [--store <dir>] [--json]",
        "ckpt protect --keep-removed <days|never> [--store <dir>] [--json]",
        "ckpt protect --auto [--store <dir>] [--json]",
        "ckpt protect off [--store <dir>] [--json]",
    ],
    about: "\
Run once in the project's folder. It says what it will change, makes a store
that only your account can open if there is none, saves the project if it was
never saved, and does one run.
A run asks Git for its linked worktrees, registers each new one as `ckpt ws
adopt` does, follows one that was moved, and saves each in which something
changed, including files Git ignores (.env). It skips what .ckptignore names
or else detected build output. Setup never writes .ckptignore. One that
Git removed is marked `removed`, with the `ckpt materialize` command that
brings its files back. A worktree whose folder is not there but that Git still
has is not. What cannot be saved is NOT PROTECTED, with the reason, and stops
nothing.
`status` looks at each worktree, saves nothing, and says whether something
changed since its last save. Up to date means no changes were detected.
Only `status --verify` also reads back the stored files of those up-to-date
worktrees. It skips busy or changed worktrees and removed worktrees.
The saves of a removed worktree are kept for 90 days, or as long as
--keep-removed says. After that `ckpt gc --yes` lets go of them, and nothing
runs that by itself.
--auto lets systemd do a run every 2 minutes, with a timer of your account for
this project; it shows the two files that it writes for that. `off` stops the
timer and deletes them; all saves stay. `status` says whether it runs, going
by when a run last came to its end.
Nothing else is deleted, and Git's own commands neither wait for ckpt nor fail
because of it. The project's own folder is saved by `ckpt save`.",
    flags: &[
        (
            "--run",
            "one run; changes nothing in how the project is set up",
        ),
        (
            "--path <folder>",
            "with --run: only the worktree that this folder is in",
        ),
        (
            "--keep-removed <days|never>",
            "only set how long the saves of a removed worktree are kept",
        ),
        ("--verify", "with status: read back the files of each up-to-date save"),
        ("--auto", "let systemd do a run every 2 minutes"),
    ],
    exit: "1 when a worktree is NOT PROTECTED, on a refusal, or when --verify cannot verify every linked worktree.",
    examples: &["ckpt protect", "ckpt protect --auto", "ckpt protect status"],
};
