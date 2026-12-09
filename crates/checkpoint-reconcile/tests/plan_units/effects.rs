use super::support::{hash, manifest, mfile, mlink, observation, ofile, olink, plan};
use checkpoint_reconcile::{
    plan_reconcile, Conflict, Effect, ManifestEntry, ObservedKind, ReconcilePolicy, SpecialEntry,
    SpecialKind,
};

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
fn a_scoped_special_can_be_a_folded_match_or_a_blocking_ancestor() {
    let source = manifest(vec![]);
    let mut dest = observation(vec![]);
    dest.specials = ["Dir/Pipe", "Ancestor", "outside"]
        .into_iter()
        .map(|path| SpecialEntry {
            path: path.into(),
            kind: SpecialKind::Fifo,
        })
        .collect();
    let policy = ReconcilePolicy {
        apfs_names: None,
        scope: Some(vec!["dir/pipe".into(), "ancestor/child".into()]),
        fold_boundaries: true,
        ..Default::default()
    };
    let plan = plan_reconcile(&source, &dest, &policy).unwrap();
    assert_eq!(
        plan.conflicts,
        ["Ancestor", "Dir/Pipe"].map(|path| Conflict::NotClaimed {
            path: path.into(),
            kind: SpecialKind::Fifo,
        })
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
