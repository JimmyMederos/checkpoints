//! A reclaim must be able to show that the policy it rescues under is the
//! one its plan showed. A plan with no status to compare is not a plan.

use std::path::Path;

use checkpoint_capture::CaptureRequest;
use checkpoint_store::save::{
    captured_files_lane_with_notices, checkpoint_if_changed, CheckpointArgs,
};
use checkpoint_store::Publisher;
use checkpoint_workspace::reclaim::{self, Plan, ReclaimOptions};
use checkpoint_workspace::registry::{AdoptRequest, Registry};

fn now() -> u64 {
    1_700_000_000_000
}

fn save_project(store: &Path, project: &Path) {
    let publisher = Publisher::open(store).unwrap();
    let request = CaptureRequest {
        store_root: Some(store.to_path_buf()),
        ..CaptureRequest::default()
    };
    let (payload, _) = captured_files_lane_with_notices(&publisher, project, &request).unwrap();
    checkpoint_if_changed(
        &publisher,
        "demo",
        "demo",
        now,
        &CheckpointArgs {
            lanes: vec![("files".to_string(), payload)],
            producer_app: "test",
            producer_version: "0",
            ts: "2026-01-01T00:00:00.000Z",
            parent: None,
            head: None,
            promote: false,
            source_tree: None,
            message: None,
        },
    )
    .unwrap();
}

#[test]
fn a_plan_without_a_status_cannot_start_a_reclaim_and_nothing_is_touched() {
    let base = std::env::temp_dir().join(format!("ckpt-ws-nostatus-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let _cleanup = checkpoint_testdir::TestDir::adopt(base.clone());
    let project = base.join("project");
    let tree = base.join("tree");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(project.join("README.md"), "p\n").unwrap();
    std::fs::write(tree.join("src/a.rs"), "fn a() {}\n").unwrap();
    let store = project.join(".checkpoints");
    checkpoint_store::init_store(&store, "demo", "demo", now).unwrap();
    save_project(&store, &project);

    let registry = Registry::open(&store);
    let record = registry
        .adopt(AdoptRequest {
            tree: &tree,
            name: None,
            project_id: Some("demo"),
        })
        .unwrap()
        .record;
    let Plan::Fresh(mut plan) =
        reclaim::plan(&registry, record, &ReclaimOptions::default()).unwrap()
    else {
        panic!("a fresh plan");
    };
    assert!(
        plan.blockers.is_empty(),
        "{:?}",
        plan.blockers.first().map(|b| &b.message)
    );
    // The status is what the policy comparison is made against.
    plan.status = None;
    let ident = reclaim::identity_from(Some("demo"), Some("demo"));
    let err = reclaim::execute(&registry, &ident, Plan::Fresh(plan)).unwrap_err();
    assert_eq!(err.code, "ws/policy-unconfirmed", "{}", err.message);
    assert!(tree.join("src/a.rs").exists(), "nothing may be deleted");
    assert!(!base.join(".ckpt-trash").exists(), "nothing may be moved");
    let _ = std::fs::remove_dir_all(&base);
}

/// A registry entry written by the linked-worktree prototype (archived at tag
/// `archive/prototypes-2026-11-02` in the private archive, not on main) is refused by ordinary
/// reclaim in planning and in execution, whatever its state, and nothing is
/// touched. Users may have registries a prototype build wrote.
#[test]
fn a_linked_prototype_record_is_refused_by_plan_and_execute() {
    let base = std::env::temp_dir().join(format!("ckpt-ws-linkedproto-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let _cleanup = checkpoint_testdir::TestDir::adopt(base.clone());
    let project = base.join("project");
    let tree = base.join("tree");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(project.join("README.md"), "p\n").unwrap();
    std::fs::write(tree.join("src/a.rs"), "fn a() {}\n").unwrap();
    let store = project.join(".checkpoints");
    checkpoint_store::init_store(&store, "demo", "demo", now).unwrap();
    save_project(&store, &project);

    let registry = Registry::open(&store);
    let record = registry
        .adopt(AdoptRequest {
            tree: &tree,
            name: None,
            project_id: Some("demo"),
        })
        .unwrap()
        .record;
    const LINKED: &str = "broker-linked-prototype";

    for state in ["ready", "reclaiming", "reclaimed", "preserved"] {
        let mut linked = record.clone();
        linked.backend = LINKED.to_string();
        linked.state = state.to_string();
        let err = reclaim::plan(&registry, linked, &ReclaimOptions::default())
            .err()
            .unwrap_or_else(|| panic!("plan must refuse a linked {state} record"));
        assert_eq!(err.code, "ws/vcs-unsupported", "{}", err.message);
    }

    let ident = reclaim::identity_from(Some("demo"), Some("demo"));
    let Plan::Fresh(mut plan) =
        reclaim::plan(&registry, record.clone(), &ReclaimOptions::default()).unwrap()
    else {
        panic!("a fresh plan");
    };
    plan.record.backend = LINKED.to_string();
    let err = reclaim::execute(&registry, &ident, Plan::Fresh(plan)).unwrap_err();
    assert_eq!(err.code, "ws/vcs-unsupported", "{}", err.message);

    let mut reclaimed = record;
    reclaimed.backend = LINKED.to_string();
    reclaimed.state = "reclaimed".to_string();
    let err = reclaim::execute(
        &registry,
        &ident,
        Plan::AlreadyReclaimed(Box::new(reclaimed)),
    )
    .unwrap_err();
    assert_eq!(err.code, "ws/vcs-unsupported", "{}", err.message);

    assert!(tree.join("src/a.rs").exists(), "nothing may be deleted");
    assert!(!base.join(".ckpt-trash").exists(), "nothing may be moved");
    let _ = std::fs::remove_dir_all(&base);
}
