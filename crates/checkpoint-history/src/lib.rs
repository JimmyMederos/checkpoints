//! Read-only Rust nucleus of the frozen checkpoint-engine history and graph
//! read side (Lane F of the Rust rebuild).
//!
//! Provenance: ported from `packages/checkpoint-engine/src/` — frozen
//! StateEngine baseline `559c757e0db1f4dda058801c3c934baad8c72ea2`,
//! Checkpoints commit `66f99a0caf12c893c25f5445eecf63865702c79d`, package
//! tree `9005218a7c0f6a4964bfa07389c97477eaab1f42` (verified: HEAD's package
//! tree is byte-identical). Sources: `records.mjs`, `heads.mjs`, `journal.mjs`,
//! `journal-horizon.mjs`, `history-window`, `graph.mjs` + `budget.mjs`,
//! `reachability.mjs`, `lanes.mjs` (read half), and the read-only sliver of
//! `store.mjs` (`log`, `roots`, `reachableObjects`, `totalBytes`). The module
//! layout here is by DOMAIN AUTHORITY, not by JS file: [`records`] owns the
//! `records/` shard scan and walks, [`heads`] the `heads/` raw reads,
//! [`journal`] the log scan and undo/redo algebra, [`window`] and
//! [`horizon`] the two age policies, [`graph`] every DAG walk (`readGraph`,
//! the budget ladder, `divergence`, `find_fork_point`), [`reachability`] the
//! roots and mark walk, [`lanes`] the lane registry and manifest decode, and
//! [`store`] the facade. The JS-runtime behaviors the ported algorithms need
//! (UTF-16 ordering, ICU-root collation, strict-ISO `Date.parse`, `String()`
//! coercion, truthiness, `Math.round`) live in the crate-private `text` and
//! `js` shims — they are implementation, not API.
//!
//! ## Semantics discipline
//!
//! - The canonical digest/id, `JSON.stringify` byte law, and ordered-key
//!   law come from `checkpoint-format` (Lane D); this crate reuses them.
//! - JS `Map` key identity is reproduced as *canonical-text* identity
//!   (crate-private `js::js_map_key`): for strings and numbers this is
//!   exactly JS SameValueZero. For object/array keys (unreached by the
//!   engine, which maps string ids, serial numbers, and node objects only)
//!   two structurally equal but distinct JS objects would be distinct Map
//!   keys while this port folds them — a divergence that cannot be observed
//!   through any engine read path.
//! - `String.prototype.localeCompare` is approximated by an ASCII-exact
//!   ICU-root-collation ladder (crate-private `text::locale_compare_ascii`);
//!   the head name registers are ASCII, so ordering is exact on the
//!   reachable corpus and pinned against Node for edge cases in the oracle
//!   tests.
//! - `Date.parse` is implemented as the strict ISO 8601 subset only
//!   (crate-private `text::parse_iso_ms`); unparseable timestamps classify
//!   as *undated*, matching `Number.isNaN(new Date(x).getTime())`.
//! - Node errno spellings (`ENOENT`, `EACCES`, ...) come from
//!   `checkpoint-format`'s one `os_code` mapping. Read refusal codes keep
//!   the JS `<lane>/<surface>` spelling throughout.
//!
//! ## Scope exclusions (per CONDUCTOR-PLAN and INTERFACES)
//!
//! - All mutation (`mint`, `writeHead`, `appendEntry`, CAS `store`) is out
//!   of scope; nothing under this crate writes to a store.
//! - `GRAPH_READ_CONCURRENCY` is retained as a named constant but reads are
//!   performed synchronously in fence order — the JS `Promise` pool cannot
//!   reorder results, so the observable output is identical.
//! - CAS reads are `checkpoint-cas`'s [`checkpoint_cas::BlobReader`]
//!   (Lane E): bounded reads, symlink refusal, rehash-on-read, and the
//!   read-only no-quarantine divergence are owned and documented there
//!   (`cas/corrupt-object` says `not quarantined (read-only nucleus)` where
//!   the JS says `quarantined`; code and detail stay byte-exact). The
//!   cannot-tell errno spellings survive the swap: `cas/object-unreadable`
//!   carries the Node spelling in `detail.code`, and the reachability walk
//!   reads it back out exactly as the JS reads `error.code` off the raw OS
//!   error.
//! - COMPAT NOTE (doctrine: accidental JS defects are not ported): a
//!   descriptor with NO `hash` key fails `cas/bad-hash` with the JS
//!   `String(undefined)` spelling `not a sha256 hex address: undefined`
//!   (Lane E's corrected behavior); the pre-swap local adapter coerced the
//!   missing key to null and said `null`. Unreachable through
//!   `read_manifest`, which always sets the key; regression-pinned in
//!   `tests/store_behavior.rs`.
//! - Budget sizes are taken as integers; a fractional `budgetBytes`
//!   (absurd in practice) is outside the ported model.

#![forbid(unsafe_code)]

pub mod error;
pub mod graph;
pub mod head_storage;
pub mod heads;
pub mod horizon;
pub mod journal;
mod js;
pub mod lanes;
pub mod provenance;
pub mod reachability;
pub mod records;
pub mod store;
pub mod store_fs;
mod text;
pub mod window;

pub use error::{integrity_error, os_code, refusal, Error};
pub use graph::{
    divergence, find_fork_point, read_graph, Divergence, ForkRelationship, GraphDetail, NodeState,
    Rung, CORRECTION_LIMIT, DEFAULT_GRAPH_BUDGET_BYTES, DIVERGENCE_LIMIT, FORK_WALK_LIMIT,
    GRAPH_READ_CONCURRENCY,
};
pub use head_storage::{head_storage, HeadStorage};
pub use heads::{name_is_current, CurrentHead, HeadStoreReader};
pub use horizon::{
    classify_journal_entry, offered_seqs, render_journal_horizon, JournalHorizon, KeptClass,
    JOURNAL_HORIZON_MS,
};
pub use journal::{
    assert_reversible, describe_entry, human_age, HistoryView, JournalReader, JournalRow,
    JournalScan, JOURNAL_FILE, JOURNAL_LINE_BUDGET,
};
pub use lanes::{
    decode_lane_payload, lane_blob_refs, normalize_scope_selectors, plan_restore, read_manifest,
    ExclusionReason, Lane, LaneCapabilities, LaneRegistryReader, NoticeLevel, PlanApply,
    PlanExcluded, PlanNotice, PlanRestore, ENV_CODEC_VERSION, ENV_LANE, FILES_CODEC_VERSION,
    FILES_LANE, STATE_CODEC_VERSION, STATE_LANE,
};
pub use provenance::capture_provenance;
pub use reachability::{
    collect_roots, reachable_objects, total_bytes, CollectedRoots, ObjectKind, ReachableObject,
    ReachableSet, Root, RootKind, WalkOutcome, WalkStores, JOURNAL_SNAPSHOT_KEYS,
};
pub use records::{
    assert_acyclic_chain, EntryState, ReadEntry, RecordStoreReader, TraverseResult, TRAVERSE_LIMIT,
};
pub use store::{Resolution, ResolutionKind, StoreReader};
pub use store_fs::StoreFs;
pub use window::{
    apply_hide_window, classify_age, render_hide_window, AgeVerdict, WindowReceipt,
    HISTORY_HIDE_WINDOW_MS,
};

// Re-exported so consumers (the CLI's config read) can name the role budgets
// and the operator override policy without a direct checkpoint-fs dependency
// edge.
pub use checkpoint_fs::budget::BudgetPolicy;
pub use checkpoint_fs::ByteBudget;
