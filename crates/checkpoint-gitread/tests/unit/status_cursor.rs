use super::*;
use crate::Limits;

fn directory_budget(memory: u64) -> Budget {
    Budget::new(&Limits {
        memory,
        ..Limits::default()
    })
}

#[test]
fn cursor_borrowed_prefixes_handle_missing_ancestors_and_sibling_boundaries() {
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = checkpoint_testdir::remove_tree(&self.0);
        }
    }
    let path = std::env::temp_dir().join(format!(
        "gitread-cursor-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    // Acquire this exact scratch pathname before installing its cleanup.
    std::fs::create_dir(&path).expect("create unique cursor fixture");
    let scratch = Scratch(path);
    std::fs::create_dir_all(scratch.0.join("ab")).unwrap();
    let b = directory_budget(1 << 20);
    let mut cursor = Cursor::new(Dir::open_root(&scratch.0).unwrap(), &b);
    let missing = b"a/x";
    assert!(!cursor.enter(missing).unwrap());
    assert_eq!(cursor.dead, Some(&b"a"[..]));
    assert!(!cursor.enter(b"a/x/deeper").unwrap());
    assert!(cursor.enter(b"ab").unwrap(), "dead a is not ancestor of ab");
    std::fs::create_dir_all(scratch.0.join("a/y")).unwrap();
    assert!(!cursor.enter(missing).unwrap());
    assert_eq!(cursor.dead, Some(&b"a/x"[..]));
    let existing = b"a/y";
    assert!(
        cursor.enter(existing).unwrap(),
        "dead a/x does not hide sibling a/y"
    );
    assert_eq!(cursor.chain.len(), 2);
    assert!(std::ptr::eq(cursor.chain[0].0.as_ptr(), missing.as_ptr()));
    assert!(cursor.enter(b"").unwrap());
    assert!(cursor.chain.is_empty());
    assert!(cursor.dead.is_none());
    drop(cursor);
    assert_eq!(b.live(), 0);

    let zero = directory_budget(0);
    let mut cursor = Cursor::new(Dir::open_root(&scratch.0).unwrap(), &zero);
    assert_eq!(
        cursor.enter(b"ab").unwrap_err().reason,
        Reason::BudgetMemory
    );
    assert!(cursor.chain.is_empty());
    assert_eq!(zero.live(), 0);
}

#[test]
fn read_chunk_len_never_truncates_large_remaining_counts() {
    assert_eq!(read_chunk_len(0, 128 * 1024), 0);
    assert_eq!(read_chunk_len(5, 128 * 1024), 5);
    assert_eq!(
        read_chunk_len(u64::from(u32::MAX) + 1, 128 * 1024),
        128 * 1024
    );
    assert_eq!(read_chunk_len(u64::MAX, 128 * 1024), 128 * 1024);
}
