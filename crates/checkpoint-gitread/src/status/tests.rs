
use super::reference::directory_budget;
use super::*;
use crate::budget::Limits;
use crate::index::build::entry;

fn tf(path: &str, mode: u32, fill: u8) -> TreeFile {
    TreeFile {
        path: path.as_bytes().to_vec(),
        mode,
        oid: Oid([fill; 20]),
    }
}

#[test]
fn merge_join_classifies() {
    let head = vec![
        tf("a", MODE_FILE, 1),
        tf("b", MODE_FILE, 2),
        tf("c", MODE_FILE, 3),
        tf("d", MODE_FILE, 4),
        tf("e", MODE_LINK, 5),
    ];
    let mut conflict1 = entry("d", 4);
    conflict1.stage = 1;
    let mut conflict2 = entry("d", 9);
    conflict2.stage = 2;
    let mut link_now_file = entry("e", 5);
    link_now_file.mode = MODE_FILE;
    let idx = [
        entry("a", 1), // same
        entry("b", 9), // modified
        conflict1,     // d: conflicted
        conflict2,
        link_now_file, // e: retyped
        entry("f", 6), // added
    ];
    let idx: Vec<&IndexEntry> = idx.iter().collect();
    let answer = head_vs_index(&head, &idx, &Budget::new(&Limits::default())).unwrap();
    let (staged, unmerged) = &*answer;
    let got: Vec<(&[u8], ChangeKind)> =
        staged.iter().map(|s| (s.path.as_slice(), s.kind)).collect();
    assert_eq!(
        got,
        vec![
            (&b"b"[..], ChangeKind::Modified),
            (&b"c"[..], ChangeKind::Deleted),
            (&b"e"[..], ChangeKind::TypeChanged),
            (&b"f"[..], ChangeKind::Added),
        ]
    );
    assert_eq!(unmerged, &vec![b"d".to_vec()]);
}

#[test]
fn retained_status_changes_share_budget_until_final_alias_drop() {
    let b = directory_budget(1 << 20);
    let head = [tf("a", MODE_FILE, 1)];
    let entries = [entry("a", 2), entry("b", 3)];
    let refs: Vec<_> = entries.iter().collect();
    let answer = head_vs_index(&head, &refs, &b).unwrap();
    let held = b.live();
    assert!(held > 0);
    let alias = answer.clone();
    drop(answer);
    assert_eq!(b.live(), held);
    let next = Budget::with_account(&b.limits, b.account());
    drop(b);
    assert_eq!(next.live(), held);
    std::thread::spawn(move || {
        assert_eq!(alias.0.len(), 2);
        drop(alias);
    })
    .join()
    .unwrap();
    assert_eq!(next.live(), 0);
}

#[test]
fn modified_paths_are_unique_sorted_and_have_an_independent_owner() {
    let b = directory_budget(1 << 20);
    let mut output = b.output();
    let mut staged = output.vec(2).unwrap();
    staged.push(StagedChange {
        path: output.bytes(b"z").unwrap(),
        kind: ChangeKind::Modified,
    });
    staged.push(StagedChange {
        path: output.bytes(b"a").unwrap(),
        kind: ChangeKind::Added,
    });
    let mut worktree = output.vec(1).unwrap();
    worktree.push(WorktreeChange {
        path: output.bytes(b"z").unwrap(),
        kind: WorktreeChangeKind::Modified,
    });
    let status = output.finish(Status {
        staged,
        worktree,
        ..Status::default()
    });
    let original_charge = b.live();
    let paths = status.modified().unwrap();
    let path_charge = b.live() - original_charge;
    assert_eq!(&**paths, &[b"a".to_vec(), b"z".to_vec()]);
    assert_eq!(path_charge, (2 * std::mem::size_of::<Vec<u8>>() + 2) as u64);
    drop(status);
    assert_eq!(
        b.live(),
        path_charge,
        "result does not pin source or temporary refs"
    );
    let alias = paths.clone();
    drop(paths);
    assert_eq!(b.live(), path_charge);
    drop(alias);
    assert_eq!(b.live(), 0);
}

#[test]
fn staged_output_low_memory_refuses_without_leaking_charge() {
    let head = [tf("a", MODE_FILE, 1)];
    let b = directory_budget(std::mem::size_of::<StagedChange>() as u64);
    let error = head_vs_index(&head, &[], &b).unwrap_err();
    assert_eq!(error.reason, Reason::BudgetMemory);
    assert_eq!(b.live(), 0);
}

#[test]
fn racy_rule() {
    let mut e = entry("a", 1);
    e.mtime = (100, 0);
    assert!(racy(&e, Some((100, 5))), "same second, no nanoseconds");
    assert!(!racy(&e, Some((101, 0))));
    assert!(racy(&e, Some((99, 0))));
    e.mtime = (100, 50);
    assert!(racy(&e, Some((100, 50))));
    assert!(racy(&e, Some((100, 40))));
    assert!(!racy(&e, Some((100, 60))));
    assert!(racy(&e, None));
}
