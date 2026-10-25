use super::*;
use crate::budget::Limits;
use std::time::Duration;

fn budget() -> Budget {
    Budget::new(&Limits::default())
}

fn expired() -> Budget {
    Budget::new(&Limits {
        time: Duration::ZERO,
        ..Limits::default()
    })
}

#[test]
fn short_searches_share_credit_and_charge_only_the_examined_prefix() {
    let b = budget();
    let mut work = TreeScanWork::start(&b).unwrap();
    assert_eq!(
        find_tree_byte(b"mode name\0tail", b' ', &mut work).unwrap(),
        Some(4)
    );
    assert_eq!(work.remaining, TREE_SCAN_CHUNK - 5);
    assert_eq!(
        find_tree_byte(b"name\0tail", 0, &mut work).unwrap(),
        Some(4)
    );
    assert_eq!(work.remaining, TREE_SCAN_CHUNK - 10);
    assert_eq!(find_tree_byte(b"name", b'/', &mut work).unwrap(), None);
    assert_eq!(work.remaining, TREE_SCAN_CHUNK - 14);
    work.fixed(3 + 4 + 20).unwrap();
    assert_eq!(work.remaining, TREE_SCAN_CHUNK - 41);
}

#[test]
fn searches_cross_exact_credit_boundaries_without_losing_carry() {
    let b = budget();
    for length in [
        TREE_SCAN_CHUNK - 1,
        TREE_SCAN_CHUNK,
        TREE_SCAN_CHUNK + 1,
        2 * TREE_SCAN_CHUNK + 3,
    ] {
        let mut work = TreeScanWork::start(&b).unwrap();
        let data = vec![b'x'; length];
        assert_eq!(find_tree_byte(&data, 0, &mut work).unwrap(), None);
        let tail = length % TREE_SCAN_CHUNK;
        assert_eq!(
            work.remaining,
            if tail == 0 { 0 } else { TREE_SCAN_CHUNK - tail }
        );
    }
    let mut data = vec![b'x'; TREE_SCAN_CHUNK + 1];
    data[TREE_SCAN_CHUNK] = 0;
    let mut work = TreeScanWork::start(&b).unwrap();
    work.fixed(7).unwrap();
    assert_eq!(
        find_tree_byte(&data, 0, &mut work).unwrap(),
        Some(TREE_SCAN_CHUNK)
    );
    assert_eq!(work.remaining, TREE_SCAN_CHUNK - 8);
}

#[test]
fn comparisons_charge_both_inputs_and_virtual_suffix_reads() {
    let b = budget();
    let mut work = TreeScanWork::start(&b).unwrap();
    assert_eq!(
        tree_cmp(b"abc", MODE_FILE, b"abc", MODE_DIR, &mut work).unwrap(),
        std::cmp::Ordering::Less
    );
    assert_eq!(work.remaining, TREE_SCAN_CHUNK - 2 * 3 - 2);
    assert_eq!(
        tree_cmp(b"abc", MODE_FILE, b"abd", MODE_FILE, &mut work).unwrap(),
        std::cmp::Ordering::Less
    );
    assert_eq!(work.remaining, TREE_SCAN_CHUNK - 2 * 3 - 2 - 2 * 3);
}

#[test]
fn odd_comparison_credit_requires_a_real_check_before_reading_a_pair() {
    let b = budget();
    let expired = expired();
    let mut work = TreeScanWork::start(&b).unwrap();
    work.fixed(TREE_SCAN_CHUNK - 1).unwrap();
    // Test-only expiration after the entry check; production never replaces
    // the borrowed budget. This reaches the real refill path deterministically.
    work.budget = &expired;
    let error = tree_cmp(b"a", MODE_FILE, b"b", MODE_FILE, &mut work).unwrap_err();
    assert_eq!(error.reason, Reason::BudgetTime);
    assert_eq!(work.remaining, 1, "a failed check cannot replenish credit");
}

#[test]
fn exact_two_input_work_reaches_the_next_check_before_suffix_reads() {
    let b = budget();
    let expired = expired();
    let name = vec![b'x'; TREE_SCAN_CHUNK / 2];
    let mut work = TreeScanWork::start(&b).unwrap();
    work.budget = &expired;
    let error = tree_cmp(&name, MODE_FILE, &name, MODE_FILE, &mut work).unwrap_err();
    assert_eq!(error.reason, Reason::BudgetTime);
    assert_eq!(
        work.remaining, 0,
        "both complete inputs must consume the quantum first"
    );
}

#[test]
fn work_arithmetic_and_expired_refills_refuse_without_resetting_credit() {
    let b = budget();
    let expired = expired();
    let mut work = TreeScanWork::start(&b).unwrap();
    assert_eq!(
        work.fixed(TREE_SCAN_CHUNK + 1).unwrap_err().reason,
        Reason::BudgetSize
    );
    assert_eq!(work.remaining, TREE_SCAN_CHUNK);
    assert_eq!(
        work.spend(TREE_SCAN_CHUNK + 1).unwrap_err().reason,
        Reason::BudgetSize
    );
    assert_eq!(work.remaining, TREE_SCAN_CHUNK);
    work.fixed(TREE_SCAN_CHUNK).unwrap();
    work.budget = &expired;
    assert_eq!(
        find_tree_byte(b"x", 0, &mut work).unwrap_err().reason,
        Reason::BudgetTime
    );
    assert_eq!(work.remaining, 0);
    assert!(TreeScanWork::start(&expired).is_err());
}

#[test]
fn virtual_order_matches_independent_iterator_at_credit_edges() {
    let b = budget();
    let long = vec![b'a'; TREE_SCAN_CHUNK / 2 + 1];
    let mut later = long.clone();
    *later.last_mut().unwrap() = b'b';
    for (a, c) in [
        (b"".as_slice(), b"a".as_slice()),
        (b"a", b"a-b"),
        (long.as_slice(), later.as_slice()),
        (long.as_slice(), long.as_slice()),
    ] {
        for left in [0, 1, 2, 3, TREE_SCAN_CHUNK - 1, TREE_SCAN_CHUNK] {
            for am in [MODE_FILE, MODE_DIR] {
                for cm in [MODE_FILE, MODE_DIR] {
                    let mut work = TreeScanWork::start(&b).unwrap();
                    work.fixed(TREE_SCAN_CHUNK - left).unwrap();
                    let expected = a
                        .iter()
                        .copied()
                        .chain((am == MODE_DIR).then_some(b'/'))
                        .cmp(c.iter().copied().chain((cm == MODE_DIR).then_some(b'/')));
                    assert_eq!(tree_cmp(a, am, c, cm, &mut work).unwrap(), expected);
                    assert!(work.remaining <= TREE_SCAN_CHUNK);
                }
            }
        }
    }
}
