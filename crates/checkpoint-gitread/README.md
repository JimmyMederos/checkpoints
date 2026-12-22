# checkpoint-gitread

An in-process, read-only Git repository reader. `checkpoint-workspace` uses it in
production:

- `ws new` and the recycle resolve a revision, read the commit's tree and import
  its blobs (`GitRepo::open_following_alternates`, `resolve_commit`,
  `commit_tree`, `visit_tree`, `read_blob`, `location`);
- a save records the `HEAD` commit as an optional annotation (`GitRepo::head`);
- `ws new` and `ws verify` hash files as Git blobs (`hash_object`,
  `ObjectHasher`, `sha1`).

It does not read the index, reflogs or the work tree, and walks no history: the
callers that need a status or an unpushed-work answer run `git`.

Repository configuration is data, never an instruction to execute a program.
Unsupported, inconsistent, or over-budget reads return a typed `CannotTell`, never
a partial answer; a refusal is not evidence that data is disposable.

## Guarantees and scope

The reader has no process-launch API. It does not run Git, hooks, filters,
credential helpers, aliases or submodules. Opens are read-only and no-follow
through held `checkpoint-fs` directory handles: it takes no Git locks, creates no
files and repairs nothing. The ambient-path opens are the ones Git itself redirects
by path: an absolute `gitdir:` or `commondir`, both checked against directory
identity, and the absolute stores `objects/info/alternates` names, which only
`open_following_alternates` reads. Tests run a trusted Git to build and compare
fixtures; that is separate from the reader.

It reads SHA-1 repositories with loose and packed refs, loose objects, version 2/3
packs (pack-index v2, offset and reference deltas), local config and verified
linked-worktree registrations.

Every returned object is checked against its SHA-1 id, and pack-index checksums are
verified. A pack's trailer is compared with the checksum in its index; **the whole
pack is not rehashed**, unused objects are not scrubbed, and packed delta bases are
not each hashed on their own. Hashing uses `sha1dc` 0.1.5, which detects the known
SHA-1 collision attacks; a detected one is `gitread/hash-collision` before any
digest is used, with no other backend tried. That does not restore general SHA-1
collision resistance. `sha1-checked` is a dev-only comparison oracle. See
[the dependency record](../../docs/DEPENDENCY_POLICY.md) and H104/H105 in
[HAZARDS](../../docs/HAZARDS.md), both still open for deletion decisions.

Deliberate differences from Git:

- Only repository-local configuration is read (with the worktree config, when
  enabled). User and system config and `GIT_*` variables are ignored.
  `include`/`includeIf` is refused, not followed.
- Blobs are returned as stored: no attributes, filters or line-ending conversion.
- There is no network fetch and no lazy retrieval of missing objects.
- A call is not an atomic snapshot of a repository that is changing.

## Refusals

`Reason` in `src/error.rs` is the list. It covers SHA-256, reftable, partial clones
and promisor packs, unknown repository extensions and format versions, bare
repositories, replace refs, grafts, alternates (unless followed), includes, corrupt
or missing objects, links and special files inside `.git`, delta cycles and depth,
and exhausted limits. Match on `Reason`; the detail text is bounded to 112 bytes and
may be truncated.

## Platforms

Linux runs every test. Windows runs `tests/portable.rs` and the unit tests; its
linked worktrees with `commondir = ../..` resolve through the absolute registry
path, with the same identity checks. Where the rooted backend is unavailable every
call that needs it is `UnsupportedPlatform`.

## Limits

`Limits::time` is a fresh deadline for each public call. `Limits::memory` (default
2 GiB) limits what one opened repository holds at once: file and object bytes,
deltas, decoder workspace, trees, refs, config text while it opens, the object cache
and answers the caller still keeps. Each allocation is admitted before it is made
and released after its storage is dropped, so holding answers can make a later call
refuse with `BudgetMemory`.

It is not a cap on the heap or on RSS. Directory listings and handles inside
`checkpoint-fs`, hash-table and B-tree overhead, allocator rounding, stacks and the
text of an error while it is being formatted are not counted. Bytes returned as a
plain `Vec` (`read_blob`, `TreeRow`) belong to the caller and are not counted either.

`head()` returns `Retained<Head>`: cloning it shares the same storage, and the last
clone releases the charge, even after the repository has been dropped or on another
thread.
