use super::{linked_common_dir, windows_common_path};
use crate::fsio::Dir;
use crate::Reason;
use std::path::Path;

#[test]
fn common_path_preserves_drive_and_unc_roots_and_refuses_relative_spellings() {
    for (registry, common) in [
        ("E:/repo/.git/worktrees/wt", "E:/repo/.git"),
        ("E:/worktrees/wt", "E:/"),
        ("//server/share/worktrees/wt", "//server/share/"),
    ] {
        assert_eq!(windows_common_path(registry).unwrap(), Path::new(common));
    }
    for registry in [
        "worktrees/wt",
        "E:worktrees/wt",
        "E:/repo/../worktrees/wt",
        "E:/repo/./worktrees/wt",
        "E:/repo\\..\\other/worktrees/wt",
        "E:/repo\\./worktrees/wt",
    ] {
        assert_eq!(
            windows_common_path(registry).err().unwrap().reason,
            Reason::Worktree
        );
    }
}

#[test]
fn replacing_the_registry_path_cannot_replace_the_held_registry_identity() {
    let parent = std::env::var_os("CKPT_GITREAD_SCRATCH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = parent.join(format!(
        "gitread-common-substitution-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir(&root).unwrap();
    let common = root.join("common");
    let registry = common.join("worktrees/wt");
    std::fs::create_dir_all(&registry).unwrap();
    let held = Dir::open_root(&registry).unwrap();
    let held_id = held.identity().unwrap();
    let text = registry.to_str().unwrap().replace('\\', "/");
    let (opened, id, _) = linked_common_dir(
        &held,
        &text,
        "../..",
        held_id,
        &mut crate::budget::Budget::new(&crate::Limits::default()).output(),
    )
    .unwrap();
    assert_eq!(id, "wt");
    assert_eq!(
        opened.identity().unwrap(),
        Dir::open_root(&common).unwrap().identity().unwrap()
    );
    drop(opened);

    // Windows forbids renaming an ancestor with a live descendant handle.
    // Replace the registry's own pathname while retaining that exact handle.
    std::fs::rename(&registry, root.join("parked-registry")).unwrap();
    std::fs::create_dir_all(&registry).unwrap();
    assert_ne!(
        Dir::open_root(&registry).unwrap().identity().unwrap(),
        held_id
    );
    let error = linked_common_dir(
        &held,
        &text,
        "../..",
        held_id,
        &mut crate::budget::Budget::new(&crate::Limits::default()).output(),
    )
    .err()
    .unwrap();
    assert_eq!(error.reason, Reason::Worktree);
    assert!(error
        .detail
        .contains("is not the git directory named by .git"));
    drop(held);
    if std::env::var_os("CKPT_GITREAD_KEEP").is_some() {
        eprintln!("retained common-path fixture: {}", root.display());
    } else {
        std::fs::remove_dir_all(root).unwrap();
    }
}
