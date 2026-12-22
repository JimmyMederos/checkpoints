# Checkpoints

> **Early release.** Until 1.0, the on-disk format, the command line and the
> documented guarantees may change between versions. Linux is the main
> platform; Windows and macOS are experimental.

Checkpoints (`ckpt`) keeps save points of a whole project directory and manages
the working trees that coding agents use, so trees can be created, reused and
cleaned up without losing anyone's work.

It works alongside Git rather than replacing it. Git keeps commits, branches
and collaboration. Checkpoints saves the working files around them: uncommitted
changes, plus the notes, plans, reports and scratch work that never go in the
repository. It does not back up `.git`.

## What it does

- **Save points for the whole project.** You can save the tree, look back
  through history and see what changed. You can also return to any save point,
  start a new line of work from one, or pull a few files out of another line.
  Content is stored by SHA-256, so unchanged content is never stored twice.
- **Agent workspaces** (Linux, experimental):
  - `ws new` creates a Git worktree for an agent. When a released tree's
    build output would make the next build sooner, it reuses that tree in
    place instead, after saving the previous agent's files.
  - `ws release` marks it finished.
  - `ws reclaim` frees the disk, but only after the tree's valuable files are
    saved and verified.
  - `ws restore` brings a reclaimed tree back.
- **Honest integrity checks.** `verify` and `prove` answer *intact*, *damaged*
  or *cannot tell*. A file that could not be read is never reported as fine.
- **Independent recovery.** `checkpoint-recover` is a separate small binary
  that extracts files from a store even when `ckpt` itself can't open it.

## Status

| Platform | State |
|---|---|
| Linux | Supported: save, history, diff, verify and fresh-output recovery, plus `ws adopt`, `ws status`, `ws list` and `ws save`. Workspace creation, recycling, reclaim and restore are experimental. |
| Windows | Experimental, NTFS: the core store commands (`init`, `save`, `log`, `heads`, `diff`, `load`, `take`, `restore-files`, `gc`, `verify`, `prove`). Workspace creation (`ws new`, with recycling, `--continue`, `--abandon` and `--sync`), `ws adopt`, `ws save`, `ws list`, `ws status`, `ws path`, `ws release`, `ws forget`, `ws verify`, `ws reclaim` and `ws restore` also run; the other `ckpt ws` commands refuse. |
| macOS | Experimental, APFS on macOS 15 or later. Supports `init`, `save`, `load`, `restore-files`, the history commands (`undo`, `redo`, `fork`, `delete`, `overwrite`), `gc`, `log`, `heads`, `journal`, `show`, `graph`, `diff`, `size-report`, `verify`, `ids`, `reachability`, `ws status`, `ws list` with optional `--status` and `--all`, `ws path <name\|id>`, `ws release` with optional `--undo`, `ws forget`, fresh unsynced `ws new`, and `ws verify`. Store writes, restore destinations, and the destination and Git administration for fresh workspaces require APFS. Other commands and workspace modes refuse with `cli/unsupported-on-macos`. |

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

`ckpt init` also writes a starter `.ckptignore` when it recognises the project
type (a `Cargo.toml` or a `package.json`, for example) and there is none yet.
In a Git repository it adds the store to the local `info/exclude`, so Git leaves
it alone; `git clean -fdx`, with the `x`, still deletes it.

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
ckpt ws reclaim --stale --dry-run --sudo-scan   # what a cleanup would free, and why
ckpt ws restore agent-1 --dry-run    # bring a reclaimed tree back (--yes to do it)

ckpt ws adopt ../existing-tree --name agent-3   # register a tree made elsewhere
ckpt protect                         # save every Git worktree of this project (Linux)
ckpt ws list                         # every registered tree
```

- **Before recycling or reclaiming a tree**, ckpt saves and verifies
  everything in it that can't be rebuilt, such as uncommitted work, `.env`
  files and agent notes. It refuses a tree that a running process is using;
  `--sudo-scan` lets it inspect your processes that hide their open files, through a
  [narrow helper](docs/CLI.md#installing-the-holder-scan-helper).
- **Build output** is never saved. Recycling keeps it in place; reclaiming
  deletes it. It is whatever `.ckptignore` names, such as `target/` or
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
| `checkpoint-capture` | tree capture, ignore rules, stat cache |
| `checkpoint-reconcile` | tree planner and restore executor |
| `checkpoint-store` | the single write authority: save, heads, lock, gc, upgrade |
| `checkpoint-integrity` | verify, prove, sealed ENV values |
| `checkpoint-diff` | checkpoint and tree diffs |
| `checkpoint-verbs` | load, take and restore composition |
| `checkpoint-workspace` | agent workspaces: create, recycle, release, reclaim, restore |
| `checkpoint-gitread` | in-process Git reader used by `ws new` and recycling |
| `checkpoint-holder-scan` | finds processes using a tree; the `ckpt-holder-scan` helper |
| `checkpoint-cli` | the `ckpt` binary |
| `checkpoint-recover` | the standalone `checkpoint-recover` binary |
| `checkpoint-salvage` | independent store scan and reconstruction |
| `checkpoint-conformance` | golden stores and conformance tests |

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
