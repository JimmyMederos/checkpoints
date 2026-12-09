use super::support::{hash, insensitive, manifest, mfile, observation, ofile, plan, posix_policy};
use checkpoint_reconcile::{
    plan_reconcile, Boundary, Conflict, Effect, ObservedKind, ReconcilePolicy, TreeManifest,
    TreeObservation,
};

#[test]
fn protected_names_are_inert_in_the_manifest_and_protected_on_disk() {
    let source = manifest(vec![mfile("sub/.git/hooks/x", 'a', 3, None)]);
    let dest = observation(vec![
        ofile("sub/.git/config", 1, Some('b'), None),
        ofile("stray.txt", 1, Some('c'), None),
    ]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.conflicts,
        vec![
            Conflict::ProtectedByBoundary {
                path: "sub/.git/config".to_string(),
                boundary: Boundary::ProtectedName(".git".to_string()),
            },
            Conflict::InertByBoundary {
                path: "sub/.git/hooks/x".to_string(),
                boundary: Boundary::ProtectedName(".git".to_string()),
            },
        ]
    );
    // Only the stray is deletable.
    assert_eq!(
        plan.effects,
        vec![Effect::Delete {
            path: "stray.txt".to_string(),
            kind: ObservedKind::File,
        }]
    );
}

#[test]
fn store_and_floor_prefixes_protect() {
    let policy = ReconcilePolicy {
        store_prefix: Some(".checkpoint".to_string()),
        floor_prefixes: vec!["node_modules/.state".to_string()],
        ..ReconcilePolicy::default()
    };
    let source = manifest(vec![]);
    let dest = observation(vec![
        ofile(".checkpoint/store/ab/cdef", 1, Some('a'), None),
        ofile("node_modules/.state/session", 1, Some('b'), None),
        ofile("keep.txt", 1, Some('c'), None),
    ]);
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    assert_eq!(
        plan.conflicts,
        vec![
            Conflict::ProtectedByBoundary {
                path: ".checkpoint/store/ab/cdef".to_string(),
                boundary: Boundary::CheckpointStore,
            },
            Conflict::ProtectedByBoundary {
                path: "node_modules/.state/session".to_string(),
                boundary: Boundary::StateFloor,
            },
        ]
    );
    assert_eq!(plan.effects.len(), 1);
}

#[test]
fn ignored_dest_paths_are_protected_by_the_captured_ignore_set() {
    let source = TreeManifest::new(
        None,
        vec!["build".to_string(), "*.log".to_string()],
        None,
        vec![],
    )
    .unwrap();
    let dest = observation(vec![
        ofile("build/out.o", 1, Some('a'), None),
        ofile("x/error.log", 1, Some('b'), None),
        ofile("src/main.rs", 1, Some('c'), None),
    ]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.conflicts,
        vec![
            Conflict::ProtectedByIgnore {
                path: "build/out.o".to_string(),
                kind: ObservedKind::File,
            },
            Conflict::ProtectedByIgnore {
                path: "x/error.log".to_string(),
                kind: ObservedKind::File,
            },
        ]
    );
    assert_eq!(plan.summary.protected, 2);
    assert_eq!(
        plan.effects,
        vec![Effect::Delete {
            path: "src/main.rs".to_string(),
            kind: ObservedKind::File,
        }]
    );
}

#[test]
fn a_scope_disarms_deletes_and_names_only_in_selection_strays() {
    let policy = ReconcilePolicy {
        scope: Some(vec!["src".to_string()]),
        ..ReconcilePolicy::default()
    };
    let source = manifest(vec![mfile("src/a.rs", 'a', 3, None)]);
    let dest = observation(vec![
        ofile("src/a.rs", 3, Some('a'), None),
        ofile("src/stray.rs", 1, Some('b'), None),
        ofile("outside.txt", 1, Some('c'), None),
        ofile(".git/config", 1, Some('d'), None),
    ]);
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    // No deletes anywhere; the in-selection stray is left_alone; the
    // out-of-selection stray and the protected path are NOT NAMED.
    assert!(plan.effects.is_empty());
    assert_eq!(
        plan.conflicts,
        vec![Conflict::LeftAlone {
            path: "src/stray.rs".to_string(),
        }]
    );
    assert_eq!(plan.summary.left_alone, 1);
    assert_eq!(plan.summary.deletes, 0);
}

#[test]
fn scoped_pass_one_only_classifies_selected_manifest_entries() {
    let policy = ReconcilePolicy {
        scope: Some(vec!["src/a.rs".into()]),
        ..posix_policy()
    };
    let source = manifest(vec![
        mfile("src/a.rs", 'a', 3, None),
        mfile("src/changed.rs", 'a', 3, None),
        mfile("src/missing.rs", 'a', 3, None),
    ]);
    let dest = observation(vec![ofile("src/changed.rs", 3, Some('b'), None)]);
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    assert_eq!(plan.effects.len(), 1, "{:?}", plan.effects);
    assert_eq!(plan.summary.creates, 1);
    assert_eq!(plan.summary.updates, 0);
    assert_eq!(plan.summary.deletes, 0);
    assert!(matches!(&plan.effects[0], Effect::CreateFile { path, .. } if path == "src/a.rs"));
}

#[test]
fn the_empty_selector_means_the_whole_root() {
    let policy = ReconcilePolicy {
        scope: Some(vec![String::new()]),
        ..ReconcilePolicy::default()
    };
    let source = manifest(vec![mfile("a.txt", 'a', 3, None)]);
    let dest = observation(vec![ofile("stray.txt", 1, Some('b'), None)]);
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    // Scope active (even though it names everything): deletes disarmed,
    // stray named left_alone.
    assert_eq!(
        plan.conflicts,
        vec![Conflict::LeftAlone {
            path: "stray.txt".to_string(),
        }]
    );
    assert!(matches!(plan.effects[0], Effect::CreateFile { .. }));
}

#[test]
fn the_manifest_scope_applies_when_the_policy_carries_none() {
    let source = TreeManifest::new(None, vec![], Some(vec!["src".to_string()]), vec![]).unwrap();
    let dest = observation(vec![ofile("src/stray.rs", 1, Some('b'), None)]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.conflicts,
        vec![Conflict::LeftAlone {
            path: "src/stray.rs".to_string(),
        }]
    );
}

#[test]
fn policy_scope_overrides_the_manifest_scope() {
    // caller scope ?? payload.scope.
    let source = TreeManifest::new(
        None,
        vec![],
        Some(vec!["src".to_string()]),
        vec![mfile("docs/d.md", 'a', 3, None)],
    )
    .unwrap();
    let policy = ReconcilePolicy {
        scope: Some(vec!["docs".to_string()]),
        ..ReconcilePolicy::default()
    };
    let dest = observation(vec![]);
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    assert!(matches!(plan.effects[0], Effect::CreateFile { .. }));
}

#[test]
fn a_root_mismatch_refuses_without_an_override() {
    let source =
        TreeManifest::new(Some("expected-root".to_string()), vec![], None, vec![]).unwrap();
    let dest = TreeObservation {
        root_id: Some("other-root".to_string()),
        ..observation(vec![])
    };
    let err = plan_reconcile(&source, &dest, &ReconcilePolicy::default()).unwrap_err();
    assert_eq!(err.code, "files/root-mismatch");
}

#[test]
fn an_uncomputed_dest_identity_counts_as_a_mismatch() {
    let source =
        TreeManifest::new(Some("expected-root".to_string()), vec![], None, vec![]).unwrap();
    let err =
        plan_reconcile(&source, &observation(vec![]), &ReconcilePolicy::default()).unwrap_err();
    assert_eq!(err.code, "files/root-mismatch");
}

#[test]
fn accept_different_root_records_the_override() {
    let source =
        TreeManifest::new(Some("expected-root".to_string()), vec![], None, vec![]).unwrap();
    let dest = TreeObservation {
        root_id: Some("actual-root".to_string()),
        ..observation(vec![])
    };
    let policy = ReconcilePolicy {
        accept_different_root: true,
        root_override_captured_for: Some("prove".to_string()),
        ..ReconcilePolicy::default()
    };
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    let over = plan.root_override.expect("override recorded");
    assert_eq!(over.expected_root_id.as_deref(), Some("expected-root"));
    assert_eq!(over.actual_root_id.as_deref(), Some("actual-root"));
    assert_eq!(over.captured_for.as_deref(), Some("prove"));
    assert_eq!(plan.root_id.as_deref(), Some("actual-root"));
}

#[test]
fn other_vcs_metadata_and_the_root_workspace_marker_are_protected_too() {
    let source = manifest(vec![
        mfile(".jj/repo/store", 'a', 3, None),
        mfile("deep/.checkpoint-workspace", 'd', 3, None),
    ]);
    let dest = observation(vec![
        ofile(".sl/store/x", 1, Some('b'), None),
        ofile(".checkpoint-workspace", 1, Some('c'), None),
    ]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.conflicts,
        vec![
            Conflict::ProtectedByBoundary {
                path: ".checkpoint-workspace".to_string(),
                boundary: Boundary::ProtectedName(".checkpoint-workspace".to_string()),
            },
            Conflict::InertByBoundary {
                path: ".jj/repo/store".to_string(),
                boundary: Boundary::ProtectedName(".jj".to_string()),
            },
            Conflict::ProtectedByBoundary {
                path: ".sl/store/x".to_string(),
                boundary: Boundary::ProtectedName(".sl".to_string()),
            },
        ]
    );
    // A marker below the root is ordinary data: it is written.
    assert!(plan
        .effects
        .iter()
        .any(|effect| matches!(effect, Effect::CreateFile { path, .. } if path == "deep/.checkpoint-workspace")));
}

/// HAZARDS W23: a protected name compared byte for byte. On NTFS (and in a
/// Linux casefold directory) `.GIT` opens `.git`, so a manifest entry
/// `.GIT/hooks/post-checkout` was planned as a create and written into the
/// real repository. Where the destination folds names (`fold_boundaries`,
/// set from the destination filesystem), the boundary folds too. Where it
/// does not, `.GIT` is project data that capture saved, and it is restored
/// (review of W23: folding everywhere made such a checkpoint unrestorable).
#[test]
fn a_case_variant_of_a_protected_name_is_protected_where_the_destination_folds() {
    let source = manifest(vec![
        mfile(".GIT/hooks/post-checkout", 'a', 3, None),
        mfile("sub/.Jj/repo/store", 'b', 3, None),
        // The coarse side of the fold: a dotless i is still `.git`.
        mfile(".g\u{0131}t/config", 'c', 3, None),
        mfile(".Checkpoint-Workspace", 'd', 3, None),
        mfile("ok.txt", 'e', 3, None),
    ]);
    let dest = observation(vec![ofile(".Git/config", 1, Some('f'), None)]);

    // A case-sensitive destination: every one is project data.
    let exact = plan(&source, &dest);
    assert_eq!(exact.summary.creates, 5, "{:?}", exact.effects);
    assert_eq!(exact.summary.deletes, 1, "{:?}", exact.effects);
    assert!(!exact
        .conflicts
        .iter()
        .any(|c| matches!(c, Conflict::InertByBoundary { .. })));

    let folding = ReconcilePolicy {
        fold_boundaries: true,
        ..posix_policy()
    };
    let plan = plan_reconcile(&source, &dest, &folding).unwrap();
    let inert: Vec<(&str, &Boundary)> = plan
        .conflicts
        .iter()
        .filter_map(|c| match c {
            Conflict::InertByBoundary { path, boundary } => Some((path.as_str(), boundary)),
            _ => None,
        })
        .collect();
    let git = Boundary::ProtectedName(".git".to_string());
    let jj = Boundary::ProtectedName(".jj".to_string());
    let marker = Boundary::ProtectedName(".checkpoint-workspace".to_string());
    assert_eq!(
        inert,
        vec![
            (".Checkpoint-Workspace", &marker),
            (".GIT/hooks/post-checkout", &git),
            (".g\u{0131}t/config", &git),
            ("sub/.Jj/repo/store", &jj),
        ]
    );
    assert!(plan.conflicts.contains(&Conflict::ProtectedByBoundary {
        path: ".Git/config".to_string(),
        boundary: git.clone(),
    }));
    assert_eq!(
        plan.effects,
        vec![Effect::CreateFile {
            path: "ok.txt".to_string(),
            hash: Some(hash('e')),
            size: Some(3),
            mode: None,
        }]
    );
}

/// HAZARDS W23: the store and floor prefixes compared as strings, so a
/// manifest entry `.Checkpoints/heads/x.json` (the store inside the tree is
/// `.checkpoints`) was written into the store on a case-insensitive volume.
#[test]
fn a_case_variant_of_the_store_or_a_floor_is_protected() {
    let exact = ReconcilePolicy {
        store_prefix: Some(".checkpoints".to_string()),
        floor_prefixes: vec!["node_modules/.state".to_string()],
        ..posix_policy()
    };
    let source = manifest(vec![
        mfile(".Checkpoints/heads/x.json", 'a', 3, None),
        mfile("Node_Modules/.STATE/session", 'b', 3, None),
    ]);
    let dest = observation(vec![ofile(".CHECKPOINTS/store.json", 1, Some('c'), None)]);
    // Case-sensitive: other directories, written and deleted like any.
    let plain = plan_reconcile(&source, &dest, &exact).unwrap();
    assert_eq!(plain.summary.creates, 2);
    assert_eq!(plain.summary.deletes, 1);
    // A destination that is NTFS, FAT, SMB (detected, `for_destination`):
    let policy = exact.for_destination(checkpoint_fs::NameSemantics {
        case_insensitive: true,
        ntfs_names: true,
        uncertain: false,
        may_fold_case: false,
    });
    assert!(policy.fold_boundaries && policy.case_insensitive && policy.ntfs_names);
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    assert!(plan.effects.is_empty(), "{:?}", plan.effects);
    assert_eq!(
        plan.conflicts,
        vec![
            Conflict::ProtectedByBoundary {
                path: ".CHECKPOINTS/store.json".to_string(),
                boundary: Boundary::CheckpointStore,
            },
            Conflict::InertByBoundary {
                path: ".Checkpoints/heads/x.json".to_string(),
                boundary: Boundary::CheckpointStore,
            },
            Conflict::InertByBoundary {
                path: "Node_Modules/.STATE/session".to_string(),
                boundary: Boundary::StateFloor,
            },
        ]
    );
}

/// HAZARDS W23: NTFS resolves an 8.3 short name to its long name, so
/// `GIT~1/hooks/post-checkout` opens `.git/hooks/post-checkout` (the Git
/// CVE-2014-9390 / CVE-2019-1353 class). Which long name a short name stands
/// for is the volume's choice, so on an NTFS or case-insensitive destination
/// every component shaped like a generated short name is refused before
/// anything changes, a superset of the aliases of protected names.
#[test]
fn an_ntfs_destination_refuses_every_possible_short_name_alias() {
    let source = manifest(vec![
        mfile("a.txt", 'a', 3, None),
        mfile("GIT~1/hooks/post-checkout", 'b', 3, None),
        mfile("CHECKP~1/heads/x.json", 'c', 3, None),
        mfile("sub/AB12CD~3.TXT", 'd', 3, None),
        mfile("jj~12/x", 'e', 3, None),
        // Not short-name shaped: kept.
        mfile("notes.txt.~1~", 'f', 3, None),
        mfile("backup~", 'g', 3, None),
        mfile("LONGERNAME~1", 'h', 3, None),
    ]);
    for policy in [
        ReconcilePolicy {
            ntfs_names: true,
            ..posix_policy()
        },
        // An unrecognised filesystem (`uncertain`, W24): may resolve aliases.
        posix_policy().for_destination(checkpoint_fs::NameSemantics {
            uncertain: true,
            may_fold_case: false,
            ..Default::default()
        }),
    ] {
        let err = plan_reconcile(&source, &observation(vec![]), &policy).unwrap_err();
        assert_eq!(err.code, "files/short-name-alias", "{}", err.message);
        let paths: Vec<String> = err
            .detail
            .get("paths")
            .and_then(|p| p.as_array())
            .unwrap()
            .iter()
            .map(|row| {
                row.as_object()
                    .and_then(|o| o.get("path"))
                    .and_then(|p| p.as_str())
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            paths,
            vec![
                "CHECKP~1/heads/x.json",
                "GIT~1/hooks/post-checkout",
                "jj~12/x",
                "sub/AB12CD~3.TXT"
            ]
        );
        assert!(err.message.contains("GIT~1/hooks/post-checkout"));
        assert!(err.message.contains("ckpt take"), "{}", err.message);
    }
    // A POSIX destination has no short names: every one is planned. Nor
    // has a case-insensitive one without Win32 rules (a casefold ext4
    // directory): `doc~1.txt` is just a name there (review, W23 item 3).
    let plan = plan(&source, &observation(vec![]));
    assert_eq!(plan.summary.creates, 8);
    let plan = plan_reconcile(&source, &observation(vec![]), &insensitive()).unwrap();
    assert_eq!(plan.summary.creates, 8);
}

/// W24: below a root that does not fold, a `chattr +F` directory does; a
/// path beneath a listed folding directory is judged by folded boundaries.
#[test]
fn a_path_under_a_folding_directory_is_judged_by_folded_boundaries() {
    let source = manifest(vec![
        mfile("steam/.GIT/hooks/x", 'a', 3, None),
        mfile("other/.GIT/hooks/x", 'b', 3, None),
    ]);
    let policy = ReconcilePolicy {
        folding_dirs: vec!["steam".to_string()],
        ..posix_policy()
    };
    let plan = plan_reconcile(&source, &observation(vec![]), &policy).unwrap();
    assert_eq!(plan.summary.creates, 1, "{:?}", plan.effects);
    assert!(plan.conflicts.contains(&Conflict::InertByBoundary {
        path: "steam/.GIT/hooks/x".to_string(),
        boundary: Boundary::ProtectedName(".git".to_string()),
    }));
    assert!(checkpoint_reconcile::boundary_differs_by_case(
        &posix_policy(),
        "steam/.GIT/hooks/x"
    ));
    assert!(!checkpoint_reconcile::boundary_differs_by_case(
        &posix_policy(),
        "steam/.git/hooks/x"
    ));
}

/// Issue #62: line terminators in file or directory names never bypass
/// manifest ignore rules during restore planning, while unignored strays with
/// line terminators are still planned as deletes.
#[test]
fn ignored_paths_with_line_terminators_are_protected_never_deleted() {
    let source = TreeManifest::new(
        None,
        vec![
            "secret".to_string(),
            "/anchored".to_string(),
            "*.key".to_string(),
            ".env".to_string(),
            "secretname".to_string(),
            "a/**/deep".to_string(),
        ],
        None,
        vec![],
    )
    .unwrap();
    let dest = observation(vec![
        ofile("secret/plain", 1, Some('a'), None),
        ofile("secret/a\nb", 1, Some('a'), None),
        ofile("secret/r\rc", 1, Some('a'), None),
        ofile("secret/u\u{2028}v", 1, Some('a'), None),
        ofile("secret/p\u{2029}q", 1, Some('a'), None),
        ofile("anchored/sub\ndir/leaf", 1, Some('a'), None),
        ofile("d\nx/app.key", 1, Some('b'), None),
        ofile("d\rx/.env", 1, Some('b'), None),
        ofile("d\u{2028}x/secretname", 1, Some('b'), None),
        ofile("a/x\u{2029}y/deep/z\nw", 1, Some('b'), None),
        ofile("stray\nfile.txt", 1, Some('c'), None),
        ofile("secretive/a\nb", 1, Some('c'), None),
    ]);
    let plan = plan(&source, &dest);
    let deletes: Vec<&str> = plan
        .effects
        .iter()
        .filter_map(|e| match e {
            Effect::Delete { path, .. } => Some(path.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deletes, vec!["secretive/a\nb", "stray\nfile.txt"]);
    assert_eq!(plan.summary.protected, 10);
    assert_eq!(plan.summary.deletes, 2);
}

#[test]
fn scoped_undo_matches_apfs_case_and_normalization_spellings_and_refuses_ambiguity() {
    use checkpoint_fs::apfs::ApfsNamePolicy;
    use checkpoint_reconcile::plan::plan_reconcile_with_scoped_undo;
    use std::collections::HashSet;

    // Folding APFS: recorded `Dir/new.txt` matches on-disk `dir/new.txt`,
    // while an unrelated sibling `dir/keep.txt` stays LeftAlone.
    let empty_dir_rescue =
        TreeManifest::new(None, vec![], Some(vec!["Dir".into()]), vec![]).unwrap();
    let dest = observation(vec![
        ofile("dir/new.txt", 3, Some('a'), None),
        ofile("dir/keep.txt", 3, Some('b'), None),
    ]);
    let apfs_policy = ReconcilePolicy {
        apfs_names: Some(ApfsNamePolicy::CONSERVATIVE),
        ..posix_policy()
    };
    let undo = HashSet::from(["Dir/new.txt"]);
    let rp =
        plan_reconcile_with_scoped_undo(&empty_dir_rescue, &dest, &apfs_policy, &undo).unwrap();
    assert_eq!(
        rp.effects,
        vec![Effect::Delete {
            path: "dir/new.txt".into(),
            kind: ObservedKind::File,
        }]
    );
    assert_eq!(
        rp.conflicts,
        vec![Conflict::LeftAlone {
            path: "dir/keep.txt".into(),
        }]
    );

    // APFS NFC/NFD: recorded NFC `Café/new.txt` matches on-disk NFD
    // `Cafe\u{301}/new.txt`, leaving `Cafe\u{301}/keep.txt` alone.
    let nfc_rescue = TreeManifest::new(None, vec![], Some(vec!["Café".into()]), vec![]).unwrap();
    let nfd_dest = observation(vec![
        ofile("Cafe\u{301}/new.txt", 3, Some('a'), None),
        ofile("Cafe\u{301}/keep.txt", 3, Some('b'), None),
    ]);
    let undo = HashSet::from(["Café/new.txt"]);
    let rp = plan_reconcile_with_scoped_undo(&nfc_rescue, &nfd_dest, &apfs_policy, &undo).unwrap();
    assert_eq!(
        rp.effects,
        vec![Effect::Delete {
            path: "Cafe\u{301}/new.txt".into(),
            kind: ObservedKind::File,
        }]
    );
    assert_eq!(
        rp.conflicts,
        vec![Conflict::LeftAlone {
            path: "Cafe\u{301}/keep.txt".into(),
        }]
    );

    // Case-sensitive non-APFS must not fold ASCII case for undo paths.
    let undo = HashSet::from(["Dir/new.txt"]);
    let cs_diff_case =
        plan_reconcile_with_scoped_undo(&empty_dir_rescue, &dest, &posix_policy(), &undo).unwrap();
    assert!(
        cs_diff_case.effects.is_empty(),
        "{:?}",
        cs_diff_case.effects
    );

    // Conservative APFS with ambiguous on-disk siblings refuses rather than guessing.
    let ambiguous_dest = observation(vec![
        ofile("Dir/new.txt", 3, Some('a'), None),
        ofile("dir/new.txt", 3, Some('b'), None),
    ]);
    let err =
        plan_reconcile_with_scoped_undo(&empty_dir_rescue, &ambiguous_dest, &apfs_policy, &undo)
            .expect_err("ambiguous APFS undo target must refuse");
    assert_eq!(err.code, "restore/apfs-name-unproven", "{err}");
}

#[test]
fn folding_dirs_matches_renamed_subdir_without_folding_sibling_case_sensitive_dirs() {
    use checkpoint_reconcile::plan::plan_reconcile_with_scoped_undo;
    use std::collections::HashSet;

    // CS root with a `+F` subfolder `box/`: `box/dir/a.txt` matches renamed
    // `box/DIR/a.txt`, while `Box/dir/a.txt` (CS root) and `other/DIR/b.txt`
    // (CS sibling dir) must stay exact.
    let source = TreeManifest::new(
        None,
        vec![],
        Some(vec![
            "box/dir".into(),
            "box/DIR".into(),
            "other/dir".into(),
            "other/DIR".into(),
            "Box/dir".into(),
        ]),
        vec![
            mfile("box/dir/a.txt", 'a', 7, None),
            mfile("other/dir/b.txt", 'b', 7, None),
        ],
    )
    .unwrap();
    let dest = observation(vec![
        ofile("box/DIR/a.txt", 7, Some('c'), None),
        ofile("box/DIR/new.txt", 3, Some('d'), None),
        ofile("Box/dir/a.txt", 7, Some('e'), None),
        ofile("other/DIR/b.txt", 7, Some('f'), None),
    ]);
    let policy = ReconcilePolicy {
        destination_folding_dirs: vec!["box".into()],
        ..posix_policy()
    };
    let undo = HashSet::from(["box/DIR/a.txt", "box/DIR/new.txt", "other/DIR/b.txt"]);
    let rp = plan_reconcile_with_scoped_undo(&source, &dest, &policy, &undo).unwrap();
    // `box/dir/a.txt` matched `box/DIR/a.txt` as WriteFile, NOT Delete + CreateFile.
    assert!(
        rp.effects.iter().any(|e| matches!(
            e,
            Effect::WriteFile { path, .. } if path == "box/dir/a.txt"
        )),
        "expected WriteFile for box/dir/a.txt under folding dir `box`, got {:?}",
        rp.effects
    );
    assert!(
        !rp.effects.iter().any(|e| matches!(
            e,
            Effect::Delete { path, .. } if path == "box/DIR/a.txt"
        )),
        "must not plan Delete for matched box/DIR/a.txt: {:?}",
        rp.effects
    );
    assert!(
        rp.effects.contains(&Effect::Delete {
            path: "box/DIR/new.txt".into(),
            kind: ObservedKind::File,
        }),
        "expected Delete for created box/DIR/new.txt: {:?}",
        rp.effects
    );
    // CS sibling `other/DIR/b.txt` must NOT fold onto `other/dir/b.txt`.
    assert!(
        rp.effects.iter().any(|e| matches!(
            e,
            Effect::CreateFile { path, .. } if path == "other/dir/b.txt"
        )),
        "CS sibling other/dir/b.txt must stay exact: {:?}",
        rp.effects
    );
    // CS root component `Box/dir/a.txt` must NOT fold onto `box/dir/a.txt`.
    assert!(
        rp.conflicts.contains(&Conflict::LeftAlone {
            path: "Box/dir/a.txt".into(),
        }),
        "CS root sibling Box/dir/a.txt must not fold into box/: {:?}",
        rp.conflicts
    );
}

#[test]
fn scoped_undo_resolves_apfs_parents_without_folding_leaf_names() {
    use checkpoint_fs::apfs::ApfsNamePolicy;
    use checkpoint_reconcile::plan::plan_reconcile_with_scoped_undo;
    use std::collections::HashSet;

    // A user-created case variant of the leaf (`dir/NEW.txt`, `NEW.txt`) must
    // NOT be matched by recorded undo paths `dir/new.txt` / `Dir/new.txt` /
    // `new.txt`: only parent directory components fold.
    let empty_rescue = TreeManifest::new(
        None,
        vec![],
        Some(vec!["Dir".into(), "new.txt".into()]),
        vec![],
    )
    .unwrap();
    let dest = observation(vec![
        ofile("dir/NEW.txt", 18, Some('1'), None),
        ofile("NEW.txt", 18, Some('2'), None),
    ]);
    let apfs_policy = ReconcilePolicy {
        apfs_names: Some(ApfsNamePolicy::CONSERVATIVE),
        ..posix_policy()
    };
    let undo = HashSet::from(["dir/new.txt", "Dir/new.txt", "new.txt"]);
    let rp = plan_reconcile_with_scoped_undo(&empty_rescue, &dest, &apfs_policy, &undo).unwrap();
    assert!(
        rp.effects.is_empty(),
        "user-created leaf case variants must be left alone, got {:?}",
        rp.effects
    );
    assert_eq!(
        rp.conflicts,
        vec![
            Conflict::LeftAlone {
                path: "NEW.txt".into(),
            },
            Conflict::LeftAlone {
                path: "dir/NEW.txt".into(),
            },
        ]
    );
}

#[test]
fn folding_dirs_does_not_fold_case_sensitive_child_inside_folding_parent() {
    // Finding 4: on ext4, a case-sensitive `-F` folder (`box/cs/`) can sit
    // inside a `+F` folder (`box/`). Folding `box/` must NOT fold `box/cs/dir`
    // onto `box/cs/Dir`.
    let source = TreeManifest::new(
        None,
        vec![],
        None,
        vec![
            mfile("box/dir/b.txt", 'b', 5, None),
            mfile("box/cs/Dir/a.txt", 'a', 5, None),
        ],
    )
    .unwrap();
    let dest = observation(vec![
        ofile("box/DIR/b.txt", 5, Some('c'), None),
        ofile("box/cs/dir/a.txt", 5, Some('d'), None),
    ]);
    let policy = ReconcilePolicy {
        destination_folding_dirs: vec!["box".into()],
        ..posix_policy()
    };
    let rp = plan_reconcile(&source, &dest, &policy).unwrap();
    assert!(
        rp.effects.contains(&Effect::Delete {
            path: "box/cs/dir/a.txt".into(),
            kind: ObservedKind::File,
        }),
        "case-sensitive box/cs/dir/a.txt inside folding box/ must be deleted, got {:?}",
        rp.effects
    );
    assert!(
        rp.effects.iter().any(|e| matches!(
            e,
            Effect::CreateFile { path, .. } if path == "box/cs/Dir/a.txt"
        )),
        "expected CreateFile for box/cs/Dir/a.txt, got {:?}",
        rp.effects
    );
    // And `folding_dirs` (boundaries-only fail-closed list) must NEVER widen
    // destination matching on its own.
    let boundary_only = ReconcilePolicy {
        folding_dirs: vec![String::new()],
        ..posix_policy()
    };
    let rp_boundary = plan_reconcile(&source, &dest, &boundary_only).unwrap();
    assert!(
        rp_boundary.effects.contains(&Effect::Delete {
            path: "box/DIR/b.txt".into(),
            kind: ObservedKind::File,
        }),
        "boundary folding_dirs alone must not widen DestinationMatcher: {:?}",
        rp_boundary.effects
    );
}

#[test]
fn collision_folding_dirs_allows_cs_child_pair_and_refuses_folding_parent_pair() {
    // Per-directory case-collision checking (Finding 5a): a `+F` root (`""`)
    // with a `-F` child (`"cs"`) allows `cs/a.txt` + `cs/A.txt` while still
    // refusing collisions inside `""` (`a.txt` + `A.txt`, `cs/a.txt` + `CS/b.txt`)
    // and inside folding subdirectories (`"box"`).
    let policy = ReconcilePolicy {
        collision_folding_dirs: vec![String::new(), "box".into()],
        ..posix_policy()
    };
    let dest = observation(vec![]);

    let cs_child = manifest(vec![
        mfile("cs/a.txt", 'a', 3, None),
        mfile("cs/A.txt", 'b', 3, None),
    ]);
    let rp = plan_reconcile(&cs_child, &dest, &policy)
        .expect("cs/{a.txt,A.txt} in a -F subdir must be allowed");
    assert_eq!(rp.effects.len(), 2);

    let root_pair = manifest(vec![
        mfile("a.txt", 'a', 3, None),
        mfile("A.txt", 'b', 3, None),
    ]);
    let err = plan_reconcile(&root_pair, &dest, &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision");

    let dir_pair = manifest(vec![
        mfile("cs/a.txt", 'a', 3, None),
        mfile("CS/b.txt", 'b', 3, None),
    ]);
    let err = plan_reconcile(&dir_pair, &dest, &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision");

    let folding_sub = manifest(vec![
        mfile("box/a.txt", 'a', 3, None),
        mfile("box/A.txt", 'b', 3, None),
    ]);
    let err = plan_reconcile(&folding_sub, &dest, &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision");
}
