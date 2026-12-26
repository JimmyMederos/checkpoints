# A read-only cleanup plan for agent worktrees

**Proposed for the next milestone, Linux first.** The example command below
is a design target. Today, `ckpt ws reclaim --stale --released-only --dry-run`
previews one store's registered workspaces.

The first screen should answer three questions. Where did the space go?
Which workspaces have their owners finished with? What could I recover if I
let one go?

```sh
ckpt cleanup plan ~/src/api ~/src/web --json
```

Accept explicit project directories, defaulting to the current project.
Never search a home directory. A project without a store still gets an
inventory. The command has no apply flag, writes no files, takes no writer
locks and never installs or invokes a privileged helper. It must work
without an agent integration, a daemon, a network connection or Git hosting.

## What the user sees

Start with released candidates, ordered by estimated disposable build
output. Group the rest by reason, with a drill-down to each tree. Keep
unknown sizes visible. Give each row a path, branch or detached commit,
owner evidence, release evidence, exclusions and the last known checkpoint.
An existing recovery command should name the specific save it would read.
Say when changes still need a final save. Omit recovery commands when no
usable save is known. Show ongoing and interrupted operations separately.

For example, an externally created tree with a readable checkpoint and no
handoff stays with its app. A released tree with a staged draft stays put
even when its working file matches HEAD. A tree with only an untracked note
can qualify for review if the rescue would include that note.

## One decision per tree

1. **Discover.** Use the Git common directory to group repeated roots.
   List linked worktrees once per repository with `protect::worktrees`.
   Exclude the main checkout from cleanup. Read the local registry if one
   exists. Include entries Git cannot see, including held and quarantined
   trees. Expose damaged registry files and per-project errors. Keep
   historical saves separate from live disk totals.
2. **Establish identity.** Use Git's administrative directory, the workspace
   ID, store ownership and the marker nonce. Detect aliases by directory
   identity. A reused path, copied ID, ambiguous store, inaccessible volume
   or pending restore cannot transfer a release. Never combine two trees
   solely because the paths match. A protection run may save an app's tree
   without an in-tree marker. That gives it recovery history only.
3. **Establish release.** Require a matching ready workspace and marker,
   plus `ws release` or an existing `ws run` session proven ended without
   a keep request. Respect release undo. Age, branch merge, a closed PR,
   a clean Git diff and an absent process cannot substitute for release.
   An unconfirmed session or process scan blocks selection.
4. **Apply existing checks.** For eligible trees, use the same idle,
   holder, policy, mount, nested repository, branch, index and operation
   checks as the released-only stale preview. Keep all reason codes.
   Never turn the stale preview's `approve` suggestion into a candidate.
   Show discrepancies between saved and current policy. A known failed
   read-back or an unaccounted exclusion blocks the recommendation.
5. **Report.** Give a concrete reason and the least invasive next step.
   A candidate is an invitation to review. No part of this report grants
   deletion authority. If inspection fails, continue with other projects
   and return an incomplete report with a nonzero exit status.

Proposed JSON shape for one row, with illustrative values

```json
{
  "project": "/src/api",
  "path": "/work/agent-7",
  "workspace_id": null,
  "branch": "feature/search",
  "ownership": "external",
  "release": null,
  "verdict": "keep",
  "reasons": ["handoff_required"],
  "checkpoint": null,
  "verification": "not_checked",
  "excluded": [],
  "rescue_logical_bytes": null,
  "output_allocated_bytes": null,
  "recovery_argv": null
}
```

Version the enclosing report and include observation time, per-project
errors, rows and totals per filesystem. Distinguish `candidate`, `keep`,
`cannot_tell` and `in_progress`. Carry the existing lifecycle state for a
held or quarantined tree. Escape paths for display, retain argument arrays
in JSON and omit marker secrets, file contents and environment values.

## Count space conservatively

- Separate the logical size of files to save from the allocated blocks of
  disposable output. The existing preview's `saves.bytes` and `frees.bytes`
  are logical sizes. Neither predicts net free space.
- Show each excluded root and its source. A directory name, Git ignore
  rule or user exclusion alone cannot prove that all its contents are
  rebuildable. Flag custom exclusions for review. Reuse existing toolchain
  detection and guard tracked files and nested repositories.
- Count regular files without following links or crossing mounts. Deduplicate
  hard links by device and inode across the report. Exclude bytes that still
  have links outside the candidate set. Keep sparse files, shared extents,
  open files, concurrent builds and unknown store growth explicit in estimates.
  Never promise a physical saving from logical sizes.
- Show what could go at quarantine separately from what could go after
  the grace period (24 hours by default). Moving a directory on one volume
  frees no blocks. A future executor should measure actual space before and
  after on both the tree and store volumes. Keep rescue retention and
  `gc` separate from workspace cleanup.

## Build it in small steps

1. Extract the read-only facts and verdict from
   [the stale command](../crates/checkpoint-cli/src/ws_stale_verbs/judge.rs)
   into `checkpoint-workspace`. Keep CLI formatting and mutation outside.
   Reuse [reclaim planning](../crates/checkpoint-workspace/src/reclaim/mod.rs)
   and the existing registration checks. First prove the existing single-store
   JSON verdicts still agree, including unknowns.
2. Add discovery and aggregation. Bound parallel walks, skip expensive
   checks for non-owned trees and make detailed sizing optional when a
   walk is costly. Use read-only Git queries with optional locks, external
   filters, hooks and lazy network fetches disabled. Where a safe query
   is unavailable, report the missing evidence. Never invoke setup,
   adoption, repair or the saving path to obtain facts.
3. Test a project with no store, repeated roots, multiple stores, a missing
   disk, a reused path, an active agent, a staged-only draft, hidden files,
   custom exclusions, hard links, sparse output and an interrupted purge.
   Compare the worktrees, Git administration, registry and store before
   and after. Run on a read-only fixture. Require zero writes, no duplicated
   bytes and no active or unowned candidates. Measure time and peak memory
   with hundreds of mostly external trees.

## What follows the planner

Pilot one agent integration at session end. The owner stops writers while
it still has the tree, explicitly hands it over, saves and verifies the last
edits, then records release. A failed step leaves the tree in place. Keep
Git responsible for commits, branches and the index. Worktree creation and
warm reuse stay optional.

Only then add a confirmation action scoped to the exact selected identities.
Recheck each tree under the existing guards, save and verify a fresh rescue,
quarantine through the existing engine and retain a recovery receipt. A
changed identity, policy, release, process or Git state cancels that item.
Never translate a selection into a blanket stale sweep. Rehearse interruption,
move-back, purge and independent recovery of a final ignored note before
enabling unattended cleanup.
