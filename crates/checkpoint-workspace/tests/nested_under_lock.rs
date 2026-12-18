//! The nesting checks of `ws reclaim` and `ws restore` are made in their
//! plans, from a registry read that takes no lock. A workspace registered
//! after the plan (or missed by that read) must still stop the run where it
//! commits, under the store lock, before anything is written.

use std::path::{Path, PathBuf};

use checkpoint_capture::CaptureRequest;
use checkpoint_store::save::{
    captured_files_lane_with_notices, checkpoint_if_changed, CheckpointArgs,
};
use checkpoint_store::Publisher;
use checkpoint_workspace::reclaim::{self, Plan, ReclaimOptions};
use checkpoint_workspace::registry::{AdoptRequest, Record, Registry, STATE_READY};
#[cfg(unix)]
use checkpoint_workspace::restore::{self, RestoreOptions};

fn now() -> u64 {
    1_700_000_000_000
}

struct Fixture {
    base: PathBuf,
    registry: Registry,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

/// A store with a saved project, and `tree` (holding `src/a.rs`) adopted.
fn fixture(tag: &str) -> (Fixture, Record) {
    let base = std::env::temp_dir().join(format!("ckpt-ws-nested-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let project = base.join("project");
    let tree = base.join("parent/tree");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(project.join("README.md"), "p\n").unwrap();
    std::fs::write(tree.join("src/a.rs"), "fn a() {}\n").unwrap();
    let store = project.join(".checkpoints");
    checkpoint_store::init_store(&store, "demo", "demo", now).unwrap();
    let publisher = Publisher::open(&store).unwrap();
    let request = CaptureRequest {
        store_root: Some(store.clone()),
        ..CaptureRequest::default()
    };
    let (payload, _) = captured_files_lane_with_notices(&publisher, &project, &request).unwrap();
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
    let registry = Registry::open(&store);
    let record = adopt(&registry, &tree);
    (Fixture { base, registry }, record)
}

fn adopt(registry: &Registry, tree: &Path) -> Record {
    registry
        .adopt(AdoptRequest {
            tree,
            name: None,
            project_id: Some("demo"),
        })
        .unwrap()
        .record
}

/// Windows adopts nothing inside a workspace. One that got there all the same
/// (moved in by hand, or registered by an older ckpt) is made beside it.
fn adopt_inside(fx: &Fixture, inner: &Path) -> Record {
    if !cfg!(windows) {
        return adopt(&fx.registry, inner);
    }
    let beside = fx.base.join("inner");
    std::fs::rename(inner, &beside).unwrap();
    let record = adopt(&fx.registry, &beside);
    std::fs::rename(&beside, inner).unwrap();
    let file = fx.base.join("project/.checkpoints/workspaces");
    let file = file.join(format!("{}.json", record.workspace_id));
    let json = |path: &str| path.replace('\\', "\\\\");
    let text = std::fs::read_to_string(&file).unwrap();
    let moved = Path::new(&record.path).with_file_name("parent");
    let moved = moved.join("tree").join("inner");
    let text = text.replace(&json(&record.path), &json(moved.to_str().unwrap()));
    std::fs::write(&file, text).unwrap();
    record
}

fn fresh_plan(registry: &Registry, record: Record) -> Box<reclaim::ReclaimPlan> {
    let Plan::Fresh(plan) = reclaim::plan(registry, record, &ReclaimOptions::default()).unwrap()
    else {
        panic!("a fresh plan");
    };
    assert!(
        plan.blockers.is_empty(),
        "{:?}",
        plan.blockers.first().map(|b| &b.message)
    );
    plan
}

fn ident() -> reclaim::StoreIdentity {
    reclaim::identity_from(Some("demo"), Some("demo"))
}

#[test]
fn a_workspace_registered_inside_the_tree_after_the_plan_stops_the_reclaim() {
    let (fx, record) = fixture("reclaim");
    let tree = PathBuf::from(&record.path);
    let plan = fresh_plan(&fx.registry, record.clone());
    // Registered after the plan looked: the plan's read cannot have seen it.
    std::fs::create_dir_all(tree.join("inner")).unwrap();
    std::fs::write(tree.join("inner/b.rs"), "fn b() {}\n").unwrap();
    let inner = adopt_inside(&fx, &tree.join("inner"));

    let err = reclaim::execute(&fx.registry, &ident(), Plan::Fresh(plan)).unwrap_err();
    assert_eq!(err.code, "ws/contains-workspace", "{}", err.message);
    assert!(err.message.contains(&inner.name), "{}", err.message);
    let now = fx.registry.resolve(&record.workspace_id).unwrap();
    assert_eq!(now.state, STATE_READY, "no intent was written");
    assert_eq!(now.reclaim, None);
    assert!(tree.join("src/a.rs").exists() && tree.join("inner/b.rs").exists());
}

// Unix only: `ws` verbs are not supported on Windows yet, and restore's own
// placement check refuses there first (a `\\?\` verbatim path is taken for
// a replaced directory), before the re-check this test is about.
#[cfg(unix)]
#[test]
fn a_workspace_registered_around_the_target_after_the_plan_stops_the_restore() {
    let (fx, record) = fixture("restore");
    let tree = PathBuf::from(&record.path);
    let plan = fresh_plan(&fx.registry, record.clone());
    reclaim::execute(&fx.registry, &ident(), Plan::Fresh(plan)).unwrap();
    assert!(!tree.exists(), "the reclaim took the tree");
    let reclaimed = fx.registry.resolve(&record.workspace_id).unwrap();

    let plan = restore::plan(&fx.registry, reclaimed.clone(), &RestoreOptions::default()).unwrap();
    assert!(
        plan.blockers.is_empty(),
        "{:?}",
        plan.blockers.first().map(|b| &b.message)
    );
    // The directory the tree goes back into becomes a workspace after the
    // plan looked.
    let outer = adopt(&fx.registry, tree.parent().unwrap());

    let err = restore::execute(&fx.registry, plan).unwrap_err();
    assert_eq!(err.code, "ws/restore-inside-workspace", "{}", err.message);
    assert!(err.message.contains(&outer.name), "{}", err.message);
    let now = fx.registry.resolve(&record.workspace_id).unwrap();
    assert_eq!(now.state, reclaimed.state, "nothing was written");
    assert!(!tree.exists(), "nothing was placed");
}
