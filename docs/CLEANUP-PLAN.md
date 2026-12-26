# Find space in agent worktrees

Linux, experimental. Start in a Git repository. No existing Checkpoints
store, agent integration, timer or prior save is required.

```sh
ckpt cleanup .                    # read-only preview of one repository
ckpt cleanup ~/src/api ~/src/web  # one-off preview of two
```

## Register once

```sh
ckpt projects add ~/src/api ~/src/web
ckpt projects list
ckpt cleanup
ckpt projects remove ~/src/web
```

The next scan asks Git for the **current** linked worktrees of each project,
including ones created since registration or by another tool. Paths inside
a linked tree also identify the project. Git needs a main checkout with a
real `.git` directory. The main checkout itself is never a cleanup target.

The private project list lives at `$XDG_STATE_HOME/ckpt/projects.json`,
defaulting to `~/.local/state/ckpt/projects.json`. Adding a project records
its path and directory identities. Removing one forgets only that entry.
A missing or replaced project is reported alongside the others. Inspect it
before removing the stale entry by its original path and adding it again.

Explicit paths bypass the list. With no paths and an empty list, cleanup
uses the current repository. It never searches your home directory.
Registration makes no backups. To have a save **before** another tool
deletes a worktree, use [protect](CLI.md#every-worktree-of-a-project-ckpt-protect).

## Read the preview

```sh
ckpt cleanup plan --idle 7d
ckpt cleanup plan --json
```

The first rows are released candidates, then worktrees that need a handoff.
Within those groups, the largest detected output comes first.

| Verdict | What to do |
| --- | --- |
| `candidate` | A managed workspace was released explicitly or its recorded session ended. Review the path, working changes and excluded output. |
| `handoff_required` | A tree belongs to another tool or has no confirmed release. Only its owner can confirm that work is finished. |
| `keep` | Read the reasons. A process, Git lock, staged draft, recent write, local commit or custom exclusion can keep a tree in place. |
| `cannot_tell` | Evidence is missing or inconsistent. Resolve the problem and scan again. |
| `in_progress` | Inspect the existing operation and its recovery options in `ckpt cleanup history` or `ckpt ws list`. |

A separate assessment highlights activity, work to review and trees that
look finished. A merged branch means the worktree commit is an ancestor of
the **current main checkout's HEAD**. Unpushed counts use locally available
remote-tracking refs. Missing upstream evidence is also local. No fetch or
hosting service is involved. These signals can be stale, and a squash merge
can hide ancestry. None grants permission to remove anything. With no
remote-tracking refs, local commits block this workflow.

The idle threshold defaults to 24 hours. Use a whole number with `s`, `m`,
`h` or `d`. On hosts that hide processes from the current account, the
preview still shows sizes and Git evidence, exits 3 and withholds affected
selections. The optional [holder helper](CLI.md#installing-the-holder-scan-helper)
can inspect those processes when explicitly requested with `--sudo-scan`.

### Which bytes count

- **Allocated** counts regular file blocks, excluding Git administration,
  the workspace marker, hard-linked files and directory overhead. Sparse
  file holes are free. Shared extents such as reflinks can inflate estimates.
- **Detected output** includes blocked trees. The separate released and
  handoff figures show output in selectable trees. Review each listed
  exclusion. Everything in excluded output, even a personal note inside a
  build directory, can be deleted immediately and cannot be recovered from
  the rescue.
- **To save** counts logical bytes selected for the rescue, including
  untracked files and Git-ignored files outside excluded output. Custom
  `.ckptignore` exclusions block this cleanup workflow. The preview reads
  saved checkpoint records without verifying every saved object.
- **After purge** estimates the remaining allocated bytes for selectable
  trees. JSON also breaks totals down by filesystem device. These are gross
  estimates. A new store, initial project save and rescues can consume
  space before any is freed. Leave enough room for those writes.

## Confirm only the trees you chose

Stop agents, builds and other writers first. Review the printed command for
each tree. For example, with IDs from a fresh preview in the default scope,

```sh
ckpt cleanup apply <released-id> --yes
ckpt cleanup apply <external-id> --yes --handoff
```

Use the printed `--root` for a one-off project and repeat the preview's
idle and process-scan options. Multiple distinct IDs can be supplied in
one command. There is no wildcard. A handoff confirms that you control
those selected trees and their owners have finished. It gives no lasting
permission to a later cleanup.

Apply scans again and validates the entire selection before its first write.
A changed selection needs a new preview. Each action then runs independently
with fresh checks under the existing workspace and store guards. A later
failure does not roll back earlier actions. Read the per-tree results.

On first use, apply can create a private `.checkpoints` store, put local
exclusions in Git's `info/exclude`, save the main project and adopt the
selected worktree. This can save sensitive files. It installs no timer.
Even a stopped operation can leave these preparations or a rescue behind.

The existing reclaim engine saves and verifies working files before moving
the tree into quarantine. A Git index can contain a different draft from
the working file, so staged changes block cleanup. Checkpoints does not
back up Git history or the index. Directory and file metadata catch many
changes between preview and confirmation. No scan can prevent a writer
from racing the last check.

## Get a worktree or its files back

```sh
ckpt cleanup history
ckpt cleanup history ~/src/api --json
```

History reads the remaining workspace records. It is useful after losing
the terminal output. While quarantined or held, use the printed
`ckpt ws reclaim ... --move-back` command. For a fresh copy of the saved
files, use the printed `checkpoint-recover` command with its full checkpoint
ID and an unused destination. A split rescue needs all its parts. After
purge, use the printed `ckpt ws restore ... --dry-run` and review it first.

Quarantine lasts at least 24 hours. Passing the deadline alone does nothing.
A separately configured stale sweep can purge eligible trees.
`ckpt ws reclaim --stale --purge-only --yes` acts on **all due quarantines
in that store**. Inspect `ckpt ws reclaim --stale --dry-run` first.
A purge compares against the rescue and can hold a changed tree for review.
See the [stale workspace rules](CLI.md#stale-workspaces-ws-release-and-ws-reclaim---stale)
and keep an independent backup of the store.
