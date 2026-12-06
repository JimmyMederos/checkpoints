# GC compatibility before recovery

A consented GC call must validate the store configuration, explicit project
assertion and GC retention settings under its mutation lock **before reading
pending receipts or republishing stranded content**. The later mark-time
configuration check remains in place. Preview never performs pending recovery.

This ordering protects the current collector. It is not a broker migration,
new store format, or a mechanism for upgrading an already installed binary.

## Finding and current boundary

At baseline `821953077bd0a2fc199daa8095c235a144b8e375`, consented
`checkpoint_store::garbage_collect` called `pending_runs` and
`recover_pending_transitions` before configuration/project validation and both
retention accessors. Recovery validates stranded object content, then publishes
absent canonical records, blobs and packs. It does **not** blindly replay an
old deletion list. Nevertheless, publication before refusal is a store change
that an unsupported format, foreign-project request or invalid configuration
should not authorize.

The CLI initially decodes configuration and checks an explicit `--project` in
`resolve_store`, then calls this public library function. That initial check
is unlocked and followed by another authority acquisition. Direct library users
bypass it, and a configuration can change before the library obtains its lock.
Therefore the CLI check cannot be the collector's compatibility boundary.

The current order is:

1. Acquire the rooted store authority and mutation lock; revalidate the binding.
2. Decode and validate configuration/schema, check the explicit project, and
   parse both GC retention settings.
3. Interpret pending receipts and recover validated stranded content.
4. Plan rescue-head closures, perform the fresh mark with its existing
   revalidation, and proceed through the existing receipt/sweep protocol.

The lock protocol still performs housekeeping before step 2, including creating
its persistent empty guard when needed and acquiring/releasing the lock record.
This is not a claim of zero I/O or no change to every filesystem attribute.
It prevents recovery publications and GC receipt/head/content effects before
these refusals. The boundary assumes cooperating mutations use the store lock;
it is not protection against an arbitrary process rewriting configuration after
validation while ignoring that lock.

## Regression evidence and scope

The shared test fixture copies the committed conformance store, sets supported
schema 2, and strands its live tip record, a valid blob and a valid pack in a
pending run. All three canonical names are absent. Its normal empty lock guard
and temporary directory already exist. The oracle compares every preexisting
path and byte, and permits at most one newly added empty lock-release marker
whose exact filename shape names the actual library/CLI child PID. Preview
permits no addition. No temporary directory or preexisting marker is excluded;
oracle controls reject nonempty, misplaced, extra or changed entries.

Library coverage includes preview and consented calls for unsupported schema,
tampered/malformed/missing configuration, foreign project, invalid rescue limit
and invalid rescue age. A malformed pending receipt must not preempt unsupported
schema refusal. Supported consented recovery must restore all three canonical
objects, preserve transition bytes and close the pending run. A supported
preview cannot mark this incomplete store and must leave recovery pending.

Compiled CLI coverage exercises the same store fixtures without a retired JS
oracle. Its existing early error for a missing configuration is retained. The
post-open tests wait for the existing `gc:authority-opened-before-lock` engagement
signal, change a previously valid configuration, and release the child. These
prove the library's under-lock check rather than merely the CLI's initial check.
A signal is required; elapsed sleep alone does not establish the interleaving.

The tests-only baseline `187979f7` kept production code byte-identical to
`82195307`. Its ten library tests reported two passing supported controls and
eight expected failures: seven canonical-absence assertions caught a republished
record before refusal; the remaining failure received `json/malformed` from the
pending receipt instead of `store/unknown-schema-major`. This is a bounded
fixture reproduction of premature publication, not a data-loss report.

## Why old collectors still block migration

The audit found one public collector entry point, re-exported by
`checkpoint-store`, plus the CLI adapter described above. Recovery is private
to the GC module and has one call site. Historical pre-pack source
`12647d728dd31336d7ce0d766cb69ef3c6881cd4` also recovered before validating its
supported store schema. Reordering current code cannot repair those binaries.

Legacy `pending_runs` scans qualifying directories immediately below `gc/`.
A version-looking run name is still an accepted plain identifier. It reads
`decisions.jsonl` as JSON objects and accepts recovery rows by `verdict`, `kind`
and `id`; adding a new `record_type` or version field does not prevent that
interpretation. Pack rows similarly use the `pack` field without a receipt
version gate. A readable `done.json` makes a run appear finished regardless of
its contents. These are observations of the existing reader, not suggested
encodings for a new format.

Current configuration supports store majors 1 and 2 and intentionally tolerates
unknown optional keys. Consequently an optional broker feature flag cannot
exclude older collectors. A new unsupported major makes them eventually refuse,
but recovery-before-validation in already installed versions can still act first.
No new schema major is allocated here.

A future migration must demonstrate all of the following before use:

- Legacy operations are quiescent and cannot straddle conversion; merely
  validating a new config after taking a lock does not patch an old process.
- Existing legacy pending transitions are settled under a supported protocol
  before conversion; ambiguous or unreadable recovery state blocks migration.
- New receipt/transition storage is outside legacy readers' recognized scanning
  namespaces, with witnesses against the relevant old entry points. Additional
  fields and versioned run-name prefixes alone do not establish isolation.
- Broker pins, old/new GC, head changes, repair, upgrade and downgrade behavior
  preserve the intended recovery closure, including broker unavailability.

These are still open design and qualification requirements. No migration or
broker is on main: the broker proposal, its prototype, the legacy migration
witnesses' write-up and the in-memory migration model are archived at tag
`archive/prototypes-2026-11-02` in the private archive. The legacy receipt-scanning regression tests stay
(`checkpoint-store` and `checkpoint-cli` `tests/gc_namespace.rs`), and current
GC still refuses a store that carries a broker pin marker or registry
(`checkpoint-store/tests/broker_pin_admission.rs`).
