# Checkpoints

**Disposable workspaces. Indispensable work.**

> **Early release.** Until 1.0, the on-disk format, the command line and the
> documented guarantees may change between versions. Linux is the main
> platform. Windows and macOS are experimental.
>
> **Cleanup requires 0.1.2 or later.** The 0.1.1 release lacks
> `ckpt cleanup`, `ckpt projects` and `ckpt protect`.
> Check `ckpt --version` after installing. If it still reports 0.1.1,
> [build from source](#from-source). New stores require the new
> binaries. Existing stores keep their format until you explicitly
> [upgrade](docs/UPGRADING.md).

Coding agents leave behind worktrees full of build output. Mixed in with
those gigabytes may be the one handoff note, ignored settings file or
unfinished edit you still need.

Checkpoints (`ckpt`) saves working files from Git worktrees created by any
tool. You can preview a cleanup, reclaim a finished workspace and bring
it back later. Git keeps the commits, branches and staging area. Checkpoints
does not back up `.git`.

## Start here on Linux

| What you need | First command |
| --- | --- |
| See what fills the drive | `ckpt cleanup .` |
| Remember a repository once | `ckpt projects add .` |
| See local changes and commits exclusive to a worktree | `ckpt cleanup review` |
| Estimate storage costs on each drive | [`ckpt cleanup space`](docs/STORAGE.md) |
| Preview recoverable actions in one list | [`ckpt cleanup recommend`](docs/CLEANUP-PLAN.md#one-approval-for-recoverable-actions) |
| Review a proposed quarantine together | `ckpt cleanup -i` and type `batch` |
| Keep a job visible during cleanup | `ckpt agent run --register -- PROGRAM` |
| Check what an agent left behind | `ckpt agent handoff ID` |
| Find an earlier draft by name | `ckpt find parser.py --all` |

Build from source for batch review, storage estimates, agent handoffs and
[single-file recovery](docs/FIND.md).
Registration alone makes discovery possible. It takes no backup.
[Protection](docs/CLI.md#every-worktree-of-a-project-ckpt-protect) and
[action recording](docs/ACTIONS.md) are separate choices.

**Try a cleanup and recovery in a disposable project.** From this source
checkout on Linux with Git, Python 3 and bubblewrap installed, run

```sh
cargo build --locked -p checkpoint-cli
python3 scripts/demo-agent-recovery.py target/debug/ckpt
```

Watch a late edit invalidate a cleanup, then recover the note from a
quarantined worktree and a previous file version from an agent action.
The demo checks the live file and staged draft, compares versions, restores
a single file and catches an ignored setting in a group of matching trees.
It measures allocated bytes and review time in an offline sandbox.

## Recover a bad command on Linux

**Experimental, build from source.** In a trusted Git checkout or an
ordinary folder, review which files will be saved before running a command.

```sh
ckpt action preview --json
ckpt action run --task refactor -- python3 refactor.py
ckpt action history
ckpt action diff ID
ckpt action recover ID before --into ../before-refactor
```

Replace `ID` with the action ID from history. This creates a separate copy.
For an in-place review, try `ckpt action undo ID -- src/parser.py`. The
preview leaves your work alone. Check the diff for concurrent edits.

Action history lives outside the checkout in private, unencrypted account
state. Check your exclusions first. [Recovery guide, agent hooks and
limits](docs/ACTIONS.md).

## Give it to your agent

The agent runner requires a Linux 0.1.3 candidate (rc.3 or later).
The published 0.1.2 supports cleanup previews without the runner.

Extract the Linux archive somewhere your agent can access. From a
trusted checkout, launch your usual agent through the downloaded binary.
For example, to run Codex, use

```sh
/path/to/ckpt agent run --register -- codex
```

For a Rust project, add `--allocate` before `--` to get a private Cargo
target without choosing a directory (rc.4 or later). Use rc.5 or later
to also catch known cross-checkout reuse of an assigned target.

This remembers the project and reserves the checkout before Codex starts.
The runner finishes the session when the job exits. If background work
survives or the runner is interrupted, check `ckpt agent list` before
releasing anything. No agent configuration or service is required.

Already inside an agent? Send one line with the actual path and your task.

> Use Checkpoints for this repo. Follow `/path/to/checkpoints/SKILL.md` before editing.

Already installed the command? Tell your agent to run `ckpt agent` and
follow the instructions it prints. Both routes use the
[same guide](skills/checkpoints/SKILL.md).

The agent registers this project once and holds a session while it works.
The session protects the checkout from Checkpoints cleanup. It makes no
backup and grants no permission to delete files. For subsequent tasks,
keep the line in your agent's project instructions or repeat it in the
task. [How sessions work](docs/AGENT-SESSIONS.md)

## Find space without setting up backups

Linux, experimental. Run `ckpt` in a Git
repository, even if every worktree was created by another tool.

```sh
ckpt cleanup .                       # inspect this project once
ckpt projects add ~/src/api ~/src/web
ckpt cleanup                         # one screen with review options and risks
ckpt cleanup plan                    # inspect each worktree and its exclusions
ckpt cleanup -i                      # sort, inspect and select at a terminal
ckpt cleanup -i --output-only        # keep worktrees, remove detected output
ckpt cleanup -i --archive-output     # compress individual build artifacts
ckpt cleanup history                 # find past rescues and recovery commands
```

Try the overview on a disposable project with
`CKPT_BIN=ckpt scripts/demo-cleanup.sh --overview`. This works over SSH
without a terminal. The fixture checks that the preview leaves a staged
draft, a later edit, an ignored setting and a handoff note intact.

**For an agent working in an existing checkout**, start a session in that
checkout. Keep the returned ID until the last writer stops.

```sh
ckpt agent start --agent ui-42 --task "Fix keyboard navigation" --json
ckpt agent status
ckpt agent finish "$session_id"       # use session.session_id from start
```

A [session](docs/AGENT-SESSIONS.md) protects the checkout from cleanup.
Finishing ends that protection. It leaves the files and Git history alone.
See the [agent instructions](skills/checkpoints/SKILL.md) for automation.

**For concurrent Cargo builds**, run this in each trusted checkout.

```sh
ckpt agent run --register --allocate -- cargo test
```

Each job gets its own external target. The next run in that checkout
can reuse compiled output. Other checkouts get empty directories.
To put builds on a specific drive, set a default once from the registered
main checkout. After that, ordinary agent runs allocate automatically.

```sh
mkdir -p ~/builds/app
ckpt builds add . ~/builds/app --allocate
ckpt agent run -- codex
ckpt builds scan
```

Existing discovery registrations stay read-only unless you opt in.
[Upgrade agents and timers together](docs/AGENT-BUILDS.md#upgrading-the-account-catalog).
See [build allocation](docs/AGENT-BUILDS.md) for overrides and reuse
rules. After release and a day of inactivity, `ckpt builds plan <target>`
can preview a [verified archive](docs/BUILD-RECLAIM.md).

**For a headless Linux box**, register the projects once, then run these
commands from any directory. The following features require the current
source build.

```sh
ckpt cleanup scan                    # save a ranked report now
ckpt cleanup --auto                  # optional low-priority systemd scans
ckpt cleanup status                  # read the last report, even over SSH
ckpt cleanup off                     # stop scheduled scans
```

The timer only gathers information. The report separates detected output,
archive input and space that could become available after quarantine and
purge. It contains no permissions to remove files. Read about
[background scans and the separate opt-in quarantine policy](docs/CLEANUP-PLAN.md#headless-linux).

On Windows and macOS, run `ckpt cleanup inventory .` to see linked
worktrees and logical file sizes. Only Linux offers cleanup decisions.

Registration remembers the repositories. It starts no service and makes
no saves. The preview shows build output, edits, ignored files, staged
drafts, local commits and signs a worktree is still in use. It leaves the
main checkout out of cleanup.

Use `ckpt cleanup recommend` to preview clean quarantines and individual
build artifacts that can be archived while their worktrees stay in place.
When your home drive fills up, try `ckpt cleanup recommend --drive "$HOME" --estimate`.
Review the cost on each drive. Narrow the list with `--only` and the
comma-separated tree IDs you want. Add `-i` to approve the exact list in
a terminal. Purge always takes a separate step. If the preview is empty,
[check what blocked it](docs/CLEANUP-DIAGNOSTICS.md).

For recovery during a trusted job, [review the files before opting
in](docs/AGENT-SESSIONS.md#choose-whether-to-record-files-before-editing)
with `ckpt agent run --record -- PROGRAM`. Ordinary agent sessions save no
files. Use `ckpt agent handoff ID --path FILE` to check a specific earlier copy.

For a closer look at branches, try [`ckpt cleanup review`](docs/INTEGRATION.md). In `ckpt cleanup -i`, type `batch` to mark
clean, merged trees without exclusions across all pages. Use `a` to review
every path. External worktrees still need owner handoff. This batch makes
no space available immediately. Check the estimated cost of rescues with
`ckpt cleanup space` before approving a quarantine.

In `ckpt cleanup -i`, type a row number to see its full path, working
changes and exclusions. Use `s 1,3` to toggle rows, `a` to review them or
`q` to quit. Nothing starts selected. Stop writers before you confirm.
You can also review the `cleanup apply` commands in `ckpt cleanup plan`.
Type `merged` to see clean worktrees whose commits are already in the main
checkout’s history. In that view, `s page` marks just the visible merged
handoffs for review. Use `suggest` for released worktrees with output.
Only the selected worktrees enter quarantine. In output-only mode they
stay in place, with no backup or quarantine.
An external tree needs an explicit owner handoff. **Excluded output goes
immediately.** For quarantine the other files are saved and verified, and the
quarantined copy stays for at least 24 hours before a separate purge.
For eligible build artifacts, `--archive-output` verifies private
gzip copies before removing individual originals. Use `ckpt cleanup history`
to find the archives and a `ckpt cleanup recover` command for each one.
[See how selection, space estimates and recovery work](docs/CLEANUP-PLAN.md).

Try [the disposable demo](scripts/demo-cleanup.sh) on Linux with
`CKPT_BIN=ckpt scripts/demo-cleanup.sh` from this repository. It sets up a build cache, an ignored setting, a handoff
note and a staged draft entirely in a temporary directory. Quarantine the
`auth` worktree, then type `restore` to check what comes back.

## What it does

- **Save points for the whole project.** You can save the tree, look back
  through history and see what changed. You can also return to any save point,
  start a new line of work from one, or pull a few files out of another line.
  Files with identical content share storage by SHA-256.
- **Agent workspaces** (Linux, experimental):
  - `protect` saves linked Git worktrees, including ones another app made.
    `protect status --verify` reads back their latest up-to-date saves.
  - `ws new` creates a Git worktree for an agent. When a released tree's
    build output would make the next build sooner, it reuses that tree in
    place instead, after saving the previous agent's files.
  - `ws release` marks it finished.
  - `ws reclaim` frees space after saving and verifying the files selected
    by the workspace's policy.
  - `ws restore` brings a reclaimed tree back.
- **Honest integrity checks.** `verify` and `prove` answer *intact*, *damaged*
  or *cannot tell*. A file that could not be read is never reported as fine.
- **Independent recovery.** `checkpoint-recover` is a separate small binary
  that extracts files from a store even when `ckpt` itself can't open it.

## Status

| Platform | State |
|---|---|
| Linux | Supported: save, history, diff, verify and fresh-output recovery, plus `ws adopt`, `ws status`, `ws list` and `ws save`. Project registration, cleanup, worktree protection, creation, recycling, reclaim and restore are experimental. |
| Windows | Experimental, NTFS. Read-only `cleanup inventory`, the core store commands (`init`, `save`, `log`, `heads`, `diff`, `load`, `take`, `restore-files`, `gc`, `verify`, `prove`), workspace creation (`ws new`, with recycling, `--continue`, `--abandon` and `--sync`), `ws adopt`, `ws save`, `ws list`, `ws status`, `ws path`, `ws run`, `ws release`, `ws forget`, `ws verify`, `ws reclaim` and `ws restore`. |
| macOS | Experimental, APFS on macOS 15 or later. Supports read-only `cleanup inventory`, `init`, `save`, `load`, `restore-files`, the history commands (`undo`, `redo`, `fork`, `delete`, `overwrite`), `gc`, `log`, `heads`, `journal`, `show`, `graph`, `diff`, `size-report`, `verify`, `ids`, `reachability`, `ws status`, `ws list` with optional `--status` and `--all`, `ws path <name\|id>`, `ws release` with optional `--undo`, `ws forget`, fresh unsynced `ws new`, and `ws verify`. Store writes, restore destinations, and the destination and Git administration for fresh workspaces require APFS. Other commands and workspace modes refuse with `cli/unsupported-on-macos`. |

[`docs/CAPABILITIES.md`](docs/CAPABILITIES.md) has the details for each
capability.

## Install

Linux (x86-64 or Arm, glibc 2.34 or later) and macOS (15 or later):

```sh
curl -fsSL https://github.com/JimmyMederos/checkpoints/releases/latest/download/install.sh | sh
```

Windows (PowerShell):

```powershell
powershell -ExecutionPolicy Bypass -c "irm https://github.com/JimmyMederos/checkpoints/releases/latest/download/install.ps1 | iex"
```

Both installers check the download against the release's `SHA256SUMS`, and
run the new `ckpt` once before replacing an installed one. They
put `ckpt` and `checkpoint-recover` in `~/.local/bin` (Windows:
`%LOCALAPPDATA%\Programs\ckpt\bin`, added to your user PATH), and need no
root or administrator rights. Set `CKPT_VERSION=0.1.1` to pin a release, or
`CKPT_INSTALL_DIR` to choose the folder. The binaries are not code-signed yet.
`ckpt --version` names the build you have. Each release also has the archives
for a manual install.

### From source

You need a stable Rust toolchain. On x86-64 Linux and Windows you also need a
C compiler (GCC or Clang on Linux; the Visual Studio C++ build tools on
Windows) for the SHA-256 backend.

```sh
cargo build --release -p checkpoint-cli -p checkpoint-recover
# target/release/ckpt                 the command line
# target/release/checkpoint-recover   standalone file recovery
```

`cargo build --profile dist ...` produces smaller, stripped binaries for
distribution. Run the test suite with `cargo test --workspace`.
Linux tests that use `--sudo-scan` require the installed helper. See
[Installing the holder-scan helper](docs/CLI.md#installing-the-holder-scan-helper).

## Quick start

### Get an ignored note back after a worktree disappears

On Linux with `ckpt` on your `PATH`, try this in a fresh
temporary directory. Git creates the worktree and knows nothing about the note.

```sh
demo=$(mktemp -d) && git init -q -b main "$demo/project" && cd "$demo/project"
echo handoff.txt > .gitignore
git add .gitignore
git -c user.name=Demo -c user.email=demo@example.invalid commit -qm start
git worktree add --detach ../agent HEAD
echo 'Recheck the migration' > ../agent/handoff.txt

ckpt protect && ckpt protect status --verify
```

After the read-back succeeds, remove **only the demo worktree**.

```sh
git worktree remove "$demo/agent"
ckpt protect --run
# Run the printed ckpt materialize command, then
cat ../agent-recovered/handoff.txt    # Recheck the migration
```

The last save is what comes back. Stop writers and save final changes before
removal. A [timer](docs/CLI.md#every-worktree-of-a-project-ckpt-protect) can
miss edits between runs. Keep a separate backup of the store.

### Save a project and check its history

```sh
mkdir demo && cd demo && echo hello > a.txt
ckpt init --project demo     # creates ./.checkpoints
ckpt save -m "first version"
ckpt log                     # save points, newest first

echo changed >> a.txt
ckpt diff                    # what changed since the last save
ckpt verify                  # INTACT / DAMAGED / CANNOT TELL
ckpt prove                   # rehearses a full restore into scratch
```

`ckpt init` suggests possible build directories. It leaves `.ckptignore` alone.
Review old rules before relying on a save. For example, `build/` can also
exclude tracked source in `src/build/`. Use `/build/` to name just the
top-level path. Without a policy file, Checkpoints looks for Git-ignored
output with build tool markers. In a Git repository, setup adds the store
to the local `info/exclude`. **`git clean -fdx` still deletes that store.**

Recover into a fresh directory without touching the working tree:

```sh
checkpoint-recover --list
checkpoint-recover --ref <serial> --out ../rescued
```

[`docs/SUPPORTED-WORKFLOW.md`](docs/SUPPORTED-WORKFLOW.md) walks through the
supported Linux workflow end to end. For a local web interface over save,
history and recovery, see the
[reference workbench](scripts/reference_gui/README.md).

## Agent workspaces (Linux, experimental)

Run these from a project with a store and at least one save:

```sh
ckpt ws new agent-1                  # a new Git worktree, in a neutral slot folder
ckpt ws run agent-1 -- codex         # run the agent; the tree is released when it exits
ckpt ws release agent-1              # or release it by hand

ckpt ws new agent-2 --sudo-scan      # reuses agent-1's tree and build output when that pays off
ckpt ws new agent-4 --fresh          # always a fresh tree; --recycle always reuses one
ckpt ws reclaim --stale --released-only --dry-run --sudo-scan   # preview released trees
ckpt ws restore agent-1 --dry-run    # bring a reclaimed tree back (--yes to do it)

ckpt ws adopt ../existing-tree --name agent-3   # register a tree made elsewhere
ckpt protect                         # save every Git worktree of this project (Linux)
ckpt protect --auto                  # and again every 2 minutes, by a systemd timer
ckpt ws list                         # every registered tree
```

- **Before recycling or reclaiming a tree**, ckpt saves and verifies the
  working files selected by its policy, including uncommitted work, `.env`
  files and agent notes. Staged Git changes block removal because the index
  may contain a different draft. Stop writers first. For process checks,
  `--sudo-scan` lets it inspect your processes that hide their open files, through a
  [narrow helper](docs/CLI.md#installing-the-holder-scan-helper).
- **Excluded output** is left out of the rescue. Recycling keeps it in place.
  Reclaiming deletes it. Review whatever `.ckptignore` names, such as `target/` or
  `node_modules/`. With no `.ckptignore`, ckpt detects it: a directory git
  ignores that holds its toolchain's own fingerprint (Cargo's
  `CACHEDIR.TAG`, `node_modules/` beside `package.json`, .NET `obj/` and
  `bin/`, a CMake build or a Python venv). Other git-ignored files, such as
  `.env` or notes, are saved. See
  [`docs/CLI.md`](docs/CLI.md#detected-build-output).
- **Which route `ws new` takes** is in its output (`route`): it recycles a
  released tree when the estimated build saving beats the extra time of the
  switch, and makes a fresh tree otherwise, or when anything stops the
  recycle. Tell it how long your builds take with `git config
  ckpt.buildSeconds 90` ([details](docs/CLI.md#when-ckpt-chooses-the-route)).
- **Scope:** the design is for cooperating agents under one account on a local
  filesystem. It does not defend against a hostile process.

The [recycle workflow](docs/LINUX-RECYCLE-WORKFLOW.md) covers a full
create, build, release and recycle cycle. [`docs/CLI.md`](docs/CLI.md)
documents every command and flag.

## Safety model

- **Rescue before destroy.** Every command that overwrites or deletes files
  first saves the current tree onto a rescue head. There is no flag to skip
  it.
- **Consequence first.** Destructive commands print what they will change, in
  paths and bytes. Without `--yes` they stop there, and `--dry-run` never
  touches anything.
- **Three answers, never two.** Intact, damaged or cannot tell; uncertainty is
  never rounded to either side.
- **Rooted filesystem access.** Every operation is relative to an opened
  directory handle and never follows a link out of the project.
- **Crash safe.** A kill at any point leaves whole records or the operation's
  own staging, never a half-written record. The test suite kills real
  processes at named points and at system calls.

[`docs/HAZARDS.md`](docs/HAZARDS.md) lists every known way a command could lose
data, what prevents it, and the test that reproduces it. That includes the open
limitations, such as the instant before an unlink (H76, H101).

## Documentation

| Document | Contents |
|---|---|
| [CLI.md](docs/CLI.md) | Commands, exit codes, `--json` output and refusals |
| [CAPABILITIES.md](docs/CAPABILITIES.md) | What is supported, experimental or refused, per platform |
| [UPGRADING.md](docs/UPGRADING.md) | Compatibility, backups and the explicit store upgrade |
| [CLEANUP-PLAN.md](docs/CLEANUP-PLAN.md) | Find worktrees across projects, review exclusions and recover a cleanup |
| [RELEASING.md](docs/RELEASING.md) | How releases are built and published, and what each archive holds |
| [SUPPORTED-WORKFLOW.md](docs/SUPPORTED-WORKFLOW.md) | The supported Linux save-and-recover workflow |
| [LINUX-RECYCLE-WORKFLOW.md](docs/LINUX-RECYCLE-WORKFLOW.md) | Creating, releasing and recycling agent workspaces |
| [HAZARDS.md](docs/HAZARDS.md) | The safety case: hazards, defences and tests |
| [FS-THREAT-MODEL.md](docs/FS-THREAT-MODEL.md) | Filesystem threat model and containment rules |
| [STORE-FORMAT.md](docs/STORE-FORMAT.md) | The on-disk format |
| [ROADMAP-PERFORMANCE.md](docs/ROADMAP-PERFORMANCE.md) | Performance direction for agent workspaces |
| [DEPENDENCY_POLICY.md](docs/DEPENDENCY_POLICY.md) | Why each third-party crate is here |

## Crates

| Crate | Role |
|---|---|
| `checkpoint-format` | canonical bytes, ids, schemas, refusal taxonomy |
| `checkpoint-fs` | rooted, no-follow, bounded filesystem access |
| `checkpoint-cas` | verified content-addressed reads and pack files |
| `checkpoint-history` | records, heads, journal and graph |
| `checkpoint-capture` | tree capture, ignore rules |
| `checkpoint-reconcile` | tree planner and restore executor |
| `checkpoint-store` | the single write authority: save, heads, lock, gc, upgrade |
| `checkpoint-integrity` | verify and prove |
| `checkpoint-diff` | checkpoint and tree diffs |
| `checkpoint-verbs` | load, take and restore composition |
| `checkpoint-workspace` | agent workspaces: create, recycle, release, reclaim, restore |
| `checkpoint-gitread` | in-process Git reader used by `ws new` and recycling |
| `checkpoint-holder-scan` | finds processes using a tree; the `ckpt-holder-scan` helper |
| `checkpoint-cli` | the `ckpt` binary |
| `checkpoint-recover` | the standalone `checkpoint-recover` binary |
| `checkpoint-conformance` | golden stores and conformance tests |

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
