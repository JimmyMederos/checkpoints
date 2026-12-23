//! When `gc` closes the head of a workspace, and what `undo` says of it then.

use super::*;

/// ckpt 0.1.1 marked the head as a rescue before its last look at the tree, and
/// left that when it stopped. `gc` asks the record whether the tree is gone.
#[test]
fn an_old_stamp_closes_the_head_only_of_a_workspace_that_is_gone() {
    let sb = Sandbox::new("gc-old-stamp");
    let id = sb.adopt(&sb.tree("w1"));
    assert_eq!(sb.ckpt(&["ws", "save", "w1"]).code, 0);
    sb.stamp_as_0_1_1(&id);
    assert!(!sb.gc_closes(&id, 60), "it is ready");
    let file = sb.store().join(format!("workspaces/{id}.json"));
    let record = fs::read_to_string(&file).unwrap();
    fs::write(&file, &record[..record.len() / 2]).unwrap();
    assert!(!sb.gc_closes(&id, 60), "its record cannot be read");
    fs::remove_file(&file).unwrap();
    assert!(sb.gc_closes(&id, 60), "nothing says that there is a tree");
}

/// The time that the old stamp has is not that of the reclaim that deletes.
#[test]
fn a_reclaim_after_an_old_stamp_keeps_the_saves_for_their_time() {
    let sb = Sandbox::new("gc-new-time");
    let id = sb.adopt(&sb.tree("w1"));
    assert_eq!(sb.ckpt(&["ws", "save", "w1"]).code, 0);
    sb.stamp_as_0_1_1(&id);
    let out = sb.ckpt(&["ws", "reclaim", "w1", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!sb.gc_closes(&id, 29));
    // Of one whose rescue is not whole a person has to look at what is left.
    let file = sb.store().join(format!("workspaces/{id}.json"));
    let record = fs::read_to_string(&file).unwrap();
    let damaged = record.replace(r#""state":"reclaimed""#, r#""state":"damaged""#);
    assert_ne!(damaged, record);
    fs::write(&file, damaged).unwrap();
    assert!(!sb.gc_closes(&id, 60));
    fs::write(&file, record).unwrap();
    assert!(sb.gc_closes(&id, 31));

    // An undo of the save does not make the head again.
    let out = sb.ckpt(&["undo"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(&format!("{id} is gone already")));
    assert!(sb.head(&id).is_none());
    let out = sb.ckpt(&["redo"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("is gone, and is not made again"));
    assert!(sb.head(&id).is_none(), "{}", out.stdout);
}
