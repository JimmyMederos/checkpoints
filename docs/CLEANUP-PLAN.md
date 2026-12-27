# Find space in agent worktrees

Linux, experimental. Start in a Git repository. No existing Checkpoints
store, agent integration, timer or prior save is required.

```sh
ckpt cleanup .                    # read-only preview of one repository
ckpt cleanup ~/src/api ~/src/web  # one-off preview of two
```

## Measure from a desktop client

On Linux, Windows and macOS, `ckpt cleanup inventory . --json` lists the
linked worktrees of one repository, including the size of files under
excluded roots. These are logical bytes, including separate counts of hard
links. They cannot predict free space. Missing sizes are null and an
incomplete inventory exits 3. There is no activity check, selection ID or
cleanup permission.

On Linux a client can pass IDs from a fresh plan back to
`ckpt cleanup -i . --pick <id>,<id>` in the project directory. Use the same
mode and options. Missing, changed or duplicate selections stop the review.
The terminal still asks the owner for any handoff and requires confirmation.
Refreshing clears all marks, including those from the client.

## Keep the worktree, clear its output

```sh
ckpt cleanup --output-only .                 # preview only
ckpt cleanup -i --output-only .              # review exact directories
```

Output-only cleanup leaves Git, the working files outside the listed roots and
the worktree registration in place. It creates no checkpoint or quarantine.
**Every file in the listed output directories goes immediately, including
notes you may have put there.** Stop writers and move such files out first.
A failed operation can leave part of the output removed.

Use the same flag on plan and apply. The ID binds the mode as well as the
tree. The usual activity, Git, ownership and exclusion checks still apply.
Only detected roots with measurable output qualify. A custom exclusion
never grants permission. The summary separates its size from detected output.

## Archive excluded Cargo executables

```sh
ckpt cleanup --archive-output .       # read-only preview
ckpt cleanup -i --archive-output .    # select and review exact files
```

This Linux mode is for worktrees where a custom `.ckptignore` excludes
`target/` and little remains of a Cargo build. A custom rule alone never
authorizes deletion. The scan requires a tracked, regular `Cargo.toml`,
one excluded root named `target` and a positive Git ignore check for every
file. It accepts up to 32 single-link ELF executables directly under
`target/debug` or `target/release`. Each must occupy at least 1 MiB and
have a logical length of at most 192 MiB. Other files, links, protected
metadata, a staged change or uncertain evidence block selection. Review
the names. A file in a build directory may be irreplaceable.

The preview reports **input allocation**. Actual savings depend on the
contents and filesystem. Apply requires `/usr/bin/gzip`, spare space and
the same project and activity checks as other modes. Stop writers before
confirming. Checkpoints saves all listed files for one tree in a fresh
private directory. It reads back each compressed file, decompresses it
and compares the SHA-256 of the restored bytes to the original. If a copy
fails verification or leaves less than 64 KiB of headroom, no original
in that tree is removed. After syncing the manifest, the executor checks
the tree and processes again and verifies the original and its archive
at each removal. It leaves the worktree, Git registration, directories
and checkpoint store in place.

### Recover an archived file

`ckpt cleanup history .` shows the project's archive directory under
`$XDG_STATE_HOME/ckpt`, defaulting to `~/.local/state/ckpt`. Each run
creates a private folder for each selected tree. Open its `manifest.json`
to check the original worktree, paths, SHA-256 hashes and Unix modes.
From that folder, recover copies with standard gzip.

```sh
gzip -dkr target                      # keep the .gz files
sha256sum target/debug/example        # compare with the manifest
```

The copies stay in the archive folder. Check the hash, then copy the
file back to an absent destination and restore the recorded mode if
needed. File contents and permission bits are recorded. Timestamps,
owners, ACLs and extended attributes are outside this format. Only run
executables you trust.

Archives have no automatic expiry. Keep them until you have verified that
the files can be replaced. A failure or interruption can leave partial
archives, and some originals may already have moved if removal had begun.
Check both locations. A retry uses a fresh directory and never overwrites
a previous archive.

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

## Review worktrees in the terminal

```sh
ckpt cleanup -i                     # registered projects or the current one
ckpt cleanup -i ~/src/api --idle 7d
```

Type a command and press Enter. Each bar shows a worktree's detected
output relative to the largest one in the scan. **On disk** includes the
files a rescue would keep. A question mark means no measurement is available.

| Input | Action |
| --- | --- |
| A row number | Show the full path, branch or commit, Git evidence, exclusions and reasons. |
| `space`, `idle`, `ready` | Show largest allocation first, longest idle first or return to the original order. Numbers stay with their worktrees. |
| `merged` | Bring clean worktrees needing handoff to the top if their commits are in the main checkout's history. Leave all marks unchanged. |
| `s page` | In the `merged` order, add only the visible rows labeled **Merged · handoff** to the selection. Nothing on other pages changes. |
| `n`, `p` | Next or previous page. Enter alone returns to the list. |
| `s 1,3` | Toggle rows 1 and 3. A blocked, repeated or invalid number leaves the entire selection unchanged. |
| `suggest` | From an empty selection, mark released candidates with measured output and no outstanding work to review. Review and confirmation are still required. |
| `x`, `r` | Clear the selection, or clear it and rescan. A new scan assigns new numbers. |
| `a` | Review every selected path and exclusion before confirming. |
| `h`, `h text`, `q` | Read history, search it or quit. |

Nothing starts selected. `[ ]` marks a selectable row, `[x]` a selected one.
The `+ work` label calls attention to changes or extra files. Check the
full paths before confirming, since the list shortens long labels.
The selected totals separate excluded output removed immediately, the
logical size of the rescue and the estimate for a later purge.

Stop all writers. For worktrees needing owner approval, type `handoff`
only if you control all the named trees and their work is finished. The
final prompt requires `yes`. Enter alone cancels at either prompt. After
confirmation, ckpt rescans and checks the original IDs before writing.
It prints the result and recovery commands, then exits. Use `h` on a
subsequent run or `ckpt cleanup history` to find the recovery commands again.

Both standard input and output must be terminals. Set `NO_COLOR` for plain
output. For a script or desktop client, use the [JSON commands](CLI.md#project-registration-and-cleanup-on-linux).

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

For a first pass over many worktrees, type `merged` in the terminal.
The corresponding JSON field is `merged_handoff`. These trees have no
reported edits, untracked or ignored files, excluded paths, unpushed
commits or known open pull request. A change to the ancestry result
invalidates the selection. Confirm each owner's handoff even if every
commit is merged.

A nested Git repository or `.checkpoints` directory always blocks cleanup.
Some repositories include sample stores as test data. For other store-shaped
directories, the scan checks every directory and regular file against the
inspected commit, including raw file contents and the Git executable bit.
A verified match counts as project data in the rescue and appears in
`evidence.tracked_stores`. An extra file, missing entry, link, exclusion
or incomplete check keeps the tree blocked. The scan reads at most 8 MiB
of file contents per worktree for this check. Trees with these layouts
are omitted from `suggest`.

The idle threshold defaults to 24 hours. Use a whole number with `s`, `m`,
`h` or `d`. On hosts that hide processes from the current account, the
preview still shows sizes and Git evidence, exits 3 and withholds affected
selections. The optional [holder helper](CLI.md#installing-the-holder-scan-helper)
can inspect those processes with `--sudo-scan` or the standing opt-in
`CKPT_SUDO_SCAN=1`. The preview checks processes once across external
worktrees and asks the helper only about unresolved processes on trees
still eligible. Apply checks again under lock. History and portable
inventory never need the helper.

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
  `.ckptignore` exclusions block quarantine and output-only removal. The preview reads
  saved checkpoint records without verifying every saved object.
- **After purge** estimates the remaining allocated bytes for selectable
  trees. JSON also breaks totals down by filesystem device. These are gross
  estimates. A new store, initial project save and rescues can consume
  space before any is freed. Leave enough room for those writes.

## Agent and pull request context

An agent host can export a small JSON snapshot outside the repository. Use
an absolute path, one main checkout, and the exact worktree paths and HEADs
from the plan. Supply a canonical path for every session. Running agents
report `active`, uncertain shutdowns report `unknown` and only a completed
session reports `ended`. Replace the report atomically after a transition.

```json
{
  "schema": 1,
  "project": "/src/api",
  "sessions": [
    {"path": "/work/api-auth", "head": "81f6b4e0be7a801d5e3ad73c9d6d6b52690ec535", "agent": "builder", "state": "ended"}
  ],
  "pull_requests": [
    {"number": 17, "state": "MERGED", "headRefName": "auth", "headRefOid": "81f6b4e0be7a801d5e3ad73c9d6d6b52690ec535"}
  ]
}
```

```sh
ckpt cleanup -i /src/api --context /run/user/1000/agent-report.json
```

The pull request array accepts the output of
`gh pr list --state all --json number,state,headRefName,headRefOid`
for that project. Checkpoints contacts no service. Only matching branch
names and exact commit IDs get labels. A reported open PR removes a tree
from bulk suggestions. Merged and closed PRs never grant owner consent,
including squash merges. A missing entry proves nothing.

A session with a different HEAD, an active session or uncertain shutdown
blocks that tree. Only known-ended sessions are informational. The optional
file is limited to 1 MiB. An invalid file stops the command. Supply it on
both plan and apply. Changing the report invalidates the IDs. An agent host
should still release managed workspaces through `ckpt ws release` only
after all writers have stopped. A separate scan without context has only
local evidence. This integration imposes no lock on another program.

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

The receipt reports the change in available space on each measured filesystem
for the whole batch. It includes new saves, other writers and delays before
blocks become available. A negative change means less space is available.
Use `--json` to keep the exact readings and results. Output-only cleanup
has no rescue record in history.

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
ckpt cleanup history --find topic
ckpt cleanup history ~/src/api --json
```

Search matches a path, branch, commit, workspace ID or save ID, ignoring
case. Unreadable records and project errors stay visible.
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

## Reproduce a scan measurement

On Linux with Python 3 and Git, run the benchmark with one or more builds
that support `cleanup plan`. Build them with the same Cargo profile.

```sh
scripts/bench-cleanup.py /path/to/before/ckpt /path/to/after/ckpt
```

The fixture has 64 detached worktrees with 240 source files each, a marked
build cache in every tree and a draft in every third tree. The script times
three previews per build against the same fixture, reversing order each
round. It stops if verdicts, assessments, eligibility, blocker codes or
output and rescue estimates differ. An exit 3 means process or other checks
were incomplete. A timing from such a run describes a partial preview.

Use `--trees` and `--runs` to vary the workload. The test never applies a
plan. Filesystem, cache state and competing builds can all affect the result.
