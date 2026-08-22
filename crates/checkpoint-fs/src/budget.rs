//! Role-specific byte budgets (FS-THREAT-MODEL §8) — CALIBRATED, with an
//! explicit operator override path (F-6, threat-model Q2).
//!
//! The law: the FILES 256 MiB per-file capture ceiling is NOT imposed on
//! every object; reads stream under a caller-selected role budget and a
//! breach is a typed refusal naming path/role/limit (B1), never silent
//! truncation. Budgets are a threat-model bound on HOSTILE stores, not a
//! format limit: the frozen JS engine slurps every one of these members
//! whole (`JSON.parse(await readFile(...))` — `src/store.mjs:1339`,
//! `src/records.mjs:200`, `src/heads.mjs:100,124,183`,
//! `src/journal.mjs:63-70`, `src/store.mjs:436`), so a store JS reads fine
//! must never become unrecoverable for exceeding a Rust default. That is the
//! F-6 resolution (GATE1.md correction 3): each role is calibrated from the
//! conformance corpus maximum with a stated headroom factor, and an operator
//! can raise one NAMED role through [`BudgetPolicy`] — never disable the
//! budget system wholesale. Streaming is deliberately NOT the answer for
//! these roles: records and store.json are parsed whole by JS itself, so a
//! streaming Rust reader would buy nothing over a calibrated bounded slurp.
//!
//! Calibration evidence (2026-08-21, this branch):
//!
//! - Corpus maxima across `checkpoint-conformance/fixtures/*` (14 stores):
//!   store.json 806 B, record 737 B, head 406 B, current-head 55 B, journal
//!   line 925 B, restore-intent absent from the corpus.
//! - Journal aggregate maxima across the same corpus (seventh-audit seam 2):
//!   journal file 10171 B / 12 rows (`history-window`); the retained parsed
//!   rows and the reconstruction republish payload are both bounded by the
//!   file's intact-line bytes, so all three aggregate roles calibrate off
//!   the same maximum.
//! - Operation-wide traversal maxima across the same corpus (the recover
//!   record walk, sixth-audit BLOCKER 2): 13 directories visited, 24
//!   entries examined, 12 records accepted, 5610 B cumulative record bytes
//!   (all `history-window`).
//! - JS oracle probe (frozen `packages/checkpoint-engine`, tree 9005218a):
//!   records of 2/16/64/256 MiB, a 32 MiB store.json and 32 MiB journal
//!   lines, all with recomputed integrity, verify `intact` under the
//!   engine's own `verifyStore` — there is no implicit JS limit short of
//!   memory (V8's string ceiling).
//!
//! Derivation rule: `corpus_max × 4096`, rounded up to the next power of
//! two, unless the member's own content model argues a different bound
//! (restore-intent, journal-line — see each role).

use std::collections::BTreeMap;

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

/// A byte budget for one read role. `role` is the stable name carried in
/// `fs/budget-exceeded` detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteBudget {
    pub role: &'static str,
    pub bytes: u64,
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// The environment variable carrying operator budget overrides:
/// `CHECKPOINT_RS_BUDGET_OVERRIDES="record=16MiB,store-config=8MiB"`.
pub const BUDGET_OVERRIDES_ENV: &str = "CHECKPOINT_RS_BUDGET_OVERRIDES";

/// The sentence every budget refusal should end with, so an operator staring
/// at a valid-but-oversized historical store learns the exact way through
/// (F-6: the refusal must name the override path). Salvage and recover also
/// accept `--budget <role>=<bytes>`; all surfaces parse the same spec.
pub fn override_hint(role: &str) -> String {
    format!(
        "to admit this member, raise the '{role}' budget explicitly: \
         {BUDGET_OVERRIDES_ENV}=\"{role}=<bytes>\" \
         (checkpoint-salvage and checkpoint-recover also accept --budget {role}=<bytes>); \
         an override raises one named role, it never disables the budget system"
    )
}

impl ByteBudget {
    /// `store.json` — 4 MiB CALIBRATED (corpus max 806 B × 4096 ≈ 3.15 MiB,
    /// next power of two). The config carries the lane registry, settings
    /// (env-key KDF block) and ids — no bulk user data — so 4 MiB is ~5000×
    /// any observed store. JS reads it whole (`src/store.mjs:1339`); the
    /// probe verified a 32 MiB config intact, and anything past 4 MiB is
    /// admitted by explicit operator override, never by default.
    pub const STORE_CONFIG: ByteBudget = ByteBudget {
        role: "store-config",
        bytes: 4 * MIB,
    };
    /// `current-head.json` — 256 KiB CALIBRATED (corpus max 55 B × 4096 =
    /// 220 KiB, next power of two). The file is `{name, updated_at}`.
    pub const CURRENT_HEAD: ByteBudget = ByteBudget {
        role: "current-head",
        bytes: 256 * KIB,
    };
    /// A head file — 2 MiB CALIBRATED (corpus max 406 B × 4096 ≈ 1.62 MiB,
    /// next power of two). Heads carry 7–9 small fields (name, ids,
    /// timestamps, a move reason); there is no bulk-content path.
    pub const HEAD: ByteBudget = ByteBudget {
        role: "head",
        bytes: 2 * MIB,
    };
    /// A record file — 4 MiB CALIBRATED (corpus max 737 B × 4096 ≈ 2.9 MiB,
    /// next power of two). The lanes map holds `{codec_version,
    /// manifest_hash}` references only — bulk content lives in CAS blobs
    /// under the streaming `files-content`/`cas-object` reads — so a record
    /// scales with lane count, not with project content; 4 MiB is ~25000
    /// lane entries. The JS probe verified 2/16/64/256 MiB records intact;
    /// past 4 MiB is operator-override territory.
    pub const RECORD: ByteBudget = ByteBudget {
        role: "record",
        bytes: 4 * MIB,
    };
    /// `restore/restore-intent.json` — 64 MiB CALIBRATED. The intent embeds
    /// the FULL path lists of the restore plan (`planned_deletes`,
    /// `planned_writes`, `src/files-restore.mjs:966-982`), so it scales with
    /// the project tree, not with a fixed schema: 64 MiB ≈ 10⁶ paths at
    /// ~60 B each. Absent from the corpus (no fixture carries one).
    pub const RESTORE_INTENT: ByteBudget = ByteBudget {
        role: "restore-intent",
        bytes: 64 * MIB,
    };
    /// One journal line — 16 MiB CALIBRATED, journal streamed per line
    /// (rows embed full before/after head-state snapshots, so a line scales
    /// with head count, `src/store.mjs:843-849`; corpus max line 925 B).
    /// JS reads the whole FILE and splits it (`src/journal.mjs:63-70`) — the
    /// per-line bound is Rust-side hardening JS does not have; the probe
    /// verified 32 MiB lines intact, so an oversized line is admitted by
    /// operator override.
    pub const JOURNAL_LINE: ByteBudget = ByteBudget {
        role: "journal-line",
        bytes: 16 * MIB,
    };
    /// The whole journal stream — 64 MiB CALIBRATED (seventh-audit seam 2;
    /// corpus max 10171 B × 4096 ≈ 39.7 MiB, next power of two). A per-line
    /// bound alone is defeated by millions of small valid rows; this is the
    /// total-bytes cap the stream stops at.
    pub const JOURNAL_BYTES: ByteBudget = ByteBudget {
        role: "journal-bytes",
        bytes: 64 * MIB,
    };
    /// Journal ROWS in one scan — 64 Ki ROWS CALIBRATED (the `bytes` field
    /// carries a row COUNT for this role). Corpus max 12 rows
    /// (`history-window`) × 4096 = 49152, next power of two = 65536.
    pub const JOURNAL_ROWS: ByteBudget = ByteBudget {
        role: "journal-rows",
        bytes: 64 * KIB,
    };
    /// Retained parsed journal rows — 64 MiB CALIBRATED (corpus max intact
    /// line bytes ≈ the 10171 B file × 4096 ≈ 39.7 MiB, next power of two;
    /// measured by source-line bytes, the honest proxy for the parsed
    /// `JsonValue` retention). Rows past the cap are COUNTED but not
    /// retained — the scan stays honest about the total, the root walk
    /// reports the truncation rather than silently rooting on a subset.
    pub const JOURNAL_ROW_BYTES: ByteBudget = ByteBudget {
        role: "journal-row-bytes",
        bytes: 64 * MIB,
    };
    /// The reconstruction republish payload — 64 MiB CALIBRATED (same
    /// derivation: the payload is exactly the intact lines, so it cannot
    /// exceed the file; the cap is the buffer held between witness
    /// verification and the durable write).
    pub const JOURNAL_WITNESS_BYTES: ByteBudget = ByteBudget {
        role: "journal-witness-bytes",
        bytes: 64 * MIB,
    };
    /// ENV/STATE manifest blob — 16 MiB CALIBRATED (manifests enumerate
    /// entries; 16 MiB is ~10⁵ entries of name+hash rows).
    pub const ENV_STATE_MANIFEST: ByteBudget = ByteBudget {
        role: "env-state-manifest",
        bytes: 16 * MIB,
    };
    /// FILES manifest blob — 256 MiB, lane-governed: aligned with the
    /// shipped FILES per-file capture ceiling below (a manifest enumerating
    /// capturable files cannot outgrow the capture law's own scale).
    pub const FILES_MANIFEST: ByteBudget = ByteBudget {
        role: "files-manifest",
        bytes: 256 * MIB,
    };
    /// FILES content entry — 256 MiB, measured from the open handle.
    /// SHIPPED LAW, format-locked (`MAX_CAPTURE_FILE_BYTES`,
    /// `src/files-lane.mjs:60,427-434`).
    pub const FILES_CONTENT: ByteBudget = ByteBudget {
        role: "files-content",
        bytes: 256 * MIB,
    };
    /// One directory enumeration — 64 Ki ENTRIES CALIBRATED (the `bytes`
    /// field carries an entry COUNT for this role: the bound is on
    /// readdir cardinality, not file size). Corpus maximum across
    /// `checkpoint-conformance/fixtures/*` (14 stores, 2026-08-21): 12
    /// entries in a single directory (`history-window/records`); 12 × 4096
    /// = 49152, next power of two = 65536. Sharded layouts spread members
    /// across 256 shard dirs, so 64 Ki entries in ONE directory is
    /// ~5400× any observed store and covers a 16M-record store at uniform
    /// distribution. JS `readdir` slurps the whole listing; a directory
    /// past the bound is admitted by explicit operator override, never by
    /// default.
    pub const DIR_ENTRIES: ByteBudget = ByteBudget {
        role: "dir-entries",
        bytes: 64 * KIB,
    };
    /// Directories visited by ONE operation-wide traversal (the recover
    /// record walk) — 64 Ki DIRECTORIES CALIBRATED (the `bytes` field
    /// carries a COUNT for the walk roles). Sixth-audit BLOCKER 2: the
    /// bound is on the WHOLE operation, not per directory — a hostile store
    /// cannot defeat a per-directory bound by sharding. Corpus maximum
    /// across `checkpoint-conformance/fixtures/*` (14 stores, 2026-08-21):
    /// 13 directories visited (`history-window`); 13 × 4096 = 53248, next
    /// power of two = 65536.
    pub const WALK_DIRS: ByteBudget = ByteBudget {
        role: "walk-dirs",
        bytes: 64 * KIB,
    };
    /// Entries examined by ONE operation-wide traversal — 128 Ki ENTRIES
    /// CALIBRATED (count). Corpus maximum: 24 entries examined
    /// (`history-window`); 24 × 4096 = 98304, next power of two = 131072.
    pub const WALK_ENTRIES: ByteBudget = ByteBudget {
        role: "walk-entries",
        bytes: 128 * KIB,
    };
    /// Records accepted by ONE operation-wide traversal — 64 Ki RECORDS
    /// CALIBRATED (count). Corpus maximum: 12 records (`history-window`);
    /// 12 × 4096 = 49152, next power of two = 65536. A store past the bound
    /// is admitted by explicit operator override, never by default.
    pub const WALK_RECORDS: ByteBudget = ByteBudget {
        role: "walk-records",
        bytes: 64 * KIB,
    };
    /// Cumulative retained record bytes across ONE operation-wide
    /// traversal — 32 MiB CALIBRATED (a genuine BYTE bound: the total the
    /// walk holds in memory at once). Corpus maximum: 5610 B total
    /// (`history-window`); 5610 × 4096 ≈ 21.9 MiB, next power of two =
    /// 32 MiB. Each record individually stays under the `record` role; this
    /// bounds the AGGREGATE.
    pub const WALK_RECORD_BYTES: ByteBudget = ByteBudget {
        role: "walk-record-bytes",
        bytes: 32 * MIB,
    };

    /// An explicit custom-lane/provider budget (§8: "budget declared at lane
    /// registration"; the registration API shape is threat-model Q2).
    pub const fn custom(role: &'static str, bytes: u64) -> ByteBudget {
        ByteBudget { role, bytes }
    }

    /// Every role [`BudgetPolicy::parse`] accepts. Custom lane-registered
    /// budgets are not reachable through the operator override surface yet
    /// (threat-model Q2); `cas-object` is the salvage blob-read role
    /// (mirrors the engine's CAS read ceiling); `dir-entries` bounds
    /// directory enumeration cardinality (its `bytes` is an entry count);
    /// the `walk-*` roles bound ONE operation-wide traversal (counts for
    /// `walk-dirs`/`walk-entries`/`walk-records`, cumulative bytes for
    /// `walk-record-bytes`); the `journal-*` roles bound one journal scan
    /// (total stream bytes, row COUNT, retained parsed-row bytes, and the
    /// reconstruction republish payload).
    pub const POLICY_ROLES: [&'static str; 19] = [
        "store-config",
        "current-head",
        "head",
        "record",
        "restore-intent",
        "journal-line",
        "journal-bytes",
        "journal-rows",
        "journal-row-bytes",
        "journal-witness-bytes",
        "env-state-manifest",
        "files-manifest",
        "files-content",
        "cas-object",
        "dir-entries",
        "walk-dirs",
        "walk-entries",
        "walk-records",
        "walk-record-bytes",
    ];
}

/// Per-role operator budget overrides (F-6). A policy RAISES named role
/// budgets above their calibrated defaults; it can never lower one and
/// never disables the budget system — every read still streams under a
/// finite typed bound.
///
/// Two operator surfaces parse the same spec (`role=bytes`, comma-separated,
/// with optional `KiB`/`MiB`/`GiB` suffixes): the
/// `CHECKPOINT_RS_BUDGET_OVERRIDES` environment variable ([`Self::from_env`])
/// and checkpoint-salvage's repeatable `--budget` flag.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BudgetPolicy {
    /// role name → raised ceiling. Only values ABOVE the role's calibrated
    /// default take effect (`apply` is raise-only).
    overrides: BTreeMap<String, u64>,
}

impl BudgetPolicy {
    /// The empty policy: calibrated defaults everywhere.
    pub fn new() -> BudgetPolicy {
        BudgetPolicy::default()
    }

    /// Builder: raise one named role to `bytes`.
    pub fn with_override(mut self, role: &str, bytes: u64) -> BudgetPolicy {
        self.overrides.insert(role.to_string(), bytes);
        self
    }

    /// The raised ceiling for `role`, when the operator named it.
    pub fn override_for(&self, role: &str) -> Option<u64> {
        self.overrides.get(role).copied()
    }

    /// True when no role is overridden.
    pub fn is_default(&self) -> bool {
        self.overrides.is_empty()
    }

    /// Apply the policy to a role's calibrated default. Raise-only: an
    /// override at or below the default is a no-op, so an operator can
    /// never weaken a threat-model bound through this surface.
    pub fn apply(&self, default: ByteBudget) -> ByteBudget {
        match self.overrides.get(default.role) {
            Some(&bytes) if bytes > default.bytes => ByteBudget {
                role: default.role,
                bytes,
            },
            _ => default,
        }
    }

    /// Parse one spec: `role=bytes[,role=bytes]*`, sizes as a bare byte
    /// count or with a `KiB`/`MiB`/`GiB` suffix. Malformed input and unknown
    /// role names refuse typed `fs/budget-override-invalid` — an override
    /// that silently did nothing would be the same lie as an absent budget.
    pub fn parse(spec: &str) -> Result<BudgetPolicy, CheckpointError> {
        let invalid = |message: String| {
            refusal(
                "fs/budget-override-invalid",
                message,
                JsonObject::from([("spec", JsonValue::from(spec))]),
            )
        };
        let mut policy = BudgetPolicy::new();
        for pair in spec.split(',') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            let Some((role, size)) = pair.split_once('=') else {
                return Err(invalid(format!(
                    "budget override {pair:?} is not role=bytes"
                )));
            };
            let role = role.trim();
            if !ByteBudget::POLICY_ROLES.contains(&role) {
                return Err(invalid(format!(
                    "unknown budget role {role:?}; known roles: {}",
                    ByteBudget::POLICY_ROLES.join(", ")
                )));
            }
            let bytes = parse_size(size.trim()).ok_or_else(|| {
                invalid(format!(
                    "budget override {pair:?} has an unparseable size; \
                     use bytes or a KiB/MiB/GiB suffix"
                ))
            })?;
            policy.overrides.insert(role.to_string(), bytes);
        }
        Ok(policy)
    }

    /// The policy from [`BUDGET_OVERRIDES_ENV`]; unset or empty is the
    /// default policy. A MALFORMED value is the typed refusal, never a
    /// silently ignored operator instruction.
    pub fn from_env() -> Result<BudgetPolicy, CheckpointError> {
        match std::env::var(BUDGET_OVERRIDES_ENV) {
            Ok(spec) if !spec.trim().is_empty() => BudgetPolicy::parse(&spec),
            _ => Ok(BudgetPolicy::new()),
        }
    }
}

/// `<u64>` with an optional exact `KiB`/`MiB`/`GiB` suffix.
fn parse_size(text: &str) -> Option<u64> {
    for (suffix, scale) in [("GiB", 1 << 30), ("MiB", MIB), ("KiB", KIB)] {
        if let Some(head) = text.strip_suffix(suffix) {
            return head.trim().parse::<u64>().ok()?.checked_mul(scale);
        }
    }
    text.parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_bytes_and_suffixes() {
        let policy =
            BudgetPolicy::parse("record=16777216, store-config=8MiB, head=512KiB").unwrap();
        assert_eq!(policy.override_for("record"), Some(16 * MIB));
        assert_eq!(policy.override_for("store-config"), Some(8 * MIB));
        assert_eq!(policy.override_for("head"), Some(512 * KIB));
    }

    #[test]
    fn parse_refuses_unknown_roles_and_bad_sizes() {
        for spec in [
            "records=16MiB",                  // typo'd role must not silently no-op
            "record=",                        // missing size
            "record=lots",                    // unparseable size
            "record",                         // not role=bytes
            "record=10MB",                    // only KiB/MiB/GiB suffixes
            "record=18446744073709551615MiB", // overflow
        ] {
            let err = match BudgetPolicy::parse(spec) {
                Ok(_) => panic!("{spec:?} parsed"),
                Err(err) => err,
            };
            assert_eq!(err.code, "fs/budget-override-invalid", "{spec:?}");
        }
    }

    #[test]
    fn apply_raises_named_roles_only_and_never_lowers() {
        let policy = BudgetPolicy::parse("record=16MiB,store-config=1MiB").unwrap();
        // Raised: record is above its 4 MiB calibrated default.
        assert_eq!(
            policy.apply(ByteBudget::RECORD),
            ByteBudget::custom("record", 16 * MIB)
        );
        // Raise-only: 1 MiB is BELOW the 4 MiB store-config default, a no-op.
        assert_eq!(
            policy.apply(ByteBudget::STORE_CONFIG),
            ByteBudget::STORE_CONFIG
        );
        // Unnamed roles keep their calibrated default.
        assert_eq!(policy.apply(ByteBudget::HEAD), ByteBudget::HEAD);
        assert!(policy.apply(ByteBudget::FILES_CONTENT).bytes <= 256 * MIB);
    }

    #[test]
    fn empty_and_blank_specs_are_the_default_policy() {
        assert!(BudgetPolicy::parse("").unwrap().is_default());
        assert!(BudgetPolicy::parse("  , ,").unwrap().is_default());
    }

    #[test]
    fn override_hint_names_the_env_var_and_role() {
        let hint = override_hint("record");
        assert!(hint.contains(BUDGET_OVERRIDES_ENV));
        assert!(hint.contains("'record'"));
        assert!(hint.contains("--budget record="));
    }

    #[test]
    fn walk_roles_parse_and_raise_like_every_other_role() {
        let policy = BudgetPolicy::parse("walk-records=131072,walk-record-bytes=64MiB").unwrap();
        assert_eq!(
            policy.apply(ByteBudget::WALK_RECORDS),
            ByteBudget::custom("walk-records", 131072)
        );
        assert_eq!(
            policy.apply(ByteBudget::WALK_RECORD_BYTES),
            ByteBudget::custom("walk-record-bytes", 64 * MIB)
        );
        // Raise-only: at/below the default is a no-op.
        assert_eq!(
            BudgetPolicy::parse("walk-dirs=1024")
                .unwrap()
                .apply(ByteBudget::WALK_DIRS),
            ByteBudget::WALK_DIRS
        );
    }

    #[test]
    fn calibrated_roles_cover_the_corpus_with_the_stated_headroom() {
        // The corpus maxima the calibration text cites (14 fixtures,
        // 2026-08-21): each calibrated default must be >= corpus_max x 4096,
        // except the content-model-derived roles documented per constant.
        let corpus: [(&str, u64, ByteBudget); 13] = [
            ("store-config", 806, ByteBudget::STORE_CONFIG),
            ("current-head", 55, ByteBudget::CURRENT_HEAD),
            ("head", 406, ByteBudget::HEAD),
            ("record", 737, ByteBudget::RECORD),
            ("journal-line", 925, ByteBudget::JOURNAL_LINE),
            // Journal aggregate roles (seventh-audit seam 2): file bytes /
            // rows / retained parsed bytes / republish payload, all off the
            // history-window maxima (10171 B file, 12 rows).
            ("journal-bytes", 10171, ByteBudget::JOURNAL_BYTES),
            ("journal-rows", 12, ByteBudget::JOURNAL_ROWS),
            ("journal-row-bytes", 10171, ByteBudget::JOURNAL_ROW_BYTES),
            (
                "journal-witness-bytes",
                10171,
                ByteBudget::JOURNAL_WITNESS_BYTES,
            ),
            // Operation-wide traversal roles (sixth-audit BLOCKER 2).
            ("walk-dirs", 13, ByteBudget::WALK_DIRS),
            ("walk-entries", 24, ByteBudget::WALK_ENTRIES),
            ("walk-records", 12, ByteBudget::WALK_RECORDS),
            ("walk-record-bytes", 5610, ByteBudget::WALK_RECORD_BYTES),
        ];
        for (role, max, budget) in corpus {
            assert!(
                budget.bytes >= max * 4096,
                "{role}: {} < {} x 4096",
                budget.bytes,
                max
            );
        }
    }
}
