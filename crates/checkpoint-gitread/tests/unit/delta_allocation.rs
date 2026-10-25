use super::*;
use crate::budget::Limits;

#[test]
fn rejected_extension_preserves_output_and_capacity() {
    let mut out = Vec::with_capacity(3);
    out.extend_from_slice(b"ab");
    let capacity = out.capacity();
    let pointer = out.as_ptr();
    assert_eq!(
        extend_delta(&mut out, b"cd", 3).unwrap_err().reason,
        Reason::CorruptPack
    );
    assert_eq!(out, b"ab");
    assert_eq!(out.capacity(), capacity);
    assert_eq!(out.as_ptr(), pointer);
    extend_delta(&mut out, b"c", 3).unwrap();
    assert_eq!(out, b"abc");
    assert_eq!(out.capacity(), capacity);
}

#[test]
fn exact_delta_admission_and_unwind_keep_storage_lifetime() {
    let limits = Limits {
        memory: 7,
        ..Limits::default()
    };
    let budget = Budget::new(&limits);
    let delta = [10, 7, 0x91, 2, 4, 3, b'x', b'y', b'z'];
    let output = apply_delta(b"0123456789", &delta, &budget).unwrap();
    assert_eq!(output, b"2345xyz");
    assert_eq!(budget.live(), 7);
    drop(output);
    assert_eq!(budget.live(), 0);
    let small = Budget::new(&Limits {
        memory: 6,
        ..limits
    });
    assert_eq!(
        apply_delta(b"0123456789", &delta, &small)
            .unwrap_err()
            .reason,
        Reason::BudgetMemory
    );
    assert_eq!(small.live(), 0);
    for invalid in [&[10, 1, 0x90, 2][..], &[10, 1, 2, b'x', b'y'][..]] {
        assert_eq!(
            apply_delta(b"0123456789", invalid, &budget)
                .unwrap_err()
                .reason,
            Reason::CorruptPack
        );
        assert_eq!(budget.live(), 0);
    }
}

#[test]
fn expired_delta_refuses_before_output_admission() {
    let budget = Budget::new(&Limits {
        time: std::time::Duration::ZERO,
        memory: 0,
        ..Limits::default()
    });
    assert_eq!(
        apply_delta(b"", &[0, 1, 1, b'x'], &budget)
            .unwrap_err()
            .reason,
        Reason::BudgetTime
    );
    assert_eq!(budget.live(), 0);
}

#[test]
fn zero_output_and_many_small_instructions_are_exact() {
    let budget = Budget::new(&Limits::default());
    assert!(apply_delta(b"", &[0, 0], &budget).unwrap().is_empty());
    // 4096 = 0x80,0x20 in Git's little-endian size varint.
    let mut delta = vec![0, 0x80, 0x20];
    for _ in 0..4096 {
        delta.extend_from_slice(&[1, b'x']);
    }
    assert_eq!(apply_delta(b"", &delta, &budget).unwrap(), vec![b'x'; 4096]);
}
