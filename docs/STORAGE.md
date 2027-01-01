# Where the space goes on Linux

Register the main projects once. Inspect storage from any directory, including
over SSH. This command uses a fresh inventory and writes no report.

```sh
ckpt projects add ~/src/api ~/src/web
ckpt cleanup space
ckpt cleanup space --idle 7d --json
```

When both output streams are terminals, `cleanup`, `plan`, `recommend`,
`review` and `space` announce a fresh scan on stderr before looking up
projects. They show discovery time and progress as worktrees finish.
Redirect either stream or use `--json` to suppress these messages. The
interactive picker keeps its own progress display. For the last dated
report, use `ckpt cleanup status` if a report already exists.

Each device has two estimates. **Proposed batch** uses the same worktree
criteria as `ckpt cleanup review` across registered projects. **All selectable**
includes the proposed batch and any other linked worktrees the ordinary
cleanup plan would let an owner consider. The latter can include ongoing
drafts or excluded files that would be permanently deleted. Never add the two
figures together. Both include trees that still require explicit owner handoff.
No selection, approval, purge or archive happens here. Inspect the live
[cleanup plan](CLEANUP-PLAN.md) before making changes.

## Check a budget and measure the outcome

`ckpt cleanup space --budget 5368709120` checks the measured categories
against 5 GiB on each device. Supply a positive integer in bytes.
`filesystems[].budget` reports `limit_bytes`, `measured_over_bytes` and
`status`. A partial inventory can show `over`. Otherwise it returns `unknown`
until a complete scan can confirm `within`. This is an advisory threshold.
It changes no policy, schedule or retention period.

After an approved cleanup, compare `filesystems[].change_bytes` (free
space gained) with `stores[].change_bytes` (allocation added to a project
store). These signed measurements cover the entire run, including other
writers. Store totals include metadata files. A missing measurement is
null. A newly created store starts at zero. Check archive receipts for
the actual size of compressed copies, which live outside the store.

## Watch retained history

`cleanup space` reports two scopes under `retention`. Both totals are
already included in the device categories. Compare fresh reports over
time to track growth. Neither history expires automatically.

- `archives` covers output archives for available registered projects.
  It counts readable manifests and the files they list. Compare
  `max_project_entries` with `project_entry_limit` (4,096). Each project
  has its own history listing limit. Removing a registration leaves its
  archives in place and outside this inventory.
- `action_history` includes all account action stores, even for moved,
  deleted or unregistered checkouts. It counts actions in readable receipts.
  The 256-entry `search_entry_limit` applies to the account history listing
  used by `ckpt find --all`. The 16 MiB `receipt_limit_bytes` applies to
  **each** project's action receipt. `receipt_bytes` is the sum of logical
  receipt sizes. Compare `largest_receipt_bytes` with the cap. Further
  writes can fail before a new action finishes. See [actions](ACTIONS.md).

At 90% of a limit, `near_limit` (archives), `near_search_limit` (action
history) or `receipts_near_limit` (a count) warns of limited room. A
warning alone does not change the exit status. Exceeding a listing limit
adds `archive_history_limit` or `action_history_limit` to `issues`.
Listing limits count every direct entry, including interrupted attempts.

Each scope reports `allocated_bytes`, `entries`, `unreadable_entries`,
`unchecked_entries` and `incomplete`. Missing or invalid receipts add
`archive_receipts` or `action_receipts` to `issues`. The scan reads up to
64 MiB of receipts in total. It marks entries beyond that budget unchecked
and reports `retention_budget`. Measured files still count toward allocation.
Preserve incomplete folders and inspect `ckpt cleanup history` or
`ckpt action history --root DIR`. Counts describe receipt contents.
They do not verify the stored copies or guarantee recovery.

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

## What a shared store can save

The **After deduplication** line prices the proposed batch a second way.
Checkpoints reads and hashes its regular files. It counts identical content
once per destination store, even across branches, filenames and worktrees.
It then verifies matching objects in that store before subtracting their
size. Two independent stores on one device each need their own copy.
No file contents or hashes appear in the report.

For example, three clean worktrees each containing an identical 10 MiB file
need 30 MiB under the full-copy assumption. They need 10 MiB of new payload
in an empty shared store, or none if the file already exists there. The
originals remain in quarantine until a separate purge. Keep headroom for
full copies and metadata. A zero payload estimate still requires room for
manifests, receipts and other bookkeeping.

This extra pass covers at most 250,000 file and link names and 2 GiB of
logical data across the proposed batch. It allows 64 MiB per regular file
and walks up to 250,000 entries and depth 128 per worktree. A failed read,
changed measurement, damaged matching object or exceeded limit withholds
the deduplicated projection for the whole batch. The full-copy figures
remain available for measured trees. No estimate approves a cleanup.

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

The top-level `timings_ms` object reports elapsed milliseconds for
`discovery` (catalog, ownership and Git lists), `worktrees` (including
process checks), `storage` (including receipt counts), `batch_dedup`,
`external_builds` and `recheck` (ownership and catalog). The `total` covers
those stages before rendering. Each interval rounds down independently.

Each device also has `batch.dedup`. When its `status` is `complete`,
subtract `reused_in_batch_bytes` from the batch's `rescue_cost_logical_bytes`
to obtain `distinct_payload_bytes`. Subtract `reused_from_store_bytes` once
to obtain `incremental_payload_bytes`. The two net fields inside `dedup`
use that incremental cost. Check `batch.initial_save_unpriced` and the
overall inspection status separately. On failure `status` is `unavailable`,
the nested estimates are absent and `issues` includes `batch_dedup`.

Exit 3 and `incomplete` indicate missing evidence. Inspect `issues` and treat
the figures as partial. Examples include a missing checkout, an incomplete
process scan, an interrupted reclaim, overlapping roots or a directory
crossing a mount. Additional walks for stored data and quarantines share a
budget of two million entries and stop at depth 128. A failed walk contributes
no partial total for that root.
The observations can change during a scan. Run a new preview before acting.
