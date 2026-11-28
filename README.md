# Checkpoints

> **Pre-release.** The on-disk format, the command line and the documented
> guarantees may still change. Linux is the supported platform; Windows
> supports the core save and recovery commands; macOS builds but refuses
> every filesystem operation until its backend lands.

Content-addressed save points for a whole project directory. Immutable records,
movable heads, and a safety case for every command that deletes anything.

Checkpoints works alongside Git to save the *project*: the code,
plus the internal docs, reports, plans, notes and scratch work that belong to
the effort but never go in a public repository, and the many working trees that
people and AI agents spin up around it. Save working files, travel back to any
save point, fork a line of work, pull a few files out of another line, or hand a
tree you no longer need back to the disk. Destructive commands plan their
changes and capture a rescue first, subject to the open limitations in the
[safety case](docs/HAZARDS.md), including H101 and the H76 residual on Linux.

Git keeps your commits, branches and collaboration history. Checkpoints adds
save points for working files, including internal material outside Git. Workspace
commands inspect Git state, and the repository does not need to be clean. A
checkpoint does not back up `.git` or replace a Git backup.

## Why

- **Agents and worktrees multiply faster than disks.** `ckpt ws` knows which
  files in a working tree are valuable and which are rebuildable, saves the
  valuable part, and checks the save before deletion, comparing each saved
  file's content with it at the unlink. Linux reclaim still has an open
  data-loss hazard (H101) and the H76 residual; see the supported workflow
  below.
- **Saves are cheap to repeat.** Objects are addressed by SHA-256 and small ones
  are packed. Repeated content adds no duplicate file-content objects; changes
  add new content. Saves still read selected file bytes and may write records,
  registry data and other metadata; deduplication is not a latency guarantee.
- **The answer to "is it intact?" has three values.** `verify` and `prove` say
  intact, damaged, or *cannot tell*. A file that could not be read is never
  reported as fine.

## Install

You need a stable Rust toolchain (edition 2021). On x86-64 Linux and Windows,
the content SHA-256 backend also needs a C compiler and its
assembler/linker: GCC or Clang with binutils on Linux, the Visual Studio C++
build tools for MSVC Windows. A native backend build failure is a build error;
it does not silently choose another implementation. Other platforms, including
macOS and AArch64, retain the existing RustCrypto backend pending native-backend
qualification on those targets.
From a checkout:

```sh
cargo build --release -p checkpoint-cli -p checkpoint-recover
# target/release/ckpt                  the command line
# target/release/checkpoint-recover    engine-independent file recovery
```

Both binaries are built by that one command; `checkpoint-recover` is the tool
you want on a rescue USB stick, so it is built by default and not by accident.
For binaries to ship, `cargo build --profile dist -p checkpoint-cli -p
checkpoint-recover` adds thin LTO and strips debug info. On x86-64 Linux that
is a 7.4 MB `ckpt` (0.8 MB `checkpoint-recover`) against 44 MB (10 MB) for
release, which keeps file and line numbers in backtraces.

```sh
cargo test --workspace      # the whole suite
```

Linux is the supported platform; see Status below.

## Quick start

Start with saving and recovery into a fresh directory. The complete Linux
agent-tree recipe is in [Supported workflow](docs/SUPPORTED-WORKFLOW.md).
For a local save/history/recovery interface, see the
[reference workbench](scripts/reference_gui/README.md).
For ordinary project saves, use a scratch directory:

```sh
mkdir demo && cd demo && echo hello > a.txt
ckpt init --project demo          # makes ./.checkpoints (plus a starter .ckptignore for known toolchains)
ckpt save -m "first version"      # a save point with a note (plain `ckpt save` works too)
ckpt log                          # one line per save point, newest first
ckpt heads                        # the lines of work in this store

echo changed >> a.txt             # work, then look at what differs from the save point
ckpt diff                         # what differs, with the lines; `--detail files` for names only

ckpt verify                       # INTACT / DAMAGED / CANNOT TELL
ckpt prove                        # rehearses a real restore into scratch
```

Linux working trees (a Git worktree or a clone an agent made). Run these
from a project with an initialized store and an initial `ckpt save`:

```sh
ckpt ws adopt ../agent-tree --name agent   # marker + local Git info/exclude entry
ckpt ws status ../agent-tree --store ./.checkpoints # inspect the adopted tree
ckpt ws list                      # every registered tree; vanished ones show MISSING
ckpt ws save agent                # save its project data onto its own head
```

Recover into a fresh output directory without replacing the working tree.
The independent reader also works when `ckpt` cannot open the store, provided
the required records and objects remain readable:

```sh
checkpoint-recover --list                          # records in ./.checkpoints
checkpoint-recover --ref <serial> --out ../rescued # writes the files, with a receipt
checkpoint-recover --ref <serial>                  # no --out: a dry run, and it says so
```

`ws reclaim` is implemented, but its presence is not a concurrency safety
guarantee. H75 (a late write through a memory mapping) is closed: reclaim now
compares each saved file's content with the rescue on the handle it unlinks.
H101 is an accepted limitation: a hostile process running as you could swap
a private temporary name in the instant before an unlink, but such a process
could delete your files directly anyway; H76 leaves a writer that
already holds a file open able to write between that comparison and the unlink.
Use the fresh-output recovery workflow here; consult
[its limits](docs/SUPPORTED-WORKFLOW.md#limits) before considering destructive
commands.

## Agent boxes: `ws run`, `ws release`, `ws reclaim --stale`, `ws restore`

Linux only, and experimental. For one person's machine running many coding
agents, each in its own adopted working tree, these commands decide when a
finished tree may be cleaned up and do it in stages:

```sh
ckpt ws run agent -- codex             # run the agent in a session of its own
ckpt ws release agent                  # or say by hand that it is done (--undo takes it back)
ckpt ws reclaim --stale --dry-run --sudo-scan   # what a run would take, and why the rest stay
ckpt ws reclaim --stale --yes --released-only --sudo-scan
ckpt ws reclaim agent --move-back      # return a quarantined or held tree
ckpt ws restore agent --dry-run        # bring a reclaimed (purged) tree back
```

Reclaiming is parking, not deleting for good: `ws restore` unparks. It
verifies the rescue, builds the tree in a private directory beside its old
path, checks it against the checkpoint exactly and renames it into place
without replacing anything, under the same workspace id. A linked worktree
whose branch did not move is registered with git again; otherwise the files
come back with the commands that re-attach them printed. Build output
(`.ckptignore`) was never saved and must be rebuilt.

- `ws run` starts the command in the tree inside a systemd user scope. While
  any process in the scope runs, no stale run takes the tree; when systemd no
  longer has the scope (the agent exited, crashed, was killed, or the machine
  restarted) the workspace counts as released. It needs a reachable user
  systemd and has no fallback (`ws/run-unsupported`). Processes started
  outside the scope (tmux panes in scopes of their own, `systemd-run --user`,
  containers) are not part of the session. The command owns stdout, so
  `ws run` has no `--json`.
- A stale run takes a ready workspace only when nothing in it changed for
  `--idle` (default 24h), no process of yours uses it, every entry is yours,
  and, with `--released-only`, it was released. It rescues and verifies the
  tree, moves it into quarantine beside it, looks again, and frees what
  `.ckptignore` names. The rest is deleted only by a run after `--grace`
  (default 24h), and only if every remaining file still matches the rescue;
  otherwise the tree is held. `--move-back` returns a quarantined or held
  tree; the freed build output does not come back.
- `--sudo-scan`: some of your own processes mark themselves not dumpable
  (`ssh-agent`, `systemd --user`, Codex while it works), and their open files
  cannot be read without privilege, so without it every tree reads cannot
  tell. It reads those processes' `/proc` links through `sudo -n`: read-only,
  never prompts, and works only where `sudo -n` succeeds. Install the
  `ckpt-holder-scan` helper and allow only it in sudoers, rather than allowing
  everything ([how](docs/CLI.md#installing-the-holder-scan-helper)).
- Nothing runs the stale reclaim on a schedule yet: no timer unit ships. The
  intended hourly command is the `--yes --released-only --sudo-scan` line
  above; `--purge-only` only finishes quarantines that are due.

Limits: the design is for cooperating agents under one account. It does not
defend against a hostile process, other accounts' processes or containers.
The process scan (H107) and idle detection (H111) are open hazards, and the
final delete is the ordinary reclaim's, so the instant before an unlink stays
exposed (H76/H101, accepted here as H108). See the
[agent-box safety model](docs/HAZARDS.md#agent-box-reclaim-ws-reclaim---stale-the-v1-safety-model)
and [`docs/CLI.md`](docs/CLI.md#stale-workspaces-ws-release-and-ws-reclaim---stale).

For creating a workspace and reusing its build output after release, follow the
[experimental Linux recycle workflow](docs/LINUX-RECYCLE-WORKFLOW.md):
`ws new`, build, `ws release`, then `ws new --recycle-from`. It includes
configuration regeneration, checks at the next commit, and recovery of the
previous owner's files.

`ckpt --help` lists every verb. Exit codes, the `--json` output and the refusal
envelope are specified in [`docs/CLI.md`](docs/CLI.md). Keep a store on a local
filesystem: its lock is an OS file lock that network filesystems do not honour.

## Principles

- **Rescue before destroy.** `load`, `take`, `restore-files` and `ws reclaim`
  capture the current tree onto a rescue head of its own before the first
  write or unlink. There is no flag to skip it. This does not make capture an
  atomic snapshot of concurrent writers or close H101/H76. The head verbs
  change no files: `overwrite` keeps the checkpoint the head pointed at on a
  new `pre-...` head, `delete` removes only a name (`ckpt undo` brings it
  back), and `gc` deletes only objects that nothing reaches.
- **Consequence first.** `load`, `take`, `restore-files` and `ws reclaim`
  print what they will delete or overwrite, in paths and bytes: `--dry-run`
  prints it and touches nothing, and without `--yes` they print it and
  refuse. `overwrite` and `fork` refuse without `--yes` and say what would
  move; `gc` without `--yes` is a preview. `delete` takes no `--yes`; it
  refuses the current, a pinned or the last head without `--force`.
- **Three answers, never two.** Intact, damaged, or cannot tell. Uncertainty is
  never promoted to either of the others.
- **Authority stops at what you typed.** A whole-tree restore makes the tree
  match the save point; `take` writes only the paths you named.
- **Rooted filesystem authority.** Every effect is relative to an opened
  directory handle and never follows a link out of the project root. See
  [`docs/FS-THREAT-MODEL.md`](docs/FS-THREAT-MODEL.md).
- **Crash safe.** A kill at any point leaves whole objects or operation-owned
  staging, never a half-written record. The test suite kills real processes at
  every named seam.
- **Independent recovery.** `checkpoint-recover` uses none of the engine's
  store, history or restore code. It shares two low-level crates with it,
  `checkpoint-format` (canonical bytes and ids) and `checkpoint-fs` (rooted,
  no-follow, bounded reads and writes), and otherwise depends only on `sha2`.
  It reads a store the engine can no longer open, provided the records and
  objects it needs are readable.

## Safety case

[`docs/HAZARDS.md`](docs/HAZARDS.md) lists every known way a command could lose
data, what prevents it, and the test that reproduces the failure on the real
code path. Design references:

- [`docs/FS-THREAT-MODEL.md`](docs/FS-THREAT-MODEL.md): the attacker and accident
  model, containment law, locks, and byte budgets, with the test behind each
  guarantee.
- [`docs/STORE-FORMAT.md`](docs/STORE-FORMAT.md): what a valid store is (schema
  1.x and 2.0 with packs), and what damaged, refused and cannot-tell mean.
- [`docs/CLI.md`](docs/CLI.md): exit codes, `--json`, and refusals.
- [`docs/DEPENDENCY_POLICY.md`](docs/DEPENDENCY_POLICY.md): why each
  third-party crate is here.

## Status

Pre-release. The on-disk format is schema `2.0` (and `1.x` stores open and can
be moved forward with `ckpt upgrade`).

| Platform | State |
|---|---|
| Linux | Supported for the [save and fresh-output recovery workflow](docs/SUPPORTED-WORKFLOW.md), including `ws adopt`, `ws status`, `ws list` and `ws save`. Destructive commands retain the accepted H101 limitation and the H76 residual. `ws run`, `ws release`, `ws reclaim --stale` and `ws restore` are experimental (see Agent boxes). The suite includes privileged tests that make real mounts. |
| Windows | NTFS: `init`, `save`, `log`, `heads`, `diff`, `load`, `take`, `restore-files`, `gc`, `verify` and `prove` are supported and tested in CI. Open items are listed in the "Windows" section of `docs/HAZARDS.md` (no alternate data streams or ACLs, 8.3 short names unproven, no directory fsync). A tree that holds a symbolic link or junction is refused, not saved. `ckpt ws ...` is refused: not supported on Windows yet. |
| macOS | Builds, but not supported: the filesystem backend is fail-closed and refuses every operation at runtime with `fs/platform-unavailable` until a certified one lands. |

## Layout

| Crate | Role |
|---|---|
| `checkpoint-format` | canonical bytes, ids, schemas, refusal taxonomy |
| `checkpoint-fs` | rooted, no-follow, bounded filesystem authority |
| `checkpoint-cas` | verified content-addressed reads, pack files |
| `checkpoint-history` | records, heads, journal, graph, reachability, lanes |
| `checkpoint-capture` | FILES / STATE capture, ignore rules, stat cache |
| `checkpoint-reconcile` | the shared tree planner and restore executor |
| `checkpoint-integrity` | verify, prove, sealed ENV envelopes |
| `checkpoint-store` | the single write authority: save, heads, journal, lock, GC, upgrade |
| `checkpoint-diff` | checkpoint and tree diffs |
| `checkpoint-workspace` | content classes, git facts, `ws status`, the registry, `ws new` and recycling, `ws save`, `ws reclaim`, `ws restore`, sessions and the stale reclaim |
| `checkpoint-gitread` | in-process Git object, ref and tree reader used by `ws new` and recycling |
| `checkpoint-holder-scan` | the process scan behind `--sudo-scan`, and the narrow `ckpt-holder-scan` helper |
| `checkpoint-verbs` | load, take, rescue composition |
| `checkpoint-cli` | the `ckpt` binary |
| `checkpoint-salvage` | independent store scan and reconstruction |
| `checkpoint-recover` | the `checkpoint-recover` binary: engine-independent file recovery |
| `checkpoint-conformance` | golden stores and the conformance tests |

## History

This engine began as a Rust rebuild of an earlier JavaScript implementation, and
was certified against it as a byte-compatible oracle. That implementation is
retired; the differential tests that required it have been removed. The golden
stores in `checkpoint-conformance/` and the ordinary tests that read them remain,
along with `checkpoint-conformance/gen/*.mjs`, which record how those stores were
minted. A normal `cargo test --workspace` needs no copy of the retired engine.
Some fixture and API identifiers still say "js" or "frozen" to record that history.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
