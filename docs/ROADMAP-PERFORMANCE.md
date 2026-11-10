# Performance roadmap: an opportunistic workspace engine

Status: `materialize`, `ws new`, and recycling are implemented. The slot pool
and the experiments below remain proposals. Performance figures are historical
observations, not guarantees for the current revision.

## The principle

Checkpoints should be **opportunistic and greedy for performance, without ever
trading away safety or anyone's data**. A plain `git worktree add` behaves the
same on every machine. Checkpoints can look at the machine it runs on and pick
the cheapest *proven-safe* way to hand an agent a ready workspace.

Every idea below has to pass four rules:

1. **Works without it.** Every speedup is optional. With all of them
   unavailable, ckpt still works out of the box, with no filesystem, drive or
   system changes required of the user.
2. **Detected, not assumed.** ckpt probes for a capability (a filesystem
   feature, a kernel interface, an OS service) and uses it only where it is
   present and works.
3. **Consent for anything privileged.** Anything that needs admin or root is a
   one-time step the user explicitly runs (like installing the holder-scan
   helper), never something ckpt does silently.
4. **Earns its place by measurement.** Each speedup comes with a benchmark
   that decides whether it ships, on the machines it targets. If it doesn't
   win, it doesn't ship.

The safety invariants do not change whichever method produces a workspace:

- the tree and index are byte-identical to what `git worktree add` would
  produce, and `git status` never lies;
- nothing is deleted unless it is proved saved or proved equal to what ckpt
  itself wrote;
- every step survives a crash at any point.

## Where we are

- **`ckpt materialize`** writes a checkpoint as a fresh tree. On one Linux
  machine (ext4 on NVMe) it took 141 ms for a 4,200-file tree, against 474 ms
  for `git worktree add`, and 1.09 s against 3.7 s for a 45,000-file tree.
- **`ckpt ws new`** builds a git linked worktree from the store. It imports
  the commit's tree once (cached by git tree id), writes it into private
  staging and writes the git index directly. It pins file mtimes so the first
  `git status` doesn't re-read every file, and falls back to plain git
  whenever bytes could differ. On a busy ext4 root disk, with a 6,400-file
  Rust repository, an earlier experiment measured time until the first
  `git status` was clean:
  - `git worktree add`: about 960 ms;
  - `ws new` with the commit already imported: about 680 ms;
  - `ws new` importing only a recent commit's changes: about 1.0 s;
  - `ws new` importing the commit from scratch: about 1.4 s.
  These figures predate atomic registration and must not be used as the
  current baseline. Registration and durable journal updates add costs that
  need to be included in end-to-end measurements.
- **`ws reclaim` / `ws restore`** save, prove and remove idle workspaces, and
  bring them back exactly.
- **Shelved:** the branch `feat/lazy-import-durability` defers the store's
  durability of git imports until a save first relies on them. It made the
  first import of a project about 4x faster, but barely moved the common
  incremental case, so it is parked until clean measurements justify it.

What none of this touches is the expensive part of an agent's start: **the
build**. In one measurement, a Rust workspace built in 4m10s from fresh and
in 2m45s when an existing tree's build output was reused in place, even with
a shared compiler cache. That is roughly 85 seconds per agent. Faster
checkouts save well under a second.

## Measuring the current implementation

These Linux scripts require Bash 4.4+, Git, Python 3 and GNU coreutils.
Use `scripts/bench-ws-new.sh` for creation plus the first successful, clean Git
status, and `scripts/bench-ws-recycle.sh` for creation/recycling plus setup and
an actual build. Both accept `BENCH_BIN` for an exact prebuilt executable. Put
`BENCH_DIR` on the filesystem being evaluated; a RAM-backed temporary directory
does not measure real disk synchronization cost.

The creation benchmark retains samples, command failures, executable hashes and
filesystem information. Recycling can retain JSONL receipts and logs through
`BENCH_RECEIPT`; include any trusted configuration regeneration in `BENCH_SETUP`.
Its fleet mode gives fresh and recycled builds separate copies of the same
previous-build compiler cache. Report synced and `--no-sync` results separately,
and measure simultaneous requests before generalizing serial gains to a fleet.
A lower synchronization count does not establish crash or power-loss safety.

Establish a current baseline and a repeatable build-readiness benefit before
adding the pre-warmed pool. Recycle's rescue, proof and holder scans are part of
its cost; retained build output must save more time than that preparation takes.

## Ways to produce a workspace, cheapest first

The engine chooses among these per request, from probed capabilities and
measured costs on this machine:

1. **Hand out a pre-warmed slot** (see "Pre-warmed slot pool"): already at
   the requested commit, possibly already built. Near-zero wait.
2. **Recycle a released tree in place** (see "Recycling"): rewrite only the
   files that differ from the new commit, and keep rebuildable build output.
3. **Clone a warm tree** where the filesystem supports reflinks: btrfs and
   XFS on Linux, APFS `clonefile` on macOS (one call can clone a whole tree),
   ReFS / Dev Drive block cloning on Windows.
4. **Materialize from the store** (`ws new` today).
5. **Plain `git worktree add`**, whenever anything makes the faster paths
   unsafe.

### Why stable paths matter

Cargo, and other build tools, tie build output to the workspace's absolute
path. Copying a warm `target/` to a new path *lost* to a fresh build in our
measurement. So warm build output can only be reused **at the same path**.
That is why recycling works in place, and why workspaces should live at
stable, neutral **slot** paths (for example `<project>.ws/slot-07`), with the
agent's name and the previous owner kept in the registry, not in the folder
name. Build setups that key a separate target directory by the worktree path
get their warm build output back automatically when a slot is reused.

## Recycling

Built: `ckpt ws new <name> --recycle` (or `--recycle-from <workspace|slot>`)
turns a released tree into the new workspace in place, and `ws new` puts new
workspaces in neutral `slot-NN` folders (`ckpt ws path <name>` finds one);
see [CLI.md](CLI.md#recycling-a-released-workspace-ws-new---recycle) and
HAZARDS.md H150-H154. Per-path tool state is reported, not cleared; stale
build output is not trimmed (its size is reported). `scripts/bench-ws-recycle.sh`
measures the time to a built workspace against a fresh `ws new`.

Requirements:

1. **Released trees only.** A tree is recycled only after an explicit
   `ws release` (when a seat or session ends), never because it merely looks
   idle. Configuration elsewhere may still point at a folder that was never
   released.
2. **Save and prove first.** The tree's current state is saved and proved
   before anything changes, with the same check reclaim already uses.
3. **Carry forward only rebuildable output.** Only paths `.ckptignore` marks
   as rebuildable (`target/`, `node_modules/`, …) stay.
4. **Rescue and clear everything else.** Untracked and ignored-but-valuable
   files (`.env`, local settings, agent tool state such as `.claude/` or
   `.codex/`, notes, handoffs) carry the previous agent's identity or
   secrets. They are rescued, proved, and removed before the new agent
   arrives.
5. **Neutral slot paths.** The registry records the agent and the previous
   owner.
6. **Refuse busy trees.** A tree that any running process is using is never
   recycled (the holder scan already answers this).
7. **Exact result.** Tracked files end byte-identical to the new commit, with
   a correct git index, exactly as `ws new` guarantees.

Open questions:

- **Per-path tool state outside the tree.** Some tools key history or memory
  by folder path, so successive agents in one slot could see each other's
  state. Decide whether recycling clears that state, or whether tools should
  take identity from the registry instead of the path.
- **How agents find or claim their slot**, now that the path is not their
  name.
- **Trimming stale build output:** whether and when, without imposing a disk
  budget on anyone.
- **Rebuild reliability.** Cargo rebuilds what changed reliably; some JS
  tooling is less trustworthy with stale output. Per-ecosystem rules may be
  needed.

## Pre-warmed slot pool

When the main branch moves, ckpt brings a parked slot up to date in the
background (often a few dozen files) and optionally starts a low-priority
build in it. A new agent then claims a slot that is already current and
already built: no checkout wait and no build wait.

- **Yields to real work.** It runs only when the machine is idle enough, at
  low CPU and IO priority, and through whatever shared build lock the host
  uses.
- **Bounded by the user's own choice** of how many warm slots to keep. No
  forced disk budget.
- **Same safety rules as recycling.**

This is likely the single biggest win on this list, because it turns build
minutes into zero, not seconds into fewer seconds.

## Experiments

Each one is a hypothesis and a benchmark that decides it. "Out of the box"
means no privileged setup.

| # | Idea | Platforms | Out of the box | Decides it |
|---|------|-----------|----------------|------------|
| 1 | Pre-warmed slot pool | all | yes | time from request to a built, ready workspace vs fresh |
| 2 | Per-workspace git settings: `core.untrackedCache`, `feature.manyFiles`, `index.skipHash` | all | yes | repeated `git status` / `git diff` latency in a large tree |
| 3 | An fsmonitor provider on Linux (git has a built-in one only on Windows and macOS) | Linux | yes | `git status` latency in a large tree, idle and after edits |
| 4 | Reftable ref storage (git 2.45+) for repos with many worktrees | all | suggest only, since it changes the repo format | ref-update contention with many concurrent worktrees |
| 5 | Batched file creation: `io_uring` on Linux; Windows IoRing where it supports writes | Linux, Windows 11 | yes | materialize time and syscall count |
| 6 | Reflink / `clonefile` / block-cloning clones of a warm tree | btrfs, XFS, APFS, ReFS, Dev Drive | when present | clone time and disk use vs materialize |
| 7 | Detect Windows Defender real-time scanning of workspace paths and report its cost | Windows | detect yes; exclusions need admin | materialize and build time with and without the exclusion |
| 8 | Mark build output so other tools skip it: `CACHEDIR.TAG`, Windows "not content indexed", Time Machine sticky exclusions | all | yes | indexer and backup load during builds |
| 9 | Hard-link identical files across *parked* trees (e.g. `node_modules`), only while nothing writes to them | all | yes | disk saved, plus proof that un-parking breaks every link before use |
| 10 | Answer "what changed" from what ckpt wrote (manifest and pinned mtimes) instead of a full scan | all | yes | status/diff latency vs git, and exactness under every edit pattern |

## Later: `ckpt accelerate` (opt-in)

A one-time, consented setup that gives a machine a better filesystem
**without repartitioning anything**:

- **Linux.** One sparse image file on the existing disk, formatted with a
  reflink-capable filesystem (btrfs or XFS) and mounted once. All workspaces
  live inside it, so clones between them share blocks. Space freed inside the
  image is returned to the disk.
- **Windows.** A Dev Drive in a virtual disk file (VHDX), the setup Microsoft
  recommends for developer workloads.
- **macOS.** Nothing needed: APFS already clones.
- **Safety.** The store and all saves stay *outside* the pool, so a damaged
  pool loses only recreatable workspaces.

This is deliberately not a near-term focus. It needs a privileged setup step,
loop/VHDX lifecycle management and its own crash story.

Ruled out: **one partition per workspace.** Workspaces grow far past their
checkout size once built, resizing live partitions is high-risk, every step
needs root, and per-workspace filesystems can't share blocks with each other,
which is the whole benefit.

## Research

- **Unprivileged overlayfs in a user namespace (Linux 5.11+).** One read-only
  copy of a commit is shared by every agent, each writing only its own
  changes. Creation is instant, but only processes inside the namespace (for
  example under `ws run`) see the workspace, which limits outside tooling.

## Next milestone

Recycling into neutral slots is implemented. The near-term focus is a documented
[Linux recycle workflow](LINUX-RECYCLE-WORKFLOW.md) qualified on real projects'
changed commits: create, configure, build, release, recycle, configure and build again.
Verify recovery of the previous owner's files separately. Compare total
readiness against a fresh workspace with equivalent compiler-cache state,
including setup, rescue and holder-scan costs.

Use that result to establish a useful documented workflow and decide the first
release's platform scope. Windows `ws` support remains unimplemented and is
required for Windows integration; it does not block this Linux qualification.

The slot pool, further creation/durability optimization, the experiments above
and `ckpt accelerate` remain deferred. A measured workload must justify the
next change; their listing here is not a commitment to implement them in order.
