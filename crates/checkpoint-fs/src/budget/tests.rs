#![cfg(test)]

use super::*;
#[test]
fn parse_accepts_bytes_and_suffixes() {
    let policy = BudgetPolicy::parse("record=16777216, store-config=8MiB, head=512KiB").unwrap();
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
