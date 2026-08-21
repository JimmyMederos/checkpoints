//! Role-specific byte budgets (FS-THREAT-MODEL §8).
//!
//! The law: the FILES 256 MiB per-file capture ceiling is NOT imposed on
//! every object; reads stream under a caller-selected role budget and a
//! breach is a typed refusal naming path/role/limit (B1), never silent
//! truncation. Numbers marked PROPOSED in §8 are carried here as PROPOSED;
//! ratification is threat-model Q2 and belongs to the conductor with corpus
//! evidence — this crate takes the budget as a parameter precisely so the
//! numbers can move without touching the mechanism.

/// A byte budget for one read role. `role` is the stable name carried in
/// `fs/budget-exceeded` detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteBudget {
    pub role: &'static str,
    pub bytes: u64,
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

impl ByteBudget {
    /// `store.json` — 1 MiB (PROPOSED; typical < 4 KiB).
    pub const STORE_CONFIG: ByteBudget = ByteBudget {
        role: "store-config",
        bytes: MIB,
    };
    /// `current-head.json` — 16 KiB (PROPOSED; `{name, updated_at}`).
    pub const CURRENT_HEAD: ByteBudget = ByteBudget {
        role: "current-head",
        bytes: 16 * KIB,
    };
    /// A head file — 64 KiB (PROPOSED; 7–9 small fields).
    pub const HEAD: ByteBudget = ByteBudget {
        role: "head",
        bytes: 64 * KIB,
    };
    /// A record file — 1 MiB (PROPOSED; lanes map is hash entries only).
    pub const RECORD: ByteBudget = ByteBudget {
        role: "record",
        bytes: MIB,
    };
    /// `restore-intent.json` — 4 MiB (PROPOSED).
    pub const RESTORE_INTENT: ByteBudget = ByteBudget {
        role: "restore-intent",
        bytes: 4 * MIB,
    };
    /// One journal line — 16 MiB, journal streamed per line (PROPOSED; rows
    /// embed full head-state snapshots, so a line scales with head count,
    /// `src/store.mjs:843-849`). This is the threat-model §8 "journal" row
    /// that was missing from the role table (the F-4 lane gap): until the
    /// ratification wiring lands, checkpoint-history carries the same number
    /// as a local `JOURNAL_LINE_BUDGET` constant with the same role name, so
    /// moving it here later is a pure constant swap with no observable change.
    pub const JOURNAL_LINE: ByteBudget = ByteBudget {
        role: "journal-line",
        bytes: 16 * MIB,
    };
    /// ENV/STATE manifest blob — 16 MiB (PROPOSED).
    pub const ENV_STATE_MANIFEST: ByteBudget = ByteBudget {
        role: "env-state-manifest",
        bytes: 16 * MIB,
    };
    /// FILES manifest blob — 256 MiB default, lane-governed (PROPOSED;
    /// corpus calibration pending, threat-model Q2).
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

    /// An explicit custom-lane/provider budget (§8: "budget declared at lane
    /// registration"; the registration API shape is threat-model Q2).
    pub const fn custom(role: &'static str, bytes: u64) -> ByteBudget {
        ByteBudget { role, bytes }
    }
}
