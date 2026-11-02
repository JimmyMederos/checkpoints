//! Planner unit scenarios — one test per decision class of the planner,
//! exercised against the pure planner.

use checkpoint_format::ContentHash;
use checkpoint_reconcile::{
    plan_reconcile, Boundary, Conflict, Effect, ManifestEntry, ObservedEntry, ObservedKind,
    ReconcilePlan, ReconcilePolicy, SpecialEntry, SpecialKind, TreeManifest, TreeObservation,
};

fn hash(ch: char) -> String {
    ch.to_string().repeat(64)
}

fn mfile(path: &str, h: char, size: u64, mode: Option<u32>) -> ManifestEntry {
    ManifestEntry::File {
        path: path.to_string(),
        hash: Some(hash(h)),
        size: Some(size),
        mode,
    }
}

fn mlink(path: &str, target: &str) -> ManifestEntry {
    ManifestEntry::Link {
        path: path.to_string(),
        target: target.to_string(),
    }
}

fn ofile(path: &str, size: u64, h: Option<char>, mode: Option<u32>) -> ObservedEntry {
    ObservedEntry::File {
        path: path.to_string(),
        size,
        hash: h.map(|c| ContentHash::new(hash(c)).unwrap()),
        mode,
    }
}

fn olink(path: &str, target: &str) -> ObservedEntry {
    ObservedEntry::Link {
        path: path.to_string(),
        target: target.to_string(),
    }
}

fn manifest(entries: Vec<ManifestEntry>) -> TreeManifest {
    TreeManifest::new(None, vec![], None, entries).unwrap()
}

fn observation(entries: Vec<ObservedEntry>) -> TreeObservation {
    TreeObservation {
        root_id: None,
        entries,
        specials: vec![],
    }
}

/// The planner is pure, so these units pin it under the POSIX policy (a case
/// sensitive destination whose modes are observable, whose boundaries compare
/// exactly and which has no short-name aliases), whatever platform runs them.
/// Every name rule is spelled out: the platform default differs on Windows
/// (`ReconcilePolicy::default`: case-insensitive, folded boundaries, aliases
/// refused, modes unobservable) and is pinned by the Windows test below.
fn posix_policy() -> ReconcilePolicy {
    ReconcilePolicy {
        case_insensitive: false,
        fold_destination_dirs: false,
        ntfs_names: false,
        fold_boundaries: false,
        refuse_aliases: false,
        mode_observable: true,
        ..ReconcilePolicy::default()
    }
}

fn plan(source: &TreeManifest, dest: &TreeObservation) -> ReconcilePlan {
    plan_reconcile(source, dest, &posix_policy()).unwrap()
}

#[test]
fn empty_destination_is_all_creates() {
    let source = manifest(vec![
        mfile("a.txt", 'a', 3, Some(0o644)),
        mlink("ln", "a.txt"),
    ]);
    let plan = plan(&source, &observation(vec![]));
    assert_eq!(
        plan.effects,
        vec![
            Effect::CreateFile {
                path: "a.txt".to_string(),
                hash: Some(hash('a')),
                size: Some(3),
                mode: Some(0o644),
            },
            Effect::CreateLink {
                path: "ln".to_string(),
                target: "a.txt".to_string(),
            },
        ]
    );
    assert!(plan.conflicts.is_empty());
    assert_eq!(plan.summary.creates, 2);
    assert_eq!(plan.summary.updates, 0);
}

#[test]
fn identical_file_plans_nothing() {
    let source = manifest(vec![mfile("a.txt", 'a', 3, Some(0o644))]);
    let dest = observation(vec![ofile("a.txt", 3, Some('a'), Some(0o644))]);
    let plan = plan(&source, &dest);
    assert!(plan.effects.is_empty());
    assert!(plan.conflicts.is_empty());
}

#[test]
fn changed_bytes_plan_an_update() {
    let source = manifest(vec![mfile("a.txt", 'a', 3, None)]);
    let dest = observation(vec![ofile("a.txt", 3, Some('b'), None)]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.effects,
        vec![Effect::WriteFile {
            path: "a.txt".to_string(),
            hash: Some(hash('a')),
            size: Some(3),
            mode: None,
            prior: ObservedKind::File,
        }]
    );
    assert_eq!(plan.summary.updates, 1);
}

#[test]
fn size_mismatch_plans_an_update_even_with_matching_hash_claim() {
    // The asymmetric predicate: size AND hash must both match
    let source = manifest(vec![mfile("a.txt", 'a', 3, None)]);
    let dest = observation(vec![ofile("a.txt", 99, Some('a'), None)]);
    let plan = plan(&source, &dest);
    assert!(matches!(plan.effects[0], Effect::WriteFile { .. }));
}

#[test]
fn unproven_destination_file_plans_an_update() {
    // hash: None on the observation = NOT PROVEN, fails closed (law #33).
    let source = manifest(vec![mfile("a.txt", 'a', 3, None)]);
    let dest = observation(vec![ofile("a.txt", 3, None, None)]);
    let plan = plan(&source, &dest);
    assert!(matches!(plan.effects[0], Effect::WriteFile { .. }));
}

#[test]
fn malformed_manifest_hash_claim_plans_an_update() {
    // Not a /^[0-9a-f]{64}$/ string: the predicate can never match
    // so the plan is always "write it".
    let source = manifest(vec![ManifestEntry::File {
        path: "a.txt".to_string(),
        hash: Some("not-a-hash".to_string()),
        size: Some(3),
        mode: None,
    }]);
    let dest = observation(vec![ofile("a.txt", 3, Some('a'), None)]);
    let plan = plan(&source, &dest);
    assert!(matches!(
        plan.effects[0],
        Effect::WriteFile {
            ref hash,
            ..
        } if *hash == Some("not-a-hash".to_string())
    ));
}

#[test]
fn missing_size_claim_plans_an_update() {
    let source = manifest(vec![ManifestEntry::File {
        path: "a.txt".to_string(),
        hash: Some(hash('a')),
        size: None,
        mode: None,
    }]);
    let dest = observation(vec![ofile("a.txt", 3, Some('a'), None)]);
    let plan = plan(&source, &dest);
    assert!(matches!(plan.effects[0], Effect::WriteFile { .. }));
}

#[test]
fn matching_bytes_with_differing_mode_plan_a_masked_chmod() {
    let source = manifest(vec![mfile("run.sh", 'a', 3, Some(0o755))]);
    let dest = observation(vec![ofile("run.sh", 3, Some('a'), Some(0o644))]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.effects,
        vec![Effect::Chmod {
            path: "run.sh".to_string(),
            mode: 0o755,
        }]
    );
    assert_eq!(plan.summary.chmods, 1);
}

#[test]
fn chmod_is_masked_to_permission_bits() {
    // A claim carrying bits outside MODE_MASK is applied masked
    let source = manifest(vec![mfile("run.sh", 'a', 3, Some(0o100755))]);
    let dest = observation(vec![ofile("run.sh", 3, Some('a'), Some(0o644))]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.effects,
        vec![Effect::Chmod {
            path: "run.sh".to_string(),
            mode: 0o755,
        }]
    );
}

#[test]
fn no_mode_claim_never_plans_a_chmod() {
    let source = manifest(vec![mfile("a.txt", 'a', 3, None)]);
    let dest = observation(vec![ofile("a.txt", 3, Some('a'), Some(0o777))]);
    let plan = plan(&source, &dest);
    assert!(plan.effects.is_empty());
}

#[test]
fn unobservable_modes_never_plan_a_chmod() {
    let source = manifest(vec![mfile("a.txt", 'a', 3, Some(0o755))]);
    // Platform cannot observe modes, or the observer could not read one:
    // unenforceable, not differs.
    let dest = observation(vec![ofile("a.txt", 3, Some('a'), None)]);
    let plan = plan(&source, &dest);
    assert!(plan.effects.is_empty());

    let policy = ReconcilePolicy {
        mode_observable: false,
        ..ReconcilePolicy::default()
    };
    let dest = observation(vec![ofile("a.txt", 3, Some('a'), Some(0o644))]);
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    assert!(plan.effects.is_empty());
}

#[test]
fn unclaimed_destination_file_is_deleted() {
    let source = manifest(vec![]);
    let dest = observation(vec![ofile("stray.txt", 1, Some('a'), None)]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.effects,
        vec![Effect::Delete {
            path: "stray.txt".to_string(),
            kind: ObservedKind::File,
        }]
    );
    assert_eq!(plan.summary.deletes, 1);
}

#[test]
fn a_link_where_the_manifest_wants_a_file_is_an_update() {
    let source = manifest(vec![mfile("x", 'a', 3, None)]);
    let dest = observation(vec![olink("x", "elsewhere")]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.effects,
        vec![Effect::WriteFile {
            path: "x".to_string(),
            hash: Some(hash('a')),
            size: Some(3),
            mode: None,
            prior: ObservedKind::Link,
        }]
    );
}

#[test]
fn a_link_on_disk_is_rewritten_even_when_the_target_matches() {
    // The executor rewrites every manifest link unconditionally, and
    // the plan names the rewrite.
    let source = manifest(vec![mlink("ln", "a.txt")]);
    let dest = observation(vec![olink("ln", "a.txt")]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.effects,
        vec![Effect::RewriteLink {
            path: "ln".to_string(),
            target: "a.txt".to_string(),
            prior_target: "a.txt".to_string(),
        }]
    );
}

#[test]
fn a_retargeted_link_is_visible_in_the_plan() {
    // A retargeted link has no row of its own to notice; the plan carries
    // the prior target — see DESIGN-NOTES.md.
    let source = manifest(vec![mlink("ln", "victim.txt")]);
    let dest = observation(vec![olink("ln", "attacker-controlled")]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.effects,
        vec![Effect::RewriteLink {
            path: "ln".to_string(),
            target: "victim.txt".to_string(),
            prior_target: "attacker-controlled".to_string(),
        }]
    );
}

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
fn case_insensitive_destinations_refuse_folded_collisions() {
    let source = manifest(vec![
        mfile("README", 'a', 3, None),
        mfile("readme", 'b', 3, None),
    ]);
    let policy = ReconcilePolicy {
        case_insensitive: true,
        ..posix_policy()
    };
    let err = plan_reconcile(&source, &observation(vec![]), &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision");
    // Case-sensitive destinations plan both creates.
    let plan = plan(&source, &observation(vec![]));
    assert_eq!(plan.summary.creates, 2);
}

#[test]
fn the_case_collision_refusal_names_the_same_pairs_in_any_manifest_order() {
    let policy = ReconcilePolicy {
        case_insensitive: true,
        ..posix_policy()
    };
    let spellings = ["README.md", "readme.md", "ReadMe.md"];
    let mut seen = Vec::new();
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        let source = manifest(
            order
                .iter()
                .map(|&i| mfile(spellings[i], 'a', 3, None))
                .collect(),
        );
        let err = plan_reconcile(&source, &observation(vec![]), &policy).unwrap_err();
        assert_eq!(err.code, "files/case-collision");
        seen.push(
            err.detail
                .get("collisions")
                .map(|c| checkpoint_format::canonicalize(c).unwrap())
                .unwrap(),
        );
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "{seen:?}");
}

/// F3 of the PR #3 review: NTFS pairs Σ with σ wherever they sit; the old
/// `str::to_lowercase` fold turned a word-final Σ into ς, so `ΑΣ` and `ασ`
/// were planned as two files and written over one another.
#[test]
fn a_final_sigma_collides_with_the_small_sigma_as_on_ntfs() {
    let policy = ReconcilePolicy {
        case_insensitive: true,
        ..posix_policy()
    };
    for (a, b) in [("ΑΣ", "ασ"), ("ΑΣ", "ας"), ("dir/ΟΔΥΣΣΕΥΣ", "dir/οδυσσευς")]
    {
        let source = manifest(vec![mfile(a, 'a', 3, None), mfile(b, 'b', 3, None)]);
        let err = plan_reconcile(&source, &observation(vec![]), &policy)
            .expect_err(&format!("{a} and {b} are one name on NTFS"));
        assert_eq!(err.code, "files/case-collision", "{a} / {b}");
    }
    // Two different names stay two files.
    let source = manifest(vec![mfile("ΑΣ", 'a', 3, None), mfile("ΑΤ", 'b', 3, None)]);
    assert_eq!(
        plan_reconcile(&source, &observation(vec![]), &policy)
            .unwrap()
            .summary
            .creates,
        2
    );
}

/// F2 of the PR #3 review: a checkpoint captured on Linux may hold names
/// NTFS cannot create. On a Windows destination the planner refuses the whole
/// restore, naming every path, before anything is changed.
#[test]
fn an_ntfs_destination_refuses_names_windows_cannot_create_naming_all_of_them() {
    let source = manifest(vec![
        mfile("a.txt", 'a', 3, None),
        mfile("z_pipe|x", 'b', 3, None),
        mfile("sub/q?mark", 'c', 3, None),
        mfile("s*tar", 'd', 3, None),
        mfile("lt<x", 'e', 3, None),
        mfile("ctl\u{1}x", 'f', 3, None),
        mfile("dq\"x", 'g', 3, None),
    ]);
    let policy = ReconcilePolicy {
        ntfs_names: true,
        ..posix_policy()
    };
    let err = plan_reconcile(&source, &observation(vec![]), &policy).unwrap_err();
    assert_eq!(err.code, "files/names-unwritable-on-windows");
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
    assert_eq!(paths.len(), 6, "{paths:?}");
    assert!(!paths.iter().any(|p| p == "a.txt"));
    for p in &paths {
        let shown = p.escape_debug().to_string();
        assert!(
            err.message.contains(&shown),
            "{p:?} missing from the message"
        );
    }
    assert!(err.message.contains("restore-files"), "{}", err.message);
    // A POSIX destination plans every one of them.
    let plan = plan(&source, &observation(vec![]));
    assert_eq!(plan.summary.creates, 7);
}

#[test]
fn unaddressable_dest_paths_are_named_and_never_deleted() {
    // A colon-named Linux file fails C5; a delete row would fail at execute
    // time. The plan refuses to plan it.
    let source = manifest(vec![]);
    let dest = observation(vec![ofile("weird:name.txt", 1, Some('a'), None)]);
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.conflicts,
        vec![Conflict::Unaddressable {
            path: "weird:name.txt".to_string(),
            reason: "destination path fails C5 validation",
        }]
    );
    assert!(plan.effects.is_empty());
    assert_eq!(plan.summary.deletes, 0);
}

#[test]
fn special_files_are_named_never_planned() {
    let source = manifest(vec![]);
    let mut dest = observation(vec![]);
    dest.specials.push(SpecialEntry {
        path: "run/fifo".to_string(),
        kind: SpecialKind::Fifo,
    });
    let plan = plan(&source, &dest);
    assert_eq!(
        plan.conflicts,
        vec![Conflict::NotClaimed {
            path: "run/fifo".to_string(),
            kind: SpecialKind::Fifo,
        }]
    );
    assert!(plan.effects.is_empty());
}

#[test]
fn plan_lists_are_sorted_and_the_summary_is_exact() {
    let source = manifest(vec![
        mfile("z/new.txt", 'a', 1, None),
        mfile("a/changed.txt", 'b', 2, Some(0o755)),
        mfile("m/chmod.sh", 'c', 3, Some(0o755)),
    ]);
    let dest = observation(vec![
        ofile("a/changed.txt", 2, Some('e'), Some(0o755)),
        ofile("m/chmod.sh", 3, Some('c'), Some(0o644)),
        ofile("b/stray.txt", 1, Some('d'), None),
    ]);
    let plan = plan(&source, &dest);
    let kinds: Vec<&str> = plan
        .effects
        .iter()
        .map(|e| match e {
            Effect::CreateFile { .. } => "create",
            Effect::WriteFile { .. } => "update",
            Effect::Chmod { .. } => "chmod",
            Effect::CreateLink { .. } => "create-link",
            Effect::RewriteLink { .. } => "rewrite-link",
            Effect::Delete { .. } => "delete",
        })
        .collect();
    assert_eq!(kinds, vec!["update", "delete", "chmod", "create"]);
    let paths: Vec<&str> = plan.effects.iter().map(Effect::path).collect();
    assert_eq!(
        paths,
        vec!["a/changed.txt", "b/stray.txt", "m/chmod.sh", "z/new.txt"]
    );
    assert_eq!(plan.summary.creates, 1);
    assert_eq!(plan.summary.updates, 1);
    assert_eq!(plan.summary.chmods, 1);
    assert_eq!(plan.summary.deletes, 1);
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

/// On Windows the default policy is the platform's: names fold case (NTFS) and
/// a mode claim is never planned (Windows observes no POSIX modes, so a
/// "differs" verdict would be invented). It protects at least what a
/// case-insensitive destination on Linux does: boundaries fold and 8.3
/// short-name aliases are refused (W23), with no filesystem asked.
#[cfg(windows)]
#[test]
fn the_windows_default_policy_folds_case_and_ignores_modes() {
    let policy = ReconcilePolicy::default();
    assert!(policy.case_insensitive);
    assert!(!policy.mode_observable);
    assert!(policy.ntfs_names && policy.fold_destination_dirs);
    assert!(policy.fold_boundaries && policy.refuse_aliases);

    let source = manifest(vec![
        mfile(".GIT/hooks/post-checkout", 'a', 3, None),
        mfile("ok.txt", 'b', 3, None),
    ]);
    let plan = plan_reconcile(&source, &observation(vec![]), &policy).unwrap();
    assert_eq!(plan.summary.creates, 1, "{:?}", plan.effects);
    assert!(plan.conflicts.contains(&Conflict::InertByBoundary {
        path: ".GIT/hooks/post-checkout".to_string(),
        boundary: Boundary::ProtectedName(".git".to_string()),
    }));
    let source = manifest(vec![mfile("GIT~1/hooks/post-checkout", 'a', 3, None)]);
    let err = plan_reconcile(&source, &observation(vec![]), &policy).unwrap_err();
    assert_eq!(err.code, "files/short-name-alias", "{}", err.message);

    let source = manifest(vec![
        mfile("README", 'a', 3, None),
        mfile("readme", 'b', 3, None),
    ]);
    let err = plan_reconcile(&source, &observation(vec![]), &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision");

    let source = manifest(vec![mfile("run.sh", 'a', 3, Some(0o755))]);
    let dest = observation(vec![ofile("run.sh", 3, Some('a'), Some(0o644))]);
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    assert!(plan.effects.is_empty(), "no chmod without observable modes");
}

fn insensitive() -> ReconcilePolicy {
    ReconcilePolicy {
        case_insensitive: true,
        ..posix_policy()
    }
}

/// The detail rows of a `files/case-collision` refusal, as `(kind, paths)`.
fn collision_kinds(err: &checkpoint_format::CheckpointError) -> Vec<(String, Vec<String>)> {
    err.detail
        .get("collisions")
        .and_then(|c| c.as_array())
        .expect("a collisions array")
        .iter()
        .map(|row| {
            let o = row.as_object().expect("a row is an object");
            (
                o.get("kind")
                    .and_then(|k| k.as_str())
                    .expect("every row says what kind of collision it is")
                    .to_string(),
                o.get("paths")
                    .and_then(|p| p.as_array())
                    .expect("paths")
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
            )
        })
        .collect()
}

/// PR #3 review 2, item 3. On NTFS `Foo` (a file) and `foo/bar` (a directory
/// `foo`) are one name used as both: the whole-path comparison never saw it,
/// the plan was `ok`, and the restore failed part way. A file whose folded
/// path is a folded ANCESTOR directory of another entry is refused, a link
/// like a file, and the same spelling too (a malformed manifest).
#[test]
fn a_file_and_a_directory_that_differ_only_by_case_are_refused_before_anything_changes() {
    for (file, below) in [
        ("Foo", "foo/bar"),
        ("aa", "Aa/x"),
        ("foo", "foo/bar"),
        ("top/Name", "top/name/deeper/file"),
        ("\u{391}\u{3a3}", "\u{3b1}\u{3c3}/x"),
        // The directory is the capital: a lowercase fold turns its final
        // sigma into the other one.
        ("\u{3b1}\u{3c3}", "\u{391}\u{3a3}/x"),
    ] {
        for order in [0, 1] {
            let mut entries = vec![mfile(file, 'a', 3, None), mfile(below, 'b', 3, None)];
            if order == 1 {
                entries.reverse();
            }
            let err = plan_reconcile(&manifest(entries), &observation(vec![]), &insensitive())
                .expect_err(&format!("{file} / {below} is one name on NTFS"));
            assert_eq!(err.code, "files/case-collision", "{file} / {below}");
            assert_eq!(
                collision_kinds(&err),
                vec![(
                    "file-directory".to_string(),
                    vec![file.to_string(), below.to_string()]
                )],
                "{file} / {below}, order {order}"
            );
        }
    }
    // A link in place of the file.
    let source = manifest(vec![
        mlink("Foo", "elsewhere"),
        mfile("foo/bar", 'b', 3, None),
    ]);
    let err = plan_reconcile(&source, &observation(vec![]), &insensitive()).unwrap_err();
    assert_eq!(err.code, "files/case-collision");
    // A case-sensitive destination holds both, as Linux did.
    let source = manifest(vec![
        mfile("Foo", 'a', 3, None),
        mfile("foo/bar", 'b', 3, None),
    ]);
    assert_eq!(plan(&source, &observation(vec![])).summary.creates, 2);
}

/// Two directories that differ only by case are ONE directory on NTFS. Each
/// holds different files (or the pair would already be a file collision), so
/// the restore would merge them into one tree whose paths no longer match the
/// checkpoint's (`dir/y` would come back as `Dir/y`): it cannot round-trip,
/// so it is refused.
#[test]
fn two_directories_that_differ_only_by_case_are_refused_as_they_cannot_round_trip() {
    let source = manifest(vec![
        mfile("Dir/x", 'a', 3, None),
        mfile("dir/y", 'b', 3, None),
        mfile("keep.txt", 'c', 3, None),
    ]);
    let err = plan_reconcile(&source, &observation(vec![]), &insensitive()).unwrap_err();
    assert_eq!(err.code, "files/case-collision");
    assert_eq!(
        collision_kinds(&err),
        vec![(
            "directory-directory".to_string(),
            vec!["Dir/x".to_string(), "dir/y".to_string()]
        )]
    );
    // NTFS pairs the two sigmas wherever they sit, a directory name included.
    let source = manifest(vec![
        mfile("\u{391}\u{3a3}/x", 'a', 3, None),
        mfile("\u{3b1}\u{3c3}/y", 'b', 3, None),
    ]);
    let err = plan_reconcile(&source, &observation(vec![]), &insensitive()).unwrap_err();
    assert_eq!(err.code, "files/case-collision");
    // Deeper, and in any manifest order the same rows come back.
    // (Several entries sit under one spelling: the row shows the same one,
    // the least, whatever order the manifest listed them in.)
    let spellings = ["a/B/c", "A/b/d", "A/B/e", "A/B/a", "a/B/zz"];
    let mut seen = Vec::new();
    for order in [[0, 1, 2, 3, 4], [4, 3, 2, 1, 0], [1, 4, 2, 0, 3]] {
        let source = manifest(
            order
                .iter()
                .map(|&i| mfile(spellings[i], 'a', 3, None))
                .collect(),
        );
        let err = plan_reconcile(&source, &observation(vec![]), &insensitive()).unwrap_err();
        assert_eq!(err.code, "files/case-collision");
        seen.push(checkpoint_format::canonicalize(err.detail.get("collisions").unwrap()).unwrap());
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "{seen:?}");
    // Same directory spelled the same is fine, and so are look-alikes.
    let fine = manifest(vec![
        mfile("dir/x", 'a', 3, None),
        mfile("dir/y", 'b', 3, None),
        mfile("dir/Sub/z", 'c', 3, None),
        mfile("dir2/x", 'd', 3, None),
        mfile("foo", 'e', 3, None),
        mfile("foobar/x", 'f', 3, None),
        mfile("Foo.txt", 'g', 3, None),
        mfile("foo.d/bar", 'h', 3, None),
    ]);
    assert_eq!(
        plan_reconcile(&fine, &observation(vec![]), &insensitive())
            .unwrap()
            .summary
            .creates,
        8
    );
    // A case-sensitive destination keeps two directories.
    let source = manifest(vec![
        mfile("Dir/x", 'a', 3, None),
        mfile("dir/y", 'b', 3, None),
    ]);
    assert_eq!(plan(&source, &observation(vec![])).summary.creates, 2);
}

/// Only what a scoped restore (`take`) writes is judged, so naming the files
/// of ONE of the two spellings is the way out.
#[test]
fn a_scoped_restore_is_judged_on_its_selection_for_directory_collisions_too() {
    let source = manifest(vec![
        mfile("Foo", 'a', 3, None),
        mfile("foo/bar", 'b', 3, None),
        mfile("Dir/x", 'c', 3, None),
        mfile("dir/y", 'd', 3, None),
    ]);
    let scoped = |paths: &[&str]| ReconcilePolicy {
        scope: Some(paths.iter().map(|p| p.to_string()).collect()),
        ..insensitive()
    };
    let err = plan_reconcile(&source, &observation(vec![]), &scoped(&["Foo", "foo"])).unwrap_err();
    assert_eq!(err.code, "files/case-collision");
    // One spelling of each is selected: no collision among what is written.
    plan_reconcile(&source, &observation(vec![]), &scoped(&["foo", "Dir"])).unwrap();
    let err = plan_reconcile(&source, &observation(vec![]), &scoped(&["Dir", "dir"])).unwrap_err();
    assert_eq!(err.code, "files/case-collision");
}

// ---- W17: a destination directory spelled differently by case ----

/// The destination folds directory names by case (NTFS) and the planner is
/// asked to see through it, as a restore and a `diff` both do on Windows.
fn folding() -> ReconcilePolicy {
    ReconcilePolicy {
        fold_destination_dirs: true,
        ..posix_policy()
    }
}

fn plan_folding(source: &TreeManifest, dest: &TreeObservation) -> ReconcilePlan {
    plan_reconcile(source, dest, &folding()).unwrap()
}

/// `Sub/f.txt` saved, `Sub` renamed to `SUB`: the file is the same file. The
/// plan is empty, so a second restore is a no-op and `diff` shows nothing.
#[test]
fn a_directory_renamed_by_case_matches_and_plans_nothing() {
    let source = manifest(vec![mfile("Sub/f.txt", 'a', 3, None)]);
    let dest = observation(vec![ofile("SUB/f.txt", 3, Some('a'), None)]);
    let folded = plan_folding(&source, &dest);
    assert!(folded.effects.is_empty(), "{:?}", folded.effects);
    assert!(folded.conflicts.is_empty(), "{:?}", folded.conflicts);
    // The same pair under the exact policy is a create and a delete.
    let exact = plan(&source, &dest);
    assert_eq!(exact.effects.len(), 2, "{:?}", exact.effects);
}

/// Changed bytes in the renamed directory are an update at the manifest's
/// spelling (the write opens the existing directory whichever way it is
/// spelled), and a stray beside it is the only delete.
#[test]
fn a_changed_file_and_a_stray_in_a_case_renamed_directory_are_one_update_and_one_delete() {
    let source = manifest(vec![
        mfile("Sub/f.txt", 'a', 3, None),
        mfile("Sub/deep/g.txt", 'b', 3, None),
    ]);
    let dest = observation(vec![
        ofile("SUB/f.txt", 3, Some('d'), None),
        ofile("sub/DEEP/g.txt", 3, Some('b'), None),
        ofile("SUB/stray.txt", 1, Some('c'), None),
    ]);
    let plan = plan_folding(&source, &dest);
    assert_eq!(
        plan.effects,
        vec![
            Effect::Delete {
                path: "SUB/stray.txt".to_string(),
                kind: ObservedKind::File,
            },
            Effect::WriteFile {
                path: "Sub/f.txt".to_string(),
                hash: Some(hash('a')),
                size: Some(3),
                mode: None,
                prior: ObservedKind::File,
            },
        ]
    );
}

/// Only the DIRECTORY part is folded: a file whose own name differs by case is
/// still replaced by the checkpoint's spelling (delete, then create), as before.
#[test]
fn the_last_component_is_still_compared_exactly() {
    let source = manifest(vec![mfile("Sub/f.txt", 'a', 3, None)]);
    let dest = observation(vec![ofile("SUB/F.TXT", 3, Some('a'), None)]);
    let plan = plan_folding(&source, &dest);
    let kinds: Vec<(&str, &str)> = plan
        .effects
        .iter()
        .map(|e| {
            (
                match e {
                    Effect::CreateFile { .. } => "create",
                    Effect::Delete { .. } => "delete",
                    _ => "other",
                },
                e.path(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        vec![("delete", "SUB/F.TXT"), ("create", "Sub/f.txt")]
    );
}

/// A link is matched the same way and is rewritten, as it is under the exact
/// spelling.
#[test]
fn a_link_in_a_case_renamed_directory_is_rewritten_not_deleted_and_created() {
    let source = manifest(vec![mlink("Sub/l", "t")]);
    let dest = observation(vec![olink("SUB/l", "t")]);
    let plan = plan_folding(&source, &dest);
    assert_eq!(plan.effects.len(), 1, "{:?}", plan.effects);
    assert!(matches!(plan.effects[0], Effect::RewriteLink { .. }));
}

/// A pair is matched only when it is unambiguous on both sides. Two manifest
/// entries in directories that fold together (a Linux checkpoint; `diff`
/// compares it) are compared by exact names, and so are two destination
/// entries (a per-directory case-sensitive NTFS tree).
#[test]
fn an_ambiguous_pair_is_compared_by_exact_names() {
    // Manifest side: `A/x` and `a/x`; the destination holds `A/x`.
    let source = manifest(vec![mfile("A/x", 'a', 3, None), mfile("a/x", 'b', 3, None)]);
    let dest = observation(vec![ofile("A/x", 3, Some('a'), None)]);
    let plan = plan_folding(&source, &dest);
    assert_eq!(plan.effects.len(), 1, "{:?}", plan.effects);
    assert_eq!(plan.effects[0].path(), "a/x");
    assert!(matches!(plan.effects[0], Effect::CreateFile { .. }));

    // Destination side: `A/x` and `a/x` on disk, the manifest names `A/x`.
    let source = manifest(vec![mfile("A/x", 'a', 3, None)]);
    let dest = observation(vec![
        ofile("A/x", 3, Some('a'), None),
        ofile("a/x", 3, Some('b'), None),
    ]);
    let plan = plan_folding(&source, &dest);
    assert_eq!(
        plan.effects,
        vec![Effect::Delete {
            path: "a/x".to_string(),
            kind: ObservedKind::File,
        }]
    );

    // And a destination pair with no exact match matches neither.
    let source = manifest(vec![mfile("Sub/x", 'a', 3, None)]);
    let dest = observation(vec![
        ofile("SUB/x", 3, Some('a'), None),
        ofile("sub/x", 3, Some('a'), None),
    ]);
    let plan = plan_folding(&source, &dest);
    assert_eq!(plan.effects.len(), 3, "{:?}", plan.effects);
}

/// The exact policy (every non-Windows destination) is unchanged.
#[test]
fn without_the_fold_a_case_renamed_directory_is_two_names() {
    let source = manifest(vec![mfile("Sub/f.txt", 'a', 3, None)]);
    let dest = observation(vec![ofile("SUB/f.txt", 3, Some('a'), None)]);
    let plan = plan(&source, &dest);
    assert_eq!(plan.effects.len(), 2, "{:?}", plan.effects);
}

/// Top-level names have no directory part: `readme.md` and `README.md` stay
/// two names (the last component is exact).
#[test]
fn a_top_level_name_is_always_exact() {
    let source = manifest(vec![mfile("readme.md", 'a', 3, None)]);
    let dest = observation(vec![ofile("README.md", 3, Some('a'), None)]);
    assert_eq!(plan_folding(&source, &dest).effects.len(), 2);
}

/// A scoped restore (`take`) never deletes, and a matched file in a renamed
/// directory is neither written nor named as a stray.
#[test]
fn a_scoped_restore_matches_through_a_case_renamed_directory() {
    let source = manifest(vec![mfile("Sub/f.txt", 'a', 3, None)]);
    let dest = observation(vec![
        ofile("SUB/f.txt", 3, Some('a'), None),
        ofile("SUB/other.txt", 1, Some('c'), None),
    ]);
    let policy = ReconcilePolicy {
        scope: Some(vec!["Sub/f.txt".to_string()]),
        ..folding()
    };
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    assert!(plan.effects.is_empty(), "{:?}", plan.effects);
    assert!(
        plan.conflicts
            .iter()
            .all(|c| !matches!(c, Conflict::LeftAlone { path } if path == "SUB/f.txt")),
        "{:?}",
        plan.conflicts
    );
}

// ---- the refusal text (PR #3 review 3, item 6: mutation survivors) ----

/// What a person reads for each kind of collision: the message says in words
/// WHY the two paths are one name, not only that they collide.
#[test]
fn the_refusal_text_says_why_for_each_kind_of_collision() {
    let message = |entries: Vec<ManifestEntry>| {
        plan_reconcile(&manifest(entries), &observation(vec![]), &insensitive())
            .unwrap_err()
            .message
    };
    let file_file = message(vec![
        mfile("README", 'a', 3, None),
        mfile("readme", 'b', 3, None),
    ]);
    assert!(
        file_file.contains("README  <->  readme  (the same name on this filesystem)"),
        "{file_file}"
    );
    let file_dir = message(vec![
        mfile("Foo", 'a', 3, None),
        mfile("foo/bar", 'b', 3, None),
    ]);
    assert!(
        file_dir.contains("Foo  <->  foo/bar  (one name used as both a file and a directory)"),
        "{file_dir}"
    );
    let dir_dir = message(vec![
        mfile("Dir/x", 'a', 3, None),
        mfile("dir/y", 'b', 3, None),
    ]);
    assert!(
        dir_dir.contains(
            "Dir/x  <->  dir/y  (the same directory spelled two ways, which this filesystem merges)"
        ),
        "{dir_dir}"
    );
    // And each kind says only its own reason.
    assert!(
        !file_file.contains("both a file and a directory"),
        "{file_file}"
    );
    assert!(!file_dir.contains("spelled two ways"), "{file_dir}");
    assert!(
        !dir_dir.contains("both a file and a directory"),
        "{dir_dir}"
    );
}

/// `n` file/file collisions `f00`/`F00`, `f01`/`F01`, ...
fn many_collisions(n: usize) -> checkpoint_format::CheckpointError {
    let mut entries = Vec::new();
    for i in 0..n {
        entries.push(mfile(&format!("f{i:02}"), 'a', 3, None));
        entries.push(mfile(&format!("F{i:02}"), 'b', 3, None));
    }
    plan_reconcile(&manifest(entries), &observation(vec![]), &insensitive()).unwrap_err()
}

/// The text shows twenty collisions and counts the rest; `--json` has them all.
/// Exactly twenty is not cut and says nothing about "more", twenty-one shows
/// twenty and says "and 1 more", thirty says "and 10 more".
#[test]
fn the_refusal_lists_twenty_collisions_and_counts_the_rest() {
    let twenty = many_collisions(20);
    assert!(
        twenty.message.contains("F19  <->  f19"),
        "{}",
        twenty.message
    );
    assert!(
        !twenty.message.contains("more"),
        "twenty fit, nothing is left over: {}",
        twenty.message
    );
    assert_eq!(collision_kinds(&twenty).len(), 20);

    let twenty_one = many_collisions(21);
    assert!(
        twenty_one.message.contains("F19  <->  f19"),
        "{}",
        twenty_one.message
    );
    assert!(
        !twenty_one.message.contains("f20"),
        "the twenty-first is cut from the text: {}",
        twenty_one.message
    );
    assert!(
        twenty_one
            .message
            .contains("...and 1 more (all are in --json)"),
        "{}",
        twenty_one.message
    );
    assert_eq!(collision_kinds(&twenty_one).len(), 21, "--json has all");

    let thirty = many_collisions(30);
    assert!(
        thirty
            .message
            .contains("...and 10 more (all are in --json)"),
        "{}",
        thirty.message
    );
    assert!(!thirty.message.contains("f20"), "{}", thirty.message);
    assert_eq!(collision_kinds(&thirty).len(), 30);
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
