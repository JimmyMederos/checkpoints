use super::build::{entry, write};
use super::*;
use crate::budget::Limits;
use std::cell::Cell;

fn budget(memory: u64) -> Budget {
    Budget::new(&Limits {
        memory,
        ..Limits::default()
    })
}

#[test]
fn admission_and_layout_refusals_never_enter_allocator() {
    let calls = Cell::new(0);
    let b = budget(7);
    let mut output = b.output();
    let refused = index_vec_with::<u8>(8, 0, &mut output, |_| {
        calls.set(calls.get() + 1);
        Ok(Vec::new())
    });
    assert_eq!(refused.unwrap_err().reason, Reason::BudgetMemory);
    assert_eq!(
        calls.get(),
        0,
        "allocation callback reached before admission"
    );
    assert_eq!(b.live(), 0);

    let b = budget(u64::MAX);
    let mut output = b.output();
    let refused = index_vec_with::<IndexEntry>(usize::MAX, 0, &mut output, |_| {
        calls.set(calls.get() + 1);
        Ok(Vec::new())
    });
    assert_eq!(refused.unwrap_err().reason, Reason::BudgetSize);
    assert_eq!(
        calls.get(),
        0,
        "allocation callback reached for impossible layout"
    );
    assert_eq!(b.live(), 0);
}

#[test]
fn allocator_observes_full_charge_and_failures_keep_call_hold() {
    let b = budget(512);
    let mut output = b.output();
    let bytes = index_vec_with::<[u8; 256]>(2, 320, &mut output, |n| {
        assert_eq!(n, 2);
        assert_eq!(b.live(), 512, "requested payload must be charged first");
        Err(CannotTell::new(
            Reason::BudgetMemory,
            "injected allocation failure",
        ))
    });
    assert_eq!(bytes.unwrap_err().reason, Reason::BudgetMemory);
    assert_eq!(
        b.live(),
        512,
        "output accounting lasts for the call on errors"
    );

    let b = budget(160);
    let mut output = b.output();
    let _: Vec<u8> = index_vec_with(1, 160, &mut output, |_| {
        assert_eq!(b.live(), 160, "conservative charge must be retained");
        Ok(Vec::new())
    })
    .unwrap();
    assert_eq!(b.live(), 160);
}

#[test]
fn reconstruction_overflow_is_a_named_refusal() {
    assert_eq!(reconstructed_path_len(7, 9).unwrap(), 16);
    assert_eq!(
        reconstructed_path_len(usize::MAX, 1).unwrap_err().reason,
        Reason::BudgetSize
    );
    assert_eq!(
        reconstructed_path_len(usize::MAX - 3, 4)
            .unwrap_err()
            .reason,
        Reason::BudgetSize
    );
}

#[test]
fn every_index_version_has_exact_output_admission() {
    let entries = [entry("a/first", 1), entry("a/second", 2), entry("z", 3)];
    let paths: u64 = entries.iter().map(|e| e.path.len() as u64).sum();
    let charge = 160 * entries.len() as u64 + paths;
    assert!(std::mem::size_of::<IndexEntry>() <= 160);
    for version in [2, 3, 4] {
        let raw = write(version, &entries, &[]);
        let b = budget(charge);
        let parsed = parse_index(&raw, Some((7, 8)), &b).unwrap();
        assert_eq!(parsed.entries, entries, "version {version}");
        assert_eq!(parsed.file_mtime, Some((7, 8)));
        assert_eq!(b.live(), charge);
        let alias = parsed.clone();
        drop(parsed);
        assert_eq!(
            b.live(),
            charge,
            "an alias keeps the same allocation admitted once"
        );
        let next = Budget::with_account(&b.limits, b.account());
        assert_eq!(
            parse_index(&raw, None, &next).unwrap_err().reason,
            Reason::BudgetMemory
        );
        drop(alias);
        assert_eq!(b.live(), 0, "the final result owner releases its output");
        let again = parse_index(&raw, None, &next).unwrap();
        assert_eq!(again.entries, entries);
        drop(again);
        assert_eq!(b.live(), 0);
        assert_eq!(
            parse_index(&raw, None, &budget(charge - 1))
                .unwrap_err()
                .reason,
            Reason::BudgetMemory
        );
        assert_eq!(
            parse_index(&raw, None, &budget(159 * entries.len() as u64))
                .unwrap_err()
                .reason,
            Reason::BudgetMemory
        );
        assert!(parse_index(&write(version, &[], &[]), None, &budget(0)).is_ok());
    }
}

#[test]
fn compressed_prefixes_need_only_returned_path_payloads() {
    let prefix = "p".repeat(32 * 1024);
    let entries = [
        entry(&format!("{prefix}/a"), 1),
        entry(&format!("{prefix}/b"), 2),
        entry("z", 3),
    ];
    let raw = write(4, &entries, &[]);
    assert!(
        raw.len() < prefix.len() + 256,
        "fixture must use prefix compression"
    );
    let charge =
        160 * entries.len() as u64 + entries.iter().map(|e| e.path.len() as u64).sum::<u64>();
    let b = budget(charge);
    let parsed = parse_index(&raw, None, &b).unwrap();
    assert_eq!(parsed.entries, entries);
    assert_eq!(b.live(), charge);
    drop(parsed);
    assert_eq!(b.live(), 0);
    assert_eq!(
        parse_index(&raw, None, &budget(charge - 1))
            .unwrap_err()
            .reason,
        Reason::BudgetMemory
    );
}

#[test]
fn required_extensions_override_deferred_path_order_and_name_errors() {
    for version in [2, 3, 4] {
        for entries in [
            vec![entry("", 1)],
            vec![entry("../x", 1)],
            vec![entry("b", 1), entry("a", 2)],
        ] {
            for (sig, reason) in [
                (b"link", Reason::SplitIndex),
                (b"sdir", Reason::SparseIndex),
            ] {
                let raw = write(version, &entries, &[(sig, vec![])]);
                assert_eq!(
                    parse_index(&raw, None, &budget(1 << 20))
                        .unwrap_err()
                        .reason,
                    reason
                );
            }
        }
        for (sig, reason) in [
            (b"link", Reason::SplitIndex),
            (b"sdir", Reason::SparseIndex),
        ] {
            let mut raw = write(version, &[entry("abc", 1)], &[(sig, vec![])]);
            raw[12 + 61] = 2; // Wrong short name length in the first entry's flags.
            let end = raw.len() - 20;
            let checksum = sha1(&raw[..end]).unwrap();
            raw[end..].copy_from_slice(&checksum);
            assert_eq!(
                parse_index(&raw, None, &budget(1 << 20))
                    .unwrap_err()
                    .reason,
                reason
            );
        }
    }
}
