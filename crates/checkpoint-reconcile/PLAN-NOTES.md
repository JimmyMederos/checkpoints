# PLAN-NOTES — checkpoint-reconcile

Archaeology record for the reconciliation planner and scratch materializer:
every semantic decision, its evidence in the frozen JavaScript engine
(`packages/checkpoint-engine/src/`, tree `9005218a7c0f6a4964bfa07389c97477eaab1f42`),
and its classification under GOVERNING-DIRECTION §"Defect corrections" /
"Non-contractual details".

Classifications used below:

- **ported** — behavior preserved byte-for-byte, with citation.
- **non-contractual** — a detail the JS never pinned (output ordering,
  internal representation); the Rust choice differs visibly but not
  contractually.
- **correction** — a deliberate behavior change, each argued from the
  ratified invariants (C5, "malformed control data fails safely", "never
  delete what you cannot safely name").
- **mapping ruling needed** — a place where the JS loses or never had data
  the Rust plan carries; needs a conductor/owner ruling on the mapping onto
  the JS-facing vocabulary.

## 1. The planner (`plan_reconcile`)

### Ported semantics

1. **Entry shape** — manifest file entry `{path, kind:"file", size, hash,
   mode?}`, link entry `{path, kind:"link", target}`; `mode` is omitted (not
   null) where the platform cannot observe POSIX modes.
   (`src/files-lane.mjs:220,233,486-488`.)
2. **Byte-truth matching, asymmetric** — a destination file matches the
   manifest only when entry kind is file, the manifest hash matches
   `/^[0-9a-f]{64}$/`, sizes agree, and the sha256 of the observed bytes
   equals the claim; every other answer is "write it". Metadata (mode
   included) may prove CHANGED, never UNCHANGED.
   (`fileMatchesManifest`, `src/files-lane.mjs:312-332`; laws.md #33.)
   The Rust observation carries `hash: None` for "not proven" — the
   observer's unreadable file, or diff's no-content zoom
   (`src/diff-verb.mjs:263-266`) — and the predicate fails closed exactly
   like the JS `catch → return false`.
3. **Four-verdict mode comparison** — `no-claim` / `unenforceable` /
   `match` / `differs`; only `differs` plans a chmod; both sides masked with
   `MODE_MASK = 0o7777`. (`modeVerdict`, `src/files-lane.mjs:388-393`;
   `MODE_MASK` at `:357`; `MODE_OBSERVABLE = !win32` at `:366`.)
4. **Effective scope** — caller scope first, then the scope captured with
   the manifest (`files-lane.mjs:707`); selectors are `""` (whole root),
   exact path, or directory prefix carrying its own separator
   (`normalizeScopeSelectors`/`inSelection`, `:979-1007`).
5. **Scope disarms deletes structurally** — under a scope the dest loop
   emits `left_alone` for in-selection strays, stays silent about
   out-of-selection paths, and never emits a delete (`:862-870`). Under a
   scope even protected dest paths are not *named* (`:855-857`).
6. **Protected beats everything** — the boundary check runs first in both
   planner passes: manifest-side protected paths are `inert_by_boundary`
   (`:741-744`), dest-side protected paths are `protected_by_boundary`
   (`:853-858`). Boundaries: inside the store root, inside a state floor,
   any path segment equal to `.git` (`isProtectedPath`, `:637-650`;
   `PROTECTED_DIR_NAMES`, `:605`). The JS check is a *string* prefix check
   on resolved paths at plan time, not a realpath check — the Rust policy
   takes root-relative prefixes and reproduces the string check.
7. **Ignore protection uses the captured ignore set** — the patterns
   recorded in the manifest, never the machine's current configuration
   (`:871-886`).
8. **Root identity guard** — expected root = `expectRootId ?? payload.root_id`,
   actual = `rootIdentity(target)`; mismatch refuses `files/root-mismatch`
   unless `acceptDifferentRoot`, which records `root_override =
   {expected_root_id, actual_root_id, captured_for}` (`:708-739`;
   `rootIdentity` at `:586`; `captured_for` at `src/files-restore.mjs:397-400`).
9. **Case-collision refusal** — on a case-insensitive destination
   (`!win32` inverted, `:756`), manifest paths that collide after case
   folding refuse `files/case-collision` before any per-entry planning
   (`:757-772`).
10. **Summary fields** — `{creates, updates, chmods, deletes, left_alone,
    protected}` with `protected` counting only `protected_by_ignore` rows
    (`:925-933`).
11. **Ignore matcher** — token-level port of `ignoreMatches` (`:104-132`):
    leading `/` anchors; one trailing `/` stripped; empty body never
    matches; `**` is JS `.` (any code point except the four line
    terminators), `*` is `[^/]*` (line terminators *included*); unanchored
    start at any segment boundary (`^(?:.*/)?`); every match covers the
    named thing and everything beneath it (`(?:/.*)?`). Tokenization reads
    left-to-right, `**` before `*`, so `***` = `.*` + `[^/]*`. The
    terminator asymmetry is real JS regex behavior and is pinned by tests.
12. **UTF-16 code-unit ordering** where ordering is contractual at all
    (JS `localeCompare` with the pinned locale behaves as code-unit order
    for the strings involved); see item N4 for where it is NOT contractual.

### Non-contractual differences

- **N1. Plan list ordering.** JS plan lists follow readdir order; nothing in
  the contract pins it (diff re-sorts rows for display,
  `src/diff-verb.mjs:379-440`). Rust sorts `effects` and `conflicts` by
  (UTF-16 path order, variant rank) so `plan_reconcile` is a pure
  deterministic function — a property the proof lane and conformance corpus
  lean on.
- **N2. The plan carries no absolute paths.** The JS plan echoes
  `target_root`, `store_root`, `floor_paths` absolute (`:921-935`). The
  Gate-1 pin (INTERFACES.md §"Reconciliation planner and scratch
  materialization") is that the plan carries no paths outside the validated
  relative form; the caller owns the absolute mapping.
- **N3. Case folding.** Rust `to_lowercase` vs JS `toLowerCase`: equivalent
  for ASCII and near-all real filenames; exotic Unicode final-sigma-style
  edges can differ. Non-contractual: valid v1 manifests mint repo-relative
  POSIX paths from real walks.
- **N4. Sort order for plan lists is UTF-16 code-unit order**, matching the
  JS engine's own canonical orderings, rather than readdir order; see N1.

### Corrections (all fail-safe; all unreachable from a valid v1 store)

- **C-1. Manifest paths are C5-validated at construction**
  (`TreeManifest::new` → `checkpoint_fs::validate_rel_path`, refusal
  `fs/path-invalid`). The JS planner never validates manifest paths; its
  executor refuses an escaping write mid-restore (`restore/write-escape`,
  `src/files-restore.mjs:1070`). Same answer, earlier, before anything is
  planned — "malformed control data fails safely". **Behavioral
  consequence to note:** a Linux tree containing a colon-named file cannot
  appear in a valid v1 manifest (capture mints C5-clean paths), but a
  hand-built or V4-historical manifest carrying one now refuses at plan
  time where JS restored it.
- **C-2. Duplicate manifest paths refuse `reconcile/duplicate-path`.** The
  JS builds `new Map(entries.map(...))` and silently keeps the last
  (`src/files-lane.mjs:789`). Capture mints unique paths; silent last-wins
  hides corruption, so it refuses instead. Unreachable from a valid store.
- **C-3. Malformed entries refuse `reconcile/bad-entry`** (missing path,
  unknown kind, link without a string target). The JS would crash or
  silently misbehave on these; the shipped writer never mints them.
- **C-4. Out-of-range scalar claims degrade to NO CLAIM, not refusal** — a
  negative/non-integer `size` or a `mode` wider than `MODE_MASK` becomes
  `None`. The JS comparisons fail closed identically
  (`observed.size !== entry.size` is never equal for a nonsense size,
  `:316`; `Number.isInteger(entry.mode)` gates the mode claim, `:389`).
- **C-5. Dest paths failing C5 are named `Conflict::Unaddressable` and are
  never planned for deletion.** The JS planner would emit a `delete` row
  for a colon-named Linux file, which only fails at execute time
  (`resolveForUnlink`). The Rust planner refuses to plan what it cannot
  safely address — deletes strictly less than JS, never more.
- **C-6. Special files (fifo/socket/device) are named
  `Conflict::NotClaimed`.** The JS walk drops them silently from
  `readTreeManifest` (`:229,248-254`), so the JS plan says nothing about
  them. Naming them is safety hardening: they are never mistaken for
  files/links and never planned for deletion.
- **C-7. An unobserved destination root identity counts as a mismatch.**
  The JS `actual` is always a string; the Rust observation may carry
  `root_id: None`, and `Some(expected) != None` fails closed into
  `files/root-mismatch` (or an override), never into silent acceptance.

### Mapping rulings requested from the conductor/owner

- **R-1. Link rewrites are named in the plan.** The JS planner emits NO row
  for a manifest link that exists on disk; the executor rewrites every link
  unconditionally (`src/files-restore.mjs:595-654`), so a *retargeted* link
  is invisible to the tree-form diff — a real data gap. The Rust plan emits
  `Effect::RewriteLink { path, target, prior_target }`, preserving the
  prior target. Ruling needed: how `RewriteLink` maps onto the JS-facing
  diff/restore vocabulary (candidate: treat as `changed` when
  `prior_target != target`, silent when equal — matching what the JS
  operator sees today).
- **R-2. `Unaddressable` and `NotClaimed` are new conflict classes** with
  no JS row to map to. They are reporting-only (never effects), so the JS
  operator surface is unchanged; ruling requested on whether the
  conformance corpus should grow fixtures for them.

## 2. The scratch materializer (`scratch_materialize`)

### Ported discipline

- **Atomic-only publish.** Content writes go through
  `RootedDir::durable_write(..., PublishOptions::ATOMIC_ONLY)`, mirroring
  `CONTENT_WRITE_FSYNC = false` (`src/files-restore.mjs:305`): restore
  content writes are rename-atomic but not individually fsync'd (laws.md
  #62).
- **Re-hash before write.** Every blob's bytes are re-hashed against the
  plan's content address and refused `cas/corrupt-object` (detail
  `{hash, actual, quarantined: null}`) before a single byte is staged —
  the never-serve-corrupt law applied at the scratch boundary
  (`src/cas.mjs` read path; the read-only nucleus never quarantines, hence
  `quarantined: null`).
- **Stop-on-first-failure.** The first failing effect is `Failed` and every
  later effect is `NotAttempted`, mirroring the prove rehearsal's stop at
  the first refused write (`prove/restore-refused`,
  `src/prove-verb.mjs:226-241`). A link that cannot be created stops the
  run, as `restore/link-unwritable` stops the JS restore
  (`src/files-restore.mjs:1103-1110`).
- **Links execute** through `RootedDir::create_symlink` (checkpoint-fs,
  commit ac2b5ef1): target stored verbatim, never resolved (A5); an
  existing entry unlinked as-the-thing-it-is and replaced, reported as
  `SymlinkOutcome::Replaced { replaced }` (`files-restore.mjs:1102-1104`,
  unlink law at `:1041-1043`); a directory at the link path is a typed
  refusal, never a recursive removal.
- **Modes execute** through `RootedDir::chmod` (no-follow end to end,
  masked with `MODE_MASK` inside the fs layer): after a fresh write when
  the manifest claims a mode and the platform observes modes
  (`files-restore.mjs:1145-1146`), and for plan `Chmod` effects (`:1130`).
  Outcomes record what actually happened (`Written::mode_applied`,
  `Chmodded { mode }`, `ChmodSkipped { reason }`), never what was
  requested. Under `MaterializeOptions::mode_observable = false` fresh-write
  chmods are skipped entirely, the JS `MODE_OBSERVABLE` gate.
- **Execution pass order.** The JS executor runs one write pass in manifest
  order because `resolveForWrite` mkdirs parents recursively
  (`files-restore.mjs:229`). checkpoint-fs `create_symlink` does NOT
  auto-create parents (silently growing a chain a plan never named would
  widen the effect), so the materializer executes in three passes, each in
  plan order: (1) file writes and deletes — a write auto-creates its parent
  chain inside `durable_write`, the JS parity point; (2) links — every
  parent a plan can create now exists; (3) chmods — every file a plan can
  write now exists. A link whose parent NO effect creates fails typed
  (`ENOENT`); a chmod of an absent path is `ChmodSkipped` (C8). The report
  keeps one outcome per effect in PLAN order regardless.
- **Authority is minted, never assumed.** `ScratchMaterializeAuthority` has
  a private constructor; acquisition witnesses emptiness
  (`prove/target-not-empty`, `src/prove-verb.mjs:226`; absent target is
  created, `:229-233`) and use re-validates identity and emptiness
  (FS-THREAT-MODEL §4.3 — acquisition pins, use re-checks). A plant between
  acquisition and use refuses `reconcile/scratch-no-longer-empty` before
  any write.
- **Read cap.** The per-blob cap equals `checkpoint_cas::MAX_READ_BYTES`
  (256 MiB, laws.md bounds #1); `MaterializeOptions::max_blob_bytes` exists
  only so tests can shrink it without 256 MiB fixtures. Excess refuses
  `reconcile/blob-too-large`.

### Gate-1 gaps (dependency requests to the conductor)

- **D-1. RESOLVED (commit ac2b5ef1).** checkpoint-fs grew
  `RootedDir::create_symlink(rel, target) -> SymlinkOutcome`; link effects
  now execute and report `EntryOutcome::Linked`.
- **D-2. RESOLVED (commit ac2b5ef1).** checkpoint-fs grew
  `RootedDir::chmod(rel, mode) -> Option<()>` (no-follow, masked
  internally); chmod effects now execute and report
  `EntryOutcome::Chmodded` / `ChmodSkipped`.
- **D-3. No public delete primitive.** A `Delete` effect against an absent
  scratch entry answers `AlreadyAbsent` (the normal scratch case); against
  a *present* entry it refuses `reconcile/scratch-delete-unsupported` — the
  materializer never deletes. Live-restore deletion is a Gate-4 concern
  with its own ceremony (`src/files-restore.mjs` unusual-delete set); no
  request from this lane.
- `EntryOutcome::Unsupported` is retained but produced by NO current
  effect; it exists for future effect kinds and for platforms where an
  effect genuinely cannot run.

### Explicitly out of scope here

- Restore-intent records, rescue, and live-tree authority (Gate 4).
- `prove/target-inside-store` (`src/prove-verb.mjs:211`) is a caller-side
  absolute-path check; the pure planner never sees absolute paths, so the
  lane that drives prove (lane G) owns it.
- V4 historical stale-size entries (hash authentic, `size` ≠ blob length):
  JS prove reports `wrong-bytes` on the size comparison
  (`src/prove-verb.mjs:290-296`). Preserved as-is — parity, not a fix.
- Ignore-file *parsing* (`parseIgnore`) is capture-side, Gate 2; the
  planner consumes the already-captured pattern list.

## 3. Dependency notes

- No new dependencies added or requested for this crate's own code. The
  glob matcher is a hand-written NFA (no regex crate); the property tests
  use a hand-rolled xorshift64 (proptest is not an approved dependency).
- `sha2` is listed in this crate's skeleton `Cargo.toml` but is no longer
  used directly — hashing goes through `checkpoint_format::sha256_hex`.
  Workspace manifests are conductor-owned; flagged here for cleanup.
