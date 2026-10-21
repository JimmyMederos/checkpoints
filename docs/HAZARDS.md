# Hazard register

Checkpoints deletes and overwrites files on people's machines. This register
lists every known way a command could lose or damage data that the user did not
intend to lose, what prevents it, and the test that proves the prevention on
the real code path. It is the safety case for the destructive verbs: `ws
reclaim`, `restore-files`, `load`, `take`, `overwrite`, `delete`, `gc`, and
`upgrade`.

Rules for this file:

- A hazard is added the moment it is suspected, before it is fixed.
- A hazard is `closed` only when a test reproduces the failure on the old code
  and passes on the new code. Tests that inject a verdict instead of exercising
  the real mechanism (for example a faked device comparison) do not close a
  hazard on their own.
- Privileged tests (real mounts) run in a private mount namespace through
  passwordless `sudo`; they print `SKIPPED` loudly where that is unavailable,
  and CI runs them.
- Every change to a destructive verb names the hazards it touches in its
  commit message and gets an independent adversarial review before merging.
  Fixes get reviewed too: H42 was introduced by a fix for H38.
- Prefer refusing with exact manual instructions over automatic recovery in
  a destructive path. An escape hatch is a new way to delete.

Severity: **S1** data outside the project is destroyed; **S2** project data is
destroyed with no rescue; **S3** a rescue or record exists but is incomplete or
unreadable; **S4** wrong report, no loss.

## Workspace reclaim

| ID | Sev | Hazard | Mitigation | Test | Status |
|---|---|---|---|---|---|
| H1 | S1 | A same-device bind mount inside a workspace is entered and its contents deleted (`st_dev` matches) | mountinfo scan at plan time; `STATX_ATTR_MOUNT_ROOT`; `openat2 RESOLVE_NO_XDEV` at delete time; checks repeated on resume | `ws_reclaim_mounts.rs` (real mounts, private namespace): same-device bind mount, in an ignored dir, appearing after the plan, on resume, file mounts, btrfs | closed (0f65416..cc8b288) |
| H2 | S2 | A repository (`.git`, `.jj`, `.sl`) nested inside a `.ckptignore`d directory is deleted without rescue | ignored-subtree scan for protected metadata; refusal names the path | `a_repository_inside_an_ignored_directory_is_refused_not_deleted`, `every_kind_of_protected_metadata…`, `other_version_control_shapes_under_an_ignored_directory_are_refused_too` | closed (0f65416..cc8b288) |
| H3 | S2 | A git-tracked file with uncommitted changes under an ignored path is deleted without rescue | cross-reference git status with ignored roots; refuse | `an_uncommitted_edit_to_a_tracked_file…`, `tracked_files_git_was_told_not_to_watch_under_an_ignored_path_are_refused` | closed (0f65416..cc8b288) |
| H4 | S2 | The plan hides what it frees (top 3 ignored roots only), so a bad `.ckptignore` line removes real data unannounced | list every ignored root; name the policy file | `the_plan_lists_every_ignored_root_sorted…` | closed (0f65416..cc8b288) |
| H5 | S2 | A file written into the tree after the last verification is deleted (TOCTOU) | delete removes only manifest entries whose stat identity still matches, or entries in ignored roots measured at plan time; anything else stops the delete | `a_file_written_after_the_last_verification_stops_the_delete…`, `hard_linked_files_do_not_stop_the_delete`, `the_racy_margin_is_measured_from_when_the_walk_began…` | closed (0f65416..cc8b288) |
| H6 | S3 | Resume in the trash with no recorded directory identity skips the identity check | refuse as cannot-tell | `a_resume_in_the_trash_with_no_recorded_identity_is_cannot_tell_not_skipped` | closed (0f65416..cc8b288) |
| H7 | S3 | Resume marks `reclaimed` without checking that a rescue exists when the original path now holds a different directory | verify the rescue head first; otherwise `damaged` | `a_gone_tree_with_a_broken_rescue_is_damaged_never_reclaimed` | closed (0f65416..cc8b288) |
| H8 | S2 | A worktree without its own `.ckptignore` is classified with no policy, so build output is rescued (SSD wear), or an inherited policy deletes more than the user expects | one resolution rule (tree, else project); every plan names the policy file; the same policy drives rescue, measurement and delete | `ws_policy.rs`, `reclaim_policy.rs`, `a_resumed_reclaim_refuses_when_the_inherited_policy_changed_since_it_began` | closed (e1add70, c237c46) |
| H9 | S2 | A standalone clone's `.git` holds data no blocker checks (hooks, local config, notes and other refs, reflog-only commits, `alternates` borrowers) | | | open, not yet scheduled |
| H10 | S3 | Empty directories, modes, xattrs, ACLs and the git index are not in the rescue and are not mentioned in the plan | | | open, not yet scheduled |

## Capture and store

| ID | Sev | Hazard | Mitigation | Test | Status |
|---|---|---|---|---|---|
| H20 | S3 | A save dedups against an old unreferenced object outside the lock; GC deletes it; the record references a missing object | under the lock, re-check every referenced object and re-publish vanished ones from the tree before the record | `store_races.rs` (save, changed tree, ws save, restore rescue, reclaim rescue) | closed (a988b3d) |
| H21 | S3 | A dedup hit on a pack that a crashed process renamed but never dir-synced; the new record is durable and the pack entry is not | fsync each directory holding a deduped object this process did not write, once per save | `dedup_only_save_syncs_the_directories_it_relies_on`, `dedup_only_save_syncs_the_pack_directory`, `dedup_publish_crosses_the_directory_barrier` | closed (d623cb1) |
| H22 | S4 | Pack merge runs outside the lock and races GC's inventory or another merge | merge under the lock | `a_batch_never_merges_and_the_save_that_follows_does`, `one_save_merges_a_bounded_amount_and_later_saves_finish_the_job` | closed (7329a1a, f01450e) |
| H23 | S2 | `save` crosses a mount point inside the project and records someone else's data as project data (and a later restore deletes against it) | capture never descends into a mount point and reports each one skipped | `save_does_not_descend_into_a_mount_and_says_so`, `ws_save_and_ws_status_skip_a_mount_and_list_it`, `save_falls_back_when_the_mount_table_is_unreadable_and_says_so` | closed (0f65416..cc8b288) |
| H24 | S4 | Concurrent writers fail with exit 1 instead of waiting, so agents cannot tell "retry" from "refused" | bounded lock wait; exit 4 for store busy | `lock_wait.rs` (16 parallel saves, 16 parallel ws saves, timeout exit 4), `json_errors.rs` | closed (7311809) |
| H25 | S3 | A 1.x store cannot move to packs; an interrupted upgrade must never leave an unreadable object | `ckpt upgrade` with crash seams; loose objects removed only after the pack is durable and read back | `upgrade_crash.rs` (every seam killed), `the_pack_limit_is_exact_for_the_repack` | closed (77d86f1) |
| H26 | S3 | `verify` trusts GC sweep receipts and reports INTACT ("retired") for an object a live record still references, hiding H20-style loss | an object reachable from a live record that cannot be read is DAMAGED, whatever the receipts say | `verify_is_damaged_when_a_live_record_reaches_an_object_the_receipts_say_was_swept`, `a_live_record_outranks_the_receipts` | closed (3670c64) |
| H27 | S4 | A lock held by a process on another host is never judged stale, and a reused pid looks alive forever, so the store stays busy until the lock is removed by hand | | `lock_identity.rs`, `another_boot_proves_death_and_the_same_boot_proves_nothing` (foreign-host locks still need manual removal, by design) | closed (96a3f9e, 77941ba) |
| H28 | S1 | `restore-files` deletes through directory handles without the no-cross-mount guarantee; a mount appearing inside the root after planning could be entered | the `openat2 RESOLVE_NO_XDEV` treatment the reclaim delete got | `a_mount_that_appears_before_restore_unlinks_is_never_followed`, `a_mount_that_appears_before_restore_replaces_a_file_is_never_followed` | closed (0f65416..cc8b288) |
| H29 | S2 | Git state (unpushed commits, nested repos, modified tracked files under ignored paths) is checked only at plan time; a commit made in a standalone clone during the rescue is deleted with the tree | re-check git facts after the rename, before the delete | `history_that_appears_between_the_plan_and_the_delete_moves_the_tree_back` | closed (0f65416..cc8b288) |
| H30 | S2 | Root identity case-folds the path, so on a case-sensitive volume a case-variant sibling (`PROJ` beside `proj`) passes as the same project: it lends its `.ckptignore` to workspaces, and also passes the restore root guard (reproduced) | case-preserving identity; legacy ids treated as unconfirmed | `case_variant_sibling_directories_have_different_root_identities`, `a_case_variant_sibling_is_not_the_project_root`, `restore_refuses_a_case_variant_sibling_of_the_saved_root` | closed (f180c37) |
| H31 | S2 | When `git status` fails (corrupt index), git facts become "unknown" and no blocker is raised, so edits to tracked files under ignored paths are deleted | unknown git facts in a repository are a cannot-tell blocker | `a_repository_whose_git_status_fails_is_cannot_tell_never_ok` | closed (0f65416..cc8b288) |
| H32 | S2 | Nested VCS detection under ignored roots knows only `.git`, `.jj`, `.sl`: bare repos, `.hg`, `.svn`, `.bzr`, and skip-worktree / assume-unchanged edits are deleted | wider detection; refuse on flagged index entries | `other_version_control_shapes_under_an_ignored_directory_are_refused_too`, `tracked_files_git_was_told_not_to_watch_under_an_ignored_path_are_refused` | closed (0f65416..cc8b288) |
| H33 | S3 | A resumed delete does not re-verify the rescue objects, so a store damaged between crash and resume still lets the tree be deleted | verify the rescue tip before any resumed delete | `a_resumed_delete_refuses_when_the_store_can_no_longer_serve_the_rescue` | closed (0f65416..cc8b288) |
| H34 | S2 | A same-size in-place write within one timestamp tick of the verifying stat passes the delete witness | re-hash racy-clean files before unlink | `witness_tests` (unit), racy re-hash before unlink | closed (0f65416..cc8b288) |
| H35 | S3 | Stale-lock takeover checks the lock file's identity and then renames it by name; two waiters judging the same dead holder can both end up holding the lock, so a save and a GC overlap | takeover that is atomic or verified after the act (or an OS lock) | `lock_takeover.rs` (three real processes, forced interleaving) | closed (7cfb651) |
| H36 | S4 | A missing record or lane manifest reached from a live head is reported CANNOT TELL instead of DAMAGED | the lenient walk reports missing records and manifests as damaged | `a_missing_record_a_live_head_reaches_is_damaged_naming_its_referrer`, `a_missing_lane_manifest_a_live_head_reaches_is_damaged_naming_its_referrer` | closed (9e9c5fe) |
| H37 | S2 | A damaged `.git` (missing `HEAD`) makes git say "not a git repository", which reclaim read as "no repository", so a clone with unpushed commits was deleted | a VCS entry at the root that git cannot describe is cannot-tell | `a_git_entry_that_git_cannot_describe_is_cannot_tell_never_no_repository`, `a_git_file_pointing_into_the_tree_is_cannot_tell…` | closed (0f65416..cc8b288) |
| H38 | S2 | Git history is re-checked before the final re-hash, stamp and record writes, so a commit or stash made after the re-check is deleted with `.git` | re-check last; delete `.git` last, after a final history snapshot comparison | `history_made_at_the_last_moment_before_the_first_unlink_stops_the_delete`, `history_made_while_the_rest_was_deleted_stops_before_the_dot_git_goes`, `a_resume_compares_the_history_with_the_snapshot_the_record_holds` | closed (0f65416..cc8b288) |
| H39 | S2 | A hung `git` (fsmonitor hook, lock wait) hangs reclaim indefinitely, possibly with the tree in the trash | bounded timeout, treated as cannot-tell; fsmonitor and optional locks off | `a_deadline_holds_when_git_runs_a_filter_that_never_returns`, `a_repositorys_fsmonitor_hook_is_never_run` | closed (0f65416..cc8b288) |
| H40 | S3 | A live lock holder is judged dead when `/proc` is hidden (`hidepid`) or missing (chroot, sandbox), or when an old stamp has no PID namespace, so a second writer steals a live lock | death needs positive proof; anything unprovable is alive | `a_missing_pid_is_dead_only_when_proc_is_visible_unhidden_and_the_namespace_is_ours`, `a_stamp_without_a_namespace_is_dead_only_in_the_hosts_initial_namespace` | closed (77941ba) |
| H41 | S4 | Salvage's unknown-member scan lists the store root with a plain `read_dir`, which the rooted authority refuses, so it reports no unknown members for any store | | | open (found 2026-10-21) |
| H42 | S2 | An "interrupted deletion" auto-finish for a half-removed `.git` also fired when git was merely unavailable (missing, timed out), deleting a `.git` with an unseen unpushed commit; failed reads were also hashed into the history snapshot | no auto-finish: an unreadable `.git` always refuses with manual instructions; failures are never a snapshot | `a_repository_that_cannot_be_read_and_compared_is_never_deleted_whatever_the_record_says`, `removing_the_repository_by_hand_lets_the_record_finish` | closed (cc8b288) |

## Finding the project (`ckpt save` and every verb that looks for a store)

`ckpt save` needs no flags: it walks up from the working directory to the
nearest directory holding a `.checkpoints`, as git finds `.git`. A wrong
answer means saving or restoring the wrong directory, and the next `load`
deletes whatever is not in what was saved, so every way of getting it wrong is
listed here. Rules the walk keeps: the nearest store wins and is never skipped
for an outer one; it never leaves a filesystem; it never looks above `$HOME`'s
parent; it follows the real path of the working directory. A pairing of store
and directory the person did not state on the command line is confirmed
against the root identity (`r2-...`) the store's current head was captured
from, or nothing is saved. Stating both `--root` and `--store` is the person
taking responsibility for the pairing, as `save --files --root <dir>` always
was. The restore verbs (`load`, `take`, `restore-files`) find the store the
same way but still act on `--root` or the working directory, never on a
discovered root, and keep their `--dry-run` / `--yes` consent. The read-only
comparisons (`diff`, `prove`) compare the project directory when the store was
found by walking up, so that run in `src/` they do not report the rest of the
project as missing; `--root` still means exactly that directory.

| ID | Sev | Hazard | Mitigation | Test | Status |
|---|---|---|---|---|---|
| H60 | S2 | `ckpt save` run in a subdirectory saves that subdirectory as the project, so the store's project becomes a fragment of itself and a later `load` deletes everything outside it | the root is the directory holding the store, not the working directory; it is printed on the first line of the output (`saved ... (root /p)`) and carried in `--json` as `root` | `h60_saving_from_a_subdirectory_saves_the_project_root_not_the_subdirectory` | closed (f1ea6a7) |
| H61 | S2 | A project nested inside another saves into the outer project's store (or the outer project absorbs the inner one's content) | the nearest `.checkpoints` wins; a nearest `.checkpoints` that is not a usable store ends the search with `cli/no-project` instead of being skipped | `h61_a_nested_project_saves_into_its_own_store_never_the_outer_one`, `h63_a_nearest_dot_checkpoints_that_is_not_a_store_is_refused_not_skipped`, `discover::tests::the_nearest_store_wins_so_a_nested_project_never_saves_into_the_outer_one` | closed (f1ea6a7) |
| H62 | S2 | A symlinked working directory is searched by its link path, finds a different project's store, or names a root the store never saw | the walk follows the real path of the working directory (`getcwd`), and the root identity is computed over the canonical path | `h62_a_symlinked_working_directory_saves_the_directory_it_really_is` (run with `PWD` set to the link, as a shell would; mutated to trust `$PWD`, it fails) | closed (f1ea6a7) |
| H63 | S2 | The walk climbs out of a mounted filesystem (a tmpfs or a same-device bind mount inside a project, a network mount, `/home`) and finds a store that belongs to the tree around the mount, or a stray `/home/.checkpoints` captures every user's work | a directory that is a mount point (mount table), or on another device than its parent, is the top; an unreadable mount table stops the walk; `$HOME`'s parent is never searched | `h63_the_walk_never_climbs_out_of_a_mounted_filesystem` (real mounts, private namespace), `h63_the_walk_stops_above_home_and_does_not_look_in_its_parent`, `discover::tests::the_walk_never_looks_in_the_parent_of_home`. The comparison of device numbers is defense in depth with no test of its own: on Linux the mount table already reports every mount point (a different device is always one), so no test fails without it | closed (f1ea6a7) |
| H64 | S2 | A workspace tree (a `.checkpoint-workspace` marker) is saved onto the project's head, recording the wrong directory there and bypassing the workspace's own head | `save` refuses with `save/workspace-tree` naming `ckpt ws save <name>`, whether the tree is the working directory's ancestor, `--root`, or `--root` with `--store`; the project directory itself may carry the marker and still saves | `h64_a_workspace_tree_is_never_saved_onto_the_projects_head`, `h64_a_registered_workspace_whose_marker_was_deleted_is_still_a_workspace` (the registry is asked by path as well as the marker) | closed (f1ea6a7) |
| H65 | S2 | A moved or copied project (its `.checkpoints` copied with it) saves into a store whose head was captured from another directory, so one store holds two projects' lines and a `load` restores the wrong one | a pairing the person did not state must match the head's root identity (`save/root-mismatch`; a legacy identity cannot confirm and refuses `save/root-unconfirmed`); a store named by `--store` alone derives its root from the store's parent and is checked too | `h65_a_copied_project_does_not_save_into_the_original_store_unless_told_to`, `h65_a_store_named_by_flag_alone_still_has_its_directory_confirmed`, `h65_a_first_save_of_another_directory_is_unconfirmed_and_stamps_nothing` (a store with no save yet confirms only the directory it sits in; anything else is `save/root-unconfirmed` unless `--root` and `--store` are both given) | closed (f1ea6a7) |
| H66 | S2 | A restore verb run from a subdirectory with a store found above acts on the subdirectory as if it were the project | `load`, `take` and `restore-files` still act on `--root` or the working directory; the root-identity guard refuses (`files/root-mismatch`) before anything is deleted | `h66_restore_verbs_found_from_a_subdirectory_never_act_on_the_wrong_directory` | closed (f1ea6a7) |
| H68 | S2 | A store in `$HOME` (or at a filesystem root) is found from an un-inited project below it, so `save` captures the whole home directory and `undo`, `delete`, `overwrite`, `gc --yes` act on the home store without a word | discovery refuses `cli/discovered-home` (exit 1, nothing done) when the store's directory is `$HOME` or a filesystem root and the working directory is not that directory; `--store` states it; every mutating verb whose store was found above the working directory prints `store: <path>` and carries `store` in `--json` | `h68_no_verb_adopts_the_home_directorys_store_for_a_directory_under_it`, `h68_a_verb_that_changes_a_store_found_above_you_names_it`, `discover::tests::a_store_in_home_or_at_a_filesystem_root_is_not_adopted_from_below` | closed |
| H69 | S3 | `ckpt ws adopt` with no path adopted the working directory, which can be a project subdirectory, and wrote a marker there; adopting the project directory made it a workspace of itself | the path is required (`cli/usage`, exit 2) and the project directory (the store's parent) is refused `ws/adopt-project-root`; the reclaim blocker `ws/store-inside-tree` still covers a record an older version wrote | `h69_ws_adopt_needs_a_path_and_never_adopts_the_project_itself`, `a_nested_repository_a_store_inside_the_tree_and_an_inner_workspace_all_refuse` (a hand-made old record) | closed |
| H70 | S3 | Store discovery was written and tested on Linux. Off Linux the mount-table check is absent (`is_mount_point` is always false), so the climb is stopped only by a change of device number (macOS: `st_dev`, which a real mount changes) or of Windows volume serial number (read through `checkpoint-fs`); neither has been run. A Windows junction or reparse-point mount on the same volume, a macOS firmlink or a union mount would not stop the walk, and `%USERPROFILE%` as the home boundary is untested | the code is shared and cross-compiled and clippy-clean for `x86_64-pc-windows-msvc` and `aarch64-apple-darwin`; the home-parent stop, nearest-store-wins, the `cli/discovered-home` refusal and the identity checks do not depend on the platform | none off Linux | open (found in review; needs a run on Windows and macOS) |

## The rescue before a restore

`load`, `take` and `restore-files` save the directory as it is onto a safety
head before they delete or overwrite anything. Into a directory that holds
nothing the restore would replace, that head would hold nothing, so it is not
made (the output says "nothing the restore would replace was present, so there
was nothing to rescue", and `--json` has `rescue_ref: null`; a `.git`, an empty
directory or an ignored path may well be there). Skipping a safety net is a safety change.

| ID | Sev | Hazard | Mitigation | Test | Status |
|---|---|---|---|---|---|
| H67 | S2 | The rescue is skipped for a directory that is not empty (a file the capture cannot read, a mount point, a special file), so a restore replaces or deletes it with nothing saved | the rescue captures the directory first, with the scope the restore works in, and is skipped only when that capture holds no entry AND skipped nothing; anything it could not claim keeps the rescue (and an unreadable file refuses the restore) | `h67_a_file_the_rescue_cannot_read_is_never_taken_for_an_empty_directory`, `h67_a_directory_with_anything_the_restore_replaces_still_gets_its_rescue`, `h67_restore_files_into_an_empty_directory_makes_no_rescue_head`, `h67_load_and_take_into_an_empty_directory_make_no_rescue_head_either`, `h67_a_directory_holding_only_a_fifo_is_never_taken_for_empty`, `h67_a_directory_holding_only_a_socket_is_never_taken_for_empty`, `h67_a_directory_holding_only_a_mount_is_never_taken_for_empty` (real tmpfs, private namespace), `h67_an_interrupted_restore_into_an_empty_directory_does_not_point_at_a_rescue_that_was_never_made`, `crash_seams_restore: a skipped rescue (nothing to rescue) survives a kill AND a resume`, `checkpoint_reconcile::tests::only_a_capture_with_no_entry_and_nothing_skipped_holds_nothing` | closed (d990059) |
