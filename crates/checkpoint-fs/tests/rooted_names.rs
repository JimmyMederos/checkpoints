#![cfg(any(target_os = "linux", target_os = "macos", windows))]

mod support;

use checkpoint_fs::{PlatformRootedDir, PublishOptions, MAX_PATH_COMPONENTS};
use support::TempDir;

#[test]
fn staged_promotion_requires_one_destination_name() {
    let base = TempDir::new("promote-name");
    let root = PlatformRootedDir::open(base.path()).unwrap();
    std::fs::create_dir(base.path().join("nested")).unwrap();
    let options = PublishOptions::ATOMIC_ONLY;

    for no_replace in [false, true] {
        let staged = root
            .stage_named_publication("tmp", "stage", b"bytes", options)
            .unwrap();
        let result = if no_replace {
            staged.promote_noreplace("", "nested/final", options)
        } else {
            staged.promote("", "nested/final", options)
        };
        assert_eq!(result.unwrap_err().code, "fs/path-invalid");
        assert!(!base.path().join("nested/final").exists());
        assert!(!base.path().join("tmp/stage").exists());
    }
}

#[test]
fn durable_promote_requires_one_name_on_each_side() {
    let base = TempDir::new("durable-promote-names");
    let parent = base.path().join("parent");
    std::fs::create_dir_all(parent.join("nested")).unwrap();
    std::fs::write(parent.join("nested/stage"), b"nested").unwrap();
    std::fs::write(parent.join("stage"), b"direct").unwrap();
    let root = PlatformRootedDir::open(base.path()).unwrap();

    for (staging, final_name) in [("nested/stage", "final"), ("stage", "nested/final")] {
        let err = root
            .durable_promote("parent", staging, final_name, PublishOptions::ATOMIC_ONLY)
            .unwrap_err();
        assert_eq!(err.code, "fs/path-invalid");
        assert_eq!(
            std::fs::read(parent.join(staging)).unwrap(),
            if staging == "stage" {
                b"direct"
            } else {
                b"nested"
            }
        );
        assert!(!parent.join(final_name).exists());
    }
}

#[test]
fn walking_refuses_names_outside_the_component_contract() {
    let base = TempDir::new("walk-name");
    let root = PlatformRootedDir::open(base.path()).unwrap();
    std::fs::create_dir_all(base.path().join("parent/child")).unwrap();
    let dir = root.walk_root().unwrap();
    for name in [
        "",
        ".",
        "..",
        "parent/child",
        r"parent\child",
        "CoM1.txt",
        "trailing.",
    ] {
        // The diagnostic path cannot vouch for the actual name.
        let rel = "diagnostic";
        for error in [
            root.walk_open_dir(&dir, name, rel).err(),
            root.walk_open_dir_no_xdev(&dir, name, rel).err(),
            root.walk_metadata(&dir, name, rel).err(),
            root.walk_read_link(&dir, name, rel).err(),
        ] {
            assert_eq!(
                error.expect("invalid component accepted").code,
                "fs/path-invalid",
                "{name:?}"
            );
        }
    }
    for name in ["", ".", "..", "parent/child", "parent/", "parent\0"] {
        for error in [
            root.walk_open_listed_dir(&dir, name, name).err(),
            root.walk_listed_metadata(&dir, name, name).err(),
        ] {
            assert_eq!(
                error.expect("invalid listing name accepted").code,
                "fs/path-invalid",
                "{name:?}"
            );
        }
    }
}

#[test]
fn child_roots_keep_the_parents_forbidden_identities() {
    let base = TempDir::new("child-root-forbidden");
    std::fs::create_dir_all(base.path().join("child/blocked")).unwrap();
    let mut root = PlatformRootedDir::open(base.path()).unwrap();
    let child_id = PlatformRootedDir::open(&base.path().join("child"))
        .unwrap()
        .identity();
    let blocked_id = PlatformRootedDir::open(&base.path().join("child/blocked"))
        .unwrap()
        .identity();
    root.forbid_identity(blocked_id);

    let children = [
        root.open_child_root("child"),
        root.open_child_root_read("child"),
        root.open_child_root_across_mounts("child", child_id),
        root.open_child_root_no_xdev("child"),
    ];
    for child in children {
        assert_eq!(
            child.unwrap().read_dir("blocked").unwrap_err().code,
            "fs/forbidden-identity"
        );
    }

    root.forbid_identity(child_id);
    let children = [
        root.open_child_root("child"),
        root.open_child_root_read("child"),
        root.open_child_root_across_mounts("child", child_id),
        root.open_child_root_no_xdev("child"),
    ];
    for child in children {
        assert_eq!(
            child.err().expect("forbidden child root accepted").code,
            "fs/forbidden-identity"
        );
    }
}

#[test]
fn publication_enforces_the_max_component_depth_boundary() {
    let base = TempDir::new("depth-boundary");
    // A regular file at the first segment turns any path that passes C5
    // validation into `fs/type-mismatch` without creating 511 nested dirs.
    std::fs::write(base.path().join("d"), b"blocker").unwrap();
    let root = PlatformRootedDir::open(base.path()).unwrap();
    let options = PublishOptions::ATOMIC_ONLY;
    let parent_512 = vec!["d"; MAX_PATH_COMPONENTS].join("/");
    let parent_511 = vec!["d"; MAX_PATH_COMPONENTS - 1].join("/");

    // Staging: 512-component parent + child (513 total) refuses at C5;
    // 511-component parent + child (512 total) passes C5 and reaches the walk.
    assert_eq!(
        root.stage_named_publication(&parent_512, "stage", b"bytes", options)
            .err()
            .expect("513-component staging path accepted")
            .code,
        "fs/path-invalid"
    );
    assert_eq!(
        root.stage_named_publication(&parent_511, "stage", b"bytes", options)
            .err()
            .expect("expected blocker type mismatch")
            .code,
        "fs/type-mismatch"
    );

    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            root.open_publication_staging(&parent_512)
                .err()
                .expect("512-component staging parent accepted")
                .code,
            "fs/path-invalid"
        );
        assert_eq!(
            root.open_publication_staging(&parent_511)
                .err()
                .expect("expected blocker type mismatch")
                .code,
            "fs/type-mismatch"
        );
    }

    // Staged promotion (both replace and no-replace).
    for no_replace in [false, true] {
        let staged = root
            .stage_named_publication("tmp", "stage", b"bytes", options)
            .unwrap();
        let err = if no_replace {
            staged.promote_noreplace(&parent_512, "final", options)
        } else {
            staged.promote(&parent_512, "final", options)
        }
        .unwrap_err();
        assert_eq!(err.code, "fs/path-invalid");
        assert!(!base.path().join("tmp/stage").exists());

        let staged = root
            .stage_named_publication("tmp", "stage", b"bytes", options)
            .unwrap();
        let err = if no_replace {
            staged.promote_noreplace(&parent_511, "final", options)
        } else {
            staged.promote(&parent_511, "final", options)
        }
        .unwrap_err();
        assert_eq!(err.code, "fs/type-mismatch");
        assert!(!base.path().join("tmp/stage").exists());
    }

    // Same-directory durable_promote.
    assert_eq!(
        root.durable_promote(&parent_512, "stage", "final", options)
            .unwrap_err()
            .code,
        "fs/path-invalid"
    );
    assert_eq!(
        root.durable_promote(&parent_511, "stage", "final", options)
            .unwrap_err()
            .code,
        "fs/type-mismatch"
    );
}
