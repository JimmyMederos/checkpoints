use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

#[cfg(unix)]
#[path = "tests/git_exclude_concurrency.rs"]
mod git_exclude_concurrency;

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
        fs::create_dir_all(dir.join("project/.checkpoints")).unwrap();
        Sandbox(dir)
    }

    fn registry(&self) -> Registry {
        Registry::open(self.0.join("project/.checkpoints"))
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

/// The registry's files, without the change-journal samples of Windows.
fn registry_files(sb: &Sandbox) -> Vec<String> {
    let files = fs::read_dir(sb.0.join("project/.checkpoints").join(REGISTRY_DIR)).unwrap();
    let names = files.map(|e| e.unwrap().file_name().into_string().unwrap());
    let samples = cfg!(windows).then_some("change-journal.json");
    names.filter(|n| Some(n.as_str()) != samples).collect()
}

#[test]
fn git_exclude_keeps_existing_bytes_and_line_endings() {
    let sb = Sandbox::new("git-exclude-bytes");
    let tree = sb.tree("tree");
    crate::git::run(&tree, &["init", "--quiet"]).unwrap_or_else(|err| panic!("{}", err.reason()));
    let path = tree.join(".git/info/exclude");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"# bytes: \xff\r\n .checkpoint-workspace\r\nkeep").unwrap();
    for _ in 0..2 {
        assert_eq!(adopt(&sb.registry(), &tree).git_excluded, Some(true));
        assert_eq!(
            fs::read(&path).unwrap(),
            b"# bytes: \xff\r\n .checkpoint-workspace\r\nkeep\r\n.checkpoint-workspace\r\n"
        );
    }
    assert!(crate::git::run(&tree, &["check-ignore", MARKER_FILE]).is_ok());
}

#[test]
fn git_exclude_uses_the_shared_directory_for_worktrees_and_the_submodules_own_directory() {
    fn git(tree: &Path, args: &[&str]) {
        crate::git::run(tree, args).unwrap_or_else(|err| panic!("{args:?}: {}", err.reason()));
    }
    fn init(tree: &Path) {
        git(tree, &["init", "--quiet", "--template="]);
        git(
            tree,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "initial",
            ],
        );
    }
    let sb = Sandbox::new("git-exclude-admin");
    let main = sb.tree("main");
    let sub_source = sb.tree("sub-source");
    init(&main);
    init(&sub_source);
    git(&main, &["worktree", "add", "--detach", "../linked"]);
    let linked = sb.0.join("linked");
    assert!(!main.join(".git/info").exists());
    assert_eq!(adopt(&sb.registry(), &linked).git_excluded, Some(true));
    git(&linked, &["check-ignore", MARKER_FILE]);
    let main_exclude = main.join(".git/info/exclude");
    let before = fs::read(&main_exclude).unwrap();
    assert_eq!(before, b"\n.checkpoint-workspace\n");
    assert!(!main.join(".git/worktrees/linked/info").exists());

    git(
        &main,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "../sub-source",
            "sub",
        ],
    );
    let sub = main.join("sub");
    assert_eq!(exclude_marker_from_git(&sub), Some(true));
    git(&sub, &["check-ignore", MARKER_FILE]);
    assert!(fs::read(main.join(".git/modules/sub/info/exclude"))
        .unwrap()
        .ends_with(b".checkpoint-workspace\n"));
    assert_eq!(fs::read(main_exclude).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn git_exclude_refuses_links_in_the_administration_directory() {
    use std::os::unix::fs::symlink;

    let sb = Sandbox::new("git-exclude-link");
    let tree = sb.tree("tree");
    crate::git::run(&tree, &["init", "--quiet"]).unwrap_or_else(|err| panic!("{}", err.reason()));
    let info = tree.join(".git/info");
    fs::create_dir_all(&info).unwrap();
    let outside = sb.tree("outside");
    let target = outside.join("exclude");
    fs::write(&target, b"untouched").unwrap();
    let exclude = info.join("exclude");
    if exclude.exists() {
        fs::remove_file(&exclude).unwrap();
    }
    symlink(&target, &exclude).unwrap();
    assert_eq!(adopt(&sb.registry(), &tree).git_excluded, Some(false));
    assert_eq!(fs::read(&target).unwrap(), b"untouched");
    assert!(exclude.is_symlink());

    fs::remove_dir_all(&info).unwrap();
    symlink(&outside, &info).unwrap();
    assert_eq!(adopt(&sb.registry(), &tree).git_excluded, Some(false));
    assert_eq!(fs::read(&target).unwrap(), b"untouched");
    assert!(info.is_symlink());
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
        released_at: Some("2026-10-21T00:00:00.000Z".into()),
        session: Some(Session {
            unit: "ckpt-ws-ws-00ff-0123.scope".into(),
            started_at: "2026-10-21T00:00:00.000Z".into(),
            runner: Some("123:456".into()),
            keep: true,
        }),
        marker_nonce: "n".into(),
        reclaim: None,
        restore: None,
        create: None,
        recycle: None,
        recycled_from: None,
    };
    assert_eq!(Record::from_json(&record.to_json()).unwrap(), record);
    assert!(Record::from_json(&JsonValue::Int(3)).is_err());

    // A record mid-reclaim round-trips with everything the next run needs.
    let mut reclaiming = record.clone();
    reclaiming.state = STATE_RECLAIMING.into();
    reclaiming.reclaim = Some(ReclaimInfo {
        ignore_digest: None,
        delete_started: false,
        history_snapshot: None,
        gate_passed: false,
        op: "0123456789abcdef".into(),
        phase: PHASE_DELETING.into(),
        trash_path: "/x/.ckpt-trash/0123456789abcdef".into(),
        dir_identity: Some("64768:1234".into()),
        rescue_checkpoint: Some("c".repeat(64)),
        started_at: "2026-10-20T00:00:00.000Z".into(),
        reclaimed_at: None,
        keep_branch: true,
        saved_files: 3,
        saved_bytes: 99,
        ignored_files: 7,
        ignored_bytes: 1 << 40,
        bytes_freed: None,
        vcs_cleanup: Some(VcsCleanup {
            kind: "git-worktree".into(),
            admin_dir: "/r/.git/worktrees/a".into(),
            common_dir: "/r/.git".into(),
            gitdir_expect: "/x/a/.git".into(),
            state: "pending".into(),
            detail: None,
        }),
        note: None,
        streams: None,
        due_at: Some("2026-10-22T00:00:00.000Z".into()),
        git: Some(GitRecord {
            layout: "linked_worktree".into(),
            branch: Some("feature".into()),
            head: Some("a".repeat(40)),
            common_dir: Some("/r/.git".into()),
            remote: None,
        }),
        rescue_checkpoints: vec!["c".repeat(64), "d".repeat(64)],
        parent_identity: Some("1:2:3".into()),
        inside_workspace: Some("ws-0aa0".into()),
    });
    assert_eq!(
        Record::from_json(&reclaiming.to_json()).unwrap(),
        reclaiming
    );

    // A record mid-restore round-trips with the operation the next run
    // resumes or finishes.
    let mut restoring = reclaiming.clone();
    restoring.state = STATE_RESTORING.into();
    restoring.restore = Some(RestoreInfo {
        op: "fedcba9876543210".into(),
        phase: RESTORE_STAGED.into(),
        target: "/x/a".into(),
        name: "a".into(),
        checkpoint: "c".repeat(64),
        checkpoints: vec!["c".repeat(64)],
        from_reclaim: reclaiming.reclaim.clone(),
        marker_nonce: "m".repeat(32),
        staging: vec!["/x/.ckpt-restore-ws-00ff-0011".into()],
        tree_identity: Some("1:2:3".into()),
        git_temp: None,
        reclaim_op: Some("0123456789abcdef".into()),
        started_at: "2026-10-23T00:00:00.000Z".into(),
        restored_at: None,
        git: None,
        note: None,
        register: None,
    });
    assert_eq!(Record::from_json(&restoring.to_json()).unwrap(), restoring);
    let mut broken_restore = restoring.to_json().into_object().unwrap();
    broken_restore.set("restore", JsonValue::from("nope"));
    assert!(Record::from_json(&JsonValue::Object(broken_restore)).is_err());
    let mut broken = reclaiming.to_json().into_object().unwrap();
    broken.set("reclaim", JsonValue::from("nope"));
    assert!(Record::from_json(&JsonValue::Object(broken)).is_err());
}

#[test]
fn resolve_finds_a_workspace_by_id_name_or_path_and_prefers_the_live_one() {
    let sandbox = Sandbox::new("resolve");
    let registry = sandbox.registry();
    let tree = sandbox.tree("alpha");
    let record = adopt(&registry, &tree).record;
    assert_eq!(registry.resolve(&record.workspace_id).unwrap(), record);
    assert_eq!(registry.resolve("alpha").unwrap(), record);
    assert_eq!(registry.resolve(tree.to_str().unwrap()).unwrap(), record);
    assert_eq!(
        registry.resolve("no-such").unwrap_err().code,
        "ws/no-such-workspace"
    );

    // Reclaimed history keeps its name for lookups, and a new workspace may
    // take the name back: the live one wins.
    registry
        .update("test", &record.workspace_id, |r| {
            r.state = STATE_RECLAIMED.into();
            Ok(())
        })
        .unwrap();
    assert_eq!(registry.resolve("alpha").unwrap().state, STATE_RECLAIMED);
    fs::remove_dir_all(&tree).unwrap();
    let again = adopt(&registry, &sandbox.tree("alpha"));
    assert_eq!(again.record.name, "alpha", "a reclaimed name is free again");
    assert_ne!(again.record.workspace_id, record.workspace_id);
    assert_eq!(registry.resolve("alpha").unwrap(), again.record);
    assert_eq!(
        registry.resolve(&record.workspace_id).unwrap().state,
        STATE_RECLAIMED
    );
}

#[test]
fn preserved_identity_and_path_cannot_be_reactivated_by_adoption() {
    let sandbox = Sandbox::new("adopt-preserved");
    let registry = sandbox.registry();
    let tree = sandbox.tree("retained");
    let record = adopt(&registry, &tree).record;
    registry
        .update("test", &record.workspace_id, |record| {
            record.state = STATE_PRESERVED.into();
            Ok(())
        })
        .unwrap();
    let marker_before = fs::read(tree.join(MARKER_FILE)).unwrap();
    let copy = sandbox.tree("copy");
    for candidate in [&tree, &copy] {
        fs::write(candidate.join(MARKER_FILE), &marker_before).unwrap();
        let error = registry
            .adopt(AdoptRequest {
                tree: candidate,
                name: None,
                project_id: Some("demo"),
            })
            .unwrap_err();
        assert_eq!(error.code, "ws/preserved");
        assert_eq!(
            fs::read(candidate.join(MARKER_FILE)).unwrap(),
            marker_before
        );
    }
    // Even loss of the marker does not free the retained source pathname.
    fs::remove_file(tree.join(MARKER_FILE)).unwrap();
    assert_eq!(
        registry
            .adopt(AdoptRequest {
                tree: &tree,
                name: None,
                project_id: Some("demo"),
            })
            .unwrap_err()
            .code,
        "ws/preserved"
    );
    assert!(!tree.join(MARKER_FILE).exists());
    assert_eq!(registry.list().unwrap().records.len(), 1);
    assert_eq!(
        registry.resolve(&record.workspace_id).unwrap().state,
        STATE_PRESERVED
    );
}

#[test]
fn update_applies_to_the_record_as_it_is_now_and_a_refusal_writes_nothing() {
    let sandbox = Sandbox::new("update");
    let registry = sandbox.registry();
    let record = adopt(&registry, &sandbox.tree("beta")).record;
    let (after, seen) = registry
        .update("test", &record.workspace_id, |r| {
            let before = r.state.clone();
            r.state = STATE_RECLAIMING.into();
            Ok(before)
        })
        .unwrap();
    assert_eq!(seen, STATE_READY);
    assert_eq!(after.state, STATE_RECLAIMING);
    let refused = registry.update("test", &record.workspace_id, |r| {
        r.state = STATE_READY.into();
        Err::<(), _>(checkpoint_format::error::refusal(
            "ws/test",
            "no",
            JsonObject::new(),
        ))
    });
    assert!(refused.is_err());
    assert_eq!(
        registry.resolve("beta").unwrap().state,
        STATE_RECLAIMING,
        "a refused update leaves the record as it was"
    );
    assert_eq!(
        registry
            .update("test", "ws-ffff", |_| Ok(()))
            .unwrap_err()
            .code,
        "ws/no-such-workspace"
    );
}

/// A `ws new` run writes its `creating` record without the store lock, so
/// another command's `update` must never write it back: a no-op is not
/// written (it could put back an older phase), a change is refused.
#[test]
fn another_command_never_writes_a_ws_new_creating_record() {
    let sb = Sandbox::new("own-creating");
    let reg = sb.registry();
    let mut creating = adopt(&reg, &sb.tree("gamma")).record;
    creating.state = STATE_CREATING.into();
    let authority = PlatformRootedDir::open(reg.store()).unwrap();
    reg.write_record(&authority, &creating).unwrap();
    let id = creating.workspace_id.clone();
    // The run moves on behind a stale reader's back; the stale no-op
    // `update` must not roll it back.
    let mut moved = creating.clone();
    moved.last_seen_at = "2099-01-01T00:00:00Z".into();
    let (seen, ()) = reg
        .update("ws run", &id, |_| {
            reg.write_record(&authority, &moved).unwrap();
            Ok(())
        })
        .unwrap();
    assert_eq!(seen, creating, "f saw the record as it was read");
    assert_eq!(reg.resolve(&id).unwrap(), moved, "nothing was written back");
    let refused = reg
        .update("ws release", &id, |r| {
            r.released_at = Some("now".into());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(refused.code, "ws/creating");
    assert_eq!(reg.resolve(&id).unwrap(), moved);
}

#[test]
fn a_reclaimed_workspaces_path_can_be_adopted_afresh_but_a_reclaiming_one_cannot() {
    let sandbox = Sandbox::new("adopt-reclaimed");
    let registry = sandbox.registry();
    let tree = sandbox.tree("gamma");
    let first = adopt(&registry, &tree).record;

    registry
        .update("test", &first.workspace_id, |r| {
            r.state = STATE_RECLAIMING.into();
            Ok(())
        })
        .unwrap();
    let err = registry
        .adopt(AdoptRequest {
            tree: &tree,
            name: None,
            project_id: Some("demo"),
        })
        .unwrap_err();
    assert_eq!(err.code, "ws/reclaiming");

    registry
        .update("test", &first.workspace_id, |r| {
            r.state = STATE_RECLAIMED.into();
            Ok(())
        })
        .unwrap();
    // The marker of the reclaimed workspace is still in the tree here; the
    // new adoption must not resurrect the old record.
    let second = adopt(&registry, &tree);
    assert_eq!(second.kind, AdoptKind::Registered);
    assert_ne!(second.record.workspace_id, first.workspace_id);
    assert_eq!(
        registry.resolve(&first.workspace_id).unwrap().state,
        STATE_RECLAIMED
    );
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
    let files = registry_files(&sb);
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
    // No command could name one that reads as a flag.
    for bad in ["a/b", "--foo", "-m", "--"] {
        assert_eq!(named(&c, bad).unwrap_err().code, "ws/bad-name", "{bad}");
    }
    for (folder, name) in [
        ("--foo", "foo"),
        ("-m", "m"),
        ("--", "workspace"),
        ("-x", "-x"),
    ] {
        assert_eq!(adopt(&reg, &sb.tree(folder)).record.name, name);
    }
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
    let inside = sb.0.join("project/.checkpoints").join("sub");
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

    let dir = sb.0.join("project/.checkpoints").join(REGISTRY_DIR);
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
    assert_eq!(registry_files(&sb).len(), 1);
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

#[test]
fn release_marks_a_ready_workspace_keeps_the_first_time_and_undo_clears_it() {
    let sb = Sandbox::new("release");
    let registry = sb.registry();
    let tree = sb.tree("w1");
    let id = adopt(&registry, &tree).record.workspace_id;
    assert_eq!(registry.resolve(&id).unwrap().released_at, None);

    let first = registry.set_released(&id, true).unwrap();
    let when = first.released_at.clone().expect("released");
    let again = registry.set_released(&id, true).unwrap();
    assert_eq!(again.released_at.as_deref(), Some(when.as_str()));
    assert_eq!(registry.resolve(&id).unwrap().released_at, Some(when));

    let undone = registry.set_released(&id, false).unwrap();
    assert_eq!(undone.released_at, None);
    assert_eq!(registry.resolve(&id).unwrap().released_at, None);
}

#[test]
fn only_a_ready_workspace_can_be_released_and_a_refusal_writes_nothing() {
    let sb = Sandbox::new("release-state");
    let registry = sb.registry();
    let tree = sb.tree("w1");
    let id = adopt(&registry, &tree).record.workspace_id;
    registry
        .update("test", &id, |record| {
            record.state = STATE_RECLAIMING.into();
            Ok(())
        })
        .unwrap();
    let err = registry.set_released(&id, true).unwrap_err();
    assert_eq!(err.code, "ws/not-ready");
    let record = registry.resolve(&id).unwrap();
    assert_eq!(record.released_at, None);
    assert_eq!(record.state, STATE_RECLAIMING);
}

#[test]
fn a_record_written_before_released_at_existed_reads_as_not_released() {
    let sb = Sandbox::new("release-old");
    let registry = sb.registry();
    let tree = sb.tree("w1");
    let record = adopt(&registry, &tree).record;
    let mut json = record.to_json();
    if let JsonValue::Object(o) = &mut json {
        assert!(o.get("released_at").is_none(), "absent when not released");
    }
    assert_eq!(Record::from_json(&json).unwrap().released_at, None);
}

#[test]
fn a_session_marks_the_workspace_in_use_and_its_end_releases_it() {
    let sb = Sandbox::new("session");
    let registry = sb.registry();
    let tree = sb.tree("w1");
    let id = adopt(&registry, &tree).record.workspace_id;
    registry.set_released(&id, true).unwrap();

    let begun = registry
        .begin_session(&id, "ckpt-ws-a.scope", None, None)
        .unwrap();
    assert_eq!(begun.session.as_ref().unwrap().unit, "ckpt-ws-a.scope");
    assert_eq!(begun.released_at, None, "a session is use");
    let err = registry
        .begin_session(&id, "ckpt-ws-b.scope", None, None)
        .unwrap_err();
    assert_eq!(err.code, "ws/session-active");

    // Ending another unit changes nothing; ending ours releases.
    assert!(!registry.end_session(&id, "ckpt-ws-b.scope").unwrap());
    assert!(registry.resolve(&id).unwrap().session.is_some());
    assert!(registry.end_session(&id, "ckpt-ws-a.scope").unwrap());
    let ended = registry.resolve(&id).unwrap();
    assert_eq!(ended.session, None);
    assert!(ended.released_at.is_some());

    // A session shown to have ended may be replaced by a new one.
    registry
        .begin_session(&id, "ckpt-ws-c.scope", None, None)
        .unwrap();
    registry
        .begin_session(&id, "ckpt-ws-d.scope", None, Some("ckpt-ws-c.scope"))
        .unwrap();
    assert_eq!(
        registry.resolve(&id).unwrap().session.unwrap().unit,
        "ckpt-ws-d.scope"
    );
}

/// H121: abandoning a session that never started puts back the release it
/// replaced, unless the person said otherwise during it: `--undo` keeps the
/// workspace, `ws release` releases it.
#[test]
fn abandoning_a_session_keeps_what_was_said_during_it() {
    let sb = Sandbox::new("session-abandon");
    let registry = sb.registry();
    let tree = sb.tree("w1");
    let id = adopt(&registry, &tree).record.workspace_id;

    // Nothing said: the earlier release comes back.
    registry.set_released(&id, true).unwrap();
    let before = registry.resolve(&id).unwrap().released_at;
    assert!(before.is_some());
    registry
        .begin_session(&id, "ckpt-ws-a.scope", None, None)
        .unwrap();
    registry
        .abandon_session(&id, "ckpt-ws-a.scope", before.clone())
        .unwrap();
    let now = registry.resolve(&id).unwrap();
    assert_eq!((now.session, now.released_at), (None, before.clone()));

    // `--undo` during it: kept.
    registry
        .begin_session(&id, "ckpt-ws-b.scope", None, None)
        .unwrap();
    registry.set_released(&id, false).unwrap();
    registry
        .abandon_session(&id, "ckpt-ws-b.scope", before.clone())
        .unwrap();
    let now = registry.resolve(&id).unwrap();
    assert_eq!((now.session, now.released_at), (None, None));

    // `ws release` during it, with no earlier release: released.
    registry
        .begin_session(&id, "ckpt-ws-c.scope", None, None)
        .unwrap();
    registry.set_released(&id, true).unwrap();
    registry
        .abandon_session(&id, "ckpt-ws-c.scope", None)
        .unwrap();
    let now = registry.resolve(&id).unwrap();
    assert_eq!(now.session, None);
    assert!(now.released_at.is_some());
}

/// `list` takes no lock, and a directory read in several `getdents` calls is
/// not a snapshot: on tmpfs (the suite's scratch) a record replaced by rename
/// while it is being listed can come back twice, or not at all. Every
/// listing must still hold each record exactly once: twice, and `resolve`
/// refuses a lone name as `ws/ambiguous`; missing, and a check that looks for
/// another workspace does not see it.
#[test]
fn a_listing_taken_while_records_are_rewritten_holds_each_record_once() {
    use std::collections::BTreeSet;
    use std::sync::atomic::AtomicBool;

    const RECORDS: usize = 16;
    let sb = Sandbox::new("list-race");
    let reg = sb.registry();
    let records: Vec<Record> = (0..RECORDS)
        .map(|i| adopt(&reg, &sb.tree(&format!("d{i}/repo"))).record)
        .collect();
    let want: BTreeSet<String> = records.iter().map(|r| r.workspace_id.clone()).collect();
    let stop = AtomicBool::new(false);
    // The writers take turns, as record writes do under the store lock.
    let lock = std::sync::Mutex::new(());
    let bad = std::thread::scope(|scope| {
        for chunk in records.chunks(RECORDS / 4) {
            let (reg, stop, lock) = (&reg, &stop, &lock);
            scope.spawn(move || {
                let authority = PlatformRootedDir::open(reg.store()).unwrap();
                while !stop.load(Ordering::Relaxed) {
                    for record in chunk {
                        let _held = lock.lock().unwrap();
                        reg.write_record(&authority, record).unwrap();
                    }
                }
            });
        }
        let mut bad = Vec::new();
        for _ in 0..3000 {
            let ids: Vec<String> = reg
                .list()
                .unwrap()
                .records
                .into_iter()
                .map(|r| r.workspace_id)
                .collect();
            let distinct: BTreeSet<String> = ids.iter().cloned().collect();
            if ids.len() != distinct.len() {
                bad.push(format!("{} listed, {} distinct", ids.len(), distinct.len()));
            }
            if distinct != want {
                bad.push(format!("{} of {RECORDS} records seen", distinct.len()));
            }
        }
        stop.store(true, Ordering::Relaxed);
        bad
    });
    assert!(
        bad.is_empty(),
        "{} bad listings: {:?}",
        bad.len(),
        &bad[..bad.len().min(5)]
    );
}

/// A reclaim writes its intent under the store lock after judging, again
/// under that lock, that no workspace lives inside its tree. A `ws new` whose
/// intent comes after that must not build inside the tree being reclaimed.
#[test]
fn a_new_workspace_is_refused_inside_a_tree_being_reclaimed() {
    let sb = Sandbox::new("new-in-reclaiming");
    let reg = sb.registry();
    let outer = adopt(&reg, &sb.tree("outer")).record;
    let mut creating = outer.clone();
    creating.workspace_id = "ws-00000000000000aa".into();
    creating.name = "inner".into();
    creating.path = format!("{}/inner", outer.path);
    creating.state = STATE_CREATING.into();
    let mut reclaiming = outer.clone();
    reclaiming.state = STATE_RECLAIMING.into();
    reg.write_locked(&reclaiming).unwrap();
    let err = reg.begin_create(&creating).unwrap_err();
    assert_eq!(err.code, "ws/new-path-claimed", "{}", err.message);
    assert!(reg.resolve("inner").is_err(), "nothing was written");
    // Not being reclaimed, a workspace inside another is allowed.
    reg.write_locked(&outer).unwrap();
    reg.begin_create(&creating).unwrap();
}

/// As for `ws new`: a tree inside one being reclaimed is not adopted.
#[test]
fn a_tree_inside_one_being_reclaimed_is_not_adopted() {
    let sb = Sandbox::new("adopt-in-reclaiming");
    let reg = sb.registry();
    let outer = adopt(&reg, &sb.tree("outer")).record;
    let inner = sb.tree("outer/inner");
    let mut reclaiming = outer.clone();
    reclaiming.state = STATE_RECLAIMING.into();
    reg.write_locked(&reclaiming).unwrap();
    let request = || AdoptRequest {
        tree: &inner,
        name: None,
        project_id: Some("demo"),
    };
    let err = reg.adopt(request()).unwrap_err();
    assert_eq!(err.code, "ws/reclaiming", "{}", err.message);
    assert_eq!(reg.list().unwrap().records.len(), 1, "nothing was written");
    assert!(!inner.join(MARKER_FILE).exists(), "no marker was written");
    // Not being reclaimed, a workspace inside another is allowed, but not on
    // Windows.
    reg.write_locked(&outer).unwrap();
    let inside = reg.adopt(request()).map_err(|err| err.code);
    if cfg!(windows) {
        assert_eq!(inside.unwrap_err(), "ws/inside-workspace");
    } else {
        inside.unwrap();
    }
}
