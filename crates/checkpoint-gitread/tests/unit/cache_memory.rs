use super::*;
use crate::budget::Limits;

fn fixture(memory: u64) -> (Odb, Budget) {
    let directory = Dir::open_root(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
    let budget = Budget::new(&Limits {
        memory,
        ..Limits::default()
    });
    (Odb::new(directory), budget)
}

#[test]
fn refused_cache_admission_does_not_count_an_uninserted_object() {
    let (odb, budget) = fixture(4);
    let memory = budget.reserve(4).unwrap();
    let data = Rc::new(Charged::new(vec![1u8; 4], memory));
    for _ in 0..3 {
        let error = odb.remember(0, 12, Kind::Blob, &data, &budget).unwrap_err();
        assert_eq!(error.reason, Reason::BudgetMemory);
        let cache = odb.cache.borrow();
        assert!(cache.map.is_empty());
        assert_eq!(cache.bytes, 0);
        assert_eq!(budget.live(), 4);
    }
    drop(data);
    assert_eq!(budget.live(), 0);
}

#[test]
fn cache_entry_and_aliased_object_have_distinct_release_lifetimes() {
    let entry_bytes = std::mem::size_of::<((usize, u64), Kind, Rc<Charged<Vec<u8>>>)>() as u64;
    let (odb, budget) = fixture(entry_bytes + 4);
    let memory = budget.reserve(4).unwrap();
    let data = Rc::new(Charged::new(vec![1u8; 4], memory));
    odb.remember(0, 12, Kind::Blob, &data, &budget).unwrap();
    assert_eq!(budget.live(), entry_bytes + 4);
    odb.remember(0, 12, Kind::Blob, &data, &budget).unwrap();
    assert_eq!(
        budget.live(),
        entry_bytes + 4,
        "replacement aliases existing storage"
    );
    drop(odb);
    assert_eq!(
        budget.live(),
        4,
        "external alias retains only object storage"
    );
    assert_eq!(&***data, &[1u8; 4]);
    drop(data);
    assert_eq!(budget.live(), 0);
}

#[test]
fn capacity_eviction_releases_entries_but_preserves_an_external_alias() {
    let entry_bytes = std::mem::size_of::<((usize, u64), Kind, Rc<Charged<Vec<u8>>>)>() as u64;
    let (odb, budget) = fixture(64 << 20);
    let mut first_alias = None;
    for offset in 0..=12 {
        let memory = budget.reserve(CACHE_ITEM_MAX as u64).unwrap();
        let data = Rc::new(Charged::new(vec![offset as u8; CACHE_ITEM_MAX], memory));
        if offset == 0 {
            first_alias = Some(Rc::clone(&data));
        }
        odb.remember(0, offset, Kind::Blob, &data, &budget).unwrap();
        if offset == 11 {
            assert_eq!(odb.cache.borrow().bytes, CACHE_CAP);
            assert_eq!(odb.cache.borrow().map.len(), 12);
        }
    }
    assert_eq!(
        odb.cache.borrow().map.len(),
        1,
        "the thirteenth item must evict"
    );
    assert_eq!(odb.cache.borrow().bytes, CACHE_ITEM_MAX);
    assert_eq!(budget.live(), 2 * CACHE_ITEM_MAX as u64 + entry_bytes);
    assert_eq!(first_alias.as_ref().unwrap()[0], 0);
    drop(odb);
    assert_eq!(budget.live(), CACHE_ITEM_MAX as u64);
    drop(first_alias);
    assert_eq!(budget.live(), 0);
}

#[test]
fn pack_path_admission_precedes_storage_and_releases_with_it() {
    let (_, budget) = fixture(10);
    assert_eq!(
        pack_path(&["pack/", "abcdef"], &budget).unwrap_err().reason,
        Reason::BudgetMemory
    );
    assert_eq!(budget.live(), 0);
    let path = pack_path(&["pack/", "a.idx"], &budget).unwrap();
    assert_eq!(&**path, "pack/a.idx");
    assert_eq!(budget.live(), 10);
    drop(path);
    assert_eq!(budget.live(), 0);
}

#[test]
fn loose_path_is_exact_lowercase_hex_without_owned_text() {
    let oid = Oid([0xab; 20]);
    assert_eq!(
        &loose_path(&oid),
        b"ab/ababababababababababababababababababab"
    );
    assert_eq!(format!("{oid}"), "abababababababababababababababababababab");
    assert_eq!(
        format!("{oid:?}"),
        "Oid(abababababababababababababababababababab)"
    );
}
