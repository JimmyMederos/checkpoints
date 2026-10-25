use super::*;
use crate::budget::Limits;

fn budget(memory: u64) -> Budget {
    Budget::new(&Limits {
        memory,
        ..Limits::default()
    })
}

fn entry(mode: &[u8], name: &[u8], fill: u8) -> Vec<u8> {
    let mut out = mode.to_vec();
    out.push(b' ');
    out.extend_from_slice(name);
    out.push(0);
    out.extend([fill; 20]);
    out
}

#[test]
fn parsed_records_and_names_have_one_exact_storage_bound_charge() {
    let mut raw = Vec::new();
    for (mode, name, fill) in [
        (b"100755".as_slice(), b"a".as_slice(), 1),
        (b"120000", b"b", 2),
        (b"40000", b"dir", 3),
        (b"160000", b"z", 4),
    ] {
        raw.extend(entry(mode, name, fill));
    }
    let total = tree_output_charge(4, 6).unwrap();
    assert_eq!(total, (4 * std::mem::size_of::<TreeEntry>() + 6) as u64);
    let exact = budget(total);
    let parsed = parse_tree(&raw, &exact).unwrap();
    assert_eq!(
        parsed
            .iter()
            .map(|e| (e.mode, e.name.as_slice(), e.oid))
            .collect::<Vec<_>>(),
        [
            (MODE_EXEC, b"a".as_slice(), Oid([1; 20])),
            (MODE_LINK, b"b", Oid([2; 20])),
            (MODE_DIR, b"dir", Oid([3; 20])),
            (MODE_GITLINK, b"z", Oid([4; 20])),
        ]
    );
    assert_eq!(exact.live(), total);
    drop(parsed);
    assert_eq!(exact.live(), 0, "the parsed storage has been freed");
    assert!(parse_tree(&raw, &exact).is_ok());
    let short = budget(total - 1);
    assert_eq!(
        parse_tree(&raw, &short).unwrap_err().reason,
        Reason::BudgetMemory
    );
    assert_eq!(
        short.live(),
        0,
        "failed admission leaves the counter unchanged"
    );
    assert!(parse_tree(b"", &budget(0)).unwrap().is_empty());
}

#[test]
fn all_structural_errors_precede_memory_admission() {
    let prefix = entry(b"100644", b"a", 1);
    let cases = [
        (
            b"100644".to_vec(),
            Reason::CorruptObject,
            "tree: no mode terminator",
        ),
        (
            b"1x0644 b\0".to_vec(),
            Reason::CorruptObject,
            "tree: bad mode",
        ),
        (
            b"100664".to_vec(),
            Reason::CorruptObject,
            "tree: no mode terminator",
        ),
        (
            b"100664 b".to_vec(),
            Reason::CorruptObject,
            "tree: unsupported entry mode 100664",
        ),
        (
            b"100644 b".to_vec(),
            Reason::CorruptObject,
            "tree: no name terminator",
        ),
        (
            b"100644 b\0".to_vec(),
            Reason::CorruptObject,
            "tree: truncated entry",
        ),
        (
            b"100644 a/b\0".to_vec(),
            Reason::CorruptObject,
            "tree: bad entry name",
        ),
        (
            b"100644 ..\0".to_vec(),
            Reason::CorruptObject,
            "tree: bad entry name",
        ),
        (
            b"100644 .GIT\0".to_vec(),
            Reason::UnsupportedPath,
            "tree: an entry named .git",
        ),
        (
            entry(b"100644", b"a", 2),
            Reason::CorruptObject,
            "tree: entries out of order or duplicated",
        ),
        (
            entry(b"100644", b"0", 2),
            Reason::CorruptObject,
            "tree: entries out of order or duplicated",
        ),
    ];
    for (suffix, reason, detail) in cases {
        let mut raw = prefix.clone();
        raw.extend(suffix);
        let b = budget(0);
        let error = parse_tree(&raw, &b).unwrap_err();
        assert_eq!((error.reason, error.detail.as_str()), (reason, detail));
        assert_eq!(b.live(), 0);
    }
}

#[test]
fn chunked_tree_order_matches_independent_virtual_name_order() {
    let names: &[&[u8]] = &[
        b"", b"a", b"a-b", b"a.c", b"a0", b"aa", b"ab", b"abc", b"b", b"z",
    ];
    let b = budget(0);
    for a in names {
        for c in names {
            for am in [MODE_FILE, MODE_DIR] {
                for cm in [MODE_FILE, MODE_DIR] {
                    let expected = a
                        .iter()
                        .copied()
                        .chain((am == MODE_DIR).then_some(b'/'))
                        .cmp(c.iter().copied().chain((cm == MODE_DIR).then_some(b'/')));
                    assert_eq!(
                        tree_cmp(a, am, c, cm, &mut TreeScanWork::start(&b).unwrap()).unwrap(),
                        expected,
                        "{a:?}/{am:o} vs {c:?}/{cm:o}"
                    );
                }
            }
        }
    }
    let mut allowed = entry(b"100644", b"same", 1);
    allowed.extend(entry(b"40000", b"same", 2));
    assert_eq!(parse_tree(&allowed, &budget(1 << 20)).unwrap().len(), 2);
    let mut reversed = entry(b"40000", b"same", 1);
    reversed.extend(entry(b"100644", b"same", 2));
    assert_eq!(
        parse_tree(&reversed, &budget(0)).unwrap_err().detail,
        "tree: entries out of order or duplicated"
    );
}

#[test]
fn long_common_prefix_and_directory_suffix_cross_scan_boundaries() {
    let prefix = vec![b'x'; 2 * TREE_SCAN_CHUNK + 1];
    let mut before = prefix.clone();
    before.push(b'-');
    let mut after = prefix.clone();
    after.push(b'0');
    let mut raw = entry(b"100644", &before, 1);
    raw.extend(entry(b"40000", &prefix, 2));
    raw.extend(entry(b"100644", &after, 3));
    let names = (before.len() + prefix.len() + after.len()) as u64;
    let b = budget(tree_output_charge(3, names).unwrap());
    let parsed = parse_tree(&raw, &b).unwrap();
    assert_eq!(parsed[0].name, before);
    assert_eq!(parsed[1].name, prefix);
    assert_eq!(parsed[2].name, after);
    assert_eq!(parsed[1].mode, MODE_DIR);
    assert_eq!(b.live(), tree_output_charge(3, names).unwrap());
}

#[test]
fn parsed_tree_does_not_add_count_or_path_caps() {
    let name = vec![b'n'; MAX_PATH + 1];
    let raw = entry(b"100644", &name, 1);
    let limits = Limits {
        max_index_entries: 0,
        memory: 1 << 20,
        ..Limits::default()
    };
    let parsed = parse_tree(&raw, &Budget::new(&limits)).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].name, name);
}

#[test]
fn checked_tree_layout_and_sum_refuse_without_huge_attempts() {
    assert_eq!(tree_output_charge(0, 0).unwrap(), 0);
    assert_eq!(
        tree_output_charge(usize::MAX, 0).unwrap_err().reason,
        Reason::BudgetSize
    );
    assert_eq!(
        tree_output_charge(1, u64::MAX).unwrap_err().reason,
        Reason::BudgetSize
    );
}

#[test]
fn expired_tree_parse_refuses_before_validation_or_admission() {
    let b = Budget::new(&Limits {
        time: std::time::Duration::ZERO,
        ..Limits::default()
    });
    for raw in [Vec::new(), entry(b"100644", b"x", 1), b"malformed".to_vec()] {
        assert_eq!(parse_tree(&raw, &b).unwrap_err().reason, Reason::BudgetTime);
        assert_eq!(b.live(), 0);
    }
}

#[test]
fn parsed_tree_owns_its_charge_after_the_call_budget_drops() {
    let raw = entry(b"100644", b"a", 1);
    let cost = tree_output_charge(1, 1).unwrap();
    let call = budget(cost);
    let observer = Budget::with_account(&call.limits, call.account());
    let parsed = parse_tree(&raw, &call).unwrap();
    drop(call);
    assert_eq!(observer.live(), cost);
    assert_eq!(
        observer.reserve(1).unwrap_err().reason,
        Reason::BudgetMemory
    );
    assert_eq!(parsed[0].name, b"a");
    drop(parsed);
    assert_eq!(observer.live(), 0);
    assert!(observer.reserve(cost).is_ok());
}

#[test]
fn traversal_buffer_admits_old_and_new_storage_before_replacement() {
    let short = budget(11);
    let mut path = Buffer::new(&short);
    path.extend_from_slice(b"abcd").unwrap();
    let pointer = path.as_ptr();
    assert_eq!(short.live(), 4);
    assert_eq!(path.push(b'e').unwrap_err().reason, Reason::BudgetMemory);
    assert_eq!(path.as_ptr(), pointer);
    assert_eq!(&*path, b"abcd");
    assert_eq!(short.live(), 4);
    drop(path);
    assert_eq!(short.live(), 0);

    let exact = budget(12);
    let mut path = Buffer::new(&exact);
    path.extend_from_slice(b"abcd").unwrap();
    path.push(b'e').unwrap();
    assert_eq!(&*path, b"abcde");
    assert_eq!(exact.live(), 8, "old four-byte buffer has been freed");
    path.truncate(0);
    assert_eq!(exact.live(), 8, "clearing keeps allocated capacity charged");
    drop(path);
    assert_eq!(exact.live(), 0);
}
