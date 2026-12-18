# FS-THREAT-MODEL — filesystem threat model and authority

This document says what Checkpoints defends against at the filesystem
boundary, and how. The boundary is the store tree and the live project tree.
It is the design behind the `checkpoint-fs` crate and the reason every effect
in the workspace goes through it.

How to read it:

- Item numbers (`A3`, `C5`, `R2`, `B1`, `§4.2`) are stable; code comments and
  error messages refer to them.
- Tests are cited as `<crate>/<file> :: <test>`, with paths relative to
  `crates/`. A guarantee marked **[no test]** has no test that pins it
  directly. It is true by construction or review, and is listed here so a
  future change does not silently lose it.
- Each guarantee is classified **format-locked** (persisted bytes or an
  accepted/refused code that stores in the wild depend on), **correction**
  (deliberately stricter than the original JavaScript implementation, with the
  consequence stated), or **implementation detail**.
- The register of known ways a command could lose data is
  [`HAZARDS.md`](HAZARDS.md). What a valid store is lives in
  [`STORE-FORMAT.md`](STORE-FORMAT.md). Crypto envelopes and the CLI grammar are
  covered there and in [`CLI.md`](CLI.md); they appear here only where they
  touch the filesystem.

## 1. Attacker and accident model

Checkpoints must fail safely against all of the following. "Hostile" covers a
malicious writer and an ordinary accident alike; the engine cannot tell them
apart and does not need to.

This is the model for the filesystem boundary itself: what a single operation
does when a path, a file or the store is not what it expects. It does not
promise that a destructive workflow is safe against a program under the same
account that keeps writing with deliberate timing, or against other accounts
on the machine. Which of those a workflow must survive is set per workflow in
[`HAZARDS.md`](HAZARDS.md): `ws reclaim --stale` targets one user's
cooperating agents and records its accepted limits there
([Agent-box reclaim](HAZARDS.md#agent-box-reclaim-ws-reclaim---stale-the-v1-safety-model));
the hostile-writer case was left to a separate-principal protected-leaf
broker, whose design and prototype are archived at tag
`archive/prototypes-2026-11-02` in the private archive (not on main).

Fresh macOS workspace checkout uses Git and assumes the repository's
configuration and filters are trusted. Use destination and Git directories
whose Unix permissions and ACLs grant write access only to trusted accounts.
The parent check covers ownership and POSIX group and public rename modes.
Inherited Darwin ACLs can grant additional access to a directory even when
it was created with mode 0700.

- A1. **Hostile store contents.** Tampered or corrupt objects, records, configs,
  journals, locks. Detection is hash-based (STORE-FORMAT §4). The honest limit
  is that the config hash is unkeyed, so a store writer can recompute it.
  Containment goal: hostile bytes never cause escapes, unbounded resource use,
  raw stacks, or silent service of corrupt data. Tests:
  `cas/tests/blob_reader.rs :: corrupt_object_is_reported_and_left_in_place`,
  `salvage/tests/hostile.rs` (the whole file), `recover/tests/hostile/` (all).
- A2. **Hostile project trees.** Symlinks pointing out of the root, FIFOs,
  sockets, devices, unreadable files and directories, names containing `\` on
  POSIX, reserved Windows names, case- and Unicode-colliding names. Capture
  must see the whole tree or refuse: a partial capture is a manifest claiming
  authority over a tree it never saw, and a later restore deletes against it.
  Special files are named in `skipped`, never silently dropped. Tests:
  `capture/tests/capture_lane/walk_rules.rs :: special_files_are_named_in_skipped_and_notices`,
  `escaping_symlink_is_recorded_not_followed`, `unreadable_directory_refuses_the_capture`,
  `unreadable_file_refuses_typed`; `capture/tests/observe_walk.rs ::
  links_are_recorded_as_links_and_never_followed`;
  `fs/tests/capture_meta.rs :: fifo_is_named_and_classified_special`,
  `socket_is_named_and_classified_special`; `fs/src/path.rs ::
  refuses_windows_reserved_and_aliasing_shapes`; `reconcile/tests/plan_units/effects.rs ::
  special_files_are_named_never_planned`.
- A3. **Races between inspection and use (TOCTOU).** A path swapped between
  check and open; a file growing between the walk and the read; a lock owner
  dying mid-protocol; a head moving between a dry run and the act
  (`head/tip-moved`). The answer is handle-relative operations and same-handle
  revalidation (§3, §4), never re-resolution of a path string. A file that
  changes while it is being captured is re-read a bounded number of times and
  then refused (`files/changed-during-capture`); the recorded size is always
  the length actually hashed (**correction**, STORE-FORMAT §5 V4). Tests:
  `fs/tests/torture.rs :: toctou_intermediate_swap_never_escapes`,
  `toctou_final_component_swap_never_escapes`, `publication_race_never_writes_through_link_or_tears`;
  `fs/tests/fast_walk.rs :: ancestor_swapped_for_symlink_mid_walk_never_escapes`;
  `capture/tests/capture_lane/stability.rs :: stability_protocol_refuses_after_bounded_retries`;
  `store/src/verbs/load/tests.rs :: stale_expect_tip_refuses_tip_moved_without_touching_anything`.
- A4. **Crashes at persistence boundaries.** A kill at any point of
  stage, fsync, rename, fsync-directory leaves an orphan in `tmp/`, never a half
  record. A journal append can tear only the last line. Restore intent phases
  rewrite `restore-intent.json` durably. Lock acquire is an atomic create, so
  `lock.json` is never observably empty. Tests: the crash-seam suites kill a real
  process at every named seam and then check the store: `store/tests/crash_seams.rs`,
  `crash_seams_batch.rs`, `crash_seams_packs.rs`, `crash_seams_verbs.rs`,
  `crash_seams_gc.rs`; `verbs/tests/crash_seams_load.rs`;
  `verbs/tests/crash_seams_restore.rs`; `cli/tests/upgrade_crash.rs`;
  `cli/tests/ws_reclaim_crash.rs`; `store/tests/journal_write.rs ::
  torn_last_line_tolerated_and_reported_as_data`.
- A5. **Symlink, junction and reparse-point escapes.** Capture records links as
  links and never traverses them. Restore refuses link and boundary escapes
  (`restore/link-escape`, `restore/write-link-escape`, `restore/boundary-escape`).
  Windows reparse points and junctions are in scope. Tests:
  `capture/tests/capture_lane/walk_rules.rs :: escaping_symlink_is_recorded_not_followed`;
  `reconcile/tests/materialize_hostile.rs :: link_through_a_symlinked_parent_is_contained_and_typed`;
  `reconcile/src/moved_restore_tests/resolve.rs :: parent_link_swap_escapes_and_refuses`;
  `reconcile/src/moved_restore_tests/write.rs :: create_through_link_to_absent_target_escapes_at_ancestor`;
  `verbs/tests/g4_conf_windows.rs :: junction_parent_swap_refuses` (Windows);
  `fs/tests/windows_leg/containment.rs :: the_no_cross_mount_open_refuses_a_junction_and_enters_a_real_directory` (Windows).
- A6. **Case and Unicode collisions.** On case-insensitive destinations the
  planner folds case, refuses folded collisions and names every member of the
  group. `prove` applies the same comparison as restore (a **correction**: the
  original implementation's `prove` skipped the fold, which was an
  inconsistent containment check). The fold can only judge identity more
  accurately: it never grants authority over a different file. **Root identity**
  is `r2-` plus 32 hex of a SHA-256 over the **case-preserved** resolved path
  (**format-locked** as persisted into `root_id`; H30). Identities minted by
  earlier versions (32 bare hex, case-folded) are recognised as legacy and
  treated as unconfirmed, so a case-variant sibling directory can neither lend
  its `.ckptignore` nor pass the restore root guard. Tests:
  `reconcile/tests/plan_units/names.rs :: case_insensitive_destinations_refuse_folded_collisions`;
  `reconcile/src/execute/write_pass.rs :: case_variants_count_as_one_name`;
  `verbs/tests/g4_conf/case_collision.rs :: case_collision_planner_refuses_and_names_the_folded_group`;
  `verbs/tests/g4_conf_windows.rs :: case_insensitive_collision_on_real_fs` (Windows);
  `capture/tests/capture_lane/contract.rs :: root_identity_is_prefixed_canonical_and_never_equal_to_a_legacy_one`,
  `case_variant_sibling_directories_have_different_root_identities`;
  `fs/tests/torture.rs :: case_and_unicode_colliding_names_are_exactly_addressed`.
  The `prove` fold is **[no test]** that distinguishes it from restore's.
  The restore **boundaries** (protected names, the store and floor prefixes)
  fold where the destination folds names, and such a destination refuses any
  written component shaped like an 8.3 short name (`GIT~1`), which it
  resolves to a long name the manifest cannot see (HAZARDS W23). Where the
  destination folds is asked of its filesystem, not the platform: Windows,
  and on Linux a FAT, exFAT, SMB, NTFS or FUSE mount, any filesystem not known
  to be POSIX, or a directory that folds (`fstatfs`, `FS_IOC_GETFLAGS`, a case
  probe; W24, which lists the residuals). On a known POSIX filesystem
  the comparison is exact, so a `.GIT` directory round-trips. Tests:
  `reconcile/tests/plan_units/boundaries.rs :: a_case_variant_of_a_protected_name_is_protected_where_the_destination_folds`,
  `an_ntfs_destination_refuses_every_possible_short_name_alias`;
  `cli/tests/fat_destination.rs` (real vfat);
  `cli/tests/cli/file_verbs/case_names.rs`.
- A7. **Reserved device names and path-length limits.** Windows `CON`, `PRN`,
  `AUX`, `NUL`, `COM1-9`, `LPT1-9`, trailing-dot and trailing-space stripping,
  MAX_PATH versus long-path syntax, UNC and drive-relative paths; POSIX
  `PATH_MAX`. Paths that name these shapes are refused before any syscall.
  Tests: `fs/src/path.rs :: refuses_traversal_and_absolute_shapes`,
  `refuses_windows_reserved_and_aliasing_shapes`, `refuses_excessive_depth`;
  `fs/tests/torture.rs :: hostile_path_shapes_are_refused_before_any_syscall`,
  `filename_length_boundaries_are_typed_not_panics`,
  `over_long_relative_paths_work_component_by_component`;
  `store/src/init/tests.rs :: windows_drive_relative_inputs_stay_drive_relative`.
  Long-path policy on Windows beyond component-by-component handling is **[no
  test]** (§9 K2).
- A8. **Concurrent writers and stale locks.** Single-writer lock; a lock held by
  another host is never auto-reclaimed; an unreadable fresh lock refuses, an
  unreadable aged one is reclaimed with a notice; a probe failure means "alive".
  **Format-locked** outcomes. Tests: `store/tests/lock.rs ::
  two_processes_race_exactly_one_wins`, `live_holder_is_never_reclaimed`,
  `killed_holder_is_reclaimed_loudly`, `foreign_host_is_refused_live_or_dead`,
  `unreadable_lock_fresh_refused_then_reclaimed_after_grace`; and §4.2 below.
- A9. **Resource exhaustion.** Huge claimed sizes, oversized inputs, deep or
  cyclic structures, unbounded traversal or allocation. Closed by the role
  budgets (§8), streaming reads, the parser's depth bound, and cycle detection
  in history walks. Tests: `history/tests/hostile.rs ::
  oversized_record_read_refuses_budget_exceeded`, `oversized_head_read_refuses_budget_exceeded`,
  `oversized_journal_line_refuses_budget_exceeded`;
  `fs/tests/torture.rs :: sparse_oversized_file_refuses_without_reading`;
  `format/src/parse/tests.rs :: depth_bound_refuses_instead_of_overflowing`;
  `history/src/records.rs :: a_repeated_node_on_one_path_is_a_cycle`;
  `salvage/tests/hostile.rs :: deep_chains_diamonds_and_dangling_parents_terminate`;
  `capture/tests/capture_lane/walk_rules.rs :: walk_budgets_refuse_depth_and_entries`;
  `capture/tests/ignore_alloc.rs`, `capture/src/ignore/tests.rs ::
  hostile_star_pattern_cannot_hang_the_matcher`.
- A10. **Replacement between inspection and use inside the store.** A dedup hit
  must not trust the name: an existing corrupt object at the right address is
  verified before it is reported as held, and repaired (quarantined and
  republished) rather than served. Either way, corrupt bytes are never served.
  Tests: `store/tests/cas_repair.rs :: corrupt_object_is_quarantined_and_republished`,
  `kill_between_quarantine_and_republish_is_recoverable`;
  `store/src/publish/tests.rs :: dedup_onto_a_corrupt_object_is_repaired_into_quarantine`;
  `store/tests/dedup_receipt_guards.rs` (final name swapped for a symlink or
  regular file, root swapped after content verified).

Non-goals: an attacker who can write the store can deny service and can
re-stamp the config hash (A1). The engine promises tamper-**evidence** and safe
refusal, not tamper-proofing against store writers. Sealed ENV values are
protected by a key that never lives in the store.

**Mount topology.** Identity comparisons are device plus inode. They detect a
bind alias of a compared directory itself, and on Linux the destructive paths
add kernel-level protection: capture does not descend into a mount point and
reports each one skipped (H23); `ws reclaim` and `restore-files` delete and
replace through handles opened with `openat2(RESOLVE_NO_XDEV)`, so a mount that
appears after planning is never entered (H1, H28); a mount table that cannot be
read is reported and the kernel check still applies. Tests: `cli/tests/ws_reclaim_mounts.rs`
(real mounts in a private namespace: `a_same_device_bind_mount_in_the_tree_is_refused_and_nothing_outside_is_touched`,
`a_mount_that_appears_after_the_plan_is_never_entered_by_the_delete`,
`a_mount_that_appears_before_restore_unlinks_is_never_followed`,
`a_mount_that_appears_before_restore_replaces_a_file_is_never_followed`,
`save_does_not_descend_into_a_mount_and_says_so`); `fs/src/rooted/tests.rs ::
inner_bind_mount_is_refused_by_the_kernel`. On Linux, minting a mount needs
privilege that A1-A10 do not grant the attacker. On macOS it does not: any user
can attach a disk image or a FUSE volume over a directory they own, so there
EVERY rooted authority (the project tree's and the store's alike) refuses to
cross a mount in every open (`UNPRIVILEGED_MOUNTS`): a directory opened is
compared with its parent by device and by the path its filesystem is mounted
at (`fstatfs` `f_mntonname`). A volume mounted inside the project before a save
is skipped and reported; one mounted after the listing, or inside the store,
makes the save refuse `fs/mount-boundary` and is never read or written
(`cli/tests/macos_scope.rs`); one over the store's optional `cache/` only
skips the stat cache. The rule governs what lies beneath an authority, not the
path to it: `init`, walking the store path it was given from `/`, enters each
existing directory whatever it is mounted on (the `/Users` firmlink, a volume
under `/Volumes`) as long as it is still the directory it inspected, and
refuses a mount at a directory it created itself.
Workspace status applies the descriptor checks to both ordinary and ignored
directories. It compares mount censuses before and after the walk and returns
cannot-tell for a mount observed during traversal that the censuses cannot
corroborate. It rechecks ignored directory identities from their held parents
and discards the counts and names below a component whose binding changed.
Not claimed: detecting a bind alias of an
individual descendant by identity alone, any mount defence on Windows, an
autofs trigger on macOS (the open itself mounts it), or a rename of a mount's
path between the two `fstatfs` samples (it reads as a crossing: a refusal,
never a crossing missed).

## 2. The containment law

`checkpoint-fs` owns one root-handle abstraction. The law, as checkable rules:

- C1. **Never search upward.** The store root comes from the working directory
  or `--store`, nothing else. There is no parent-directory discovery anywhere.
  **Format-locked.** Tests: `cli/tests/cli/general.rs` (no-project cases);
  `store/tests/read_back.rs :: nested_missing_parents_still_bootstrap_the_store`.
- C2. **Component-by-component resolution** from an opened root handle. Every
  lookup opens the next component relative to the parent's handle; there is no
  absolute-path re-resolution after the root is opened. Tests:
  `fs/tests/fast_walk.rs :: renamed_or_replaced_ancestor_is_seen_by_the_next_operation`,
  `fs/tests/torture.rs :: renamed_root_does_not_redirect_the_handle`,
  `symlink_intermediate_component_never_escapes`.
- C3. **No-follow where required.** Terminal components are opened without
  following symlinks wherever the semantics require it: capture reads the link,
  never the target, and takes size and type from `lstat`. Tests:
  `fs/tests/torture.rs :: symlink_final_component_is_inspected_not_followed`;
  `fs/tests/fast_walk.rs :: open_path_refuses_symlinks_in_any_component`;
  `fs/tests/capture_meta.rs :: symlink_target_is_verbatim_even_when_it_escapes_the_root`.
- C4. **Type checks from the handle**, not from a prior walk. Regular-file and
  directory assertions happen on the opened handle. Tests:
  `fs/tests/capture_meta.rs :: open_regular_file_opens_reads_and_refuses_other_kinds_typed`,
  `fs/tests/torture.rs :: special_files_presented_as_regular_are_typed_refusals`.
- C5. **No `..` ever reaches the filesystem.** Head names refuse `..`, `//` and
  a trailing `/`; object and record ids are hex-only; capture scopes refuse
  absolute paths and `..` segments (`files/scope-escapes-root`), validated on
  encode **and** decode so an unreadable scope can never widen into full-tree
  delete authority. Tests: `fs/src/path.rs :: refuses_traversal_and_absolute_shapes`;
  `fs/tests/torture.rs :: hostile_path_shapes_are_refused_before_any_syscall`;
  `format/src/heads.rs :: name_rule_refuses_with_exact_code_and_detail`;
  `capture/tests/capture_lane/contract.rs :: scope_normalization_refusals_match_js`;
  `reconcile/tests/plan_units/boundaries.rs :: a_scope_disarms_deletes_and_names_only_in_selection_strays`;
  `verbs/tests/take_verb.rs :: selector_outside_the_root_refuses`,
  `an_absolute_selector_is_outside_the_root_not_rerooted`.
- C6. **Protected boundary checked before the ignore set** on capture: any
  path segment named `.git`, `.jj` or `.sl`, the store root, STATE floor paths,
  and the workspace marker at the root are never descended and never deleted by
  a restore. (Other version-control directories at a tree's root, such as `.hg`
  or `.svn`, are captured like any directory, but `ws reclaim` treats their
  presence as history it cannot account for and refuses; see `cli/tests/ws_reclaim_safety.rs ::
  another_vcs_directory_at_the_root_is_cannot_tell_not_ignored`.) An ignore-file
  negation cannot pull a protected path back in. Tests: `capture/tests/capture_lane/walk_rules.rs ::
  boundary_precedes_ignore`; `capture/tests/observe_walk.rs ::
  other_vcs_metadata_is_protected_at_any_depth_like_git`,
  `the_workspace_marker_is_protected_at_the_root_only`;
  `capture/tests/state_lane.rs :: floor_inside_store_refuses`;
  `reconcile/tests/plan_units/boundaries.rs :: protected_names_are_inert_in_the_manifest_and_protected_on_disk`,
  `other_vcs_metadata_and_the_root_workspace_marker_are_protected_too`;
  `verbs/tests/take_verb.rs :: other_vcs_metadata_and_the_root_marker_are_boundaries_too`.
- C7. **Atomic destination-local staging and publication**: stage in the
  destination's directory or the store's `tmp/`, fsync, rename and sync
  the rename parents as described in R5.
  Cross-filesystem rename is impossible by construction, since staging is always
  destination-local. Publication that must not replace uses a no-replace rename.
  Tests: `fs/tests/removal_witness.rs :: no_replace_publication_never_clobbers_an_existing_canonical_name`,
  `atomic_stage_and_restore_never_replace_a_racing_destination`;
  `fs/tests/staging_exclusivity.rs` (both tests);
  `fs/tests/promote_hardening.rs :: final_name_replaced_by_a_symlink_refuses_and_never_follows_it`.
- C8. **Platform error normalisation.** ENOENT means absent, which is an answer.
  The cannot-tell OS-code set is closed (STORE-FORMAT §7.1). Everything else
  propagates typed. Absent is never collapsed into unreadable. Tests:
  `fs/tests/torture.rs :: absent_is_an_answer_everywhere`;
  `format/src/os_code.rs :: cannot_tell_vocabulary_is_covered`,
  `win32_raw_codes_resolve_through_the_dosmaperr_doctrine`.

## 3. Root-handle semantics (the `checkpoint-fs` contract)

- R1. One open per component, relative to the parent directory handle (Unix:
  `openat`-family; Windows: handle-relative opens). A renamed or swapped
  ancestor after the root is opened cannot redirect the walk outside the root.
  Tests: `fs/tests/fast_walk.rs :: both_walks_classify_hostile_shapes_identically`;
  `fs/tests/torture.rs :: renamed_root_does_not_redirect_the_handle`.
- R2. The root handle is opened once, its identity witnessed (device and inode
  on Unix, volume and file index on Windows), and revalidated before effects
  where the authority demands it (§4). Tests: `fs/tests/promote_hardening.rs ::
  root_swapped_at_every_announced_boundary_never_earns_a_receipt`,
  `root_swapped_twice_after_dest_sync_still_refuses_the_receipt`;
  `fs/src/rooted/tests.rs :: forbidden_identity_refuses_every_effect_by_inode_after_a_rename`;
  `verbs/tests/load_verb.rs :: a_swapped_root_after_acquisition_refuses_before_any_effect`.
- R3. Directory enumeration is streaming and safe under concurrent mutation:
  entries may appear or disappear, and an entry that vanished between listing
  and open is ENOENT (absent), not damage. Filesystems that do not populate
  dirent types (`DT_UNKNOWN`: XFS `ftype=0`, some NFS and FUSE mounts) yield
  `EntryKind::Unknown`; callers that decide by entry type must resolve
  `Unknown` with a no-follow metadata call through the held authority or
  directory handle (never by ambient path, and with no extra syscalls when
  the kind is already known), surfacing metadata errors as unreadable /
  cannot-tell on verify paths, an error/refusal or recorded skip on
  store-maintenance paths, or a fail-closed refusal on reclaim store guards —
  never as damage or silent deletion (HAZARDS H172). Tests: `fs/tests/torture.rs ::
  enumeration_under_concurrent_mutation_is_safe`; `fs/tests/listing_twice.rs`;
  `fs/src/rooted/tests.rs :: bounded_enumeration_stops_reading_at_the_limit`;
  `cas/tests/packs.rs :: dt_unknown_packs_load_and_read_through_authority`;
  `integrity/tests/verify/receipts.rs :: verify_under_dt_unknown_honors_retired_receipts_and_turns_metadata_failure_into_cannot_tell`.
- R4. Reads stream under the §8 role budget for the call's purpose. Hashing,
  verification, capture, proof and restoration do not materialise whole objects
  as a `Vec<u8>` by default. Tests: `fs/tests/torture.rs ::
  sparse_oversized_file_refuses_without_reading`; `capture/src/pipeline/ordered.rs ::
  bytes_in_flight_stay_bounded`; `cas/tests/blob_reader.rs ::
  oversized_object_is_refused_not_read`.
- R5. fsync semantics: file fsync, rename, then parent-directory fsync on POSIX.
  When a durable publication creates missing destination directories (such as a
  new `objects/<hh>`, `records/<hh>`, or `objects/pack/` directory), Linux (and
  `durable_write` on macOS) fsyncs each created directory's held parent
  immediately after `mkdir` succeeds, before placing anything in the new
  directory (removing the empty directory via `rmdir` if an in-process parent
  fsync fails so retries do not skip the barrier; macOS promotions continue to
  sync all proper destination ancestors after the rename). A batched save on
  Linux (`PublishBatch`) creates every shard a chunk of loose objects needs
  first, then syncs each touched parent (`objects/`, told apart by the
  identity of the handle each `mkdir` ran under) once for the chunk, still
  before any rename into those shards. A `mkdir` that fails part way still
  syncs and keeps the shards already made; a failed barrier attempts to
  remove every empty shard the chunk created, by name through the handle it
  was created under (#82).
  Once a shard
  directory exists, subsequent new and reused publications on Linux sync only
  the destination shard and `tmp/` (reused publications and interrupted-GC
  recovery retries sync the destination directory and `tmp/` on Linux, plus
  destination ancestors on macOS). **Residual window (Linux):** a shard whose creator
  has not completed its parent fsync (killed, still in flight, or failed and
  unable to remove the empty directory) can be published into by another
  process in the same boot; a power loss before anything else syncs `records/`
  or `objects/` can then lose the shard directory entry (after a reboot, any
  visible shard was read back from disk). The cleanup `rmdir` after a failed
  parent fsync removes only an empty directory, by name through the held
  parent; if it fails too, the directory stays and later publications take
  the fast path, the same window.
  On Linux and macOS, a store promotion also syncs the held source parent.
  A same-directory rename needs one parent barrier. A batch shares each
  staging-parent barrier across loose objects and packs and waits for it
  before returning to the save. Linux runs the destination barriers first,
  so a staging sync failure leaves the published entries durable. Directory
  fsync is a documented **no-op on Windows**.
  **Format-locked** durability claim. Doing more on Windows is permitted only if
  it cannot change observable refusal or error surfaces. Restore content writes
  are rename-only (atomic, not individually fsynced) on Linux, and the restore
  makes the whole tree durable with one `syncfs` on the root's handle before
  it records `complete`; where no such call exists (Windows) each restored
  file is synced before its publishing rename instead (HAZARDS H132; test
  `reconcile/src/execute/husk_finalize.rs :: complete_is_recorded_only_after_the_tree_is_durable`). Tests:
  `fs/tests/torture.rs :: durable_promote_renames_staged_file_and_syncs`;
  `fs/tests/promote_sync_failure.rs`;
  `fs/src/rooted/tests.rs :: durable_write_and_promote_sync_only_newly_created_parents`;
  `store/src/record/tests.rs :: mint_into_new_shard_syncs_records_parent`,
  `publish_bytes_into_new_shard_syncs_objects_parent`,
  `publication_fsync_counts_match_main_for_existing_shards_and_add_one_on_create`,
  `store/src/publish/tests.rs :: a_batch_creating_many_shards_syncs_objects_once_per_chunk`,
  `a_failed_shard_barrier_removes_the_chunks_new_shards_and_a_retry_succeeds`,
  `a_mkdir_failure_part_way_keeps_the_directories_already_created_and_synced`,
  `durable_write_syncs_created_parents_at_mkdir_on_macos` (macOS APFS);
  `store/src/record/tests.rs :: interrupted_creation_after_mkdir_has_already_synced_shard_parent`,
  `failed_parent_sync_at_mkdir_refuses_before_rename_and_retries_cleanly`;
  `store/tests/gc/receipts.rs :: salvage_into_new_shard_syncs_objects_parent_and_rechecks_on_retry`;
  `store/tests/dedup_receipt_guards.rs`; and
  for the dedup path `store` tests named `dedup_only_save_syncs_the_directories_it_relies_on`,
  `dedup_publish_crosses_the_directory_barrier` (H21). The Windows no-op itself
  is **[no test]**.

## 4. Authority types: acquisition, witnesses, revalidation, holders

Marker types alone do not prevent misuse, so constructors are private and
acquisition paths are narrow: ordinary graph, diff and read-only code cannot
manufacture live-tree or sweep authority. `reconcile/tests/public_surface_audit.rs
:: no_public_function_reaches_a_mutation_primitive_unsanctioned` and
`reconcile/tests/seal_boundary_compile_fail.rs` check the shape of that wall.

### 4.1 StoreReadAuthority

- ACQUIRED by opening the store root handle (R1-R2), reading `store.json` and
  passing the config checks: integrity (when a string), schema major, and
  project/root identity. An absent config means an unborn store: read authority
  over an empty store.
- WITNESSES bound: store root identity, config content, the closed cannot-tell
  OS-code set.
- REVALIDATION before effects: none; it authorises no effects. Reads re-hash
  what they serve.
- MAY BE HELD BY: verify, prove (read half), diff, log, graph, reachability.
  The read-only verify path writes **nothing**, not even a quarantine.
  Tests: `integrity/tests/verify/receipts.rs :: quarantined_bytes_are_named_not_a_mystery`;
  `store/tests/read_back.rs :: symlinked_store_root_refuses_and_touches_nothing`.

### 4.2 LockedStoreWriteAuthority

- ACQUIRED by StoreReadAuthority plus the store lock: a staged stamp `{pid,
  host, command, started_at}` created atomically with `link()` (EEXIST on
  contention). On contention the owner is probed: a foreign host or a live pid
  gives `lock/held`; a dead same-host pid is reclaimed with notice
  `stale-lock-reclaimed`; an unreadable fresh lock gives `lock/held` with
  `retry_after_ms`; an unreadable lock older than the 10 s grace is reclaimed
  with a notice; two attempts then `lock/contended`. Bootstrap re-reads the
  config under the lock. Tests: `store/tests/lock.rs :: two_processes_race_exactly_one_wins`,
  `killed_holder_is_reclaimed_loudly`, `live_holder_is_never_reclaimed`,
  `foreign_host_is_refused_live_or_dead`, `unreadable_lock_fresh_refused_then_reclaimed_after_grace`,
  `bootstrap_waits_out_a_holder_within_the_deadline`,
  `bootstrap_surfaces_the_lock_error_past_the_deadline`.
- WAITING. A verb that finds the lock held retries `lock/held` and
  `lock/contended` with exponential backoff (10 ms doubling to a 500 ms cap,
  jittered) until `--lock-timeout <secs>` / `CKPT_LOCK_TIMEOUT` (default 30 s; 0
  means do not wait) has passed, then refuses `lock/timeout` and the process
  exits 4 ("store busy, run it again"; 1 is refused, 3 is cannot tell). A dead
  same-host owner is reclaimed by the first attempt, with no waiting. A
  foreign-host owner is never judged stale, so it is waited out like a live one:
  a lock stranded by a crashed machine costs one full timeout, then names the
  host, and is removed by hand. The policy is per thread; the library default is
  no waiting. Tests: `cli/tests/lock_wait.rs` (all, including
  `sixteen_parallel_saves_on_one_store_all_succeed`, `a_holder_that_outlasts_the_timeout_gives_exit_4`,
  `a_dead_local_holder_is_reclaimed_without_waiting`,
  `a_holder_on_another_host_is_never_judged_stale`) (H24, H27).
- CHANGES TO `lock.json` ARE MUTUALLY EXCLUDED. The claim, the stale reclaim and
  the release each happen while holding an OS advisory lock on `lock.guard`, a
  file that is never renamed or removed. The stale reclaim and the release check
  by inode that the name still denotes the file they mean to remove and then
  rename it; without the guard those are two steps, and a waiter descheduled
  between them could rename away a fresh lock another waiter had just installed
  (two holders; H35). Under the guard nothing else can change the name between
  the check and the rename, so the loser of a takeover finds a different inode
  and retries. The kernel drops the guard if its holder dies, and it is held
  only across one check-and-act. Writers from before the guard do not take it:
  a fleet mixing them keeps the old window until all are upgraded. Tests:
  `store/tests/lock_takeover.rs`, `store/tests/lock.rs ::
  slow_stale_reclaimer_never_deletes_the_fast_ones_fresh_lock`,
  `release_leaves_a_lock_swapped_in_after_the_ownership_check`,
  `release_never_deletes_another_owners_stamp`.
- A HOSTNAME CAN BE SHARED. A stamp records the hostname and, when available,
  an application-specific digest of the OS machine identity. A stamped
  machine identity must agree with the local one, and the hostname must
  match even across boots. On Linux and macOS a different boot UUID
  establishes a prior boot only when the stamp predates the local boot by
  more than five seconds. Linux reads `btime` from `/proc/stat`, and macOS
  reads `kern.boottime`. The margin accounts for clock skew and rounding.
  A missing boot time or an invalid stamp timestamp leaves the lock held.
  Within a boot, Linux requires matching PID namespaces before checking
  visible, unhidden `/proc` for process absence or PID reuse. macOS probes
  with `kill(pid, 0)`.
  Windows records the kernel's boot time (`SystemTimeOfDayInformation`);
  stamps from earlier versions hold an estimate from system uptime. Setting
  the wall clock moves the kernel's boot time by the step, so a stamp from
  before a clock change can read as another boot. A difference of at most
  250 ms permits a process probe. A distinct, earlier boot
  estimate also needs a stamp that predates the local boot by more than
  five seconds. Windows uses `GetProcessTimes` to detect PID reuse.
  On Linux and macOS, a legacy stamp with a matching boot can still be
  probed using the available PID evidence. Other legacy stamps without
  verifiable boot evidence require manual recovery after the original
  holder's exit has been verified. A stamp with a malformed machine digest
  is treated as a mismatch.
  Clones that share both a hostname and a machine ID must regenerate at
  least one of them to distinguish their locks. The boot-time check catches
  some collisions, but a live holder on an older clone can predate this
  machine's boot.
  Tests: `store/tests/lock_identity.rs`, `store/tests/lock.rs ::`
  `only_a_matching_machine_can_reclaim_a_previous_boot` (H40).
- A STORE LOCK ATTEMPTS RELEASE ON DROP. It uses the same witnessed release
  as an explicit call, including when work panics and unwinds. A process
  that is killed can leave a stamp for stale-lock recovery.
- THE STORE MUST BE ON A LOCAL FILESYSTEM. The guard is `flock` / `LockFileEx`,
  and their behaviour on network filesystems (NFS, SMB, some FUSE mounts) is
  unreliable: locks may silently not exclude. Do not share a store across
  machines through one; give each machine its own store. **[no test]** (no
  test can reproduce a particular network filesystem).
- A RELEASE THAT CANNOT TAKE THE GUARD (a holder stuck for more than 2 s) does
  not fail the verb whose work already succeeded: it leaves `lock.json` as it
  is, records a `lock-release-deferred` notice and a late warning that `ckpt`
  prints on stderr, and the lock is reclaimed as stale once the process has
  exited. A `lock.guard` that is a symlink or directory refuses
  `lock/guard-unusable` with the way out. Tests: `store/tests/lock_guard.rs`
  (all four).
- THE RESTORE GUARD IS REACHED THROUGH HELD HANDLES, like `lock.guard`. The
  store root is opened once, `restore/` is created through it and held as a
  child authority (no-follow on every component: a symbolic link at
  `<store>/restore` is refused `restore/guard-unusable`, naming that entry, and
  nothing is created behind it), and `restore.guard` is opened and created
  relative to that held directory (`RootedDir::open_lock_file` /
  `create_lock_file`: the final name never followed, regular files only). A
  shared hold and a probe open `restore/` read/traverse-only and the probe never
  creates. After the lock, `<store>/restore` is opened again and must be the
  held directory (strong identity), then the guard in it must be the locked
  file. WHAT IS READ AND WRITTEN THROUGH THE HELD `restore/`: the record read
  by a command that holds the shared guard (the save and head guards, a
  pointer-only `load`'s head move, `ws reclaim --yes`), and every read and
  write of the record by the restore executor, which is handed the exclusive
  guard's directory. NOT THROUGH IT: `--continue` / `--abort` read the record
  before any guard (`open_restore`), and dry runs, previews and probe-then-check
  reads look without holding anything; those are unguarded observations, made
  by a no-follow lookup from the store root (`restore/` opened as a child of
  the store root, no-follow, with the rights to list, traverse and read only:
  `inspect_intent_in_store`, and for the previews, the executor's dry run,
  `inspect_intent_no_follow`), and the executor's admission decides. A record
  that is there but cannot be read as one (torn, not UTF-8, invalid) is never
  taken for "no restore": the guarded verbs and `--continue` / `--abort`
  refuse it, and so does `ws reclaim` (ordinary and `--stale`), `ws/cannot-tell`.
  A reclaim reads the record through the hold again before every delete (a
  purge, a resumed reclaim, a fresh one), at the path the tree stands at then:
  a tree in the trash area is checked at its trash path, where a restore into
  it recorded it (HAZARDS R20). Limits: the identity check is
  made once, after the lock, so a `restore/` renamed or replaced after it splits
  exclusion. Tests: `verbs/src/restore_guard.rs` (link, swap, probe and Windows
  junction cases), `cli/tests/cli/file_verbs/resolve/guard.rs ::
  a_save_refuses_a_linked_restore_directory_and_creates_nothing_behind_it`,
  `a_save_reads_the_record_beside_the_guard_it_holds`,
  `a_restore_writes_its_record_only_into_the_directory_its_guard_holds`,
  `continue_and_abort_do_not_read_a_record_through_a_linked_restore_directory`,
  `a_restore_admits_on_the_record_in_the_directory_its_guard_holds`,
  `cli/tests/ws_save_guard.rs ::
  ws_reclaim_refuses_when_the_restore_record_cannot_be_inspected`,
  `ws_reclaim_refuses_a_torn_restore_record`,
  `ws_reclaim_reads_the_held_restore_directory_after_a_swap`,
  `cli/tests/ws_reclaim_trash_restore.rs`,
  `reconcile/src/execute/preview_tests.rs` (HAZARDS R19, R20).
- PACK MERGING UNDER THE LOCK IS BOUNDED: at most 64 MiB of pack input per save
  (up to a pack's 256 MiB only once the store holds more than 64 packs), so a
  backlog is worked off over later saves and a merge cannot hold the lock past
  the writers' wait. Test: `store/tests/pack_merge_locked.rs ::
  one_save_merges_a_bounded_amount_and_later_saves_finish_the_job`.
- THE LOCK COVERS WHAT IS PUBLISHED, NOT WHAT IS CAPTURED. Capture and its dedup
  decisions run before the lock (holding it across a capture would serialise
  every agent's cold save), so a save re-checks **under** the lock that every
  object its record will name is still in the store, and republishes from the
  captured tree any that a collection swept in between, or refuses
  `save/tree-changed` when the file no longer holds the captured bytes
  (`Publisher::ensure_referenced_objects`). Pack merging runs under the same
  lock, after the record is published. Tests: `cli/tests/store_races.rs ::
  save_republishes_an_object_collected_after_it_was_deduped`,
  `save_refuses_when_the_tree_no_longer_holds_what_was_collected`,
  `ws_save_republishes_an_object_collected_after_it_was_deduped`,
  `restore_rescue_republishes_an_object_collected_after_it_was_deduped`,
  `ws_reclaim_rescue_republishes_an_object_collected_after_it_was_deduped` (H20).
- WITNESSES bound: the stamp written, the config re-read under lock, and head
  tips read under lock for tip-sensitive operations.
- REVALIDATION before effects: release deletes the lock **only** if the file
  still carries our stamp, otherwise notice `lock-not-ours-at-release` and no
  delete. Decide-check-write: intended writes are reduced and checked before any
  write, so a refusal changes nothing. Tests: `store/tests/lock.rs ::
  release_never_deletes_another_owners_stamp`;
  `store/tests/travel/target_validation.rs ::
  retired_checkpoint_refusal_says_nothing_was_changed_and_writes_zero`.
- MAY BE HELD BY: init, save, fork, delete, promote, undo and redo, journal
  append, the dedup repair that quarantines a corrupt occupant, GC planning, `upgrade`, workspace registry
  mutations. Test: `store/tests/journal_write.rs ::
  append_runs_under_the_real_store_lock_like_every_mutating_entry`.

### 4.3 ScratchMaterializeAuthority

- ACQUIRED by creating a new directory exclusively, or proving an existing
  directory empty, under a caller-supplied scratch root handle. This is the
  only authority the materialiser initially accepts.
- WITNESSES bound: scratch directory identity (creation exclusivity or
  emptiness proof), the plan (manifest plus record id).
- REVALIDATION before effects: the directory is still empty and ours at the
  first write.
- MAY BE HELD BY: `prove`, which exercises the **real** materialiser, so proof
  rehearses real recovery. Tests: `integrity/tests/prove/link_mode.rs ::
  prove_creates_links_and_applies_modes_for_real`; `integrity/tests/prove/destination.rs ::
  prove_refuses_a_symlinked_alias_of_the_store`; `salvage/tests/race.rs ::
  symlink_swap_race_never_escapes_the_acquired_destination`.

- A FRESH TREE (`checkpoint_fs::FreshTree`, used by `ckpt materialize` and
  `ws restore`) is the same acquisition by creation, held tighter: its root is
  created exclusively (`RootedDir::create_fresh_tree`, inside a private
  container from `RootedDir::create_private_dir`), each directory below it is
  created once with `mkdirat`, opened no-follow and its identity recorded
  (depth first, holding only the handles on the current path), and every file
  and link is created exclusively (`O_CREAT|O_EXCL|O_NOFOLLOW`, `symlinkat`) at
  its final name through its parent, reopened from the tree's root in one
  `openat2(RESOLVE_NO_SYMLINKS|RESOLVE_BENEATH)` and refused unless it is the
  inode recorded (`fs/fresh-tree-changed`): one open per directory batch, not
  per file, and descriptors bounded by the writer count. Nothing is walked
  per file, no staging name or rename-over is used, and nothing that exists is
  ever opened for writing, because nothing can be there that this build did
  not make; anything that is fails the build. The finished tree is placed by
  one no-replace rename between held handles (`rename_noreplace_into`) after
  the parent's binding is revalidated (R2). Tests:
  `fs/tests/fresh_tree.rs` (all), `reconcile/tests/fresh_tree.rs` (all).

### 4.4 LiveProjectAuthority

- ACQUIRED by a consented plan token bound to: the exact store identity; the
  exact target-root identity; the exact planned effects; the current head and
  relevant record witnesses; a current filesystem witness; a rescue checkpoint
  and proof it is reachable; explicit consent; and staleness rules.
- WITNESSES bound: head tip id (`head/tip-moved`); the durable restore intent at
  `restore/restore-intent.json`; the rescue head id (`restore/no-rescue`,
  `restore/rescue-failed`).
- REVALIDATION before effects: witnesses are re-checked immediately before the
  first effect; a stale preview or dry run **refuses** rather than executing
  against a changed tree. Tests: `verbs/tests/execute_resume/staleness.rs`
  (all, including `destination_change_after_confirmation_stales_the_token`,
  `source_tip_movement_stales_the_token`, `new_uncaptured_file_in_plan_scope_stales_the_token`,
  `equal_total_delete_substitution_stales_the_token`);
  `verbs/tests/execute_resume/consent_matrix.rs :: consent_matrix_every_binding_field_stales_independently`.
- MAY BE HELD BY: restore, load, overwrite and take, and nothing else. The
  rescue is minted by the library **before** any unlink and has no opt-out
  flag. Tests: `verbs/tests/load_verb.rs :: the_rescue_is_a_head_you_can_load_back`,
  `without_yes_load_refuses_with_the_full_sentence_and_touches_nothing`,
  `an_unfinished_restore_blocks_a_load_before_any_rescue`;
  `verbs/tests/take_verb.rs :: the_returned_rescue_head_names_the_actual_pre_take_rescue`;
  `verbs/tests/execute_resume/execution.rs :: store_rescue_mints_a_discoverable_head_and_main_never_moves`;
  `cli/tests/ceremony_real_binary.rs :: fully_confirmed_run_deletes_exactly_the_announced_set`,
  `rescued_bytes_are_independently_recoverable`.

### 4.5 GcSweepAuthority

- ACQUIRED by LockedStoreWriteAuthority plus a **complete** reachability walk
  plus consent (`--yes`).
- WITNESSES bound: the complete root set (every head, the current head,
  promoted pins, the journal's snapshot keys, the restore intent), the journal
  horizon clock, and the consented decision set.
- REVALIDATION before effects: an incomplete or cannot-tell mark **cannot**
  construct sweep authority (`gc/incomplete-mark`, `gc/cannot-assess`). Grace
  window: objects younger than one hour are never collectable (strict cutoff).
- MAY BE HELD BY: the sweep only. Receipts are complete **before** the first
  unlink (`decisions.jsonl`); each unlink is receipted after the fact
  (`swept.jsonl`); resume re-marks and never replays unlinks. Tests:
  `store/tests/gc/core.rs :: consent_writes_decisions_before_deleting_records_then_blobs`,
  `grace_cutoff_is_strict_and_withheld_receipt_bytes_are_exact`,
  `composed_roots_preserve_every_reachable_record_and_object_byte`,
  `missing_reachable_refuses_before_receipts_or_orphan_deletion`;
  `store/tests/gc/safety.rs :: malformed_late_root_projects_gc_cannot_assess_before_receipts_or_deletion`,
  `symlink_candidate_refuses_instead_of_becoming_garbage`;
  `store/tests/gc/receipts.rs :: pending_decision_is_re_marked_and_reachable_content_is_announced_not_replayed`,
  `crash_stranded_live_record_is_restored_before_the_fresh_mark`,
  `post_validation_transition_swap_never_installs_attacker_bytes`;
  `history/tests/reachability_malformed.rs :: public_empty_root_cannot_bypass_conservative_marking`,
  `history/src/reachability.rs :: total_bytes_refuses_an_incomplete_mark`;
  `store/tests/gc/authority.rs :: persistent_root_replacement_refuses_at_every_gc_authority_boundary`;
  `store/tests/crash_seams_gc.rs`.

## 5. Platform split

- P1. **Linux** (supported): the std-only backend. Every component is opened
  with `openat`-equivalents through `/proc/self/fd/<fd>/<component>`, one
  component per syscall, `O_NOFOLLOW | O_DIRECTORY` on subdirectories and
  `O_NOFOLLOW | O_NONBLOCK` on file reads (so a FIFO cannot hang the open), with
  type and size checked by `fstat` on the returned handle. `rustix` supplies
  `renameat2(RENAME_NOREPLACE)` and `openat2(RESOLVE_NO_XDEV)`. A second backend
  built on `cap-std` is kept as an independent implementation that the
  containment tests compare against; it is not used in production (it adds four
  transitive crates and makes terminal no-follow and directory fsync impossible
  without working around its API). Tests: `fs/tests/cap_eval.rs` (all six),
  `fs/tests/torture.rs`, `fs/tests/fast_walk.rs`.
- P2. **Windows** (partially supported): `windows-sys` handle-relative opens
  (`NtCreateFile` with object attributes, no-reparse), reparse-point and
  junction inspection, directory flush on NTFS only (R5, through a handle
  with `FILE_ADD_FILE` reopened from the held one), reserved-name and
  trailing-dot/space refusals, and a `GetProcessTimes`-based liveness probe. The
  backend is one of the crate's scoped unsafe exceptions (§6, U2). Tests: `fs/tests/windows_leg.rs`
  (Windows-only), `verbs/tests/g4_conf_windows.rs`; the
  expected-failing set on a given Windows image is recorded in the CI results
  rather than here.
- P3. **macOS** (experimental, APFS): the descriptor backend (`std_impl`,
  safe rustix `*at` calls) is selected, with Darwin branches: a walk that
  must not cross a mount compares each opened directory with its parent by
  device and by mount path (`fstatfs` `f_mntonname`), and because any user
  can mount a disk image or FUSE volume there (`UNPRIVILEGED_MOUNTS`), a
  save's capture refuses to cross a mount in every open, content reads
  included (an autofs trigger still mounts on the open itself); there is no
  `syncfs`
  (`FILESYSTEM_SYNC_AVAILABLE` is false; `sync_all` is `F_FULLFSYNC`), and
  no-replace rename never falls back. The CLI runs `init`, `save`, `load`,
  `restore-files`, `undo`, `redo`, `fork`, `delete`, `overwrite`, `gc`,
  the reading verbs, `ws status`, `ws list` with optional `--status` and `--all`, exact-name-or-ID `ws path`,
  `ws release` with optional `--undo`, `ws forget` (it unlinks one record file of the store), fresh unsynced `ws new` and `ws verify`. Release writes the ready workspace's
  registry record under the store lock through a held APFS authority. Git
  worktree locks stay in place and imported systemd session liveness remains
  unknown. Fresh unsynced workspace creation checks the destination, registry
  and Git common directory independently for APFS, verifies names before
  intent and uses an exclusive rename for placement. Verification requires
  APFS for the workspace and registry and checks names, bindings and file
  identities before recording its per-file and directory barriers. Status
  uses the held-directory mount checks for both project data
  and ignored paths. It reports an already visible nested volume as skipped
  and marks a race or failed probe in the ignored walk as cannot-tell.
  The separate Git probes report repository-wide facts under Git's own rules.
  Configured Git clean or process filters may run and write when Git rechecks
  tracked files.
  Other commands and workspace modes refuse
  `cli/unsupported-on-macos` from the command line alone
  (`checkpoint-cli/src/platform_scope.rs`). Live restore uses the APFS
  Unicode-normalization and case policy and requires `fstatfs` on the held
  destination root to identify it as APFS. A failed probe or another filesystem
  refuses before rescue and intent, including on a dry run. The no-cross-mount
  directory opens apply throughout the restore. The CI job `test (<runner>, descriptor backend on
  APFS)` runs `scripts/macos-staged-tests.txt` on case-insensitive and
  case-sensitive APFS volumes, including `cli/tests/macos_scope.rs` (a disk
  image mounted inside the project, before or during the save, is not
  saved), `cli/tests/macos_restore_scope.rs` (late mount and non-APFS
  restore refusals, previews and recovery), `cli/tests/macos_gc.rs` (collection,
  crash recovery, rescue retention, and mount and filesystem refusals),
  `cli/tests/macos_ws_registry.rs`
  (workspace admission, record and marker health, and registry-only release),
  `cli/tests/macos_ws_status.rs` (workspace observation, nested images and
  timed mount and symlink swaps), `cli/tests/macos_ws_new.rs` (fresh checkout,
  aliases, other filesystems and interrupted publication), and
  `cli/tests/macos_ws_verify.rs` (clean and torn files, index and directory
  races, and file and directory barrier failures).
  `checkpoint-recover --out` and `checkpoint-salvage --dest` refuse
  on macOS too (HAZARDS M5).
- P4. Platform error normalisation (C8) lives in `checkpoint-fs`: callers see
  the engine's typed conditions, never raw `errno` or NTSTATUS. Test:
  `format/src/os_code.rs` (all).
- P5. Lock liveness probes are per-platform (§4.2). Liveness outcomes are
  format-locked; mechanics are an implementation detail.

## 6. Unsafe-code honesty rule

- U1. Ordinary crates are `#![forbid(unsafe_code)]`: `checkpoint-format`,
  `-cas`, `-history`, `-capture`, `-reconcile`, `-integrity`, `-store`, `-diff`,
  `-verbs`, `-workspace`, `-salvage`, `-recover`, `-cli`, `-testdir` (test
  support) and `checkpoint-conformance`, and so are the binary roots (`src/main.rs`,
  `src/bin/*.rs`) of every crate. A change that needs unsafe in one of them
  does not compile.
- U2. `checkpoint-fs` is `#![deny(unsafe_code)]` with three scoped exceptions.
  All three are compiled out on Linux.
  - **Windows backend.** `checkpoint-fs/src/windows_impl.rs` allows unsafe
    within the module for direct Win32 integration.
  - **macOS APFS/HFS+ case query.** In `checkpoint-fs/src/std_impl/apfs_case.rs`,
    `StdDir::pathconf_case_sensitive` (used by `apfs_name_policy` and
    `name_semantics`) allows unsafe on the single statement calling
    `libc::fpathconf(fd, _PC_CASE_SENSITIVE)` after `fstatfs` identifies APFS
    or HFS+. The call borrows a live directory descriptor and passes integer
    arguments. Only an answer of `1` establishes case sensitivity (`0`
    establishes case folding; any other answer falls back).
  - **Darwin mount census.** In `checkpoint-fs/src/mounts/darwin.rs`,
    `DarwinMounts::snapshot` calls `getfsstat(MNT_NOWAIT)` with a bounded,
    owned, aligned buffer. It exposes only complete rows the kernel returned
    and refuses a full buffer because the census may be truncated. Status uses
    the snapshots for reporting. The descriptor backend still guards each
    descent. [Apple getfsstat manual](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/getfsstat.2.html)
- U3. Each exception is named, isolated and exercised by the corresponding
  platform tests. Unsafe in third-party dependencies is recorded per dependency
  in [`DEPENDENCY_POLICY.md`](DEPENDENCY_POLICY.md).

The compiler enforces U1 and U2. The `unsafe-code policy` CI job runs
`scripts/check-unsafe-policy.sh` to check the library and binary root attributes and the placement
of these exceptions across Rust tokens, including multiline attributes. It also
checks the approved unsafe count in each workspace file, including the existing
test and example sites, with comments and string literals skipped.

## 7. Crash and persistence boundary inventory

| boundary | protocol | evidence |
|---|---|---|
| record, head, config, manifest write | stage in `tmp/`, write, fsync, create any missing destination directory and fsync its parent immediately after `mkdir` (e.g. `records/` or `objects/`; Linux residual window: hard kill between `mkdir` and parent fsync, same-boot reuse by another process, then power loss before that parent syncs), rename, fsync destination and `tmp/` (R5; macOS promotions also sync destination ancestors) | `store/tests/crash_seams.rs`, `store/src/record/tests.rs :: mint_into_new_shard_syncs_records_parent`, `publish_bytes_into_new_shard_syncs_objects_parent`, `publication_fsync_counts_match_main_for_existing_shards_and_add_one_on_create`, `interrupted_creation_after_mkdir_has_already_synced_shard_parent`, `fs/tests/torture.rs :: durable_write_mirrors_durable_mjs_semantics` |
| loose object publish | stage exclusively, fsync, sync `objects/` immediately after `mkdir` when creating a new shard (Linux; a batch creates a chunk's new shards first and syncs `objects/` once for them, before any rename; macOS syncs ancestors after the rename), promote and sync the rename parents (R5); failure sweeps staging | `store/tests/batched_publish.rs :: linux_syncs_the_held_tmp_once_after_all_batch_renames`, `failure_before_handoff_sweeps_every_staged_file`, `failure_after_a_chunk_landed_leaves_only_whole_objects_and_no_tmp` |
| pack publish | stage in `tmp/`, fsync, sync `objects/` immediately after `mkdir` when creating `objects/pack/` (Linux), no-replace rename, sync the rename parents (R5) and `objects/` | `store/tests/crash_seams_packs.rs`, `store/tests/packed_publish.rs :: store_receipts_wait_for_both_rename_parents` |
| journal append | append through the held root after the head directory barriers for history commands, including retries. The journal file and its parent sync on macOS. A torn **last** line is healed on the next append | `store/tests/journal_write.rs :: heal_before_append_converts_torn_tail_to_clean_parseable_journal` |
| lock acquire and release | staging plus a rooted no-replace rename for history, exclusive rooted claim for GC, staging plus `link()` for other callers. The guard serializes changes to the lock name. Reclaim and release move and unlink the witnessed entry without changing the inode contents | `store/tests/lock.rs`, `store/tests/lock_guard.rs` |
| quarantine | best-effort rename; a failure still refuses and never serves | `store/tests/cas_repair.rs :: unfileable_quarantine_refuses_and_leaves_the_damaged_bytes` |
| restore content writes | rename-only atomicity; one `syncfs` before `complete` (H132) | `verbs/tests/crash_seams_restore.rs` |
| restore intent | durable rewrite per phase | `verbs/tests/execute_resume/execution.rs :: an_interrupted_record_is_superseded_with_a_fresh_rescue_never_resumed` |
| GC sweep | receipts before the first unlink; per-unlink receipt after; pack replacement durable before the old pack moves | `store/tests/crash_seams_gc.rs`, `store/tests/gc/receipts.rs` |
| upgrade | schema rewrite first, loose files removed only after the pack is durable and read back | `cli/tests/upgrade_crash.rs` |
| fresh macOS workspace | record intent, build private Git checkout, publish its registration, exclusively rename the tree, sync the publication parents and record ready. The checkout is unsynced. An interrupted run keeps the reserved name and artifacts | `cli/tests/macos_ws_new.rs` |
| macOS workspace verification | hash witnessed files, flush those file identities and the directories that hold them, recheck the worktree and index, then record verification | `cli/tests/macos_ws_verify.rs` |
| workspace reclaim | resumable state machine: rescue, verify, trash, delete, record | `cli/tests/ws_reclaim_crash.rs` |

A kill at any row leaves complete objects or operation-owned staging.

## 8. Role-specific byte budgets

The FILES per-file capture ceiling (256 MiB) is **not** imposed on every
object. Reads are bounded by a per-role budget chosen by the caller. The source
of the numbers is `checkpoint-fs/src/budget.rs`, where each is derived from the
largest value seen across the golden stores when the roles were calibrated (fourteen then; the corpus now holds seventeen), times 4096, rounded up to a power of
two, unless the member's content model argues otherwise. They bound **hostile**
stores. They are not format limits: a store the original implementation wrote
(which read everything whole) must never become unopenable by exceeding one.
Any named role can be raised with `CHECKPOINT_RS_BUDGET_OVERRIDES="record=16MiB"`
(or `--budget` on `checkpoint-recover`); a role is never lowered or disabled wholesale.

| role | budget |
|---|---|
| FILES content entry (hard ceiling, measured from the open handle) | 256 MiB (**format-locked**) |
| FILES manifest | 256 MiB |
| ENV / STATE manifest | 16 MiB |
| `store.json` (`store-config`) | 4 MiB |
| `current-head.json` | 256 KiB |
| head file | 2 MiB |
| record file | 4 MiB |
| restore intent | 64 MiB |
| journal: per line / whole file / retained rows / retained row bytes / witness bytes | 16 MiB / 64 MiB / 64 Ki rows / 64 MiB / 64 MiB |
| directory enumeration (`dir-entries`) | 64 Ki entries |
| recover walk: directories / entries / records / record bytes | 64 Ki / 128 Ki / 64 Ki / 32 MiB (operation-wide, not per shard) |
| parser nesting | 1024 levels (`MAX_DEPTH`) |

Rules:

- B1. Budgets are **refusals** with typed codes naming path, role and limit,
  never silent truncation (`fs/budget-exceeded` carries `{path, role, size,
  limit}` and names the override). Tests: `fs/src/budget/tests.rs :: override_hint_names_the_env_var_and_role`;
  `recover/tests/hostile/budgets.rs :: record_budget_below_and_at_pass_above_refuses_naming_the_override`;
  `capture/tests/capture_lane/contract.rs :: injected_cap_refuses_by_name_and_admits_boundary_size`.
- B2. A budget breach during a **read** of a historical store is cannot-tell
  class: the store is not damaged for exceeding a budget the writer never had;
  the operation refuses and says why. Damage is a statement about bytes; a
  budget is a statement about us. Tests: `integrity/tests/verify/evidence.rs ::
  an_oversized_head_is_cannot_tell_never_damaged`; `salvage/tests/budgets.rs`
  (`budget_exhaustion_is_cannot_tell_and_reads_nothing_past_the_budget` in
  `hostile.rs`).
- B3. A store above a default budget must not become unopenable: every role has
  the operator override, and calibration is tested. Tests: `fs/src/budget/tests.rs ::
  calibrated_roles_cover_the_corpus_with_the_stated_headroom`,
  `apply_raises_named_roles_only_and_never_lowers`;
  `history/tests/hostile.rs :: record_above_old_default_within_calibrated_bound_reads`;
  `salvage/tests/budgets.rs :: operator_budget_flag_recovers_the_oversized_journal_line`;
  `cli/src/store/tests.rs :: config_over_calibrated_bound_opens_under_operator_raised_budget`.
- B4. Parser depth: the parser bounds nesting at `MAX_DEPTH = 1024`
  (`format/src/parse.rs`); the parser and the canonicaliser are iterative, so
  depth is a counter and not stack. A breach on read is cannot-tell class.
  Custom lane payloads may legally exceed built-in shapes, so acceptance is
  proven, not assumed. Tests: `format/src/parse/tests.rs ::
  depth_bound_refuses_instead_of_overflowing`, `f5_depth_600_manifest_round_trips`;
  `format/src/canonical.rs :: depth_bound_applies_to_hand_built_values`.
- B5. Hashing, verification, capture, proof and restoration stream under their
  role ceiling; no default whole-object `Vec<u8>` returns. Tests as R4.
- B6. Traversal is budgeted too: capture refuses a tree beyond its depth and
  entry budgets; history walks and graph reads have their own bounds. Tests:
  `capture/tests/capture_lane/walk_rules.rs :: walk_budgets_refuse_depth_and_entries`,
  `capture/tests/observe_walk.rs :: a_budget_breach_still_refuses_because_totals_would_be_short`,
  `the_default_walk_budget_admits_monorepo_sized_trees`;
  `recover/tests/hostile/operation_budgets.rs` (all four);
  `history/tests/store_behavior.rs :: read_graph_smoke_and_budget`.

## 9. Known limits

These are not asserted as guarantees.

- K1. **Concurrent mount changes off Linux.** Darwin checks device and mount
  path on held descriptors as described in §5. Linux's atomic no-cross-mount
  open constraint is specific to `openat2`. An autofs trigger can mount during
  a Darwin open before the descriptor checks run. A Git subprocess resolves
  its own paths. Workspace creation checks their bindings at its Git
  boundaries. A deliberate, same-account rename between a boundary check
  and Git's open can evade that witness. Verification runs Git's index and
  conversion queries, and uses held-path opens for its own reads and flushes.
- K2. **Windows long-path policy.** Paths are handled component by component
  relative to a handle, and the root is opened through `std`, which prefixes
  long paths (HAZARDS.md W6, tested). No `longPathAware` manifest is asserted,
  so a process cannot be started with a working directory over MAX_PATH, and
  `std::fs` call sites outside the authority are not tested at that length.
- K3. **Windows lock liveness.** The `GetProcessTimes` probe compiles
  and its tests have run on one Windows image; whether every case matches POSIX
  signal-0 semantics is unproven. A false "alive" only costs a wait; a false "dead" cannot be
  excluded on Windows.
- K4. **Scratch emptiness proof under a race.** `ScratchMaterializeAuthority`
  proves a directory empty at one instant; a process that populates it between
  the proof and the first write is caught by the first-write revalidation, not
  prevented.
- K5. **Windows pack removal.** A pack held open by another process without
  `FILE_SHARE_DELETE` cannot be unlinked (STORE-FORMAT §11.6); an ordinary
  reader does not block it (HAZARDS.md W3).
- K6. **Network filesystems.** See §4.2; the lock does not exclude reliably there.
- K7. **Pre-guard writers.** A writer from before `lock.guard` existed does not
  take it (§4.2) and keeps the old two-step window.
