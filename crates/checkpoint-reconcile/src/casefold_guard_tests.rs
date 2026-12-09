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
    asked: Vec<String>,
}

impl FakeTree {
    fn new(folding: &'static [&'static str]) -> Self {
        Self {
            folding,
            missing: &[],
            unreadable: &[],
            asked: Vec::new(),
        }
    }

    fn probe(&mut self, dir: &str) -> DirSemanticsProbe {
        self.asked.push(dir.to_string());
        if self.missing.contains(&dir) {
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
    root: NameSemantics,
    effects: &[&str],
    scope: &[&str],
    context: &[&str],
    tree: &mut FakeTree,
) -> Result<(), CaseRuleRefusal> {
    check_case_rule(
        rule,
        root,
        effects,
        scope,
        context.iter().copied(),
        &mut |dir| tree.probe(dir),
    )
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
    let mut tree = FakeTree::new(&[]);
    let refused = run(
        DestinationCaseRule::PerDirectory,
        CASEFOLD,
        &["cs/a.txt"],
        &[],
        &[],
        &mut tree,
    );
    assert_eq!(
        refused,
        Err(CaseRuleRefusal::FoldingDirectory(String::new()))
    );
    assert!(
        tree.asked.is_empty(),
        "the root is answered by its held handle"
    );

    // A plan with no changes depends on no case rule.
    assert_eq!(
        run(
            DestinationCaseRule::PerDirectory,
            CASEFOLD,
            &[],
            &[],
            &[],
            &mut tree,
        ),
        Ok(())
    );
}

#[test]
fn a_folding_child_under_a_case_sensitive_root_refuses_naming_it() {
    let mut tree = FakeTree::new(&["box"]);
    let refused = run(
        DestinationCaseRule::PerDirectory,
        POSIX,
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
            POSIX,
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
            POSIX,
            &["other/a.txt", "top.txt"],
            &[],
            &[],
            &mut tree,
        ),
        Ok(())
    );
    assert_eq!(tree.asked, vec!["other".to_string()]);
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
            POSIX,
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
            POSIX,
            &["new/sub/deep/a.txt"],
            &[],
            &[],
            &mut tree,
        ),
        Ok(())
    );
    assert_eq!(tree.asked, vec!["new".to_string()]);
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
        POSIX,
        &effects,
        &[],
        &context,
        &mut tree,
    )
    .unwrap();
    let mut asked = tree.asked.clone();
    asked.sort();
    assert_eq!(asked, ["docs", "src", "src/a", "src/b"]);
    // Shallowest first, each once.
    assert_eq!(tree.asked.len(), 4);
    assert_eq!(tree.asked.iter().position(|d| d == "src"), Some(1));
}

#[test]
fn uniform_destinations_are_never_probed_or_refused() {
    for root in [POSIX, NTFS, CASEFOLD] {
        let mut tree = FakeTree::new(&["box"]);
        assert_eq!(
            run(
                DestinationCaseRule::Uniform,
                root,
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
    for root in [UNCERTAIN, MAY_FOLD] {
        let mut tree = FakeTree::new(&[]);
        // Both spellings written into one directory (xfs ascii-ci R5-5A).
        assert_eq!(
            run(
                DestinationCaseRule::Unproven,
                root,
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
                root,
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
                root,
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
                root,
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
                root,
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
    assert!(error.message.contains("/work/box"), "{}", error.message);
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
    let root =
        CaseRuleRefusal::FoldingDirectory(String::new()).to_error(std::path::Path::new("/work"));
    assert!(root.message.starts_with("/work is"), "{}", root.message);
    let unproven = CaseRuleRefusal::UnprovenVariants {
        dir: "d".into(),
        spellings: ["d/A".into(), "d/a".into()],
    }
    .to_error(std::path::Path::new("/w"));
    assert!(unproven.detail.get("paths").is_some());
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
            authority.name_semantics(),
            &effects,
            &[],
            std::iter::empty(),
            &mut |dir| authority.probe_dir(dir),
        )
    };
    assert_eq!(probe_check(&authority), Ok(()));
    // `src`, `src/a`, `new` (absent, so `new/sub` is skipped).
    assert_eq!(authority.dir_probe_count(), 3);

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
    std::fs::remove_dir_all(base).unwrap();
}
