use std::path::PathBuf;

use checkpoint_reconcile::announce::ManifestEntry;
use checkpoint_reconcile::execute::RestorePlan;

use super::support::{authority, sha, FakeRescue, FixtureControl, TempRoot};

#[test]
fn consent_matrix_every_binding_field_stales_independently() {
    // TABLE-DRIVEN IDENTITY PROOF: each entry mutates
    // exactly ONE binding field of the confirmed base scenario; execution
    // with the base token MUST refuse restore/stale-confirmation. The
    // matrix is the mechanical proof that consent binds every such field.
    let t = TempRoot::new("matrix");
    std::fs::write(t.0.join("doomed.txt"), vec![b'd'; 100]).unwrap();
    let store = t.0.join("store");
    let now = || 1_760_000_000_000_u64;
    checkpoint_store::init_store(&store, "proj", "rootid", now).unwrap();
    checkpoint_store::checkpoint(
        &checkpoint_store::Publisher::open(store.as_path()).unwrap(),
        "proj",
        "rootid",
        now,
        &checkpoint_store::CheckpointArgs {
            lanes: vec![("state".into(), checkpoint_format::JsonValue::Int(0))],
            producer_app: "test",
            producer_version: "0",
            ts: "t",
            parent: None,
            head: None,
            promote: true,
            source_tree: None,
            message: None,
        },
    )
    .unwrap();
    let witnessed_tip = checkpoint_verbs::witness_source(&store, "main").unwrap();

    let base_plan = || RestorePlan {
        source_tip: Some(witnessed_tip.clone()),
        delete_paths: vec!["doomed.txt".into()],
        entries: vec![
            ManifestEntry::File {
                path: "new.txt".into(),
                digest: sha(b"payload"),
                size: 7,
                mode: Some(0o644),
            },
            ManifestEntry::Link {
                path: "l.txt".into(),
                target: "../elsewhere".into(),
            },
        ],
        store_root_real: Some(store.clone()),
        floor_paths: vec![PathBuf::from("/somewhere/floor")],
        protected_by_boundary: vec![("p.txt".into(), ".git".into())],
        inert_by_boundary: vec![("i.txt".into(), "boundary now covers it".into())],
        root_override: None,
        current_ignore: Default::default(),
    };
    let auth = authority(&t.0);
    let token = checkpoint_reconcile::execute::confirm_plan(
        &auth,
        &base_plan(),
        None,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        true,
    )
    .unwrap();

    type Mutation<'a> = (&'a str, Box<dyn Fn(&mut RestorePlan) + 'a>);
    let mutations: Vec<Mutation> = vec![
        (
            "source tip witness",
            Box::new(|p: &mut RestorePlan| {
                p.source_tip = Some(format!("{}x", p.source_tip.as_deref().unwrap_or_default()));
            }),
        ),
        (
            "delete path",
            Box::new(|p| {
                p.delete_paths = vec!["other-doomed.txt".into()];
            }),
        ),
        (
            "write path",
            Box::new(|p| {
                if let ManifestEntry::File { path, .. } = &mut p.entries[0] {
                    *path = "renamed-new.txt".into();
                }
            }),
        ),
        (
            "write digest",
            Box::new(|p| {
                if let ManifestEntry::File { digest, .. } = &mut p.entries[0] {
                    *digest = sha(b"OTHER-PAYLOAD");
                }
            }),
        ),
        (
            "write size",
            Box::new(|p| {
                if let ManifestEntry::File { size, .. } = &mut p.entries[0] {
                    *size = 9;
                }
            }),
        ),
        (
            "write mode",
            Box::new(|p| {
                if let ManifestEntry::File { mode, .. } = &mut p.entries[0] {
                    *mode = Some(0o755);
                }
            }),
        ),
        (
            "link target",
            Box::new(|p| {
                // Mutate the EXISTING manifest link's target (entries[1]).
                match &mut p.entries[1] {
                    ManifestEntry::Link { target, .. } => {
                        *target = "../SOMEWHERE-ELSE".into();
                    }
                    other => {
                        panic!("matrix base entries[1] must be the link, got {other:?}")
                    }
                }
            }),
        ),
        (
            "entry kind file->link",
            Box::new(|p| {
                p.entries[0] = ManifestEntry::Link {
                    path: "new.txt".into(),
                    target: "../elsewhere".into(),
                };
            }),
        ),
        (
            "store boundary",
            Box::new(|p| {
                p.store_root_real = Some(PathBuf::from("/somewhere/OTHER-store"));
            }),
        ),
        (
            "floor path",
            Box::new(|p| {
                p.floor_paths = vec![PathBuf::from("/somewhere/OTHER-floor")];
            }),
        ),
        (
            "protected row",
            Box::new(|p| {
                p.protected_by_boundary = vec![("q.txt".into(), ".git".into())];
            }),
        ),
        (
            "inert row removed",
            Box::new(|p| {
                p.inert_by_boundary = vec![];
            }),
        ),
        (
            "root override added",
            Box::new(|p| {
                p.root_override = Some(checkpoint_reconcile::execute::RootOverrideEvidence {
                    expected_root_id: "aaa".into(),
                    actual_root_id: "bbb".into(),
                });
            }),
        ),
    ];

    for (name, mutate) in &mutations {
        let mut mutated = base_plan();
        mutate(&mut mutated);
        // The mutation names carry `/`, `:` and the like, which are not file
        // name characters everywhere (`:` is not one on Windows).
        let control =
            t.0.join(format!("control-{name}").replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
        std::fs::create_dir_all(&control).unwrap();
        let err = checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
            &auth,
            &mutated,
            &FixtureControl::new(&control).args(false),
            Some(&token),
            Some(&FakeRescue {
                panic_if_called: true,
            }),
            None,
            None,
            checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        )
        .unwrap_err();
        // Source-tip mutations may surface as EITHER a digest staleness or
        // the dedicated moved-source refusal — both refuse before effects.
        // Every binding-field mutation must produce a TYPED PRE-EFFECT
        // REFUSAL: digest staleness, a moved/unreadable source witness, or
        // an unwitnessable plan (the mutated field changed WHERE the
        // witness is verified). What is forbidden is success.
        let staled = matches!(
            err.code,
            "restore/stale-confirmation"
                | "restore/source-tip-moved"
                | "restore/source-head-read-failed"
                | "restore/source-unwitnessable"
        );
        assert!(
            staled,
            "mutation [{name}] did not refuse before effects ({})",
            err.code
        );
        assert!(
            !control.join("restore-intent.json").exists(),
            "mutation [{name}] wrote evidence"
        );
    }

    // AND THE BASE ITSELF STILL PASSES token validation (reaches the
    // rescue gate — the sink panics there, which is our sentinel).
    let control = t.0.join("control-base-ok");
    std::fs::create_dir_all(&control).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        checkpoint_reconcile::execute::execute_restore::<FakeRescue>(
            &auth,
            &base_plan(),
            &FixtureControl::new(&control).args(false),
            Some(&token),
            Some(&FakeRescue {
                panic_if_called: true,
            }),
            None,
            None,
            checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
        )
    }));
    assert!(
        result.is_err(),
        "base plan must reach rescue capture (sentinel panic)"
    );
}
