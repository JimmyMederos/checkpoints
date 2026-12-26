//! The phase checks on the reclaim's registry transitions (HAZARDS H170):
//! a run puts a record back to `ready`, or records `deleting`, only from the
//! phase it planned with, never over what another run made of the record.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::registry::{AdoptRequest, STATE_RECLAIMED};

const OP: &str = "0123456789abcdef";
const OTHER_OP: &str = "fedcba9876543210";

struct Sandbox(PathBuf);

impl Sandbox {
    fn new(tag: &str) -> Sandbox {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-reclaim-engine-{tag}-{}-{}",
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

    /// A path under the sandbox as the registry spells it.
    fn registry_path(&self, below: &[&str]) -> String {
        let mut path = crate::registry::canonical_tree(&self.0).unwrap();
        path.extend(below);
        path.to_str().unwrap().to_string()
    }

    /// A registered workspace whose record says `state` with a reclaim of
    /// `op` at `phase`.
    fn workspace(&self, state: &str, info: Option<ReclaimInfo>) -> (Registry, Record) {
        let tree = self.0.join("alpha");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("file.txt"), "payload").unwrap();
        let registry = self.registry();
        let adopted = registry
            .adopt(AdoptRequest {
                tree: &tree,
                name: None,
                project_id: Some("demo"),
            })
            .unwrap();
        let (record, ()) = registry
            .update("test", &adopted.record.workspace_id, |r| {
                r.state = state.to_string();
                r.reclaim = info.clone();
                Ok(())
            })
            .unwrap();
        (registry, record)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn info(op: &str, phase: &str, delete_started: bool) -> ReclaimInfo {
    ReclaimInfo {
        op: op.into(),
        phase: phase.into(),
        trash_path: format!("/x/.ckpt-trash/{op}"),
        dir_identity: Some("64768:1234".into()),
        ignore_digest: None,
        delete_started,
        freeing_started: false,
        history_snapshot: None,
        gate_passed: false,
        rescue_checkpoint: Some("c".repeat(64)),
        started_at: "2026-12-06T00:00:00.000Z".into(),
        reclaimed_at: None,
        keep_branch: false,
        saved_files: 1,
        saved_bytes: 7,
        ignored_files: 0,
        ignored_bytes: 0,
        bytes_freed: None,
        vcs_cleanup: None,
        note: None,
        streams: None,
        due_at: None,
        git: None,
        rescue_checkpoints: vec!["c".repeat(64)],
        parent_identity: None,
        inside_workspace: None,
    }
}

fn record(state: &str, info: Option<ReclaimInfo>) -> Record {
    Record {
        workspace_id: "ws-00ff".into(),
        name: "alpha".into(),
        path: "/x/alpha".into(),
        project_id: None,
        base_checkpoint: None,
        base_vcs_rev: None,
        policy_hash: None,
        backend: "adopted".into(),
        state: state.into(),
        created_at: "2026-12-06T00:00:00.000Z".into(),
        last_seen_at: "2026-12-06T00:00:00.000Z".into(),
        rescue_head: None,
        released_at: None,
        worktree: None,
        session: None,
        marker_nonce: "n".into(),
        reclaim: info,
        restore: None,
        create: None,
        recycle: None,
        recycled_from: None,
        store: None,
    }
}

fn identity() -> StoreIdentity {
    StoreIdentity {
        project_id: String::new(),
        root_id: String::new(),
    }
}

#[test]
fn only_the_runs_own_intent_with_nothing_deleted_may_be_rolled_back() {
    let reclaiming = |i| record(STATE_RECLAIMING, Some(i));
    assert!(may_roll_back(
        &reclaiming(info(OP, PHASE_INTENT, false)),
        OP
    ));
    // Another run resumed the operation and moved it on.
    assert!(!may_roll_back(
        &reclaiming(info(OP, PHASE_DELETING, false)),
        OP
    ));
    assert!(!may_roll_back(
        &reclaiming(info(OP, PHASE_INTENT, true)),
        OP
    ));
    assert!(!may_roll_back(&reclaiming(info(OP, PHASE_DONE, false)), OP));
    assert!(!may_roll_back(
        &reclaiming(info(OP, PHASE_PURGING, false)),
        OP
    ));
    // Another operation, or none.
    assert!(!may_roll_back(
        &reclaiming(info(OTHER_OP, PHASE_INTENT, false)),
        OP
    ));
    assert!(!may_roll_back(&record(STATE_RECLAIMING, None), OP));
    // Not reclaiming any more, whatever the phase says.
    for state in [STATE_READY, STATE_RECLAIMED, STATE_QUARANTINED, STATE_HELD] {
        assert!(
            !may_roll_back(&record(state, Some(info(OP, PHASE_INTENT, false))), OP),
            "{state}"
        );
    }
}

#[test]
fn a_record_is_still_at_a_phase_only_when_state_operation_and_phase_all_agree() {
    let at = |state: &str, i| record(state, Some(i));
    assert!(still_at(
        &at(STATE_RECLAIMING, info(OP, PHASE_INTENT, false)),
        OP,
        PHASE_INTENT
    ));
    assert!(still_at(
        &at(STATE_RECLAIMING, info(OP, PHASE_DELETING, true)),
        OP,
        PHASE_DELETING
    ));
    assert!(still_at(
        &at(STATE_RECLAIMING, info(OP, PHASE_PURGING, false)),
        OP,
        PHASE_PURGING
    ));
    // The phase moved on under the run.
    assert!(!still_at(
        &at(STATE_RECLAIMING, info(OP, PHASE_DELETING, false)),
        OP,
        PHASE_INTENT
    ));
    assert!(!still_at(
        &at(STATE_RECLAIMING, info(OP, PHASE_DONE, false)),
        OP,
        PHASE_DELETING
    ));
    // Another operation, another state, no reclaim.
    assert!(!still_at(
        &at(STATE_RECLAIMING, info(OTHER_OP, PHASE_INTENT, false)),
        OP,
        PHASE_INTENT
    ));
    assert!(!still_at(
        &at(STATE_RECLAIMED, info(OP, PHASE_DONE, false)),
        OP,
        PHASE_DONE
    ));
    assert!(!still_at(
        &at(STATE_QUARANTINED, info(OP, PHASE_INTENT, false)),
        OP,
        PHASE_INTENT
    ));
    assert!(!still_at(&record(STATE_READY, None), OP, PHASE_INTENT));
}

/// The issue #61 interleaving at the registry: the first run's rollback
/// meets a record a second run of the same operation moved on. It must not
/// put it back to `ready`.
#[test]
fn a_rollback_over_a_record_another_run_moved_on_refuses_and_writes_nothing() {
    let ident = identity();
    for (state, phase, started) in [
        (STATE_RECLAIMING, PHASE_DELETING, false),
        (STATE_RECLAIMING, PHASE_DELETING, true),
        (STATE_RECLAIMED, PHASE_DONE, true),
    ] {
        let sb = Sandbox::new("rollback-refused");
        let (registry, before) = sb.workspace(state, Some(info(OP, phase, started)));
        let run = Run::new(&registry, &ident, &before, OP);
        let err = run.rollback_intent().expect_err("refused");
        assert_eq!(err.code, "ws/busy", "{}", err.message);
        assert!(
            err.message.contains("not put back to ready"),
            "{}",
            err.message
        );
        let after = registry.resolve(&before.workspace_id).unwrap();
        assert_eq!(after.state, state);
        assert_eq!(after.reclaim, before.reclaim, "the record is as it was");
    }
}

#[test]
fn a_rollback_of_the_runs_own_intent_puts_the_record_back_to_ready() {
    let ident = identity();
    let sb = Sandbox::new("rollback-own");
    let (registry, before) = sb.workspace(STATE_RECLAIMING, Some(info(OP, PHASE_INTENT, false)));
    // A run of another operation cannot.
    let other = Run::new(&registry, &ident, &before, OTHER_OP);
    assert_eq!(other.rollback_intent().unwrap_err().code, "ws/busy");
    assert_eq!(
        registry.resolve(&before.workspace_id).unwrap().state,
        STATE_RECLAIMING
    );
    // Its own run can.
    let run = Run::new(&registry, &ident, &before, OP);
    run.rollback_intent().unwrap();
    let after = registry.resolve(&before.workspace_id).unwrap();
    assert_eq!(after.state, STATE_READY);
    assert!(after.reclaim.is_none());
}

/// `in_trash` reads the record again and refuses one that is not at the
/// phase the run planned with; the plan's copy is never the answer.
#[test]
fn the_reread_sees_the_record_as_it_is_now_not_as_planned() {
    let ident = identity();
    let sb = Sandbox::new("reread");
    let (registry, planned) = sb.workspace(STATE_RECLAIMING, Some(info(OP, PHASE_INTENT, false)));
    let run = Run::new(&registry, &ident, &planned, OP);
    // Another run moves it on after the plan.
    registry
        .update("test", &planned.workspace_id, |r| {
            r.reclaim.as_mut().unwrap().phase = PHASE_DELETING.to_string();
            Ok(())
        })
        .unwrap();
    let now = run.reread().unwrap().expect("the record is there");
    assert!(
        still_at(&planned, OP, PHASE_INTENT),
        "the plan's copy would pass"
    );
    assert!(
        !still_at(&now, OP, PHASE_INTENT),
        "the record as it is now does not"
    );
    let err = changed_under_run(&now, PHASE_INTENT, "nothing was deleted");
    assert_eq!(err.code, "ws/busy");
    assert!(
        err.message
            .contains("phase deleting, not reclaiming, phase intent"),
        "{}",
        err.message
    );
}

/// A rename into the trash that failed rolls back only a tree confirmed at
/// its path. A tree moved, replaced or removed is "no longer at" it; a look
/// that fails (here EACCES on the parent) is "could not be confirmed at" it.
/// Either way the message says what the registry says now, never the plan's
/// copy of the record.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_rename_rolls_back_only_a_tree_confirmed_in_place() {
    use std::os::unix::fs::PermissionsExt;
    let ident = identity();
    let sb = Sandbox::new("not-in-place");
    let (registry, record) = sb.workspace(STATE_RECLAIMING, Some(info(OP, PHASE_INTENT, false)));
    let run = Run::new(&registry, &ident, &record, OP);
    let tree = sb.0.join("alpha");
    let trash = || {
        let parent = PlatformRootedDir::open(&sb.0).unwrap();
        parent.ensure_dir_all(TRASH_DIR).unwrap();
        let root = parent.open_child_root(TRASH_DIR).unwrap();
        Trash {
            parent,
            name: "alpha".to_string(),
            root,
            op: OP.to_string(),
            path: sb.0.join(TRASH_DIR).join(OP),
            tree: RefCell::new(None),
        }
    };
    let checked = PlatformRootedDir::open(&tree).unwrap().identity();
    let failed = refusal("ENOENT", "rename failed", JsonObject::new());
    let message = |trash: &Trash| {
        run.not_in_place(trash, checked, &record, &failed)
            .map(|err| (err.code, err.message))
    };

    // Still there: the record may be put back to ready.
    assert_eq!(message(&trash()), None);
    // Replaced by another directory, then removed.
    fs::rename(&tree, sb.0.join("alpha-moved")).unwrap();
    fs::create_dir(&tree).unwrap();
    for _ in 0..2 {
        let (code, text) = message(&trash()).expect("not in place");
        assert_eq!(code, "ws/trash-rename-failed");
        assert!(
            text.contains(&format!("is no longer at {}", record.path)),
            "{text}"
        );
        assert!(text.contains("it says reclaiming"), "{text}");
        assert!(!text.contains("left in place"), "{text}");
        let _ = fs::remove_dir(&tree);
    }
    // The look itself fails: not taken for "gone". The registry (in the same
    // directory) cannot be read either.
    let held = trash();
    fs::set_permissions(&sb.0, fs::Permissions::from_mode(0o000)).unwrap();
    let as_root = fs::read_dir(&sb.0).is_ok();
    let seen = message(&held);
    fs::set_permissions(&sb.0, fs::Permissions::from_mode(0o755)).unwrap();
    if !as_root {
        let (_, text) = seen.expect("not confirmed");
        assert!(
            text.contains(&format!("could not be confirmed at {}", record.path)),
            "{text}"
        );
        // Never the plan's copy, and never "missing": the registry cannot be
        // looked at either.
        assert!(text.contains("it says unreadable"), "{text}");
    }
}

/// A fresh run writes its intent again over a `reclaiming` record only when
/// it resumes its own operation exactly as planned: same operation, nothing
/// deleted, the same phase as the plan was made from, `intent` or
/// `deleting` (the tree moved back by hand after a crash before the first
/// unlink, the `ws/policy-changed` way out).
#[test]
fn an_intent_is_written_again_only_over_the_record_the_plan_was_made_from() {
    let at = |state: &str, op: &str, phase: &str, started: bool| {
        record(state, Some(info(op, phase, started)))
    };
    for phase in [PHASE_INTENT, PHASE_DELETING] {
        let planned = at(STATE_RECLAIMING, OP, phase, false);
        assert!(resumes_own_intent(&planned, &planned, OP), "{phase}");
        // Its delete began since, or the plan's copy says it had.
        let started = at(STATE_RECLAIMING, OP, phase, true);
        assert!(!resumes_own_intent(&started, &planned, OP), "{phase}");
        assert!(!resumes_own_intent(&started, &started, OP), "{phase}");
        // Another operation.
        let other = at(STATE_RECLAIMING, OTHER_OP, phase, false);
        assert!(!resumes_own_intent(&other, &other, OP), "{phase}");
    }
    // Moved on since the plan (a run that does not know the lock).
    let planned = at(STATE_RECLAIMING, OP, PHASE_INTENT, false);
    let moved_on = at(STATE_RECLAIMING, OP, PHASE_DELETING, false);
    assert!(!resumes_own_intent(&moved_on, &planned, OP));
    assert!(!resumes_own_intent(&planned, &moved_on, OP));
    // Phases a fresh plan never resumes, and records not reclaiming.
    for phase in [PHASE_DONE, PHASE_PURGING] {
        let r = at(STATE_RECLAIMING, OP, phase, false);
        assert!(!resumes_own_intent(&r, &r, OP), "{phase}");
    }
    for state in [STATE_RECLAIMED, STATE_QUARANTINED, STATE_HELD] {
        let r = at(state, OP, PHASE_INTENT, false);
        assert!(!resumes_own_intent(&r, &r, OP), "{state}");
    }
    assert!(!resumes_own_intent(
        &record(STATE_RECLAIMING, None),
        &planned,
        OP
    ));
}

/// A run that does not know the lock rewrote the record after the plan and
/// it came back to the same phase (`deleting` → `intent` → `deleting`, or a
/// second `intent`): another pass's rescue, start and digest under the same
/// op. The intent is not written over it.
#[test]
fn an_intent_is_not_written_over_a_record_rewritten_to_the_same_phase() {
    for phase in [PHASE_INTENT, PHASE_DELETING] {
        let planned = record(STATE_RECLAIMING, Some(info(OP, phase, false)));
        let rewritten = |change: fn(&mut Record)| {
            let mut r = planned.clone();
            change(&mut r);
            r
        };
        let cases: [(&str, Record); 6] = [
            (
                "started_at",
                rewritten(|r| {
                    r.reclaim.as_mut().unwrap().started_at = "2026-12-07T00:00:00.000Z".into()
                }),
            ),
            (
                "rescue_checkpoint",
                rewritten(|r| r.reclaim.as_mut().unwrap().rescue_checkpoint = Some("d".repeat(64))),
            ),
            (
                "ignore_digest",
                rewritten(|r| r.reclaim.as_mut().unwrap().ignore_digest = Some("e".repeat(64))),
            ),
            (
                "rescue_checkpoints",
                rewritten(|r| {
                    r.reclaim.as_mut().unwrap().rescue_checkpoints = vec!["d".repeat(64)]
                }),
            ),
            (
                "policy_hash",
                rewritten(|r| r.policy_hash = Some("f".repeat(64))),
            ),
            (
                "last_seen_at",
                rewritten(|r| r.last_seen_at = "2026-12-07T00:00:00.000Z".into()),
            ),
        ];
        for (what, current) in &cases {
            assert_eq!(current.reclaim.as_ref().unwrap().phase, phase, "{what}");
            assert!(
                !resumes_own_intent(current, &planned, OP),
                "{phase}: {what}"
            );
        }
        // Unchanged since the plan (the tree moved back by hand): resumed.
        assert!(
            resumes_own_intent(&planned.clone(), &planned, OP),
            "{phase}"
        );
    }
}

/// A record file that cannot be read is "unreadable", never "missing", and
/// the re-read is an error, not an absent record.
#[test]
fn a_record_that_cannot_be_read_is_unreadable_not_missing() {
    let ident = identity();
    let sb = Sandbox::new("damaged");
    let (registry, record) = sb.workspace(STATE_RECLAIMING, Some(info(OP, PHASE_INTENT, false)));
    let run = Run::new(&registry, &ident, &record, OP);
    let file =
        sb.0.join("project/.checkpoints")
            .join("workspaces")
            .join(format!("{}.json", record.workspace_id));
    fs::write(&file, "{ not json").unwrap();
    let err = run.reread().expect_err("damaged");
    assert_eq!(err.code, "ws/reclaim-record-damaged", "{}", err.message);
    let trash_path = sb.0.join(TRASH_DIR).join(OP);
    let stop = run.record_at(PHASE_INTENT, &trash_path).expect_err("stops");
    assert_eq!(stop.code, "ws/reclaim-record-damaged");
    assert!(
        stop.message.contains("nothing was deleted"),
        "{}",
        stop.message
    );
    assert!(
        stop.message
            .contains(&format!("the tree was left at {}", trash_path.display())),
        "{}",
        stop.message
    );
    // A missing record is still "gone from the registry".
    fs::remove_file(&file).unwrap();
    assert!(run.reread().unwrap().is_none());
}

/// The folder a disk was mounted on, with the disk away, has no trash area
/// either. That says nothing about the tree on the disk: no purge holds it and
/// no move back gives up on it. A disk that only got another number at a restart
/// is still that disk, and so is one that an old record says too little about.
#[test]
fn the_folder_of_a_disk_that_is_away_is_not_an_empty_trash_area() {
    let ident = identity();
    let here = |dir: &Path| {
        let found = PlatformRootedDir::open(dir).unwrap().identity();
        (found.device, found.inode)
    };
    /// What the record says of the disk, against the folder that is there.
    type Recorded = fn(u64, u128, &str) -> (String, Option<String>);
    let cases: [(&str, bool, Recorded); 7] = [
        ("the same disk", false, |device, _, now| {
            (format!("{device}:1234"), Some(now.to_string()))
        }),
        (
            "another folder on the same disk",
            false,
            |device, inode, _| {
                (
                    format!("{device}:1234"),
                    Some(format!("{device}:{}", inode + 1)),
                )
            },
        ),
        ("another disk", true, |device, inode, _| {
            let other = device + 1;
            (
                format!("{other}:1234"),
                Some(format!("{other}:{}", inode + 1)),
            )
        }),
        (
            "a disk with another number",
            cfg!(windows),
            |device, inode, _| {
                let other = device + 1;
                (format!("{other}:1234"), Some(format!("{other}:{inode}")))
            },
        ),
        (
            "the same, and it says when",
            cfg!(windows),
            |device, _, now| {
                let (_, rest) = now.split_once(':').unwrap();
                let other = device + 1;
                (format!("{other}:1234"), Some(format!("{other}:{rest}")))
            },
        ),
        // Every ext4 disk's top folder has the same inode.
        ("another disk's top folder", true, |device, inode, _| {
            let other = device + 1;
            (
                format!("{other}:1234"),
                Some(format!("{other}:{inode}:12345")),
            )
        }),
        (
            "a record from before the parent was in it",
            false,
            |device, _, _| (format!("{}:1234", device + 1), None),
        ),
    ];
    for (what, away, recorded) in cases {
        let sb = Sandbox::new("disk-away");
        let (device, inode) = here(&sb.0);
        let now = crate::restore::dir_identity(&sb.0).unwrap();
        let dated = now.split(':').count() == 3;
        if what == "another disk's top folder" && !dated && !cfg!(windows) {
            eprintln!("SKIP-LOUD: {what}: this filesystem does not say when a folder was made");
            continue;
        }
        let mut info = info(OP, PHASE_QUARANTINED, false);
        info.trash_path = sb.registry_path(&[TRASH_DIR, OP]);
        let (dir_identity, parent_identity) = recorded(device, inode, &now);
        info.dir_identity = Some(dir_identity);
        info.parent_identity = parent_identity;
        info.due_at = Some("2026-12-06T00:00:00.000Z".into());
        let (registry, record) = sb.workspace(STATE_QUARANTINED, Some(info.clone()));
        let run = Run::new(&registry, &ident, &record, OP);
        let expect = |found: Result<Option<Trash>, CheckpointError>| match found {
            Ok(None) => assert!(!away, "{what}"),
            Ok(Some(_)) => panic!("there is none"),
            Err(err) => {
                assert!(away, "{what}: {}", err.message);
                assert_eq!(err.code, "ws/cannot-tell");
                let file = format!("{}.json", record.workspace_id);
                for said in ["mount it", "gone for good", "ckpt restore-files", &file] {
                    assert!(err.message.contains(said), "{}", err.message);
                }
            }
        };
        expect(run.reopen_trash(&record, &info));
        // One of another workspace there changes nothing.
        let trash = sb.0.join(TRASH_DIR);
        let dir = PlatformRootedDir::open(&sb.0).unwrap();
        drop(tree_checks::open_trash(&dir, &sb.0, true).unwrap());
        match run.reopen_trash(&record, &info) {
            Ok(Some(_)) => assert!(!away, "{what}"),
            other => {
                assert!(away, "{what}");
                expect(other);
            }
        }
        fs::remove_dir(&trash).unwrap();

        let stale = StaleOptions {
            idle: std::time::Duration::ZERO,
            grace: std::time::Duration::ZERO,
            released_only: false,
            sudo_scan: false,
        };
        let purge = stale::purge(&registry, &ident, record.clone(), &stale).unwrap_err();
        let state = registry.resolve("alpha").unwrap().state;
        if away {
            assert_eq!(purge.code, "ws/cannot-tell");
            assert_eq!(state, STATE_QUARANTINED);
            let back = stale::move_back(&registry, record.clone()).unwrap_err();
            assert_eq!(back.code, "ws/cannot-tell");
            // As the message says, for a disk that does not come back.
            let store = registry.store();
            let file = store.join(Registry::rel(&record.workspace_id));
            fs::rename(file, sb.0.join("aside.json")).unwrap();
            assert!(registry.list().unwrap().records.is_empty());
        } else {
            assert_eq!(state, STATE_HELD, "{what}");
        }
        assert!(Path::new(&record.path).join("file.txt").exists());
    }
}

/// Start at the durable `purging` transition, after the activity and
/// rescue checks. The working file still matches, but Git now has a draft.
#[test]
fn a_purge_holds_the_tree_if_the_index_changed() {
    let sb = Sandbox::new("purge-staged");
    if crate::git::version(&sb.0).is_none() {
        return;
    }
    let mut info = info(OP, PHASE_PURGING, false);
    info.trash_path = sb.registry_path(&[TRASH_DIR, OP]);
    info.due_at = Some("2026-12-06T00:00:00.000Z".into());
    let (registry, record) = sb.workspace(STATE_RECLAIMING, Some(info.clone()));
    let path = Path::new(&info.trash_path);
    let parent = Path::new(&record.path).parent().unwrap();
    tree_checks::open_trash(&PlatformRootedDir::open(parent).unwrap(), parent, true).unwrap();
    fs::rename(&record.path, path).unwrap();
    let git = |args: &[&str]| {
        crate::git::run_writing(path, args).unwrap_or_else(|err| panic!("{}", err.reason()))
    };
    git(&["init", "-q", "-b", "main"]);
    fs::write(path.join("file.txt"), "draft").unwrap();
    git(&["add", "file.txt"]);
    fs::write(path.join("file.txt"), "payload").unwrap();

    let ident = identity();
    let mut run = Run::new(&registry, &ident, &record, OP);
    run.purging = true;
    let trash = run.reopen_trash(&record, &info).unwrap().unwrap();
    let tree = trash.root.open_child_root(OP).unwrap();
    let err = run
        .in_trash(trash, tree, PHASE_PURGING, info.rescue_checkpoint.unwrap())
        .unwrap_err();
    assert_eq!(err.code, "ws/stale-held", "{}", err.message);
    assert!(err.message.contains("ws/reclaim-staged"), "{}", err.message);
    assert_eq!(registry.resolve("alpha").unwrap().state, STATE_HELD);
    assert_eq!(git(&["show", ":file.txt"]), b"draft");
    assert_eq!(fs::read(path.join("file.txt")).unwrap(), b"payload");
}

/// What is due is not purged where it may be another project's (HAZARDS H199).
#[test]
fn a_purge_asks_whose_the_tree_is() {
    let sb = Sandbox::new("purge-whose");
    let mut info = info(OP, PHASE_QUARANTINED, false);
    info.trash_path = sb.registry_path(&[TRASH_DIR, OP]);
    info.due_at = Some("2026-12-06T00:00:00.000Z".into());
    let (registry, mut record) = sb.workspace(STATE_QUARANTINED, Some(info));
    let marker = Path::new(&record.path).join(crate::registry::MARKER_FILE);
    fs::remove_file(marker).unwrap();
    let away = if cfg!(windows) {
        r"\\ckpt-no-such-host.invalid\share\proj\.checkpoints"
    } else {
        "/run/media/nobody/ckpt-no-such-disk/proj/.checkpoints"
    };
    record.store = Some(away.into());
    registry.write_locked(&record).unwrap();
    let stale = StaleOptions {
        idle: std::time::Duration::ZERO,
        grace: std::time::Duration::ZERO,
        released_only: false,
        sudo_scan: false,
    };
    let refused = stale::purge(&registry, &identity(), record, &stale).unwrap_err();
    assert_eq!(refused.code, "ws/cannot-tell");
    assert!(refused.message.contains(away), "{}", refused.message);
    assert_eq!(registry.resolve("alpha").unwrap().state, STATE_QUARANTINED);
}

/// A command that has used up the time it may wait still leaves things whole:
/// the tree goes back to its path, its record to `ready`, the lock on its Git
/// registration goes, and a tree that is held is recorded so. (Every file that
/// another program may have open is opened under those limits, so without a
/// reserve none of it could be done.)
#[cfg(windows)]
#[test]
fn what_leaves_things_whole_is_done_with_no_time_left() {
    use checkpoint_fs::wait_limit::{within, Limits};
    let spent = Limits {
        one: std::time::Duration::from_secs(40),
        all: std::time::Duration::ZERO,
    };
    let ident = identity();
    for what in ["rollback", "undo", "hold", "move back"] {
        let sb = Sandbox::new("no-time-left");
        let (registry, record) = sb.workspace(STATE_READY, None);
        let tree = PathBuf::from(&record.path);
        let parent = tree.parent().unwrap().to_path_buf();
        // A registration like Git's, locked as a quarantine locks it.
        let common = parent.join("repo.git");
        let admin = common.join("worktrees/alpha");
        fs::create_dir_all(&admin).unwrap();
        let text = |path: &Path| path.to_str().unwrap().to_string();
        fs::write(admin.join("gitdir"), text(&tree.join(".git"))).unwrap();
        let cleanup = VcsCleanup {
            kind: "git-worktree".into(),
            admin_dir: text(&admin),
            common_dir: text(&common),
            gitdir_expect: text(&tree.join(".git")),
            state: "pending".into(),
            detail: None,
        };
        super::super::super::cleanup::quarantine_lock(&cleanup, &record, OP).unwrap();

        let dir = PlatformRootedDir::open(&parent).unwrap();
        let root = tree_checks::open_trash(&dir, &parent, true).unwrap();
        let number = PlatformRootedDir::open(&tree).unwrap().identity();
        let trash = Trash {
            parent: dir,
            name: "alpha".to_string(),
            root,
            op: OP.to_string(),
            path: parent.join(TRASH_DIR).join(OP),
            tree: RefCell::new(None),
        };
        let mut info = info(OP, PHASE_INTENT, false);
        info.trash_path = text(&trash.path);
        info.dir_identity = Some(identity_text(number));
        info.vcs_cleanup = Some(cleanup);
        let (record, ()) = registry
            .update("test", &record.workspace_id, |r| {
                r.state = if what == "move back" {
                    STATE_HELD.to_string()
                } else {
                    STATE_RECLAIMING.to_string()
                };
                r.reclaim = Some(info.clone());
                Ok(())
            })
            .unwrap();
        if what != "rollback" {
            fs::rename(&tree, &trash.path).unwrap();
        }
        let run = Run::new(&registry, &ident, &record, OP);
        within(spent, || {
            // Nothing else is done any more.
            let other = registry.update("test", &record.workspace_id, |_| Ok(()));
            assert!(other.is_err(), "{what}: the limits are not asked");
            match what {
                "rollback" => run.rollback_intent().unwrap(),
                "undo" => {
                    let said = run.undo_rename_as(&trash, "something", "ws/stale-changed");
                    assert!(said.message.contains("was moved back"), "{}", said.message);
                }
                "hold" => {
                    let said = run.hold("something");
                    assert!(!said.message.contains("could not"), "{}", said.message);
                }
                _ => {
                    // Its own steps need time; the record after the move has it.
                    let info = record.reclaim.as_ref().unwrap();
                    fs::rename(&trash.path, &tree).unwrap();
                    let done = stale::called_back(&registry, &record, info).unwrap();
                    assert_eq!(done.note, None);
                }
            }
        });
        let now = registry.resolve("alpha").unwrap();
        let state = if what == "hold" {
            STATE_HELD
        } else {
            STATE_READY
        };
        assert_eq!(now.state, state, "{what}");
        assert_eq!(tree.join("file.txt").exists(), what != "hold", "{what}");
        assert_eq!(admin.join("locked").exists(), what == "hold", "{what}");
        assert_eq!(trash.path.exists(), what == "hold", "{what}");
    }
}
