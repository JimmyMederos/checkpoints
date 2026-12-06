# checkpoint-reconcile: design notes

The decisions behind the reconciliation planner (`plan_reconcile`) and the
scratch materialiser (`scratch_materialize`), and the places where they are
deliberately stricter than the JavaScript implementation this engine replaced.
Code comments refer to this file. Tests are in `tests/plan_units.rs`,
`tests/plan_properties.rs` and `tests/materialize_hostile.rs`.

Each rule is one of: **compatible** (behaviour preserved so old stores keep
meaning what they meant), **detail** (a choice the old implementation never
pinned), or **correction** (deliberately safer; always fail-safe and
unreachable from a store the engine itself wrote).

## 1. The planner

### Rules that keep old stores meaning what they meant

1. **Entry shape.** A manifest file entry is `{path, kind: "file", size, hash,
   mode?}`; a link entry is `{path, kind: "link", target}`. `mode` is omitted
   (not null) where the platform cannot observe POSIX modes.
2. **Byte-truth matching, asymmetric.** A destination file matches the manifest
   only if the entry is a file, the manifest hash is 64 lowercase hex, sizes
   agree, and the SHA-256 of the observed bytes equals the claim. Every other
   answer is "write it". Metadata, mode included, can prove a file CHANGED,
   never UNCHANGED. An observation with no hash ("not proven": an unreadable
   file, or a no-content diff) fails closed the same way.
3. **Four-verdict mode comparison.** `no-claim`, `unenforceable`, `match`,
   `differs`; only `differs` plans a chmod, with both sides masked by
   `MODE_MASK = 0o7777`.
4. **Effective scope.** The caller's scope first, then the scope captured with
   the manifest. A selector is `""` (whole root), an exact path, or a directory
   prefix that carries its own separator.
5. **A scope disarms deletes structurally.** Under a scope the destination pass
   emits `left_alone` for in-selection strays, says nothing about
   out-of-selection paths, and never emits a delete. Protected destination paths
   are not even named under a scope. Test: `a_scope_disarms_deletes_and_names_only_in_selection_strays`.
6. **Protected beats everything.** The boundary check runs first in both passes:
   manifest-side protected paths are `inert_by_boundary`, destination-side ones
   are `protected_by_boundary`. Boundaries: inside the store root, inside a state
   floor, any path segment named `.git`, `.jj` or `.sl`, and the workspace marker at
   the root. Tests:
   `protected_names_are_inert_in_the_manifest_and_protected_on_disk`,
   `other_vcs_metadata_and_the_root_workspace_marker_are_protected_too`.
7. **Ignore protection uses the captured ignore set**, the patterns recorded in
   the manifest, never the machine's current configuration. Test:
   `ignored_dest_paths_are_protected_by_the_captured_ignore_set`.
8. **Root identity guard.** The expected root is the caller's, else the one in
   the payload; a mismatch refuses `files/root-mismatch` unless the caller
   accepts a different root, which records `root_override = {expected_root_id,
   actual_root_id, captured_for}`. An unobserved destination identity counts as a
   mismatch. Tests: `accept_different_root_records_the_override`,
   `an_uncomputed_dest_identity_counts_as_a_mismatch`.
9. **Case-collision refusal.** On a case-insensitive destination, manifest paths
   that collide after folding refuse `files/case-collision` before any
   per-entry planning. The comparison covers the implied directories too: a file
   whose folded path is a folded ancestor of another entry (`Foo`, `foo/bar`) and
   one directory spelled two ways (`Dir/x`, `dir/y`, which NTFS merges and which
   would not round-trip) refuse as well. Tests:
   `case_insensitive_destinations_refuse_folded_collisions`,
   `a_file_and_a_directory_that_differ_only_by_case_are_refused_before_anything_changes`,
   `two_directories_that_differ_only_by_case_are_refused_as_they_cannot_round_trip`.
10. **Summary fields.** `{creates, updates, chmods, deletes, left_alone,
    protected}`; `protected` counts only `protected_by_ignore` rows.
11. **Ignore matcher.** A leading `/` anchors; one trailing `/` is stripped; an
    empty body never matches; `**` matches any run of code points (dotAll `.*`,
    including `/` and line terminators `\n`, `\r`, U+2028, U+2029); `*` is
    `[^/]*` (single segment, line terminators included, never crossing `/`); an
    unanchored pattern starts at the root or after any `/` (crossing line
    terminators); every match covers the named thing and everything beneath it
    regardless of line terminators. Independently of the matcher, the restore
    planner checks ancestor directory prefixes top-down before planning deletes
    so it never deletes beneath a directory the capture walker prunes. Pinned
    by tests in `checkpoint-capture/src/ignore/tests.rs` and
    `checkpoint-reconcile/src/glob.rs`.
12. **UTF-16 code-unit ordering** wherever ordering is contractual.

### Details

- **Plan ordering.** The old plan lists followed directory order; nothing pinned
  it. `effects` and `conflicts` are sorted by (UTF-16 path order, variant rank),
  which makes `plan_reconcile` a pure, deterministic function.
- **The plan carries no absolute paths**, only validated relative ones; the
  caller owns the mapping.
- **Case folding** uses Rust's `to_lowercase`. It matches the original for ASCII
  and almost all real file names; exotic Unicode edges (final sigma and the like)
  can differ. Valid manifests are made of repo-relative POSIX paths from real
  walks, so this is not reachable from a store the engine wrote.

### Corrections

- **Manifest paths are validated at construction** (`TreeManifest::new` runs
  `validate_rel_path`, refusal `fs/path-invalid`). The old planner never
  validated them and refused an escaping write mid-restore. Same answer, earlier,
  before anything is planned. Consequence: a hand-built manifest carrying, for
  example, a colon-named path now refuses at plan time where the old engine
  restored it.
- **Duplicate manifest paths refuse** (`reconcile/duplicate-path`); the old
  planner silently kept the last. Capture mints unique paths, so silence would
  hide corruption.
- **Malformed entries refuse** (`reconcile/bad-entry`): a missing path, an unknown
  kind, a link without a string target.
- **Out-of-range scalar claims degrade to no claim**, not refusal: a negative or
  non-integer `size`, or a `mode` wider than `MODE_MASK`, becomes `None`.
- **Destination paths that fail validation are named `Conflict::Unaddressable`
  and never planned for deletion.** The planner refuses to plan what it cannot
  safely address, so it deletes strictly less than the original would.
- **Special files** (fifo, socket, device) are named `Conflict::NotClaimed`.
  The old walk dropped them silently. Naming them means they are never mistaken
  for files or links and never planned for deletion. Test: `special_files_are_named_never_planned`.
- **Link rewrites are named in the plan** as `Effect::RewriteLink { path,
  target, prior_target }`. The old planner emitted no row for a manifest link that
  already existed on disk and the executor rewrote every link unconditionally, so
  a retargeted link was invisible to the tree-form diff. Tests: `a_retargeted_link_is_visible_in_the_plan`,
  `a_link_on_disk_is_rewritten_even_when_the_target_matches`.

## 2. The scratch materialiser

- **Atomic-only publish.** Content writes use `PublishOptions::ATOMIC_ONLY`:
  rename-atomic, not individually fsynced (the restore choice).
- **Re-hash before write.** Every blob is re-hashed against the plan's content
  address and refused `cas/corrupt-object` before a single byte is staged. The
  read-only path never quarantines, so the detail carries `quarantined: null`.
- **Stop on first failure.** The first failing effect is `Failed` and every later
  one is `NotAttempted`, matching the `prove` rehearsal. A link that cannot be
  created stops the run.
- **Links** execute through `RootedDir::create_symlink`: the target is stored
  verbatim and never resolved; an existing entry is unlinked as the thing it is
  and replaced; a directory at the link path is a typed refusal, never a recursive
  removal. Tests in `checkpoint-fs/tests/link_mode.rs`.
- **Modes** execute through `RootedDir::chmod` (no-follow end to end, masked
  inside the fs layer), after a fresh write when the manifest claims a mode and
  the platform observes modes, and for plan `Chmod` effects. Outcomes record what
  actually happened (`Written::mode_applied`, `Chmodded { mode }`,
  `ChmodSkipped { reason }`).
- **Three passes, each in plan order**: (1) file writes and deletes, where a
  write creates its parent chain; (2) links, once every parent a plan can create
  exists; (3) chmods, once every file a plan can write exists. A link whose
  parent no effect creates fails typed (`ENOENT`); a chmod of an absent path is
  `ChmodSkipped`. The report keeps one outcome per effect in plan order.
  Tests: `link_into_a_parent_no_effect_creates_creates_the_chain`,
  `parent_creating_effects_run_before_link_effects_regardless_of_plan_order`.
- **Authority is minted, never assumed.** `ScratchMaterializeAuthority` has a
  private constructor; acquisition witnesses emptiness (an absent target is
  created) and use re-validates identity and emptiness. A plant between
  acquisition and use refuses `reconcile/scratch-no-longer-empty` before any
  write. See [`FS-THREAT-MODEL.md`](../../docs/FS-THREAT-MODEL.md) §4.3.
- **Read cap.** The per-blob cap equals `checkpoint_cas::MAX_READ_BYTES`
  (256 MiB); `MaterializeOptions::max_blob_bytes` exists so tests can shrink it.
  Excess refuses `reconcile/blob-too-large`.
- **The materialiser never deletes.** A `Delete` effect against an absent
  scratch entry answers `AlreadyAbsent`; against a present one it refuses
  `reconcile/scratch-delete-unsupported`. Live-restore deletion has its own
  ceremony in this crate's `execute` module.
- `EntryOutcome::Unsupported` is retained for future effect kinds and platforms
  where an effect genuinely cannot run; no current effect produces it.

## 3. Out of scope for this crate

- Store-backed rescue composition (`checkpoint-verbs`); restore intent and
  live-tree authority live in this crate alongside the sealed engine.
- The `prove` target-inside-store check: a caller-side absolute-path check that
  the pure planner never sees.
- Historical entries whose `size` differs from the object's length (hash
  authentic): `prove` reports `wrong-bytes` on the size comparison, preserved
  as-is. See STORE-FORMAT §5 V4.
- Ignore-file parsing belongs to capture; the planner consumes the captured
  pattern list.

## 4. Dependencies

None of its own. The glob matcher is a hand-written NFA (no regex crate) and the
property tests use a hand-rolled xorshift64 generator (`proptest` is not an
approved dependency).
