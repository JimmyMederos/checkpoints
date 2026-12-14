//! W27 on Windows: the contents walk unlinks a junction as the link it is.
//! The backend's unlink used to open it as a non-directory, which NTFS
//! refuses for a directory junction, so a failed `ws new`'s staging (which
//! git may have filled with a directory link) could not be removed.

use super::*;

#[test]
fn a_junction_in_disposable_contents_is_unlinked_and_its_target_kept() {
    let base = std::env::temp_dir().join(format!("ckpt-ws-delete-junction-{}", std::process::id()));
    let staging = base.join("staging");
    let outside = base.join("outside");
    std::fs::create_dir_all(staging.join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(staging.join("sub").join("f.txt"), b"staged").unwrap();
    std::fs::write(outside.join("keep.txt"), b"OUTSIDE").unwrap();
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(staging.join("sub").join("jn"))
        .arg(&outside)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");

    let dir = PlatformRootedDir::open(&staging).unwrap();
    let removed = remove_contents(&dir, &mut |_| {});
    let left: Vec<_> = std::fs::read_dir(&staging).unwrap().collect();
    let kept = std::fs::read(outside.join("keep.txt"));
    // Unlink any junction a failure left before removing the scratch tree.
    let _ = std::fs::remove_dir(staging.join("sub").join("jn"));
    let _ = std::fs::remove_dir_all(&base);
    removed.unwrap();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(kept.unwrap(), b"OUTSIDE");
}
