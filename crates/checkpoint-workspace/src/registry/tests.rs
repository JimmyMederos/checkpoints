use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

struct Sandbox(PathBuf);

impl Sandbox {
    fn new(tag: &str) -> Sandbox {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-registry-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("store")).unwrap();
        Sandbox(dir)
    }

    fn registry(&self) -> Registry {
        Registry::open(self.0.join("store"))
    }

    fn tree(&self, name: &str) -> PathBuf {
        let dir = self.0.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("file.txt"), "payload").unwrap();
        dir
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn adopt(registry: &Registry, tree: &Path) -> AdoptOutcome {
    registry
        .adopt(AdoptRequest {
            tree,
            name: None,
            project_id: Some("demo"),
        })
        .unwrap()
}

#[test]
fn record_round_trips_through_json() {
    let record = Record {
        workspace_id: "ws-00ff".into(),
        name: "a".into(),
        path: "/x/a".into(),
        project_id: Some("p".into()),
        base_checkpoint: None,
        base_vcs_rev: Some("abc".into()),
        policy_hash: None,
        backend: "adopted".into(),
        state: "ready".into(),
        created_at: "2026-10-20T00:00:00.000Z".into(),
        last_seen_at: "2026-10-20T00:00:00.000Z".into(),
        rescue_head: Some("rescue-1".into()),
        marker_nonce: "n".into(),
    };
    assert_eq!(Record::from_json(&record.to_json()).unwrap(), record);
    assert!(Record::from_json(&JsonValue::Int(3)).is_err());
}

#[test]
fn adopt_registers_and_lists_and_writes_only_the_marker() {
    let sb = Sandbox::new("basic");
    let tree = sb.tree("alpha");
    let reg = sb.registry();
    let out = adopt(&reg, &tree);
    assert_eq!(out.kind, AdoptKind::Registered);
    assert_eq!(out.record.name, "alpha");
    assert_eq!(out.git_excluded, None);
    let mut names: Vec<_> = fs::read_dir(&tree)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, [MARKER_FILE, "file.txt"]);
    assert_eq!(
        fs::read_to_string(tree.join("file.txt")).unwrap(),
        "payload"
    );

    let listing = reg.list().unwrap();
    assert_eq!(listing.records, vec![out.record.clone()]);
    assert!(listing.damaged.is_empty());
    assert!(liveness(&out.record).is_ok());
    // Only the record is in the registry directory: staging left no litter.
    let files: Vec<_> = fs::read_dir(sb.0.join("store").join(REGISTRY_DIR))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(files, [format!("{}.json", out.record.workspace_id)]);
}

#[test]
fn adopting_twice_is_idempotent_and_repairs_a_lost_marker() {
    let sb = Sandbox::new("idem");
    let tree = sb.tree("alpha");
    let reg = sb.registry();
    let first = adopt(&reg, &tree);
    let second = adopt(&reg, &tree);
    assert_eq!(second.kind, AdoptKind::AlreadyRegistered);
    assert_eq!(second.record, first.record);
    assert_eq!(reg.list().unwrap().records.len(), 1);

    fs::remove_file(tree.join(MARKER_FILE)).unwrap();
    let third = adopt(&reg, &tree);
    assert_eq!(third.kind, AdoptKind::MarkerRepaired);
    assert_eq!(third.record.workspace_id, first.record.workspace_id);
    assert_eq!(third.record.marker_nonce, first.record.marker_nonce);
    assert!(liveness(&third.record).is_ok());
}

#[test]
fn names_are_derived_numbered_or_refused() {
    let sb = Sandbox::new("names");
    let a = sb.tree("one/repo");
    let b = sb.tree("two/repo");
    let c = sb.tree("three/repo");
    let reg = sb.registry();
    assert_eq!(adopt(&reg, &a).record.name, "repo");
    assert_eq!(adopt(&reg, &b).record.name, "repo-2");
    let named = |tree: &Path, name| {
        reg.adopt(AdoptRequest {
            tree,
            name: Some(name),
            project_id: None,
        })
    };
    assert_eq!(named(&c, "repo").unwrap_err().code, "ws/name-taken");
    assert_eq!(named(&c, "a/b").unwrap_err().code, "ws/bad-name");
    assert_eq!(named(&c, "mine").unwrap().record.name, "mine");
    // A refusal wrote nothing into the tree it refused.
    let d = sb.tree("four/repo");
    assert_eq!(named(&d, "mine").unwrap_err().code, "ws/name-taken");
    assert!(!d.join(MARKER_FILE).exists());
}

#[test]
fn refuses_missing_files_and_the_store_itself() {
    let sb = Sandbox::new("refuse");
    let reg = sb.registry();
    fn request(tree: &Path) -> AdoptRequest<'_> {
        AdoptRequest {
            tree,
            name: None,
            project_id: None,
        }
    }
    assert_eq!(
        reg.adopt(request(&sb.0.join("nope"))).unwrap_err().code,
        "ws/no-such-path"
    );
    let file = sb.0.join("plain.txt");
    fs::write(&file, "x").unwrap();
    assert_eq!(
        reg.adopt(request(&file)).unwrap_err().code,
        "ws/not-a-directory"
    );
    let inside = sb.0.join("store").join("sub");
    fs::create_dir_all(&inside).unwrap();
    assert_eq!(
        reg.adopt(request(&inside)).unwrap_err().code,
        "ws/inside-store"
    );
    assert!(reg.list().unwrap().records.is_empty());
}

#[cfg(unix)]
#[test]
fn symlinked_paths_resolve_to_one_workspace() {
    let sb = Sandbox::new("symlink");
    let tree = sb.tree("real");
    let link = sb.0.join("link");
    std::os::unix::fs::symlink(&tree, &link).unwrap();
    let reg = sb.registry();
    let first = adopt(&reg, &link);
    assert_eq!(
        Path::new(&first.record.path),
        fs::canonicalize(&tree).unwrap()
    );
    let second = adopt(&reg, &tree);
    assert_eq!(second.kind, AdoptKind::AlreadyRegistered);
    assert_eq!(second.record.workspace_id, first.record.workspace_id);
    assert_eq!(reg.list().unwrap().records.len(), 1);
}

#[cfg(unix)]
#[test]
fn a_symlinked_marker_is_refused_not_followed() {
    let sb = Sandbox::new("marker-link");
    let tree = sb.tree("alpha");
    let target = sb.0.join("target.txt");
    fs::write(&target, "keep").unwrap();
    std::os::unix::fs::symlink(&target, tree.join(MARKER_FILE)).unwrap();
    assert!(sb
        .registry()
        .adopt(AdoptRequest {
            tree: &tree,
            name: None,
            project_id: None
        })
        .is_err());
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
}

#[test]
fn a_missing_tree_is_listed_honestly_and_a_moved_one_is_followed() {
    let sb = Sandbox::new("moved");
    let tree = sb.tree("alpha");
    let reg = sb.registry();
    let first = adopt(&reg, &tree);

    let moved = sb.0.join("beta");
    fs::rename(&tree, &moved).unwrap();
    let listing = reg.list().unwrap();
    assert_eq!(listing.records.len(), 1, "a missing tree is not dropped");
    let live = liveness(&listing.records[0]);
    assert_eq!(live.path, PathState::Missing);
    assert_eq!(live.marker, MarkerState::NotChecked);

    let again = adopt(&reg, &moved);
    assert!(matches!(&again.kind, AdoptKind::Moved { from } if *from == first.record.path));
    assert_eq!(again.record.workspace_id, first.record.workspace_id);
    assert_eq!(again.record.name, "alpha");
    assert_eq!(reg.list().unwrap().records.len(), 1);
    assert!(liveness(&again.record).is_ok());
}

#[test]
fn a_copied_tree_gets_its_own_identity() {
    let sb = Sandbox::new("copied");
    let tree = sb.tree("alpha");
    let reg = sb.registry();
    let first = adopt(&reg, &tree);
    let copy = sb.tree("copy");
    fs::copy(tree.join(MARKER_FILE), copy.join(MARKER_FILE)).unwrap();
    let second = adopt(&reg, &copy);
    assert!(matches!(&second.kind, AdoptKind::Copied { of } if *of == first.record.workspace_id));
    assert_ne!(second.record.workspace_id, first.record.workspace_id);
    assert!(liveness(&second.record).is_ok());
    assert!(liveness(&first.record).is_ok());
}

#[test]
fn marker_mismatch_and_damaged_records_are_reported() {
    let sb = Sandbox::new("damage");
    let tree = sb.tree("alpha");
    let reg = sb.registry();
    let first = adopt(&reg, &tree);
    fs::write(tree.join(MARKER_FILE), "not json").unwrap();
    assert_eq!(liveness(&first.record).marker, MarkerState::Mismatch);

    let dir = sb.0.join("store").join(REGISTRY_DIR);
    fs::write(dir.join("ws-deadbeef.json"), "{ torn").unwrap();
    fs::write(dir.join("notes.txt"), "ignored").unwrap();
    let listing = reg.list().unwrap();
    assert_eq!(listing.records.len(), 1);
    assert_eq!(listing.damaged.len(), 1);
    assert!(listing.damaged[0].file.ends_with("ws-deadbeef.json"));
}

#[test]
fn rewriting_a_record_replaces_it_atomically() {
    let sb = Sandbox::new("replace");
    let tree = sb.tree("alpha");
    let reg = sb.registry();
    let first = adopt(&reg, &tree);
    let authority = PlatformRootedDir::open(reg.store()).unwrap();
    let mut changed = first.record.clone();
    changed.state = "reclaiming".into();
    reg.write_record(&authority, &changed).unwrap();
    let listing = reg.list().unwrap();
    assert_eq!(listing.records, vec![changed]);
    let count = fs::read_dir(sb.0.join("store").join(REGISTRY_DIR))
        .unwrap()
        .count();
    assert_eq!(count, 1);
}

#[test]
fn concurrent_adopts_of_different_paths_all_register_with_distinct_names() {
    let sb = Sandbox::new("conc-diff");
    let reg = sb.registry();
    let trees: Vec<PathBuf> = (0..8).map(|i| sb.tree(&format!("d{i}/repo"))).collect();
    std::thread::scope(|scope| {
        for tree in &trees {
            let reg = reg.clone();
            scope.spawn(move || {
                adopt(&reg, tree);
            });
        }
    });
    let listing = reg.list().unwrap();
    assert_eq!(listing.records.len(), 8);
    assert!(listing.damaged.is_empty());
    let mut names: Vec<_> = listing.records.iter().map(|r| r.name.clone()).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 8);
    for tree in &trees {
        assert!(tree.join(MARKER_FILE).exists());
    }
}

#[test]
fn concurrent_adopts_of_the_same_path_yield_one_workspace() {
    let sb = Sandbox::new("conc-same");
    let reg = sb.registry();
    let tree = sb.tree("shared");
    let outcomes: Vec<AdoptOutcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let reg = reg.clone();
                let tree = tree.clone();
                scope.spawn(move || adopt(&reg, &tree))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let listing = reg.list().unwrap();
    assert_eq!(listing.records.len(), 1);
    let id = &listing.records[0].workspace_id;
    assert!(outcomes.iter().all(|o| &o.record.workspace_id == id));
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| o.kind == AdoptKind::Registered)
            .count(),
        1
    );
    assert!(liveness(&listing.records[0]).is_ok());
}
