use super::*;
use crate::budget::Limits;

fn row(mode: &[u8], name: &[u8], oid: Oid) -> Vec<u8> {
    let mut bytes = mode.to_vec();
    bytes.push(b' ');
    bytes.extend(name);
    bytes.push(0);
    bytes.extend(oid.0);
    bytes
}

fn charged(bytes: Vec<u8>, budget: &Budget) -> Rc<Charged<Vec<u8>>> {
    let charge = budget.reserve(bytes.capacity() as u64).unwrap();
    Rc::new(Charged::new(bytes, charge))
}

#[test]
fn cursor_matches_materializing_oracle_across_modes_and_binary_names() {
    let names: &[&[u8]] = &[
        b"a",
        b"a-b",
        b"a.c",
        b"a0",
        b"b",
        b"space name",
        b"\xfe",
        b"\xff",
    ];
    let modes = [
        (b"40000".as_slice(), MODE_DIR),
        (b"100644".as_slice(), MODE_FILE),
        (b"0100755".as_slice(), MODE_EXEC),
        (b"120000".as_slice(), MODE_LINK),
        (b"160000".as_slice(), MODE_GITLINK),
    ];
    for mask in 0..256 {
        let mut selected: Vec<_> = names
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(i, name)| (*name, modes[(i + mask) % modes.len()], Oid([i as u8; 20])))
            .collect();
        selected.sort_unstable_by(|(a, (_, am), _), (b, (_, bm), _)| {
            a.iter()
                .copied()
                .chain((*am == MODE_DIR).then_some(b'/'))
                .cmp(b.iter().copied().chain((*bm == MODE_DIR).then_some(b'/')))
        });
        let raw: Vec<_> = selected
            .iter()
            .flat_map(|(name, (mode, _), oid)| row(mode, name, *oid))
            .collect();
        let b = Budget::new(&Limits::default());
        let expected = parse_tree(&raw, &b).unwrap();
        let source = charged(raw, &b);
        let start = source.as_ptr() as usize;
        let end = start + source.len();
        let mut cursor = TreeCursor::new(source, &b).unwrap();
        for expected in expected.iter() {
            let actual = cursor.next(&b).unwrap().unwrap();
            assert_eq!(
                (actual.mode, actual.name, actual.oid),
                (expected.mode, expected.name.as_slice(), expected.oid),
                "mode/name matrix {mask}"
            );
            let name = actual.name.as_ptr() as usize;
            assert!(name >= start && name + actual.name.len() <= end);
        }
        assert!(cursor.next(&b).unwrap().is_none());
        assert!(cursor.next(&b).unwrap().is_none());
        drop((expected, cursor));
        assert_eq!(b.live(), 0);
    }
}

#[test]
fn complete_validation_rejects_malformed_suffixes_before_returning_a_cursor() {
    let prefix = row(b"100644", b"a", Oid([1; 20]));
    let suffixes = [
        b"100644".to_vec(),
        b"100644 b".to_vec(),
        b"100644 b\0".to_vec(),
        row(b"1x0644", b"b", Oid([2; 20])),
        row(b"100664", b"b", Oid([2; 20])),
        row(b"100644", b"a/b", Oid([2; 20])),
        row(b"100644", b"..", Oid([2; 20])),
        row(b"100644", b".GIT", Oid([2; 20])),
        row(b"100644", b"", Oid([2; 20])),
        row(b"100644", b"a", Oid([2; 20])),
        row(b"100644", b"0", Oid([2; 20])),
    ];
    for suffix in suffixes {
        let raw: Vec<_> = prefix.iter().chain(&suffix).copied().collect();
        let oracle = parse_tree(&raw, &Budget::new(&Limits::default())).unwrap_err();
        let b = Budget::new(&Limits {
            memory: raw.capacity() as u64,
            ..Limits::default()
        });
        let source = charged(raw, &b);
        let error = TreeCursor::new(source, &b).unwrap_err();
        assert_eq!(error, oracle);
        assert_eq!(b.live(), 0, "refused cursor releases the consumed owner");
    }
}

#[test]
fn cursor_needs_no_entry_or_name_admission_and_keeps_only_its_raw_owner() {
    let raw = row(b"100644", b"retained", Oid([0; 20]));
    let size = raw.capacity() as u64;
    let call = Budget::new(&Limits {
        memory: size,
        ..Limits::default()
    });
    let observer = Budget::with_account(&call.limits, call.account());
    let source = charged(raw, &call);
    let alias = Rc::clone(&source);
    let mut cursor = TreeCursor::new(source, &call).unwrap();
    assert_eq!(observer.live(), size);
    assert_eq!(
        observer.reserve(1).unwrap_err().reason,
        Reason::BudgetMemory
    );
    drop(call);
    assert_eq!(cursor.next(&observer).unwrap().unwrap().name, b"retained");
    assert!(cursor.next(&observer).unwrap().is_none());
    assert_eq!(observer.live(), size);
    drop(cursor);
    assert_eq!(
        observer.live(),
        size,
        "the external alias still owns storage"
    );
    drop(alias);
    assert_eq!(observer.live(), 0);
}

#[test]
fn cursor_refuses_expired_entry_and_chunk_work_without_advancing() {
    let b = Budget::new(&Limits::default());
    let expired = Budget::new(&Limits {
        time: std::time::Duration::ZERO,
        ..Limits::default()
    });
    let name = vec![b'n'; 2 * TREE_SCAN_CHUNK + 1];
    let raw = row(b"100644", &name, Oid([7; 20]));
    let source = charged(raw, &b);
    assert_eq!(
        TreeCursor::new(Rc::clone(&source), &expired)
            .unwrap_err()
            .reason,
        Reason::BudgetTime
    );
    let mut cursor = TreeCursor::new(source, &b).unwrap();
    assert_eq!(
        cursor.next(&expired).unwrap_err().reason,
        Reason::BudgetTime
    );
    assert_eq!(cursor.at, 0);
    // Reach the actual framing scan's refill, after its entry check succeeded.
    let mut work = TreeScanWork::start(&b).unwrap();
    work.budget = &expired;
    assert_eq!(
        cursor.next_with_work(&mut work).unwrap_err().reason,
        Reason::BudgetTime
    );
    assert_eq!(work.remaining, 0, "the long name exhausted its first chunk");
    assert_eq!(cursor.at, 0);
    let actual = cursor.next(&b).unwrap().unwrap();
    assert_eq!(actual.name, name);
    assert_eq!(actual.oid, Oid([7; 20]));
    assert!(cursor.next(&b).unwrap().is_none());
}

#[test]
fn cursor_accepts_empty_and_equal_file_directory_names_in_git_order() {
    let b = Budget::new(&Limits::default());
    let mut empty = TreeCursor::new(charged(Vec::new(), &b), &b).unwrap();
    assert!(empty.next(&b).unwrap().is_none());
    let mut raw = row(b"100644", b"same", Oid([1; 20]));
    raw.extend(row(b"40000", b"same", Oid([2; 20])));
    let mut cursor = TreeCursor::new(charged(raw, &b), &b).unwrap();
    assert_eq!(cursor.next(&b).unwrap().unwrap().mode, MODE_FILE);
    assert_eq!(cursor.next(&b).unwrap().unwrap().mode, MODE_DIR);
    assert!(cursor.next(&b).unwrap().is_none());
}
