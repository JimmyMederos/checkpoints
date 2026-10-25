# checkpoint-gitread

An in-process, read-only Git repository reader under development. Repository
configuration is data, never an instruction to execute a program. Unsupported,
inconsistent, or over-budget reads return a typed `CannotTell`; callers must not
interpret a refusal as evidence that data is disposable. Refusal details use a
bounded inline `Detail` (112 UTF-8 bytes, with `...` on truncation); `Reason`
remains the control-flow contract. Retained errors and clones hold no heap
allocation. Formatting a dynamic diagnostic before construction may allocate
transiently and is outside the managed-payload memory budget.

## Reader guarantees and scope

The production reader has no process-launch API. It does not run Git, hooks,
filters, fsmonitor, credential helpers, aliases or submodules; local config
values remain data. Opens are read-only and no-follow through held
`checkpoint-fs` directory handles: it does not refresh the index, acquire Git
locks, create files or repair a repository. Absolute `gitdir:`/`commondir`
redirections are the exceptional ambient-path opens and are checked against
directory identity. Tests invoke trusted Git to construct and compare fixtures;
that is separate from the reader's production path.

It reads SHA-1 repositories with loose/packed refs, index versions 2/3/4, loose
objects and version-2/3 packs (pack-index v2, offset/reference deltas), local
config and verified linked-worktree registration. History questions include
reachability, stash and reflog-only commits. `ReflogScope::Current` corresponds
to Git's `--single-worktree --reflog`; `AllWorktrees` also includes sibling HEADs
and HEAD reflogs. Selecting a narrower scope is not evidence that a sibling has
no unique work.

Returned objects are checked against their SHA-1 IDs, and index/pack-index
checksums are verified. Pack trailers are compared with the checksum stored in
the pack index; **the whole pack is not rehashed**, nor are all unused objects
scrubbed. This isolated prototype hashes with released `sha1dc` 0.1.5, using
its ordinary-digest detector and explicit `std` runtime CPU dispatch.
`sha1-checked` 0.10.0 is retained only as a dev comparison oracle. Any detected
condition returns typed `CannotTell` (`gitread/hash-collision`) before digest
identity/equality use, including detection during padding. No alternative digest
or ordinary-backend retry is used. Public hash helpers are fallible. The new
detector is young and remains a candidate pending independent compatibility,
caller, platform and measured performance qualification; H104/H105 remain OPEN.
Detection
covers the backend's supported known attack vectors and does not restore general
SHA-1 collision resistance. Existence, stat and known-empty shortcuts can return
without hashing; packed intermediates are not each independently hashed. See
[the dependency record](../../docs/DEPENDENCY_POLICY.md) and OPEN H105 in
[HAZARDS](../../docs/HAZARDS.md). The reader is not yet wired into workspace
operations or admitted as authority for deletion.

## Deliberate differences from Git

- Comparisons hash raw worktree bytes when stat information cannot establish a
  match. No attributes, filters, `autocrlf`, `eol` or other conversion runs; a
  file Git calls clean after conversion can appear modified here.
- Untracked enumeration applies no ignore rules; ignored files are included.
  Status reports unmerged paths, intent-to-add paths, gitlinks and paths marked
  assume-unchanged/skip-worktree separately. A hidden path is not examined and
  must not be interpreted as clean. Submodule/nested-repository contents are
  not recursively judged.
- Only repository-local configuration is read (including enabled worktree
  config). User/system config and `GIT_*` environment overrides are ignored.
  `include`/`includeIf` is refused rather than followed, even for an innocent
  include. There is no network fetch or lazy retrieval of missing objects.
- A query is not a locked transaction or an atomic snapshot across concurrent
  repository/worktree changes. Checks and typed refusals do not establish a
  complete concurrency proof or authorize a later destructive operation.

## Platform bounds

Linux has the rooted backend and filesystem integration/hostile tests. Windows
has a rooted backend, but missing stat fields disable the shortcut and require
raw hashing; symlink-content comparison is Unix-only and can refuse on Windows.
The original integration suite is Linux-only. `tests/portable.rs` supplies a
separate Linux/Windows filesystem subset; build/library checks alone do not
execute it or establish reader parity. Git-generated Windows linked worktrees
with exact `commondir = ../..` now resolve through the existing ambient-root
authority after checking their absolute registry shape. The held registry
identity and worktree backlink must match before config or object reads. The
rooted Windows backend still refuses parent-component opens. Native portable
tests cover this generated layout, wrong registry/backlink identities and a
no-follow registry walk; live UNC behavior and broader parity remain unqualified.
macOS's rooted backend is unavailable: operations requiring it refuse with `UnsupportedPlatform`;
macOS runtime qualification remains deferred. Buildability and parser tests on a
target are not filesystem behavior qualification.

## Memory limit: shared managed payload

`Limits::memory` limits simultaneously admitted managed data for one opened
repository, including its retained answers and caches. Its numerical default is
unchanged (2 GiB). Each repository instance has a separate account. Each public
query gets a fresh deadline and work/count limits, while memory admissions use
that repository's existing account. Keeping earlier answers can therefore cause a
later query to return `BudgetMemory`.

The account uses checked atomic admission. A refused admission leaves its counter
unchanged. Individual storage owns its reservation, and storage drops before the
reservation releases its charge. Replacement vectors admit the entire new request
while the old request remains live. Fixed builders never use allocator-reported
excess capacity to grow beyond their admitted request. Existing conservative
estimates, including the index entry estimate, remain in place when they exceed
the corresponding Rust allocation request.

This contract covers reader-managed Vec/String data and logical collection-entry
payloads: repository configuration and location text; pack descriptors, names and
index buffers; inflated objects and pending/reconstructed deltas; commit-parent
storage; parsed tree/index data; query output vectors, paths and strings; traversal
and worker-container payloads. Implementation-specific hash-table buckets/control
bytes and B-tree node overhead are excluded, while the logical key/value payload
is admitted before insertion. Existing entry/depth/file/object limits continue to
bound their respective structures. This is a managed-data contract, not a cap on
all reader heap allocations or process RSS.

### Retained owners and copies

Heap-bearing answers use `Retained<T>`, a private shared owner with immutable
borrowed access. `clone()` aliases the same data and does not charge the payload a
second time. There is no mutable dereference or public storage-extraction method.
The final alias releases its data charge, including when the repository has
already been dropped or the final alias is dropped on another thread. Answer
`Send`/`Sync` properties follow their contained data, and equality compares values
rather than account identity. Configuration clones also share retained storage.

Output admissions belong only to the output's own allocations. Temporary
traversal/index/query admissions are not transferred wholesale into an unrelated
answer or cache. Conservative temporary collection-entry holds can last until the
call ends even if their storage is freed earlier. Existing cache eligibility and
eviction thresholds are unchanged.
A cache hit aliases its admitted data. Clearing or replacing cache entries releases
only cache ownership: a live external/internal alias keeps its own data charge.
Object and parent-cache logical entries have separate admissions from their shared
payloads.

Explicit caller copies are caller-owned memory outside the reader account. For
example, `answer.entries.clone()` or `(*answer).clone()` requests a separate copy
of borrowed data; formatting a value into a caller's String also uses the caller's
memory. These operations do not detach or mutate the reader's original storage.
Standalone DTO construction and input selectors likewise belong to the caller.
`Config::get_all`/`subsections` and ref shortening borrow their existing data;
`ConfigEntry::full_key` returns a borrowed display value. Allocating repository
convenience answers such as remotes, branch configuration and changed-path
collections are fallible retained results.

### Deliberate exclusions

- Backend-owned directory listings, directory/root-handle internals and
  link-target buffers are outside this account. In particular, the backend
  materializes directory names before the reader receives them. Existing listing
  count limits do not turn those buffers into memory-admitted reader storage.
- Allocation-account/reference control blocks, allocator rounding, bookkeeping,
  fragmentation, OS resources, thread-runtime allocations and thread stacks are
  excluded. Control-block costs are fixed per owner/account, but their total is
  not bounded by this managed-payload limit when callers retain arbitrarily many
  handles, including empty answers.
- Error values use bounded inline detail and have no retained heap payload.
  Emergency memory and collision refusals use static messages. Temporary dynamic
  diagnostic formatting, including backend error formatting, is outside the
  managed-data account. Caller formatting/copying and unrelated process memory
  are also excluded.

These exclusions are part of the API's stated scope. Success does not prove that
all allocations or RSS stayed below `Limits::memory`, does not establish an atomic
repository snapshot, and does not authorize a later destructive operation.

### Allocation and lifetime checks

File reads preserve the original admission through consumers and pack-index
retention. Growth uses a one-byte stack probe and admits old plus replacement
storage. Pack/loose decoding separately admits compressed input, fixed output and
decoder workspace before allocating them. Delta reconstruction keeps base,
remaining deltas and new output admitted while they overlap. Tree traversal fully
validates each immutable object before visiting its entries, then decodes their
framing from the same charged object bytes using an offset cursor. It allocates no
entry records or copied entry names. Stored trees are still validated even when
comparison output omits a matching subtree. Reduced allocation can allow queries
that formerly exhausted memory; resource-error precedence is not a stable API.

Each packed entry now reads a bounded 1 KiB local probe, clipped at the captured
pack-file extent. Header parsing still sees at most its original 64 bytes. The
decoder uses probe bytes only when the actual successfully read prefix covers
the entire original size-capped compressed-input request after that header.
Otherwise it performs the complete original payload read. There is no partial
decode/retry or cross-entry probe cache. Output and decoder workspace stay fresh;
the original conservative input admission remains even when a probe hit avoids
both the second read and transient input Vec allocation.

The probe uses fixed local stack storage rather than managed heap payload. Its
array is 1,024 bytes versus the former 64-byte header array; this describes the
bounded design, not measured compiler/ABI stack-frame usage or RSS. Prefetch reads
more bytes and observes payload/I/O failures earlier. During concurrent pack
mutation it can observe different bytes or refusals; no atomic snapshot or new
pack-integrity guarantee is claimed. Actual valid length, the original inflater
input cap/trailer exclusion, checked object identity and all delta checks remain.

Parallel scans retain their container admissions until all started workers are
joined, including spawn failure and panic. Explicit thread settings remain bounded
by nonempty scan chunks; the automatic choice and serial threshold are unchanged.

For large `status` scans with more than one selected execution slot, staged
validation runs on the caller while at most one fewer work-tree workers scan the
index. Single-slot and small scans remain sequential; other scan APIs keep their
existing worker plan. Every started worker is joined before any result is returned,
including a staged refusal or panic. Staged errors take priority over scan
preparation/spawn errors and then scan errors in index-chunk order. Partial scan
preparation is released before staged validation is attempted on that failure path.
The same deadline and managed-data account cover both branches. Their overlap
increases simultaneous memory use, observes the work tree earlier, and can change
resource refusals. A staged refusal may wait for already-started workers to join;
deadline checks do not guarantee interruptible filesystem I/O. Full stored-tree
validation remains required for success, and no atomic repository snapshot is claimed.

Ownership tests cover exact/one-short admission, failed reservations, repeated
calls, aggregate held answers, alias retention, final cross-thread drop,
repository-independent accounts and storage-first cleanup. Allocator observations
and native platform qualification remain separate evidence; counter tests alone
do not qualify the excluded storage or process memory.

## Performance measurements

Staged comparison merges the validated HEAD tree walk directly with the sorted
index, copying only changed output paths. It does not construct synthetic tree
IDs or an auxiliary directory-ID table. Every stored tree still undergoes object
hash and structural validation, including empty subtrees and descendants reached
after the last index entry. The vector merge and synthetic-tree helper tests are
reference checks; synthetic-tree hashing is no longer a production operation.

The Linux corpus benchmark requires clean tracked content and validates every
timed answer. Its existing target compares reader **status-only** time with Git
status, using the best of five interleaved samples; reader open and total times
are printed separately. Git subprocesses discard inherited repository/config
environment overrides while preserving explicit test-runner settings. HEAD,
index bytes and tracked paths must match before and after sampling.

`CKPT_GITREAD_PERF_ASSERT=1` requires Git, the corpus and a release build, then
enforces the existing three-times-Git target. Ordinary debug/diagnostic test
success is not performance qualification. `CKPT_GITREAD_PERF_COLD=1` requests
advisory cache eviction; it does not prove physical cold storage reads. Record
the exact source/binary, host load and raw samples when reporting a result.

## Refusals and validation

`Reason` in `src/error.rs` is the authoritative list of typed refusals. Budget
failures include `BudgetMemory`, `BudgetTime`, and `BudgetCount`; unsupported
paths and formats and corrupt input have separate reasons. Public methods return
`Result<_, CannotTell>` rather than silently returning an incomplete answer.

Unsupported repository shapes include split/sparse index, SHA-256, reftable,
partial clone/promisor packs, unknown repository extensions/format versions,
bare repositories, alternate object databases, replace refs and grafts.
Shallow repositories can answer status questions but refuse history walks.
Invalid refs/config/index/objects, unresolved missing objects, suspicious
filesystem layouts, include directives, delta cycles/depth and exhausted limits
also refuse. A caller must preserve the typed failure and must not substitute
an empty/clean result. `Status::hidden` and `gitlinks` describe deliberately
unexamined paths even on a successful query.

Unit tests cover exact budget boundaries, rejection without counter mutation,
release/unwind, concurrent admissions, tree order, wide/deep paths and retained
result lifetime. Integration tests compare reader results with Git and ensure
unchanged output does not bypass stored-tree validation. Those checks cover their
stated properties; they do not extend the managed-payload contract to its exclusions.
