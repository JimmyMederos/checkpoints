# Where the space goes on Linux

Register the main projects once. Inspect storage from any directory, including
over SSH. This command uses a fresh inventory and writes no report.

```sh
ckpt projects add ~/src/api ~/src/web
ckpt cleanup space
ckpt cleanup space --idle 7d --json
```

Each device has two estimates. **Proposed batch** uses the same worktree
criteria as `ckpt cleanup review` across registered projects. **All selectable**
includes the proposed batch and any other linked worktrees the ordinary
cleanup plan would let an owner consider. The latter can include ongoing
drafts or excluded files that would be permanently deleted. Never add the two
figures together. Both include trees that still require explicit owner handoff.
No selection, approval, purge or archive happens here. Inspect the live
[cleanup plan](CLEANUP-PLAN.md) before making changes.

## Read the numbers

- The measured total counts allocated blocks of regular files with a single
  hard link. It includes linked worktree payloads, registered external build
  targets, the default project stores, quarantined or held trees, project
  output archives and all account action history, including deleted projects.
  Git administration for live trees, primary checkout files, directory overhead
  and unrelated caches are outside this inventory. Shared extents can inflate
  physical estimates. Hard-linked files can make them too low.
- Each rescue can share data with other saves. Its recorded logical size is
  context only. The checkpoint store already accounts for the stored objects.
  This inventory does not verify receipts or prove that a save can be restored.
- **Net now** subtracts the estimated rescue payload on the store's device
  from the detected output removed on the worktree's device. A negative value
  means additional space may be needed. Start with room to write rescues
  before expecting any savings. The calculation assumes one full logical
  copy per tree. Compression, deduplication, sparse files, metadata and other
  writers affect the real outcome. A first project save can add an unknown
  cost. That cost is excluded and flagged separately.
- **Net after purge** adds the remaining allocation of those same trees after
  a later, separate purge. Existing quarantine contents, external builds,
  checkpoint history and archives contribute no forecast savings.

## For agents

The schema 1 JSON response has one entry per observed device in
`filesystems`. Its `available_bytes` gives current free space for this user
or null if unavailable. Its `categories` sum to `allocated_bytes`. Categories with no
observed roots are absent. Each device's `estimated_net_now_bytes`,
`estimated_net_after_purge_bytes`, `rescue_cost_logical_bytes` and
`initial_save_unpriced` describe all measured selectable trees. The nested
`batch` object has the same fields for the proposal. Top-level `selectable`
and `batch.count` give the respective counts. The idle default is 24 hours.
As with a live plan, `--sudo-scan` can request the configured holder helper.

Exit 3 and `incomplete` indicate missing evidence. Inspect `issues` and treat
the figures as partial. Examples include a missing checkout, an incomplete
process scan, an interrupted reclaim, overlapping roots or a directory
crossing a mount. Additional walks for stored data and quarantines share a
budget of two million entries and stop at depth 128. A failed walk contributes
no partial total for that root.
The observations can change during a scan. Run a new preview before acting.
