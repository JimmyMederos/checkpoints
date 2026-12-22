use super::*;

use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::activity::Activity;
use crate::reclaim::{self, SaveOutcome};
use crate::registry::STATE_REMOVED;

const HOUR: Duration = Duration::from_secs(3600);

#[test]
fn a_listing_is_read_with_any_name_and_every_word_about_it() {
    let out = b"worktree /p\0HEAD a\0branch refs/heads/main\0\0\
        worktree /w/two\nlines\0HEAD b\0detached\0locked usb disk\0\0\
        worktree /w/\xff\0HEAD c\0branch refs/heads/x\0prunable gone\0\0\
        worktree /w/plain lock\0HEAD d\0locked\0\0";
    let all = parse(out);
    assert_eq!(all.len(), 4);
    assert_eq!(all[1].path.as_deref(), Some(Path::new("/w/two\nlines")));
    assert!(all[1].detached && all[1].head.as_deref() == Some("b"));
    assert_eq!(all[1].locked.as_deref(), Some("usb disk"));
    assert_eq!(all[2].path, None, "not UTF-8, and not taken for another");
    assert_eq!(all[2].prunable.as_deref(), Some("gone"));
    assert_eq!(all[3].locked.as_deref(), Some(""));
    // Every repository has a main one: a list without it is no list.
    assert_eq!(linked_ones(out).unwrap().len(), 3);
    assert_eq!(linked_ones(b"").unwrap_err().code, "protect/git-failed");
}

/// A notice names eight of what a save has not.
#[test]
fn what_a_save_has_not_is_named_or_counted() {
    let world = World::new("left-out");
    let tree = &world.one();
    let nested = |n: usize| {
        let path = tree.join(format!("in/{n}"));
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(".git"), "").unwrap();
        Listed {
            path: Some(path),
            ..Listed::default()
        }
    };
    let listed: Vec<Listed> = (0..10).map(nested).collect();
    let said = |code: &str, total_skipped: usize| {
        let named = (0..8).map(|n| (format!("in/{n}"), "nested worktree".to_string()));
        let notice = reclaim::SaveNotice {
            code: code.to_string(),
            level: "info".to_string(),
            total_skipped,
            rows: named.collect(),
        };
        let saved = reclaim::SaveReceipt {
            head: "h".to_string(),
            checkpoint_id: "c".to_string(),
            serial: "s".to_string(),
            unchanged: false,
            notices: vec![notice],
            store_notices: Vec::new(),
        };
        left_out(tree, &listed, &IgnoreSet::none(), &saved)
    };
    let nested = "files/nested-worktree-skipped";
    assert_eq!(said(nested, 10), Vec::<String>::new(), "each has a row");
    assert_eq!(said(nested, 11), [format!("1 more [{nested}]")]);
    let sockets = said("files/special-skipped", 10);
    assert!(sockets[0].contains("in/7") && sockets[0].contains("2 more"));
}

/// What a run saw, its row, a look that saw the same, and the time now.
fn seen(changed_ago: Duration, saved_ago: Duration) -> (Saw, Row, Activity, SystemTime) {
    let now = SystemTime::now();
    let look = Activity {
        newest_change: Some((now - changed_ago, "a".to_string())),
        digest: 7,
        ..Activity::default()
    };
    let saw = Saw {
        checkpoint: "c".to_string(),
        saved_at: iso(now - saved_ago),
        left_out: Vec::new(),
        digest: Some(digest(&look)),
        rules: "r".to_string(),
    };
    let mut row = Row::new("/w");
    row.checkpoint = Some("c".to_string());
    (saw, row, look, now)
}

#[test]
fn nothing_is_called_the_same_that_can_have_changed() {
    let why = |change: &dyn Fn(&mut Saw, &mut Row, &mut Activity, &mut SystemTime)| {
        let (mut saw, mut row, mut look, mut now) = seen(HOUR * 3, HOUR);
        change(&mut saw, &mut row, &mut look, &mut now);
        unsaved(&saw, &row, &look, "r", now).unwrap_or_default()
    };
    assert_eq!(why(&|_, _, _, _| {}), "", "the same as last time");
    assert!(why(&|_, _, look, _| look.digest = 8).contains("changed since its save, last a"));
    let blind = |_: &mut Saw, _: &mut Row, look: &mut Activity, _: &mut SystemTime| {
        look.unreadable = 1;
        look.unreadable_sample = vec!["shut".to_string()];
    };
    assert!(why(&blind).contains("cannot be told: shut"));
    assert!(why(&|_, _, look, _| look.other_mounts = 1).contains("another disk"));
    assert!(why(&|_, _, look, _| look.newest_change = None).contains("cannot be told"));
    assert!(why(&|saw, _, _, _| saw.digest = None).contains("cannot be told"));
    assert!(why(&|saw, _, _, _| saw.saved_at = String::new()).contains("cannot be told"));
    assert!(why(&|saw, _, _, _| saw.rules = String::new()).contains(".ckptignore"));
    let other = |_: &mut Saw, row: &mut Row, _: &mut Activity, _: &mut SystemTime| {
        row.checkpoint = Some("d".to_string());
    };
    assert!(why(&other).contains("not made by a run"));
    let back = |_: &mut Saw, _: &mut Row, _: &mut Activity, now: &mut SystemTime| {
        *now -= HOUR * 2;
    };
    assert!(why(&back).contains("clock"));
}

#[test]
fn a_worktree_is_saved_now_and_then_whatever_its_change_times_say() {
    let due = |changed, saved| {
        let (saw, _, look, now) = seen(changed, saved);
        is_save_due(&saw.saved_at, &look, now)
    };
    assert!(!due(DAY * 2, HOUR * 23));
    assert!(due(DAY * 2, HOUR * 25), "changed this week");
    assert!(!due(DAY * 30, DAY * 6), "nothing changed for long");
    assert!(due(DAY * 30, DAY * 8), "but once a week");
}

/// A change just before a look can be followed by one that looks the same.
#[test]
fn a_look_so_soon_after_a_change_is_not_relied_on() {
    let is_settled = |ago: Duration, whole: bool| {
        let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let secs = Duration::from_secs(since.unwrap().as_secs());
        let part = Duration::from_millis(if whole { 0 } else { 500 });
        let at = SystemTime::UNIX_EPOCH + secs + part;
        let look = Activity {
            newest_change: Some((at, "a".to_string())),
            ..Activity::default()
        };
        settled(&look, at + ago)
    };
    assert!(!is_settled(Duration::from_millis(5), false));
    assert!(is_settled(Duration::from_millis(50), false));
    assert!(!is_settled(Duration::from_millis(1500), true));
    assert!(is_settled(Duration::from_millis(2500), true));
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A repository, `project`, with a saved store, and a worktree of it, `one`.
struct World(PathBuf);

impl World {
    fn new(tag: &str) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "ckpt-protect-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let base = real_path(&std::env::temp_dir()).unwrap().join(name);
        let world = World(base);
        let dir = world.project().dir;
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q", "-b", "main"]);
        fs::write(dir.join(".gitignore"), ".env\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-q", "-m", "one"]);
        git(&dir, &["worktree", "add", "-q", "../one", "-b", "one"]);
        fs::write(world.one().join(".env"), "SECRET=1\n").unwrap();
        world.first_save();
        world
    }

    fn project(&self) -> Project {
        let dir = self.0.join("project");
        Project {
            common: dir.join(".git"),
            dir,
        }
    }

    fn one(&self) -> PathBuf {
        self.0.join("one")
    }

    fn registry(&self) -> Registry {
        Registry::open(self.project().dir.join(".checkpoints"))
    }

    fn first_save(&self) {
        use checkpoint_store::save::{
            captured_files_lane_with_notices, checkpoint, CheckpointArgs,
        };
        let store = self.project().dir.join(".checkpoints");
        checkpoint_store::init_store(&store, "p", "p", || 1).unwrap();
        let publisher = checkpoint_store::Publisher::open(&store).unwrap();
        let request = checkpoint_capture::payload::CaptureRequest {
            store_root: Some(store.clone()),
            ..Default::default()
        };
        let dir = self.project().dir;
        let (lane, _) = captured_files_lane_with_notices(&publisher, &dir, &request).unwrap();
        let args = CheckpointArgs {
            lanes: vec![("files".to_string(), lane)],
            producer_app: "test",
            producer_version: "0",
            ts: "2026-01-01T00:00:00.000Z",
            parent: None,
            head: Some("main"),
            promote: false,
            source_tree: Some(&dir),
            message: None,
        };
        checkpoint(&publisher, "p", "p", || 1, &args).unwrap();
    }

    /// One run in which `meanwhile` happens before each save, and `after` it.
    fn run(&self, meanwhile: &dyn Fn(), after: &dyn Fn()) -> Done {
        let registry = self.registry();
        let ident = reclaim::identity_from(Some("p"), Some("p"));
        let save = |record: &Record| -> Result<SaveOutcome, CheckpointError> {
            meanwhile();
            let saved = reclaim::save_workspace(&registry, &ident, record);
            after();
            saved
        };
        let run = Run {
            registry: &registry,
            project: &self.project(),
            project_id: Some("p"),
            save: Some(&save),
        };
        // A `git` that another test starts has this one's lock from its fork to
        // its exec.
        for _ in 0..200 {
            match run.go(None) {
                Err(err) if err.code == "protect/busy" => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                done => return done.unwrap(),
            }
        }
        panic!("the lock is still held");
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

#[test]
fn a_worktree_that_goes_before_its_save_is_an_ordinary_result() {
    let world = World::new("gone");
    let dir = world.project().dir;
    let remove = || drop(git(&dir, &["worktree", "remove", "../one"]));
    let done = world.run(&remove, &|| {});
    assert_eq!(done.rows[0].state, RowState::NotProtected);
    let reason = done.rows[0].reason.clone().unwrap();
    assert!(reason.contains("went away"), "{reason}");
    // Nothing was saved, and the record says that too.
    let done = world.run(&|| {}, &|| {});
    assert!(done.rows.is_empty(), "{:?}", done.rows);
    assert_eq!(done.removed.len(), 1);
    assert_eq!(done.removed[0].state, STATE_REMOVED);
    let store = world.project().dir.join(".checkpoints");
    let said = reclaim::if_removed(&store, &done.removed[0]).unwrap();
    assert!(said.contains("nothing was saved"), "{said}");
}

/// HAZARDS H214: `git worktree remove` deletes file by file, and a save can
/// look in between.
#[test]
fn a_save_of_a_half_deleted_worktree_does_not_hide_the_whole_one() {
    let world = World::new("half");
    let (dir, one) = (world.project().dir, world.one());
    let done = world.run(&|| {}, &|| {});
    assert_eq!(done.rows[0].state, RowState::Protected);
    let whole = done.rows[0].checkpoint.clone().unwrap();

    let half = || fs::remove_file(one.join(".env")).unwrap();
    let rest = || drop(git(&dir, &["worktree", "remove", "--force", "../one"]));
    fs::write(one.join("note"), "x").unwrap();
    let done = world.run(&half, &rest);
    assert_eq!(
        done.rows[0].state,
        RowState::NotProtected,
        "{:?}",
        done.rows
    );
    let removed = match done.removed.first() {
        Some(record) => record.clone(),
        None => world.run(&|| {}, &|| {}).removed[0].clone(),
    };
    let info = removed.worktree.clone().unwrap();
    assert_eq!(info.fuller_save.as_deref(), Some(whole.as_str()));
    let commands = reclaim::recover_commands(&dir.join(".checkpoints"), &removed);
    assert_eq!(commands.len(), 2, "{commands:?}");
    assert!(commands[1].contains(&whole), "{commands:?}");
}

/// Which save has more is then not known, and that is said.
#[test]
fn a_save_that_cannot_be_compared_is_named() {
    let world = World::new("unread");
    let (dir, one) = (world.project().dir, world.one());
    let first = world.run(&|| {}, &|| {}).rows[0]
        .checkpoint
        .clone()
        .unwrap();
    fs::write(one.join("note"), "x").unwrap();
    world.run(&|| {}, &|| {});
    let store = dir.join(".checkpoints");
    let record = store
        .join("records")
        .join(&first[..2])
        .join(format!("{first}.json"));
    fs::remove_file(record).unwrap();
    git(&dir, &["worktree", "remove", "--force", "../one"]);
    let removed = world.run(&|| {}, &|| {}).removed[0].clone();
    let said = reclaim::if_removed(&store, &removed).unwrap();
    assert!(said.contains("brings its files back"), "{said}");
    let unread = format!("not known: {first} cannot be read");
    assert!(said.contains(&unread), "{said}");
}

#[test]
fn another_worktree_made_at_the_path_during_a_save_is_not_called_protected() {
    let world = World::new("swapped");
    let dir = world.project().dir;
    let swap = || {
        git(&dir, &["worktree", "remove", "--force", "../one"]);
        git(&dir, &["worktree", "add", "-q", "../one", "-b", "other"]);
    };
    let done = world.run(&|| {}, &swap);
    assert_eq!(done.rows[0].state, RowState::NotProtected);
    let first = done.rows[0].workspace_id.clone();
    let done = world.run(&|| {}, &|| {});
    assert_eq!(done.rows[0].state, RowState::Protected);
    assert_ne!(done.rows[0].workspace_id, first);
}

#[test]
fn one_run_at_a_time() {
    let world = World::new("busy");
    let registry = world.registry();
    let held = registry.protect_lock().unwrap();
    let run = Run {
        registry: &registry,
        project: &world.project(),
        project_id: Some("p"),
        save: Some(&|_| unreachable!("the other run saves")),
    };
    assert_eq!(run.go(None).unwrap_err().code, "protect/busy");
    drop(held);
    assert_eq!(world.run(&|| {}, &|| {}).saved, 1);
}
