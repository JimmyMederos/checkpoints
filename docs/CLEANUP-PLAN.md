# Find space in agent worktrees

Linux, experimental. Start in a Git repository. No existing Checkpoints
store, agent integration, timer or prior save is required.

```sh
ckpt cleanup .                    # read-only preview of one repository
ckpt cleanup ~/src/api ~/src/web  # one-off preview of two
```

## Start with one screen

Use `ckpt cleanup` for the live overview across registered projects. With
none registered it uses the current Git project. The overview shows the
largest review options and separates worktrees from external targets.
Use `ckpt cleanup plan` to see the full evidence and commands. An explicit
project path still gives a detailed preview. Neither command writes a report.

The JSON field `review` counts overlapping signals. For example, a checkout
can contain local edits and share a committed tree with another checkout.
For each repository, a bounded Git query compares its linked heads with
the last 2,048 first-parent commits of the main checkout. Where available,
`worktrees[].snapshot` gives the committed tree ID, number of peers and a
matching mainline commit. `possible_squash` means identical committed files
with different commits and no confirmed ancestor relationship. It cannot
confirm a particular merge. Changes after a squash can also obscure a match.
`review.shared_snapshots` groups matching paths by project and tree ID,
including the number with observed local edits. Missing evidence stays absent. No comparison ever changes eligibility.

When Git has a local symbolic `origin/HEAD`, the same comparison runs
against its last 2,048 first-parent commits. `snapshot.default_branch`
reports the ref name, tip, matching commit and whether the worktree commit
appeared among up to 65,536 ancestors including the tip. No fetch runs.
These refs can be stale. A missing match proves nothing about uniqueness.

Type `triage` in `cleanup -i` to order rows by the same review rank shown
in `worktrees[].triage`. It selects nothing. The groups in `review.groups`
separate unfinished cleanup, integration matches, individual inspection,
work to preserve, incomplete inspections, blocked and active worktrees.
Within a group, larger allocations come first. Always check `verdict` and
`reasons` for blockers. A draft can be visible even with a blocked verdict.

`review.storage` and the live row's `evidence.storage` break out untracked,
singly linked blocks in recognizable Node, Python, Maven, Gradle, .NET,
Go, Cargo and CMake layouts. Nested layouts count once. Dependencies,
caches and artifacts can all contain irreplaceable files. These byte counts
can overlap detected output and never add exclusions or grant permission
to trim. Cached rows put `storage` directly on the row.

An active [session](AGENT-SESSIONS.md) or build claim blocks selection,
including in the policy and output modes. New records follow a checkout
by directory identity if it moves. A 24-hour reminder means check with
the owner. No timeout grants permission. Changing ownership anywhere
on the account invalidates old plans. When offline status detects a change
it withholds affected rows and reports incomplete data. Refresh before
relying on totals. Session task text and IDs stay out of the report.

## One approval for recoverable actions

On Linux, start with `ckpt cleanup recommend` across registered projects
or give one or more project paths. The preview lists every proposed action
and file. Review the owner handoffs and stop writers before approving.

- Quarantine saves a clean, merged worktree with no exclusions. Space for
  the original tree stays occupied until a separate purge. Inspect
  [storage estimates](STORAGE.md) first.
- Archive keeps the checkout and removes only the listed build artifacts,
  after verifying smaller private copies. Check for files you need in
  place. Rebuilding may be necessary. The combined proposal skips observed
  local edits outside excluded output and open PRs in the supplied context.
- See [installed dependencies](INSTALLED-DEPENDENCIES.md) for the files kept out of suggestions.
- No worktree gets both actions. This proposal cannot run an unarchived
  trim, a purge or a scheduled cleanup. For exceptions, use `cleanup plan`
  and [review branch integration](INTEGRATION.md).

Use `ckpt cleanup recommend -i` to review in a terminal. Type `yes`, or
`handoff yes` when prompted if you own every listed workspace. Anything
else cancels. To choose fewer trees, cancel and start a new preview with
`--only` and the comma-separated tree IDs on the rows you want. An ID that
is missing, duplicated, out of scope or no longer eligible stops the preview.
If nothing is offered, check the [diagnostic](CLEANUP-DIAGNOSTICS.md).

For an agent, `ckpt cleanup recommend --json` returns `actions`, the number
of `handoffs` and, for a nonempty proposal, `pick` and `apply_argv`.
Inspect `incomplete` and the unresolved worktrees first. Keep paths private.
Obtain explicit approval of the precise list and any handoffs before
running the argument array. A fresh scan must reproduce the approved
list. A stale selection stops before the first action. Each action then
rechecks its own conditions under lock. A later refusal leaves earlier
actions in place. Check the returned receipts and `cleanup history`.

### Choose a drive and price the selected work

```sh
ckpt cleanup recommend --drive "$HOME" --estimate
ckpt cleanup recommend --drive "$HOME" --only "$TREE_ID" --estimate --json
```

Use an existing path on the filesystem that needs space. Set `TREE_ID` to
a selection from the first preview. Keep the same project paths and other
options. A drive filters the **original worktrees**, with immediate archive
savings listed before quarantine. The private copies may use another drive.
A preview writes no archive or rescue. Pricing reads the selected files again
and compresses up to 2 GiB of inputs in memory, one file at a time. Narrow
larger sets with `--only`. A single tree over the limit stays unpriced
even when selected alone. A row beyond the budget remains
visible with an unknown cost and `estimate_issue: compression_budget`.
If even one file compresses too little, the estimate leaves that tree out
and reports its ID under `estimate_exclusions`. Explicitly asking for such
an ID stops the preview. Apply still verifies every copy.

Device numbers come from Linux `st_dev`. Btrfs subvolumes can have distinct
numbers while sharing free space. Check the backing filesystem before
treating these figures as separate storage pools.

The JSON `scope` records the source device, requested IDs and estimate flag.
Inspection totals and diagnostics cover all projects queried, even when the
scope is empty. The approval binds the scope, actions and cost estimates.
Each action reports its source and destination device. The `filesystems`
list includes both sides even if you filtered by drive. A positive
`estimated_net_now_bytes` means space gained, a negative value means space
consumed. `estimated_net_after_purge_bytes` includes the additional space
from a separate future purge. Neither command authorizes a purge.

- Archive inputs use allocated bytes. `--estimate` rounds each gzip stream
  up to 4 KiB and checks shared rescue payloads across the selection.
- An unavailable sharing estimate assumes the full rescue size. Without
  compression pricing, archive write cost on the destination is unknown.
  A required initial project save is also unpriced. Affected net totals and
  temporary budgets are `null` in JSON.
- `temporary_budget_bytes` allows for all selected gzip copies plus logical
  rescue sizes before crediting any removals. Actual filesystem allocation,
  metadata, staging and receipts can require more. Leave a margin.

## Review a batch on Linux

Run `ckpt cleanup review` for registered projects or `ckpt cleanup review .`
for one repository. Use the same idle, process and context options in the
review and terminal. The preview is read-only. For a large fleet it groups
exceptions by reason, shows up to eight proposed paths and leaves long
lists of changes to `--json`. Keep the JSON private. It contains filenames,
including Git-ignored names. Scheduled reports do not retain those lists.

In `ckpt cleanup -i` type `batch` with an empty selection. The proposal
covers all pages. It only marks selectable worktrees merged into the
current primary checkout, with remote-tracking evidence, no observed local
changes, no known open PR and no exclusions. Matches against a different
default branch, a squashed snapshot or another linked checkout do not
qualify on their own. As in the merged view, an owner can review a tracked
example store verified against Git. Real nested stores stay blocked.
The automatic policy is unchanged. Batch is unavailable in output modes.

Review every path with `a`. Stop writers and confirm ownership before
giving handoff. The normal confirmation and fresh checks still apply.
Use `x` to clear. A batch saves files and moves trees to quarantine, so
available space can fall until a separate purge. [Storage estimates](STORAGE.md)
include the estimated cost on the device holding each rescue.

The live plan and review expose the same `batch.selections` IDs for tools.
They are proposals only. Never submit IDs from an old report. A fresh
`cleanup -i --pick` with the same scope and options can review the exact
set. Each review row has an `in_batch` flag, an exception reason if omitted,
and the underlying blocker codes. Review also provides the following.

- `local.paths` identifies staged, modified, deleted, conflicted, untracked
  and Git-ignored changes. A path can have both staged and later edits.
  Excluded roots are listed separately. A directory can contain private
  work even when a toolchain generated most of its contents.
- `exclusive_commits` lists commit IDs reachable through this linked tip
  and no other linked tip, primary HEAD or local symbolic origin/HEAD.
  Other refs may still retain them. Equal contents after a squash do
  not establish shared history. No network query checks remote state.
- `branch_changes.paths` lists committed paths changed since the unique
  merge base with local origin/HEAD (primary HEAD when absent). This
  can include work shared by several peers. A rename is a delete and add.

Comparisons use at most 1,024 distinct tips and 65,536 commits beyond
the two base histories. Shallow or unavailable history can leave no
comparison. A missing field means unavailable. Each name list is limited
to 128 entries or 32 KiB of paths and each commit list to 128 entries.
Check `partial`, `exclusive_commits_partial`, per-row `incomplete` and
exit 3. Missing comparison evidence cannot permit a blocked operation.

## Headless Linux

Register the main repositories once. Run these commands as the account
that owns the worktrees. A scan needs no terminal or running service.

```sh
ckpt projects add ~/src/api ~/src/web
ckpt cleanup scan                  # refresh now, using a 24-hour idle window
ckpt cleanup status                # read the last report from anywhere
ckpt cleanup status --json         # include every row
ckpt cleanup --auto                # optional read-only timer
ckpt cleanup scan --fresh          # inspect every tree again
ckpt cleanup off                   # stop the timer and keep the report
```

**Only registered projects participate.** An empty list never falls back to
the current directory. Changing registrations invalidates the previous
report. The next scan uses Git's current list of linked worktrees, including
trees created by other tools. Scan writes one private report under
`$XDG_STATE_HOME/ckpt/cleanup.json` (default `~/.local/state/ckpt`).
Keep this directory outside your repositories. The report contains local
paths, branches, commits, counts and reasons. It contains no file contents,
selection IDs or apply commands. A successful refresh replaces it atomically.
The report size limit is 16 MiB.

### External Cargo builds

For builds outside Git, [approve a build parent](AGENT-BUILDS.md).
`cleanup scan` then refreshes that inventory too. `cleanup status` shows
the largest external targets separately from worktree estimates. Type
`b` during interactive review to inspect all registered build parents
and `h` for recovery history. External targets have their own
[archive plan](BUILD-RECLAIM.md) and cannot be selected as worktrees.

### Reading the report

Status reads local state and the timer files without opening a repository,
calling Git or waiting for systemd. The timestamp is the last completed
refresh. An installed timer can be inactive. Check the age and use
`systemctl --user status ckpt-cleanup.timer ckpt-cleanup.service` to diagnose
missed scans. Exit 3 means some evidence was unavailable or the report is
stale. A refresh older than 75 minutes, an observation at least two hours
old or a clock that moved behind the report makes it stale.

The top ten options are ranked by input size. Each worktree contributes
to at most one group. Use `--json` for the complete list.

| Option | What the size counts | Live review |
| --- | --- | --- |
| Output | Detected build output that would be deleted without a backup | `ckpt cleanup -i --output-only` |
| Archive | Original blocks before compression, including space the archive will need | `ckpt cleanup -i --archive-output` |
| Quarantine | Allocation of a likely finished tree before rescue costs, available only after a separate purge | `ckpt cleanup -i` |

Other rows need individual review or have blockers. Activity, local edits,
unpushed work and handoff counts can overlap. An owner must still confirm
each handoff. Confirm that writers have stopped and inspect exclusions.
Always use a new live plan to act. For scripts, use `ckpt cleanup plan --json`
with the appropriate mode, scope and idle threshold. **Cached information
never authorizes a change.**

### What a refresh checks

Each scan rediscovers registered projects and Git worktrees and checks
visible processes. It uses up to three workers for independent worktrees.
To avoid repeated Git queries and content checks, it can reuse an external
worktree observation for up to two hours after its original inspection.
Reuse requires a previous handoff verdict, the same scan options, matching
Git refs, checkout and branch, and no known holder or registration change.
It checks change times throughout the worktree and its Git administration,
including ignored paths. Managed, active, blocked and unknown trees get
a new inspection. Reused rows keep their original `observed_at` time.
These checks are hints. A hidden process, a clock change or an edit during
the scan can leave a report out of date. Run `ckpt cleanup scan --fresh`
to bypass reuse. Ordinary preview, apply and policy never use this cache.

The optional `ckpt-cleanup.timer` runs under user systemd, first about one
minute after activation and again 30 minutes after each completion. Its
service runs `ckpt cleanup scan --json` at nice 19 with idle I/O scheduling,
a 50% CPU quota (half of one CPU) and a one-hour timeout. Resource controls
depend on the host. Scans require a running user manager. On a machine
where it stops after logout, check your account's lingering setting.
The installer records the executable, Git location, state directory and
optional holder-helper permission from `--sudo-scan` or `CKPT_SUDO_SCAN=1`.
Run `--auto` again to update them. A scan already in progress can finish
after `off`. This timer makes no backups, quarantines or deletions.

### Optional quarantine policy

For one registered project, first preview the rule.

```sh
ckpt cleanup policy ~/src/api --idle 7d --json
```

The path must name the registered main checkout directly. The idle age
is mandatory and at least 24 hours. Both the last change and the recorded
release must be that old. A release can come from `ckpt ws release` or
the recorded completion of `ckpt ws run`. A guessed end to a session,
an idle external tree or a merged pull request never authorizes the policy.

Only clean, merged, managed worktrees with a recorded release, no session,
no excluded files, no local changes and no unpushed commits qualify.
Merge and push evidence comes from the main checkout's current HEAD and
local remote-tracking refs. Keep them current. There is no network lookup.
Any incomplete inspection blocks the whole project.

To authorize the rule for a single run, add `--yes`. An owner who wants a
schedule can put that exact command in their scheduler with absolute paths.
Each invocation chooses current matches independently, so a later run can
include different trees. Do this only when your agents respect releases.
The rule rechecks registration, activity and the working files under the
cleanup guards. It creates a verified rescue and moves qualifying worktrees
to quarantine. It never approves a handoff, removes output or starts a purge.
A failure on a later tree leaves earlier results in place. Use
`ckpt cleanup history ~/src/api` to find the move-back commands.
Existing, separately scheduled stale sweeps can still purge due quarantines.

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

## Archive individual build artifacts

```sh
ckpt cleanup --archive-output .       # read-only preview
ckpt cleanup -i --archive-output .    # select and review exact files
```

On Linux, under automatically detected output roots, this mode looks for
Git-ignored, single-link files with recognized ELF, static library, Rust
metadata or WebAssembly headers. It lists up to 32 large files per tree,
each 1–192 MiB and together at most 512 MiB of logical input. It hashes
the selected contents during preview. Directory names alone cannot select
files. Other files and directory structure stay in place.

This narrow archival action can leave unpushed commits in place. They
still block worktree cleanup and `--output-only`. Staged changes, active
claims, unresolved activity and incomplete inspections remain blockers.

A separate rule applies when a custom `.ckptignore` excludes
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

Use the recovery command from the apply receipt or `ckpt cleanup history .`
to publish verified copies under a new, private directory.

```sh
ckpt cleanup recover /absolute/path/to/archive ./ckpt-recovered
```

Specify the individual folder containing `manifest.json`. Choose an absent
destination under an existing trusted parent. Use paths without symlinks
or `..` components. Recovery checks hashes and sizes, restores the recorded
permission bits and publishes the full directory without replacing an
existing path. It keeps the archive and needs no Git checkout. History checks
receipts only. Incomplete receipts are reported with exit 3.

For manual recovery, `ckpt cleanup history .` shows the archive directory under
`$XDG_STATE_HOME/ckpt`, defaulting to `~/.local/state/ckpt`. Each run
creates a private folder for each selected tree. Open its `manifest.json`
to check the original worktree, paths, SHA-256 hashes and Unix modes.
For schema 2, `gzip` names a flat compressed member for each `source`.
Use `cleanup recover` to recreate their directory structure. For schema 1
you can also recover copies from that folder with standard gzip.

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
the files can be replaced. On a handled failure before the
manifest appears, Checkpoints withdraws only unchanged copies it created
during that attempt. It reports the directory if rollback stops. A crash
can leave incomplete copies. Once the manifest exists, copies stay in
place even if the sync or the final checks fail. Some originals may have
moved if removal had begun.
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
| `batch` | From an empty selection, mark the proposed quarantine across all pages. Review and handoff still apply. |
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
A separately configured stale sweep can purge eligible trees. For one
due tree, start with `purge_preview_argv` from history. To select several
or extend the minimum age, [preview specific quarantines](CLI.md#review-and-purge-specific-quarantines-on-linux).
Keep `--pick` when confirming.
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
