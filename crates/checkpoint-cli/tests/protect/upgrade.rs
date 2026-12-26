//! H219. A store that an old writer can still open cannot safely start
//! automatic saves. Inspection and stopping a timer must stay available.

use super::*;

#[test]
fn a_fresh_project_bootstraps_the_new_schema() {
    let world = World::new("new-schema");
    assert_eq!(state(&world.set_up(), "one"), "protected");
    let text = fs::read_to_string(world.store().join("store.json")).unwrap();
    let config = checkpoint_format::decode_config(&text, "store").unwrap();
    assert_eq!(config.schema_version(), Some("3.0"));
}

#[test]
fn a_legacy_store_is_refused_before_the_first_save_or_any_setup() {
    let world = World::new("before-upgrade");
    checkpoint_store::init_store_legacy_loose(&world.store(), "demo", "demo", || 0).unwrap();
    let before = ws_sandbox::snapshot(&world.app());
    for args in [
        &["protect"][..],
        &["protect", "--auto"],
        &["protect", "--run"],
        &["protect", "--keep-removed", "never"],
    ] {
        let out = world.ckpt(args);
        assert_ne!(out.code, 0);
        assert!(
            out.stderr.contains("protect/upgrade-required"),
            "{args:?}: {}",
            out.stderr
        );
        assert!(out.stderr.contains("ckpt upgrade"), "{}", out.stderr);
        assert_eq!(ws_sandbox::snapshot(&world.app()), before);
    }
    assert_eq!(state(&world.status(1), "one"), "not_protected");
    let checked = world.doc(&["protect", "status", "--verify"], 1);
    assert_eq!(state(&checked, "one"), "not_protected");
    assert_eq!(world.ckpt(&["protect", "off"]).code, 0);
    assert_eq!(ws_sandbox::snapshot(&world.app()), before);
    world.doc(&["upgrade"], 0);
    assert_eq!(state(&world.set_up(), "one"), "protected");
}

#[test]
fn library_calls_refuse_before_registration_or_file_publication() {
    use checkpoint_workspace::protect::{Project, Run};
    use checkpoint_workspace::reclaim::{save_workspace, SavedBy, StoreIdentity};
    use checkpoint_workspace::registry::Registry;

    let world = World::new("legacy-library");
    checkpoint_store::init_store_legacy_loose(&world.store(), "demo", "demo", || 0).unwrap();
    world.doc(&["save"], 0);
    let registry = Registry::open(world.store()).leaving_trees_alone();
    let project = Project {
        dir: world.app(),
        common: git_dir(&world.app()),
    };
    let before = ws_sandbox::snapshot(&world.app());
    let run = Run {
        registry: &registry,
        project: &project,
        project_id: Some("demo"),
        save: Some(&|_| panic!("legacy run reached the save callback")),
    };
    assert_eq!(run.go(None).unwrap_err().code, "protect/upgrade-required");
    assert_eq!(ws_sandbox::snapshot(&world.app()), before);

    let tree = world.at("one");
    world.doc(&["ws", "adopt", tree.to_str().unwrap()], 0);
    fs::write(tree.join("new"), "only in this workspace").unwrap();
    let before = ws_sandbox::snapshot(&world.store());
    let record = registry.list().unwrap().records.pop().unwrap();
    let ident = StoreIdentity {
        project_id: "demo".into(),
        root_id: "demo".into(),
    };
    let err = save_workspace(&registry, &ident, &record, SavedBy::Run).unwrap_err();
    assert_eq!(err.code, "protect/upgrade-required");
    assert_eq!(ws_sandbox::snapshot(&world.store()), before);
}
