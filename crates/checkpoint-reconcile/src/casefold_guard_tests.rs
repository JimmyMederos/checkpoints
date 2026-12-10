use super::*;

const POSIX: NameSemantics = NameSemantics {
    case_insensitive: false,
    ntfs_names: false,
    uncertain: false,
    may_fold_case: false,
};
const CASEFOLD: NameSemantics = NameSemantics {
    case_insensitive: true,
    ntfs_names: false,
    uncertain: false,
    may_fold_case: false,
};
const NTFS: NameSemantics = NameSemantics {
    case_insensitive: true,
    ntfs_names: true,
    uncertain: false,
    may_fold_case: false,
};
const UNCERTAIN: NameSemantics = NameSemantics {
    case_insensitive: false,
    ntfs_names: false,
    uncertain: true,
    may_fold_case: false,
};
const MAY_FOLD: NameSemantics = NameSemantics {
    case_insensitive: false,
    ntfs_names: false,
    uncertain: false,
    may_fold_case: true,
};

/// A fake per-directory filesystem: `folding` dirs are `+F`, `missing` do
/// not exist, `unreadable` cannot be asked, everything else is `-F`. Every
/// call is recorded.
struct FakeTree {
    folding: &'static [&'static str],
    missing: &'static [&'static str],
    unreadable: &'static [&'static str],
    mounts: &'static [&'static str],
    asked: Vec<String>,
}

impl FakeTree {
    fn new(folding: &'static [&'static str]) -> Self {
        Self {
            folding,
            missing: &[],
            unreadable: &[],
            mounts: &[],
            asked: Vec::new(),
        }
    }

    fn probe(&mut self, dir: &str) -> DirSemanticsProbe {
        self.asked.push(dir.to_string());
        if self.mounts.contains(&dir) {
            DirSemanticsProbe::MountBoundary
        } else if self.missing.contains(&dir) {
            DirSemanticsProbe::NotDir
        } else if self.unreadable.contains(&dir) {
            DirSemanticsProbe::Unreadable
        } else if self.folding.contains(&dir) {
            DirSemanticsProbe::Dir(CASEFOLD)
        } else {
            DirSemanticsProbe::Dir(POSIX)
        }
    }
}

fn run(
    rule: DestinationCaseRule,
    effects: &[&str],
    scope: &[&str],
    context: &[&str],
    tree: &mut FakeTree,
) -> Result<(), CaseRuleRefusal> {
    check_case_rule(rule, effects, scope, context.iter().copied(), &mut |dir| {
        tree.probe(dir)
    })
}

#[test]
fn the_rule_follows_the_root() {
    use DestinationCaseRule::*;
    // ext4/f2fs/tmpfs/bcachefs, `+F` root or not.
    assert_eq!(DestinationCaseRule::of(POSIX, true, false), PerDirectory);
    assert_eq!(DestinationCaseRule::of(CASEFOLD, true, false), PerDirectory);
    // NTFS/FAT/exFAT/SMB, a probed xfs: proven for the whole volume.
    assert_eq!(DestinationCaseRule::of(NTFS, false, false), Uniform);
    assert_eq!(DestinationCaseRule::of(CASEFOLD, false, false), Uniform);
    // btrfs, ramfs, a probed exact xfs.
    assert_eq!(DestinationCaseRule::of(POSIX, false, false), Uniform);
    // 9p/NFS, xfs/overlay without an answer, a root that could not be asked.
    assert_eq!(DestinationCaseRule::of(UNCERTAIN, false, false), Unproven);
    assert_eq!(DestinationCaseRule::of(MAY_FOLD, false, false), Unproven);
    assert_eq!(
        DestinationCaseRule::of(NameSemantics::STRICTEST, false, false),
        Unproven
    );
    // APFS uses its own policy, whatever the semantics say.
    assert_eq!(DestinationCaseRule::of(MAY_FOLD, true, true), Uniform);
}

#[test]
fn a_folding_root_refuses_on_a_per_directory_filesystem() {
    let mut tree = FakeTree::new(&[""]);
    let refused = run(
        DestinationCaseRule::PerDirectory,
        &["cs/a.txt"],
        &[],
        &[],
        &mut tree,
    );
    assert_eq!(
        refused,
        Err(CaseRuleRefusal::FoldingDirectory(String::new()))
    );
    assert_eq!(tree.asked, [""], "the root is asked live, first");

    // A top-level change, and a root that cannot be asked.
    let mut tree = FakeTree::new(&[""]);
    assert_eq!(
        run(
            DestinationCaseRule::PerDirectory,
            &[".CHECKPOINT-WORKSPACE"],
            &[],
            &[],
            &mut tree,
        ),
        Err(CaseRuleRefusal::FoldingDirectory(String::new()))
    );
    for (unreadable, missing) in [(&[""][..], &[][..]), (&[][..], &[""][..])] {
        let mut tree = FakeTree {
            unreadable,
            missing,
            ..FakeTree::new(&[])
        };
        assert_eq!(
            run(
                DestinationCaseRule::PerDirectory,
                &["a.txt"],
                &[],
                &[],
                &mut tree,
            ),
            Err(CaseRuleRefusal::UnreadableDirectory(String::new()))
        );
    }

    // A plan with no changes depends on no case rule.
    let mut tree = FakeTree::new(&[""]);
    assert_eq!(
        run(DestinationCaseRule::PerDirectory, &[], &[], &[], &mut tree,),
        Ok(())
    );
    assert!(tree.asked.is_empty());
}

#[test]
fn a_folding_child_under_a_case_sensitive_root_refuses_naming_it() {
    let mut tree = FakeTree::new(&["box"]);
    let refused = run(
        DestinationCaseRule::PerDirectory,
        &["box/dir/a.txt"],
        &[],
        &[],
        &mut tree,
    );
    assert_eq!(
        refused,
        Err(CaseRuleRefusal::FoldingDirectory("box".into()))
    );

    // A selection rooted in it refuses when the plan changes anything,
    // even a change outside that directory.
    let mut tree = FakeTree::new(&["box"]);
    assert_eq!(
        run(
            DestinationCaseRule::PerDirectory,
            &["top.txt"],
            &["box/dir"],
            &[],
            &mut tree,
        ),
        Err(CaseRuleRefusal::FoldingDirectory("box".into()))
    );

    // A `+F` directory the plan does not touch is not asked.
    let mut tree = FakeTree::new(&["box"]);
    assert_eq!(
        run(
            DestinationCaseRule::PerDirectory,
            &["other/a.txt", "top.txt"],
            &[],
            &[],
            &mut tree,
        ),
        Ok(())
    );
    assert_eq!(tree.asked, ["", "other"]);
}

#[test]
fn an_unreadable_touched_directory_refuses_and_missing_ones_are_not_probed() {
    let mut tree = FakeTree {
        unreadable: &["locked"],
        ..FakeTree::new(&[])
    };
    assert_eq!(
        run(
            DestinationCaseRule::PerDirectory,
            &["locked/a.txt"],
            &[],
            &[],
            &mut tree,
        ),
        Err(CaseRuleRefusal::UnreadableDirectory("locked".into()))
    );

    // `new` does not exist yet: nothing below it is asked, and a write
    // there is judged by `new`'s parent (the root, exact).
    let mut tree = FakeTree {
        missing: &["new"],
        ..FakeTree::new(&[])
    };
    assert_eq!(
        run(
            DestinationCaseRule::PerDirectory,
            &["new/sub/deep/a.txt"],
            &[],
            &[],
            &mut tree,
        ),
        Ok(())
    );
    assert_eq!(tree.asked, ["", "new"]);
}

#[test]
fn probes_one_per_distinct_touched_directory() {
    // 3 changes in `src/a`, 2 in `src/b`, 1 at the root, a delete in `docs`.
    let effects = [
        "src/a/one.rs",
        "src/a/two.rs",
        "src/a/three.rs",
        "src/b/one.rs",
        "src/b/two.rs",
        "README.md",
        "docs/old.md",
    ];
    // A large unchanged context costs nothing on a per-directory filesystem.
    let context: Vec<String> = (0..500).map(|i| format!("vendor/d{i}/f.rs")).collect();
    let context: Vec<&str> = context.iter().map(String::as_str).collect();
    let mut tree = FakeTree::new(&[]);
    run(
        DestinationCaseRule::PerDirectory,
        &effects,
        &[],
        &context,
        &mut tree,
    )
    .unwrap();
    let mut asked = tree.asked.clone();
    asked.sort();
    assert_eq!(asked, ["", "docs", "src", "src/a", "src/b"]);
    // Shallowest first (the root first), each once.
    assert_eq!(tree.asked.len(), 5);
    assert_eq!(tree.asked[0], "");
    assert_eq!(tree.asked.iter().position(|d| d == "src"), Some(2));
}

#[test]
fn uniform_destinations_are_never_probed_or_refused() {
    {
        let mut tree = FakeTree::new(&["", "box"]);
        assert_eq!(
            run(
                DestinationCaseRule::Uniform,
                &["box/A.txt", "box/a.txt"],
                &["box"],
                &["box/A.txt"],
                &mut tree,
            ),
            Ok(())
        );
        assert!(tree.asked.is_empty());
    }
}

#[test]
fn an_unproven_root_refuses_only_where_folding_would_matter() {
    {
        let mut tree = FakeTree::new(&[]);
        // Both spellings written into one directory (xfs ascii-ci R5-5A).
        assert_eq!(
            run(
                DestinationCaseRule::Unproven,
                &["2026/sub/A.txt", "2026/sub/a.txt"],
                &[],
                &["2026/sub/keep_me.txt"],
                &mut tree,
            ),
            Err(CaseRuleRefusal::UnprovenVariants {
                dir: "2026/sub".into(),
                spellings: ["2026/sub/A.txt".into(), "2026/sub/a.txt".into()],
            })
        );
        // One spelling written beside the other, unchanged, on disk.
        assert!(matches!(
            run(
                DestinationCaseRule::Unproven,
                &["2026/sub/a.txt"],
                &[],
                &["2026/sub/A.txt", "2026/sub/a.txt"],
                &mut tree,
            ),
            Err(CaseRuleRefusal::UnprovenVariants { .. })
        ));
        // A directory spelled two ways, and a file named like a directory.
        assert!(matches!(
            run(
                DestinationCaseRule::Unproven,
                &["dir/y.txt"],
                &[],
                &["Dir/x.txt"],
                &mut tree,
            ),
            Err(CaseRuleRefusal::UnprovenVariants { ref dir, .. }) if dir.is_empty()
        ));
        assert!(matches!(
            run(
                DestinationCaseRule::Unproven,
                &["foo/bar.txt"],
                &[],
                &["Foo"],
                &mut tree,
            ),
            Err(CaseRuleRefusal::UnprovenVariants { .. })
        ));
        // Case variants nothing touches, and an ordinary file-to-directory
        // swap under one spelling, are fine.
        assert_eq!(
            run(
                DestinationCaseRule::Unproven,
                &["src/main.rs", "foo", "foo/x"],
                &[],
                &["include/xt_DSCP.h", "include/xt_dscp.h", "src/main.rs"],
                &mut tree,
            ),
            Ok(())
        );
        assert!(tree.asked.is_empty(), "an unproven answer is never asked");
    }
}

#[test]
fn the_refusal_names_the_directory_and_the_issue() {
    let error =
        CaseRuleRefusal::FoldingDirectory("box".into()).to_error(std::path::Path::new("/work"));
    assert_eq!(error.code, CODE);
    let shown = std::path::Path::new("/work").join("box");
    assert!(
        error.message.contains(&shown.display().to_string()),
        "{}",
        error.message
    );
    assert!(error.message.contains(TRACKING_ISSUE), "{}", error.message);
    assert!(
        error.message.ends_with("Nothing was changed"),
        "{}",
        error.message
    );
    assert_eq!(
        error.detail.get("directory").and_then(JsonValue::as_str),
        Some("box")
    );
    assert_eq!(
        error.detail.get("reason").and_then(JsonValue::as_str),
        Some("casefold-directory")
    );
    let hint = |error: &CheckpointError| {
        error
            .detail
            .get("hint")
            .and_then(JsonValue::as_str)
            .unwrap()
            .to_string()
    };
    assert!(hint(&error).contains("chattr -F"), "{}", hint(&error));
    let root =
        CaseRuleRefusal::FoldingDirectory(String::new()).to_error(std::path::Path::new("/work"));
    assert!(root.message.starts_with("/work is"), "{}", root.message);
    let unproven = CaseRuleRefusal::UnprovenVariants {
        dir: "d".into(),
        spellings: ["d/A".into(), "d/a".into()],
    }
    .to_error(std::path::Path::new("/w"));
    assert!(unproven.detail.get("paths").is_some());
    // No directory flag to clear on an unproven filesystem: its own hint.
    assert!(!hint(&unproven).contains("chattr"), "{}", hint(&unproven));
    assert!(hint(&unproven).contains("rename"), "{}", hint(&unproven));
}

/// The live authority on this machine's scratch filesystem (tmpfs or ext4,
/// both per-directory types): real `-F` directories pass, each touched
/// directory is probed once, and `folds_under` never answers from a cache.
#[cfg(target_os = "linux")]
#[test]
fn the_live_authority_probes_each_touched_directory_once_and_never_caches() {
    let base = std::env::temp_dir().join(format!(
        "ckpt-casefold-guard-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("src/a")).unwrap();
    std::fs::create_dir_all(base.join("box/sub")).unwrap();
    let rooted = checkpoint_fs::PlatformRootedDir::open(&base).unwrap();
    let mut authority = LiveTreeAuthority::from_rooted(rooted, &base).unwrap();
    if !authority.supports_per_dir_casefold() {
        // Scratch is on a uniform filesystem: simulate the per-directory one.
        authority.set_per_dir_casefold_root_for_test(false);
    }
    let effects = ["src/a/one.rs", "src/a/two.rs", "new/sub/x.rs"];
    let probe_check = |authority: &LiveTreeAuthority| {
        check_case_rule(
            DestinationCaseRule::PerDirectory,
            &effects,
            &[],
            std::iter::empty(),
            &mut |dir| authority.probe_dir(dir),
        )
    };
    assert_eq!(probe_check(&authority), Ok(()));
    // The root, `src`, `src/a`, `new` (absent, so `new/sub` is skipped).
    assert_eq!(authority.dir_probe_count(), 4);

    // The boundary guard asks live, every time.
    let before = authority.dir_probe_count();
    assert!(!authority.folds_under("box/sub/.GIT/hooks/x"));
    assert!(!authority.folds_under("box/sub/.GIT/hooks/x"));
    assert!(authority.dir_probe_count() >= before + 4);
    authority.set_dir_folds_for_test("box", true);
    assert!(
        authority.folds_under("box/sub/.GIT/hooks/x"),
        "a directory flipped to +F after an earlier answer must fold"
    );
    assert_eq!(
        probe_check(&authority),
        Ok(()),
        "the flip is outside this plan's directories"
    );
    authority.set_dir_folds_for_test("src/a", true);
    assert_eq!(
        probe_check(&authority),
        Err(CaseRuleRefusal::FoldingDirectory("src/a".into()))
    );

    // The ROOT is asked live too, for top-level names as well: a root
    // flipped to `+F` after minting makes `.GIT` the `.git` boundary and
    // `.CHECKPOINT-WORKSPACE` the marker.
    assert!(!authority.folds_under(".GIT/config"));
    assert!(!authority.folds_under(".CHECKPOINT-WORKSPACE"));
    authority.set_dir_folds_for_test("", true);
    assert!(authority.folds_under(".GIT/config"));
    assert!(authority.folds_under(".CHECKPOINT-WORKSPACE"));
    assert!(authority.folds_under("other/.GIT/config"));
    assert_eq!(
        probe_check(&authority),
        Err(CaseRuleRefusal::FoldingDirectory(String::new())),
        "the plan-time check asks the root live, not the minted answer"
    );
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn an_unproven_root_uses_the_widest_fold_any_filesystem_may_apply() {
    // Each pair is one name to some backing filesystem (ext4/f2fs casefold:
    // full fold + NFD; NTFS's table; Turkic dotted I; NFC vs NFD).
    for (written, existing) in [
        ("d/Straße.txt", "d/STRASSE.txt"),
        ("d/ﬁle.txt", "d/file.txt"),
        ("d/caf\u{e9}.txt", "d/cafe\u{301}.txt"),
        ("d/\u{130}.txt", "d/i\u{307}.txt"),
        ("d/\u{212a}.txt", "d/k.txt"),
        ("D\u{200b}ir/x.txt", "Dir/y.txt"),
    ] {
        let mut tree = FakeTree::new(&[]);
        assert!(
            matches!(
                run(
                    DestinationCaseRule::Unproven,
                    &[written],
                    &[],
                    &[existing],
                    &mut tree,
                ),
                Err(CaseRuleRefusal::UnprovenVariants { .. })
            ),
            "{written:?} vs {existing:?}"
        );
    }
    // Distinct names stay distinct.
    let mut tree = FakeTree::new(&[]);
    assert_eq!(
        run(
            DestinationCaseRule::Unproven,
            &["d/cafe.txt"],
            &[],
            &["d/caf\u{e9}.txt", "d/b.txt"],
            &mut tree,
        ),
        Ok(())
    );
}

#[test]
fn an_unproven_roots_scope_roots_are_variants_too() {
    // `take Docs` where the destination holds only `docs`: the scope root
    // is the one context the selection and observation may not repeat.
    let mut tree = FakeTree::new(&[]);
    assert!(matches!(
        run(
            DestinationCaseRule::Unproven,
            &["Docs/new.md"],
            &["docs"],
            &[],
            &mut tree,
        ),
        Err(CaseRuleRefusal::UnprovenVariants { .. })
    ));
}

/// A live unproven root (an `xfs`/overlay that could not be asked): the
/// listing of every touched directory, empty directories and specials the
/// observation never recorded included, is context.
#[cfg(unix)]
#[test]
fn a_live_unproven_root_lists_touched_directories_and_counts_specials() {
    let base = std::env::temp_dir().join(format!(
        "ckpt-casefold-unproven-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("2026/Empty")).unwrap();
    let rooted = checkpoint_fs::PlatformRootedDir::open(&base).unwrap();
    let mut authority = LiveTreeAuthority::from_rooted(rooted, &base).unwrap();
    authority.per_dir_casefold = false;
    authority.names = MAY_FOLD;
    if authority.apfs_names().is_some() {
        // APFS has its own policy; the rule is never Unproven there.
        std::fs::remove_dir_all(base).unwrap();
        return;
    }
    let source = TreeManifest::new(None, vec![], None, vec![]).unwrap();
    let effect = |path: &str| Effect::CreateFile {
        path: path.into(),
        hash: None,
        size: None,
        mode: None,
    };
    let check = |effects: &[Effect], dest: &TreeObservation| {
        refuse_unsupported_case_rule(&authority, effects, None, None, &source, dest)
    };

    // An empty directory is in no observation: only the listing names it.
    let refused = check(&[effect("2026/empty/new.txt")], &TreeObservation::empty()).unwrap_err();
    assert_eq!(refused.code, CODE, "{}", refused.message);
    assert_eq!(
        refused.detail.get("reason").and_then(JsonValue::as_str),
        Some("case-folding-unproven")
    );
    assert!(check(&[effect("2026/other/new.txt")], &TreeObservation::empty()).is_ok());

    // A special file the walk could not claim is a variant as well.
    let dest = TreeObservation {
        specials: vec![crate::manifest::SpecialEntry {
            path: "2026/Pipe".into(),
            kind: crate::manifest::SpecialKind::Fifo,
        }],
        ..TreeObservation::empty()
    };
    assert_eq!(check(&[effect("2026/pipe")], &dest).unwrap_err().code, CODE);
    std::fs::remove_dir_all(base).unwrap();
}

/// The executor's check sees what the plan's effects do not: a pass after
/// an unconfirmed durability barrier rewrites every entry, so every entry's
/// directories are judged, and an overwrite of a file edited after
/// planning is a change.
#[cfg(target_os = "linux")]
#[test]
fn the_execute_time_check_counts_rewrites_and_announced_changes() {
    let base = std::env::temp_dir().join(format!(
        "ckpt-casefold-exec-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("box")).unwrap();
    let rooted = checkpoint_fs::PlatformRootedDir::open(&base).unwrap();
    let mut authority = LiveTreeAuthority::from_rooted(rooted, &base).unwrap();
    if !authority.supports_per_dir_casefold() {
        authority.set_per_dir_casefold_root_for_test(false);
    }
    authority.set_dir_folds_for_test("box", true);
    let entries = vec![ManifestEntry::File {
        path: "box/a.txt".into(),
        digest: "0".repeat(64),
        size: 1,
        mode: None,
    }];
    let none = std::collections::HashSet::new();
    let quiet = Announcement::default();
    // Byte-identical and not rewritten: nothing changes, nothing refuses.
    assert!(refuse_for_execution(&authority, &entries, &[], &quiet, false, &none).is_ok());
    // Rewritten after an unconfirmed barrier: a write into `box`.
    let refused = refuse_for_execution(&authority, &entries, &[], &quiet, true, &none).unwrap_err();
    assert_eq!(refused.code, CODE);
    assert_eq!(
        refused.detail.get("directory").and_then(JsonValue::as_str),
        Some("box")
    );
    // A protected (skipped) entry is never written, so never judged.
    let skipped: std::collections::HashSet<&str> = ["box/a.txt"].into();
    assert!(refuse_for_execution(&authority, &entries, &[], &quiet, true, &skipped).is_ok());
    // An overwrite the announcement measured (the file was edited after
    // the plan was made from an identical copy).
    let edited = Announcement {
        overwrites: vec![crate::announce::OverwriteRow {
            path: "box/a.txt".into(),
            bytes_at_risk: 1,
            new_size: Some(1),
            is_link: false,
        }],
        ..Announcement::default()
    };
    assert_eq!(
        refuse_for_execution(&authority, &entries, &[], &edited, false, &none)
            .unwrap_err()
            .code,
        CODE
    );
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_mount_point_is_never_entered_or_called_a_case_rule() {
    // `sub` is a mount point (the walk stopped at it): nothing beyond it is
    // asked, and the change there is left to the operation, which meets the
    // same boundary and refuses it as a mount.
    let mut tree = FakeTree {
        mounts: &["sub"],
        ..FakeTree::new(&["sub/inner"])
    };
    assert_eq!(
        run(
            DestinationCaseRule::PerDirectory,
            &["sub/inner/extra.txt", "top.txt"],
            &[],
            &[],
            &mut tree,
        ),
        Ok(())
    );
    assert_eq!(tree.asked, ["", "sub"]);
}

/// Paths the announcement could not place (a file in the way that the plan
/// deletes, so preflight clears them) are written too: they count.
#[cfg(target_os = "linux")]
#[test]
fn the_execute_time_check_counts_writes_the_announcement_could_not_place() {
    let base = std::env::temp_dir().join(format!(
        "ckpt-casefold-refused-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("box")).unwrap();
    let rooted = checkpoint_fs::PlatformRootedDir::open(&base).unwrap();
    let mut authority = LiveTreeAuthority::from_rooted(rooted, &base).unwrap();
    if !authority.supports_per_dir_casefold() {
        authority.set_per_dir_casefold_root_for_test(false);
    }
    authority.set_dir_folds_for_test("box", true);
    let entries = vec![ManifestEntry::File {
        path: "box/sub/a.txt".into(),
        digest: "0".repeat(64),
        size: 1,
        mode: None,
    }];
    let none = std::collections::HashSet::new();
    let refused_write = Announcement {
        write_refused: vec![crate::announce::RefusedWrite {
            path: "box/sub/a.txt".into(),
            kind: crate::announce::RefusalKind::OutsideRoot(std::path::PathBuf::from("/x")),
        }],
        ..Announcement::default()
    };
    assert_eq!(
        refuse_for_execution(&authority, &entries, &[], &refused_write, false, &none)
            .unwrap_err()
            .code,
        CODE
    );
    std::fs::remove_dir_all(base).unwrap();
}

/// On an unproven root every writable entry counts, measured or not: two
/// spellings of one name in the checkpoint refuse even when this run's
/// measurement saw nothing to write (a file edited after it would be).
#[cfg(unix)]
#[test]
fn an_unproven_root_counts_every_entry_at_execution() {
    let base = std::env::temp_dir().join(format!(
        "ckpt-casefold-unproven-exec-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("2026/sub")).unwrap();
    let rooted = checkpoint_fs::PlatformRootedDir::open(&base).unwrap();
    let mut authority = LiveTreeAuthority::from_rooted(rooted, &base).unwrap();
    authority.per_dir_casefold = false;
    authority.names = MAY_FOLD;
    if authority.apfs_names().is_some() {
        std::fs::remove_dir_all(base).unwrap();
        return;
    }
    let file = |path: &str| ManifestEntry::File {
        path: path.into(),
        digest: "0".repeat(64),
        size: 1,
        mode: None,
    };
    let none = std::collections::HashSet::new();
    let quiet = Announcement::default();
    let entries = vec![file("2026/sub/A.txt"), file("2026/sub/a.txt")];
    let refused =
        refuse_for_execution(&authority, &entries, &[], &quiet, false, &none).unwrap_err();
    assert_eq!(refused.code, CODE);
    // No variants: nothing refused.
    let entries = vec![file("2026/sub/A.txt"), file("2026/sub/b.txt")];
    assert!(refuse_for_execution(&authority, &entries, &[], &quiet, false, &none).is_ok());
    std::fs::remove_dir_all(base).unwrap();
}

/// A flags ioctl that failed for another reason leaves semantics that fold
/// boundaries without saying the directory is case-insensitive: refused as
/// unreadable, not as casefold.
#[test]
fn an_unread_flag_is_refused_as_unreadable_not_casefold() {
    assert_eq!(case_rule_of(MAY_FOLD), DirCaseRule::Unknown);
    assert_eq!(case_rule_of(UNCERTAIN), DirCaseRule::Unknown);
    assert_eq!(case_rule_of(CASEFOLD), DirCaseRule::Folds);
    assert_eq!(case_rule_of(POSIX), DirCaseRule::Exact);
    let mut probe = |dir: &str| {
        if dir == "box" {
            DirSemanticsProbe::Dir(MAY_FOLD)
        } else {
            DirSemanticsProbe::Dir(POSIX)
        }
    };
    assert_eq!(
        check_per_directory(&["".into(), "box".into()], &mut probe),
        Err(CaseRuleRefusal::UnreadableDirectory("box".into()))
    );
    let part_way = CaseRuleRefusal::FoldingDirectory("box".into()).to_error_part_way(
        std::path::Path::new("/w"),
        "2 path(s) were already deleted",
        "Run `ckpt restore-files --continue` (or `--abort`).",
    );
    assert!(!part_way.message.contains("Nothing was changed"));
    assert!(part_way.message.contains("2 path(s) were already deleted"));
    assert!(part_way.message.contains("--abort"));
}
