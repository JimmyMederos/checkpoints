# FS-THREAT-MODEL — filesystem threat model and authority acquisition

Gate 0 exit artifact (Gate 0d). `checkpoint-fs` is built against this
document (`GOVERNING-DIRECTION.md` §"Filesystem architecture": "`checkpoint-fs`
is the first load-bearing Rust advantage"). Evidence base: frozen JavaScript at
`packages/checkpoint-engine` (tree `9005218a7c0f6a4964bfa07389c97477eaab1f42`).
Citations `src/<file>.mjs:<line>`; tests `test/<file>.mjs :: "<name>"`;
`[unpinned]` = no test measures it.

Governing rule: **archaeology is evidence, not automatic product law**
(`GOVERNING-DIRECTION.md` §"Non-contractual JavaScript quirks"). Every
behavioral claim carries a classification — **format-locked**,
**contract-compatible correction** (compat note recorded), or
**non-contractual detail**. A disagreement with the frozen JS that has NO
classification recorded here is a defect in THIS document — report it; a
classified correction stands against the JS text. Ungroundable items are
parked in §9 Open questions, not asserted.

Scope: the filesystem boundary of the engine — the store tree and the live
project tree. Crypto envelope threats, parser threats, and CLI grammar are
covered elsewhere (`VALID-V1-STORE.md`, parser comparison); they are named
here only where they intersect the filesystem.

## 1. Attacker and accident model

The engine must fail safely against all of the following. "Hostile" covers
both a malicious writer and an ordinary accident; the engine cannot tell them
apart and does not need to.

- A1. **Hostile store contents.** Tampered/corrupt blobs, records, configs,
  journals, locks. Detection is hash-based (VALID-V1-STORE §4); the honest
  limit is that the config hash is unkeyed — a store writer can recompute it
  (`src/store.mjs:50-61`). Containment goal: hostile bytes never cause
  escapes, unbounded resource use, raw stacks, or silent service of corrupt
  data (`src/cas.mjs:134-142`).
- A2. **Hostile project trees.** Symlinks pointing out of the root, FIFOs,
  sockets, devices, unreadable files/dirs, names with `\` on POSIX, reserved
  Windows names, case/Unicode-colliding names. Capture must see the whole
  tree or refuse — a partial capture is a manifest claiming authority over a
  tree it never saw, and a later restore deletes against it
  (`src/files-lane.mjs:190-208`; special files are named in `skipped`, never
  silently dropped, `src/files-lane.mjs:227-253`).
- A3. **Races between inspection and use (TOCTOU).** A path swapped between
  check and open; a file growing between the walk's `lstat` and the read
  (JS records the stale walk size beside later-read bytes —
  `src/files-lane.mjs:233,480-486`; the governing doc forbids minting this,
  §"Stable capture" — **contract-compatible correction**, already ruled); a
  lock owner dying mid-protocol; a head moving between a dry run and the act
  (`head/tip-moved`, `src/heads.mjs:47-54`). The answer is handle-relative
  operations and same-handle revalidation (§3, §5), never re-resolution of a
  path string.
- A4. **Crashes at persistence boundaries.** Kill at any point of
  stage→fsync→rename→fsync-dir (`src/durable.mjs:68-91`): a crash leaves an
  orphan in `tmp/`, never a half record (`src/durable.mjs:3-4`;
  `src/cas.mjs:28-29`). Journal append can tear only the LAST line
  (`src/journal.mjs:56-58,150-154`). Restore intent phases rewrite
  `restore-intent.json` (`src/files-restore.mjs:825-826,1195`). Lock acquire
  is atomic-create via staging + `link()` EEXIST, so `lock.json` is never
  observably empty (`src/lock.mjs:99-120`).
- A5. **Symlink/junction/reparse-point escapes.** Capture records links AS
  links and never traverses (`src/files-lane.mjs:146-150,219-221`). Restore
  refuses link/boundary escapes (`restore/link-escape`,
  `restore/write-link-escape`, `restore/boundary-escape`,
  `src/files-restore.mjs:324,859,1010-1109`; law 48 in
  `archaeology/laws.md`). Windows reparse points and junctions are in scope
  explicitly (`GOVERNING-DIRECTION.md` §"Filesystem architecture").
- A6. **Case and Unicode collisions.** Containment and collision checks fold
  case with JS-Unicode folding on win32 (`src/files-restore.mjs:65-69,706`).
  Prove's target check omits the fold (`src/prove-verb.mjs:211`;
  ambiguities.md #40): **contract-compatible correction** — Rust applies the
  same win32 case-insensitive comparison in prove as in restore. Basis:
  `GOVERNING-DIRECTION.md` §"Safety hardening" permits normalized
  cross-platform OS behavior, and §"Non-contractual JavaScript quirks"
  refuses to enshrine raw-platform accidents; an inconsistent containment
  check is a hole, not a contract. Direction of change: the fold recognizes
  case-variant spellings of the SAME on-disk file (Windows name resolution
  is case-insensitive), so the correction can only judge identity more
  accurately — it never grants authority over a different file and never
  widens an escape. Compat note: on win32, prove may answer about
  case-variant paths the JS prove mishandled. Reopening evidence: a pinned
  JS test or shipped-workflow evidence relying on prove's case-sensitive
  answer. Root identity = sha256 over the lowercased resolved path string
  (`src/files-lane.mjs:586`; ambiguities.md #41) — **format-locked**
  (persisted into `root_id` and cross-root refusals).
- A7. **Reserved device names and path-length limits.** Windows CON/PRN/AUX/
  NUL/COM1–9/LPT1–9, trailing-dot/space stripping, MAX_PATH (260) vs
  long-path syntax, UNC and drive-relative paths; POSIX PATH_MAX. Inclusion
  here is mandated by `GOVERNING-DIRECTION.md` §"Mandatory adversarial
  themes" ("path traversal, absolute, drive-relative, UNC, reserved Windows
  names") — these are threat-model requirements, not JS-pinned behaviors.
  `[unpinned]` in the JS estate.
- A8. **Concurrent writers and stale locks.** Single-writer lock
  (`src/lock.mjs`); foreign-host locks never auto-reclaimed
  (`src/lock.mjs:162-170`); unreadable-fresh locks refuse, unreadable-aged
  reclaim with notice (`src/lock.mjs:25,147-159`); EPERM probing a pid means
  ALIVE (`src/lock.mjs:27-37`). Behavior **format-locked**; pin:
  `test/checkpoint-engine.test.mjs :: "the lock refuses a live or foreign
  owner and reclaims a dead one"`.
- A9. **Resource exhaustion.** Huge claimed sizes, oversized inputs, deep or
  cyclic structures, unbounded traversal/allocation
  (`GOVERNING-DIRECTION.md` §"Mandatory adversarial themes"). Closed by §8
  role budgets, streaming reads, and the parser's depth bound (§8 B4).
- A10. **Replacement between inspection and use on the STORE tree itself.**
  `putBytes` dedup trusts the name: an existing corrupt object at the right
  address reports `deduped: true` without re-hashing (`src/cas.mjs:89`;
  ambiguities register). `[unpinned]`. Classification: **non-contractual
  detail, with an optional correction** — no valid-store behavior depends on
  skipping the re-hash; Rust MAY re-hash on a dedup hit (permitted hardening,
  `GOVERNING-DIRECTION.md` §"Safety hardening": "elimination of raw stacks,
  races, and partial publication"), in which case a corrupt existing object
  surfaces `cas/corrupt-object` at write time instead of at the next read.
  Either choice serves corrupt bytes never.

Non-goals: an attacker who can write the store can deny service and can
re-stamp the config hash (A1); the engine promises tamper-EVIDENCE and safe
refusal, not tamper-proofing against store writers. Sealed ENV values are
protected by the key, which never lives in the store
(`src/store.mjs:56-59`).

**Mount topology is out of scope (recorded 2026-08-21, Gate 1 sixth-audit
directive 6).** Identity comparisons are dev+inode: they detect a bind
ALIAS of a compared directory itself (a bind mount shares dev+inode), but
canonicalization resolves symlink aliases only, and no layer claims to
detect a bind alias of an individual DESCENDANT or to survive concurrent
mount/umount of the trees under authority. Concurrent mount-topology
changes are therefore EXCLUDED from the attacker model — minting a mount
requires privilege the rest of this model does not grant the attacker
(A1–A10 are all unprivileged filesystem shapes), and no containment claim
in any campaign document is to be read as covering it. Reopening evidence:
an owner ruling adopting mount-aware containment (per-platform:
`/proc/self/mountinfo` ancestry on Linux, equivalent volume discovery on
Windows) as in-scope.

## 2. The containment law

`checkpoint-fs` owns one root-handle abstraction (`GOVERNING-DIRECTION.md`
§"Filesystem architecture"). The law, as checkable rules:

- C1. **Never search upward.** The store root is resolved from cwd or
  `--store` only (`bin/checkpoint.mjs:57,192-193`; `recover.mjs:60`).
  There is no parent-directory discovery anywhere. **Format-locked.**
- C2. **Component-by-component resolution** from an opened root handle. Every
  lookup opens the next component relative to the parent's handle — no
  absolute-path re-resolution after the root is opened.
- C3. **No-follow where required.** Terminal components are opened without
  following symlinks wherever the JS semantics require it (capture reads the
  link, never the target — `src/files-lane.mjs:219-221`; capture size/type
  from `lstat`, `src/files-lane.mjs:232`).
- C4. **Type checks from the handle**, not from a prior walk: regular-file
  and directory assertions happen on the opened handle
  (`GOVERNING-DIRECTION.md` §"Filesystem architecture").
- C5. **No `..` ever reaches the filesystem.** Head names refuse `..`, `//`,
  trailing `/` (`src/heads.mjs:22-32`); CAS/record ids are hex-only
  (`src/cas.mjs:52-54`; `src/records.mjs:126`); capture scopes refuse
  absolute paths and `..` segments (`files/scope-escapes-root`,
  `src/files-lane.mjs:992-994`) — validated on encode AND decode so an
  unreadable scope can never widen to full-tree delete authority
  (`src/files-lane.mjs:1026,1038`).
- C6. **Protected boundary checked before the ignore set** on capture:
  `.git`, the store root, and STATE floor paths are never descended
  (`PROTECTED_DIR_NAMES = [".git"]`, `src/files-lane.mjs:605,213-218`;
  `state/floor-inside-store`, `src/state-lane.mjs:166-172`). An ignore-file
  negation cannot pull a protected path back in
  (`src/files-lane.mjs:213-216`).
- C7. **Atomic destination-local staging and publication**: stage in the
  destination's own `tmp/`, fsync, rename, fsync parent dir
  (`src/durable.mjs:68-91`). Cross-filesystem rename is impossible by
  construction — staging is always destination-local.
- C8. **Platform error normalization**: ENOENT = absent (an answer), the
  cannot-tell OS-code set is closed (`src/verify-verb.mjs:125`), everything
  else propagates. Never collapse absent into unreadable
  (`src/cas.mjs:63-82`).

## 3. Root-handle semantics (the `checkpoint-fs` contract)

- R1. One open per component, relative to the parent directory handle
  (Unix: `openat`-family; Windows: handle-relative opens). A renamed or
  swapped ancestor after root-open cannot redirect the walk outside the root.
- R2. The root handle is opened once, its identity witnessed (device+inode /
  volume+file-index), and revalidated before effects where the authority
  demands it (§4).
- R3. Directory enumeration is streaming and safe under concurrent mutation:
  entries may appear/disappear; an entry that vanished between listing and
  open is ENOENT (absent), not damage.
- R4. Reads stream under the §8 role budget for the call's purpose; hashing,
  verification, capture, proof, and restoration never materialize whole
  objects as `Vec<u8>` by default (`GOVERNING-DIRECTION.md` §"Streaming and
  role-specific budgets"). JS precedent: verify streams blobs
  (`src/verify-verb.mjs:160-173`).
- R5. fsync semantics preserved exactly: file fsync + rename + parent-dir
  fsync on POSIX; parent-dir fsync is a documented NO-OP on win32
  (`DIRECTORY_SYNC_SUPPORTED`, `src/durable.mjs:17,24-39`). Classification:
  **format-locked behavior** — keeping the win32 no-op preserves the shipped
  durability claims exactly; doing MORE on win32 (e.g. `FlushFileBuffers` on
  a directory) is permitted hardening only if it cannot change observable
  refusal/error surfaces (ambiguities.md #42 notes the behavior-match
  requirement). Restore content writes are rename-only
  (`CONTENT_WRITE_FSYNC = false`, `src/files-restore.mjs:305`).

## 4. Authority types — acquisition, witnesses, revalidation, holders

From `GOVERNING-DIRECTION.md` §"Authority model". Marker types alone do not
prevent misuse; constructors are private and acquisition paths narrow, so
ordinary graph/diff/read-only code cannot manufacture live-tree or sweep
authority.

### 4.1 StoreReadAuthority

- ACQUIRED by: opening the store root handle (§3 R1–R2), reading `store.json`
  and passing the config checks: integrity (when a string,
  `src/store.mjs:1357-1362`), schema major (`src/store.mjs:1383-1389`),
  project/root identity (`src/store.mjs:1390-1396`). Absent config ⇒ unborn
  store, read authority over an empty store.
- WITNESSES bound: store root identity, config content (project_id, root_id,
  schema major), the closed cannot-tell OS-code set for error classification.
- REVALIDATION before effects: none — it authorizes no effects. Reads
  re-hash what they serve (`src/cas.mjs:134`; `src/records.mjs:211`).
- MAY BE HELD BY: verify, prove (read half), diff, log/history, graph,
  reachability walks. The read-only verify nucleus writes NOTHING — not even
  a quarantine (`src/verify-verb.mjs:160`;
  `test/checkpoint-verify-verb.test.mjs:203`).

### 4.2 LockedStoreWriteAuthority

- ACQUIRED by: StoreReadAuthority + the store lock (`src/lock.mjs:88-180`):
  staged stamp `{pid, host, command, started_at}`, atomic create via `link()`
  EEXIST; contention → owner probe (foreign host or live pid ⇒ `lock/held`;
  dead same-host pid ⇒ reclaim with notice `stale-lock-reclaimed`;
  unreadable-fresh ⇒ `lock/held` with `retry_after_ms`; unreadable-aged past
  10 s grace ⇒ reclaim with notice; two attempts then `lock/contended`).
  Bootstrap additionally re-reads the config UNDER the lock
  (`src/store.mjs:1434-1440`).
- WAITING (Rust addition): a verb that finds the lock held retries `lock/held`
  and `lock/contended` with exponential backoff (10 ms doubling to a 500 ms
  cap, jittered) until `--lock-timeout <secs>` / `CKPT_LOCK_TIMEOUT` (default
  30 s; 0 = do not wait) has passed, then refuses `lock/timeout` and the
  process exits 4 ("store busy, run it again"; 1 is refused, 3 cannot tell).
  A dead same-host owner is reclaimed by the first attempt, no waiting. A
  foreign-host owner is never judged stale, so it is waited out like a live
  one: a lock stranded by a crashed machine costs one full timeout, then names
  the host, and is removed by hand. The policy is per thread (the thread that
  runs the verb takes the lock); the library default is no waiting.
- CHANGES TO `lock.json` ARE MUTUALLY EXCLUDED (Rust addition). The claim
  (`link`), the stale reclaim and the release each happen while holding an OS
  advisory lock on `lock.guard`, a file that is never renamed or removed. The
  stale reclaim and the release check by inode that the name still denotes
  the file they mean to remove and then rename it; without the guard those
  are two steps, and a waiter descheduled between them could rename away a
  fresh lock another waiter had just installed (two holders). Under the guard
  nothing else can change the name between the check and the rename, so the
  loser of a takeover finds a different inode and retries. The kernel drops
  the guard if its holder dies, and it is held only across one check-and-act.
  Writers from before the guard do not take it: a fleet mixing them keeps
  the old window until all are upgraded.
- A HOLDER IS A PID PLUS ITS START TIME, PID NAMESPACE AND BOOT (Linux). A
  same-host owner is taken to be dead only on positive proof, and every doubt
  is "alive":
  * a different boot id on the same host: every process of that boot is gone
    (the one case where "different" proves death);
  * a missing `/proc/<pid>`, but only where that means something: our own
    `/proc/self/stat` is readable (a chroot or sandbox without `/proc` makes
    every pid look absent), `/proc` is not mounted with `hidepid` (which
    hides other users' live processes), our PID namespace is known, and the
    stamp's namespace is the same; a stamp from before namespaces were
    recorded counts only when we are in the host's initial namespace
    (`NSpid` has one entry);
  * a live pid whose start time differs from the recorded one (a reused pid).
  A pid from another namespace (containers sharing a store over a bind mount),
  a hidden or missing `/proc`, and a probe that failed are never stale. The
  macOS start time is `ps -o lstart=` (C locale, one-second resolution, any
  other shape is "unknown"); the Windows one is `GetProcessTimes`.
- THE STORE MUST BE ON A LOCAL FILESYSTEM. The guard is `flock` /
  `LockFileEx`, and their behaviour on network filesystems (NFS, SMB, some
  FUSE mounts) is unreliable: locks may silently not exclude. Do not share a
  store across machines through one, and do not put a store on one to share
  it between agents; give each machine its own store.
- A RELEASE THAT CANNOT TAKE THE GUARD (a holder stuck for more than 2 s) does
  not fail the verb whose work already succeeded: it leaves `lock.json` as it
  is, records a `lock-release-deferred` notice and a late warning that `ckpt`
  prints on stderr, and the lock is reclaimed as stale once the process has
  exited. A `lock.guard` that is a symlink or directory refuses
  `lock/guard-unusable` with the way out (remove it if no ckpt is running).
- PACK MERGING UNDER THE LOCK IS BOUNDED: at most 64 MiB of pack input per
  save (up to a pack's 256 MiB only once the store holds more than 64
  packs), so a backlog is worked off over later saves and a merge cannot hold
  the lock past the writers' wait.
- THE LOCK COVERS WHAT IS PUBLISHED, NOT WHAT IS CAPTURED. Capture and its
  dedup decisions run before the lock (holding it across a capture would
  serialise every agent's cold save), so a save re-checks UNDER the lock that
  every blob its record will name is still in the store, and republishes from
  the captured tree any that a collection swept in between, or refuses
  `save/tree-changed` when the file no longer holds the captured bytes
  (`Publisher::ensure_referenced_objects`). Pack merging runs under the same
  lock, after the record is published.
- WITNESSES bound: the stamp written, config re-read under lock, head tips
  read under lock for tip-sensitive operations (`assertTipUnmoved`,
  `src/heads.mjs:47-54`).
- REVALIDATION before effects: release deletes the lock ONLY if the file
  still carries our stamp; otherwise notice `lock-not-ours-at-release` and
  no delete (`src/lock.mjs:192-203`). Decide-check-write order: intended
  writes reduced and checked (`#assertTargetsSurvive`) before any write — a
  refusal changes nothing (`src/store.mjs:864-881,950-975`; pin
  `test/checkpoint-retired-bytes-refusal.test.mjs :: "the refusal changes
  NOTHING"`).
- MAY BE HELD BY: bootstrap, checkpoint/save, fork, delete-name, promote,
  undo/redo, journal append, quarantine-on-read (the mutating read path),
  GC planning.

### 4.3 ScratchMaterializeAuthority

- ACQUIRED by: creating a NEW directory exclusively, or proving an existing
  directory empty, under a caller-supplied scratch root handle. This is the
  ONLY authority the materializer initially accepts
  (`GOVERNING-DIRECTION.md` §"Shared reconciliation and materialization").
- WITNESSES bound: scratch dir identity (creation exclusivity or emptiness
  proof), the plan (manifest + record id).
- REVALIDATION before effects: the dir is still empty/ours at first write.
- MAY BE HELD BY: `prove` — which must exercise the REAL materializer, so
  proof rehearses real recovery (`GOVERNING-DIRECTION.md` §"Shared
  reconciliation"; `test/checkpoint-prove-verb.test.mjs` family).

### 4.4 LiveProjectAuthority

- ACQUIRED by: a consented plan token bound to (governing doc §"Authority
  model"): exact store identity; exact target-root identity
  (`root_identity`, `src/files-lane.mjs:586`); exact planned effects; current
  head and relevant record witnesses; a current filesystem witness; a rescue
  checkpoint and proof of reachability; explicit consent; operation ID and
  expiry/staleness rules.
- WITNESSES bound: head tip id (`head/tip-moved`, `src/heads.mjs:47-54`);
  durable restore intent at `restore/restore-intent.json`
  (`src/files-restore.mjs:48,786,825-826`); rescue head id
  (`restore/no-rescue`, `restore/rescue-failed`,
  `src/files-restore.mjs:887,963`).
- REVALIDATION before effects: witnesses re-checked immediately before the
  first effect; a stale preview or dry run REFUSES rather than executing
  against a changed tree (governing doc §"Authority model"; law 65
  decide-check-write, `src/store.mjs:864-881`).
- MAY BE HELD BY: restore/load/overwrite/take — and nothing else. Rescue is
  minted by the library BEFORE any unlink, has no opt-out flag (law 51,
  `archaeology/laws.md`; `src/files-restore.mjs:887-963`).

### 4.5 GcSweepAuthority

- ACQUIRED by: LockedStoreWriteAuthority + a COMPLETE reachability walk +
  independent verify agreement where required + consent (`--yes`;
  `GC_SWEEP_ARMED = true` is the sole arming authority, `src/sweep.mjs:65`).
- WITNESSES bound: the complete root set (head, current-head, promoted-pin,
  journal — BOTH snapshot keys, restore-intent; `src/reachability.mjs:66,396,
  422-434`), the journal horizon clock (`gc/no-horizon-clock`,
  `src/journal-horizon.mjs:97`), the consented decision set.
- REVALIDATION before effects: an INCOMPLETE or cannot-tell mark CANNOT
  construct sweep authority — `gc/incomplete-mark`
  (`src/reachability.mjs:443`), `gc/cannot-assess` (`src/collect.mjs:87`).
  Grace window: objects younger than 1 h never collectable
  (`DEFAULT_GRACE_MS`, `src/collect.mjs:36,110`).
- MAY BE HELD BY: the sweep only. Receipts complete BEFORE the first unlink
  (`decisions.jsonl`, `src/sweep.mjs:142-143`); each unlink is receipted
  after the fact (`swept.jsonl`, `src/sweep.mjs:175-179`); resume re-marks,
  never replays unlinks (`src/sweep.mjs:388-398`).

## 5. Platform split

Decision owner: the filesystem spike proves what each candidate guarantees
BEFORE adoption (`GOVERNING-DIRECTION.md`: "`cap-std` is a candidate, not a
presumed solution").

- P1. **Unix/macOS**: `rustix` — `openat2(RESOLVE_BENEATH|RESOLVE_NO_SYMLINKS)`
  where available, else component-wise `openat` + `O_NOFOLLOW` loops; fsync /
  `fsync` on directory handles; `statx`/`fstat` identity from the handle.
- P2. **Windows**: `windows-sys` — handle-relative opens
  (`NtCreateFile`/object attributes or `CreateFile2` with
  `FILE_FLAG_OPEN_REPARSE_POINT` where no-follow is required), reparse-point
  and junction inspection via `FSCTL_GET_REPARSE_POINT`, no directory fsync
  (parity with `DIRECTORY_SYNC_SUPPORTED = false`, `src/durable.mjs:17`),
  reserved-name and trailing-dot/space normalization awareness, long-path
  (`\\?\`) policy decided and recorded.
- P3. **cap-std**: candidate covering both; the spike must demonstrate
  containment, no-follow, and reparse semantics per platform before it is
  used for anything load-bearing.
- P4. Platform error normalization (§2 C8) lives in `checkpoint-fs`; callers
  see the engine's typed conditions, never raw `errno`/NTSTATUS.
- P5. Lock liveness probes are per-platform: POSIX signal-0 semantics (ESRCH
  dead, EPERM alive) vs Node's win32 mapping (`src/lock.mjs:27-37`;
  ambiguities.md #43). Classification: the liveness OUTCOMES (live/foreign
  refused, dead same-host reclaimed, EPERM = alive) are **format-locked**;
  the probe MECHANICS per platform are a **non-contractual implementation
  detail**, with Node's documented signal-0 contract as the spec to match on
  win32 (from Node docs, not experimentation). The PID-reuse window accepted
  by JS is accepted identically. `[unpinned]` on win32.

## 6. Unsafe-code honesty rule

- U1. Ordinary crates: `#![forbid(unsafe_code)]`
  (`GOVERNING-DIRECTION.md` §"Filesystem architecture").
- U2. Where direct OS integration genuinely requires unsafe (P2 is the
  expected case), isolate it in ONE tiny platform module/crate with: explicit
  stated invariants, dedicated review, and adversarial tests.
- U3. A blanket promise that simultaneously requires `windows-sys` and
  forbids all unsafe code is not honest (governing doc, verbatim intent).
  The dependency policy records unsafe usage per crate
  (`docs/DEPENDENCY_POLICY.md`; `GOVERNING-DIRECTION.md`
  §"Dependency policy").

## 7. Crash / persistence boundary inventory (what the FS layer must survive)

| boundary | protocol | evidence |
|---|---|---|
| record/head/config/manifest write | stage `tmp/` → write → fsync → rename → fsync dir | `src/durable.mjs:68-91`; `src/records.mjs:298`; `src/heads.mjs:143,157,164` |
| blob publish | stage `wx` → fsync → `durablePromote` (rename + dir fsync); failure sweeps staging | `src/cas.mjs:91-107` |
| journal append | bare append; worst case torn LAST line; heal on next append | `src/journal.mjs:118-120,150-154` |
| lock acquire/release | staging + `link()` EEXIST; release only if stamp matches | `src/lock.mjs:99-127,192-203` |
| quarantine | best-effort rename; failure still throws, never serves | `src/cas.mjs:146-159` |
| restore content writes | rename-only atomicity, no fsync | `src/files-restore.mjs:305` |
| restore intent | durable rewrite per phase | `src/files-restore.mjs:825-826,1195` |
| GC sweep | receipts before first unlink; per-unlink receipt after | `src/sweep.mjs:142-143,175-179` |

Kill at any row leaves complete objects or operation-owned staging
(`GOVERNING-DIRECTION.md` Gate 2 exit evidence).

## 8. Role-specific byte budgets

Law (`GOVERNING-DIRECTION.md` §"Streaming and role-specific budgets"): the
FILES 256 MiB per-file capture ceiling is NOT imposed on every CAS object;
reads are streaming with caller-selected role budgets. The JS fixes exactly
ONE byte ceiling (`MAX_CAPTURE_FILE_BYTES`, `src/files-lane.mjs:60`,
handle-measured, refusal `files/file-too-large`, `src/files-lane.mjs:427-434`;
pin `test/checkpoint-engine.test.mjs:884`) and reads everything else whole.
Numbers marked PROPOSED are engineering proposals (Gate 1 calibrates them
against the corpus; §9 Q2 tracks ratification).

| role | budget | status / grounding |
|---|---|---|
| FILES content entry | 256 MiB hard ceiling, measured from the open handle | SHIPPED LAW, format-locked (`src/files-lane.mjs:60,427-434`) |
| `store.json` | 1 MiB | PROPOSED (typical < 4 KiB; no JS cap) |
| `current-head.json` | 16 KiB | PROPOSED (`{name, updated_at}`, `src/heads.mjs:192-196`) |
| head file | 64 KiB | PROPOSED (7–9 small fields, `src/heads.mjs:135-142,150-156`) |
| record file | 1 MiB | PROPOSED (lanes map is `{codec_version, manifest_hash}` entries only, `src/lanes.mjs:107`) |
| journal | stream per line; 16 MiB per line | PROPOSED (rows embed full head-state snapshots — scales with head count, `src/store.mjs:843-849`) |
| restore-intent | 4 MiB | PROPOSED |
| GC receipts (`decisions.jsonl`, `swept.jsonl`) | stream per line; 1 MiB per line | PROPOSED (`src/sweep.mjs:143,179`) |
| ENV/STATE manifest blob | 16 MiB | PROPOSED (sealed entries are small; no content objects, `src/env-lane.mjs:189-191`, `src/state-lane.mjs:297-299`) |
| FILES manifest blob | 256 MiB default, lane-governed | PROPOSED — "separately governed manifest budgets" (governing doc); must be corpus-calibrated: entry count is unbounded in JS |
| custom lane / provider manifests | budget declared at lane registration | PROPOSED — "explicit custom-lane/provider budgets" (governing doc) |
| total traversal budget | per-operation component/step ceiling | PROPOSED — "total traversal and allocation budgets" (governing doc); JS bounds that exist: fork walk 50 000 (`src/graph.mjs:452`), graph fan-out 32 (`src/graph.mjs:103`), rewind guard 1000 (`src/store.mjs:44`) |
| total allocation budget | per-operation byte ceiling across all roles | PROPOSED (governing doc); verify already streams blobs (`src/verify-verb.mjs:160-173`) |

Rules:

- B1. Budgets are REFUSALS with typed codes naming path/role/limit, never
  silent truncation — model: `files/file-too-large` carries
  `{path, size, limit, remedy}` (`src/files-lane.mjs:430-433`).
- B2. A budget breach during READ of a historical store is cannot-tell-class
  honesty: the store is not DAMAGED for exceeding a budget the writer never
  had; the operation refuses and says why. (Consequence of VALID-V1-STORE §7:
  damage is a statement about bytes; a budget is a statement about us.)
- B3. A store exceeding a mis-calibrated PROPOSED budget must not become
  unopenable — calibration evidence is a Gate 1 exit item, and ratified
  numbers replace the PROPOSED column.
- B4. Parser depth: the existing Rust parser bounds nesting at
  `MAX_DEPTH = 512` (`crates/checkpoint-format/src/parse.rs:43`); custom lane
  payloads may LEGALLY exceed built-in shapes
  (`GOVERNING-DIRECTION.md` §"Parser comparison") — depth policy per role is
  part of budget ratification, not assumed.
- B5. Hashing, verification, capture, proof, and restoration stream under
  their role ceiling; no default `Vec<u8>` whole-object returns (governing
  doc, §"Streaming and role-specific budgets").

## 9. Open questions (parked, NOT asserted)

- Q1. **cap-std vs rustix+windows-sys**: unresolved until the filesystem
  spike reports guarantees per platform (governing doc leaves it open).
  Deciding evidence: the spike's containment/no-follow/reparse matrix on all
  three OSes.
- Q2. **Ratification of the PROPOSED budget numbers** (§8) and the depth
  policy per role (§8 B4): conductor decision with corpus evidence; needs
  lane-registration API shape for custom-lane budgets.
- Q3. **Lock liveness on win32 — remaining unknown** (ambiguities.md #43):
  whether Node's documented signal-0 mapping can be matched exactly with
  `windows-sys` probes (§5 P5 classifies outcomes as locked and mechanics as
  detail). `[unpinned]`. Deciding evidence: Node docs + a win32 two-process
  contention leg (Gate 3 exit evidence).
- Q4. **LiveProjectAuthority expiry/staleness parameters** (operation ID
  lifetime, witness freshness window): the governing doc names them; no JS
  numbers exist beyond `head/tip-moved` and the lock's 10 s unreadable grace
  / 5000 ms bootstrap wait (`src/lock.mjs:25`; `src/store.mjs:1418`).
  Concrete values are a Gate 4 design input. Deciding evidence: Gate 4
  adversarial review of stale-plan scenarios.
- Q5. **Scratch emptiness proof under race** (§4.3): "proven-empty" needs a
  defined re-check protocol against a concurrently-populated scratch dir;
  `tempfile` is the candidate dependency for proof scratch dirs (governing
  doc §"Dependency policy") but the revalidation protocol itself is
  undesigned. Deciding evidence: the checkpoint-fs spike + Gate 1
  adversarial review.
- Q6. **Windows long-path policy** (`\\?\` prefixing, manifest-declared
  longPathAware): JS inherits Node's behavior; no pin found. `[unpinned]`.
  Deciding evidence: spike measurements against the pinned Node version's
  documented behavior on the target Windows images.
- Q7. **Root identity portability** (`sha256(lowercase(path.resolve(root)))`,
  `src/files-lane.mjs:586`): handle-witness-based identity (§3 R2) is
  STRONGER than the JS string hash; whether the Rust internal witness may
  diverge from the persisted `root_id` string semantics is unaddressed —
  persisted `root_id` bytes are format-locked, internal witnesses are not.
  Record the boundary in the spike report. Deciding evidence: spike report +
  conductor ruling on the internal/persisted identity split.
