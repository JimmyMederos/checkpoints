//! Help of `ckpt protect`.

use super::{Group, Verb};

pub(super) const PROTECT: Verb = Verb {
    name: "protect",
    group: Group::Workspaces,
    summary: "save every Git worktree of the project, whoever made it",
    usage: &[
        "ckpt protect [--store <dir>] [--json]",
        "ckpt protect --run [--path <folder>] [--store <dir>] [--json]",
        "ckpt protect status [--store <dir>] [--json]",
        "ckpt protect --keep-removed <days|never> [--store <dir>] [--json]",
    ],
    about: "\
Run once in the project's folder. It says what it will change, makes a store
that only your account can open if there is none, saves the project if it was
never saved, and does one run.
A run asks Git for its linked worktrees, registers each new one as `ckpt ws
adopt` does, follows one that was moved, and saves each in which something
changed, files that Git ignores (.env) included, but no build output. One that
Git removed is marked `removed`, with the `ckpt materialize` command that
brings its files back. A worktree whose folder is not there but that Git still
has is not. What cannot be saved is NOT PROTECTED, with the reason, and stops
nothing.
`status` looks at each worktree, saves nothing, and says whether something
changed since its last save.
The saves of a removed worktree are kept for 90 days, or as long as
--keep-removed says. After that `ckpt gc --yes` lets go of them, and nothing
runs that by itself.
Nothing repeats a run yet: a timer or a script of yours has to. Nothing is
deleted, and Git's own commands neither wait for ckpt nor fail because of it.
The project's own folder is saved by `ckpt save`.",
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
    ],
    exit: "1 when a worktree is NOT PROTECTED, or on a refusal.",
    examples: &["ckpt protect", "ckpt protect --run", "ckpt protect status"],
};
