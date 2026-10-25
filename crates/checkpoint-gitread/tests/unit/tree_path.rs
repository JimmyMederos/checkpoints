use super::*;

#[test]
fn rejected_name_preserves_path_payload_pointer_and_capacity() {
    let budget = Budget::new(&crate::Limits::default());
    let mut path = Buffer::new(&budget);
    path.extend_from_slice(&vec![b'p'; MAX_PATH - 1]).unwrap();
    let pointer = path.as_ptr();
    let charge = budget.live();
    let before = path.to_vec();
    let error = append_tree_name(&mut path, b"xy").unwrap_err();
    assert_eq!(error.reason, Reason::UnsupportedPath);
    assert_eq!(error.detail, "a path longer than 64 KiB");
    assert_eq!(&*path, before);
    assert_eq!(path.as_ptr(), pointer);
    assert_eq!(budget.live(), charge);
    append_tree_name(&mut path, b"x").unwrap();
    assert_eq!(path.len(), MAX_PATH);
    assert_eq!(path[MAX_PATH - 1], b'x');
}

#[test]
fn directory_slash_is_not_added_to_the_existing_name_limit() {
    let budget = Budget::new(&crate::Limits::default());
    let mut path = Buffer::new(&budget);
    path.extend_from_slice(&vec![b'p'; MAX_PATH - 1]).unwrap();
    append_tree_name(&mut path, b"d").unwrap();
    path.push(b'/').unwrap();
    assert_eq!(path.len(), MAX_PATH + 1);
    let charge = budget.live();
    assert_eq!(
        append_tree_name(&mut path, b"f").unwrap_err().reason,
        Reason::UnsupportedPath
    );
    assert_eq!(path.len(), MAX_PATH + 1);
    assert_eq!(budget.live(), charge);
}
