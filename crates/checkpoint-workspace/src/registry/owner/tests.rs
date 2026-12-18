use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

/// `first` and `copy`, two projects, each with a store and the record of one
/// workspace, whose tree is `tree`.
struct Two(PathBuf);

impl Two {
    fn new(tag: &str) -> Two {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = format!("ckpt-owner-{tag}-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(dir);
        let _ = fs::remove_dir_all(&dir);
        for project in ["first", "copy"] {
            fs::create_dir_all(dir.join(project).join(".checkpoints/workspaces")).unwrap();
        }
        fs::create_dir_all(dir.join("tree")).unwrap();
        let two = Two(real_path(&dir).unwrap());
        let record = two.record();
        for project in ["first", "copy"] {
            two.at(project).write_locked(&record).unwrap();
        }
        two
    }

    fn store(&self, project: &str) -> PathBuf {
        self.0.join(project).join(".checkpoints")
    }

    fn at(&self, project: &str) -> Registry {
        Registry::open(self.store(project))
    }

    /// As ckpt 0.1.0 wrote it: it says nothing of a store.
    fn record(&self) -> Record {
        let record = format!(
            r#"{{"schema":1,"workspace_id":"ws-00ff","name":"agent","path":{},
            "backend":"adopted","state":"ready","created_at":"t","last_seen_at":"t",
            "marker_nonce":"n"}}"#,
            checkpoint_format::canonicalize(&JsonValue::from(
                self.0.join("tree").to_str().unwrap()
            ))
            .unwrap()
        );
        Record::from_json(&checkpoint_format::parse_json(&record).unwrap()).unwrap()
    }

    fn mark(&self, tree: &Path, id: &str, store: &Path) {
        let marker = Marker {
            workspace_id: id.into(),
            marker_nonce: "n".into(),
        };
        fs::create_dir_all(tree).unwrap();
        fs::write(tree.join(MARKER_FILE), marker.to_bytes(store).unwrap()).unwrap();
    }

    fn text(&self, path: &str) -> String {
        self.0.join(path).to_str().unwrap().to_owned()
    }
}

impl Drop for Two {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn unknown(owner: &Owner) -> bool {
    matches!(owner, Owner::Unknown { .. })
}

#[test]
fn the_marker_says_whose_it_is_before_the_record_does() {
    let two = Two::new("marker");
    let (first, copy) = (two.store("first"), two.store("copy"));
    two.mark(&two.0.join("tree"), "ws-00ff", &first);
    let mut record = two.record();
    assert_eq!(two.at("first").owner(&record), Owner::Ours);
    assert_eq!(two.at("copy").owner(&record), Owner::Another(first.clone()));
    record.store = Some(copy.to_str().unwrap().into());
    assert_eq!(two.at("copy").owner(&record), Owner::Another(first.clone()));
    two.mark(&two.0.join("tree"), "ws-00ff", &copy);
    record.store = Some(first.to_str().unwrap().into());
    assert_eq!(two.at("copy").owner(&record), Owner::Ours);
    // One of another workspace says nothing of this one.
    two.mark(&two.0.join("tree"), "ws-0aa0", &copy);
    assert_eq!(two.at("copy").owner(&record), Owner::Another(first));
}

#[test]
fn the_marker_is_found_wherever_the_tree_is() {
    let two = Two::new("places");
    let first = two.store("first");
    let reclaim = r#"{"op":"o","phase":"deleting","trash_path":"","started_at":"t","saved_files":0,"saved_bytes":0,"ignored_files":0,"ignored_bytes":0}"#;
    let restore = r#"{"op":"o","phase":"placing","target":"","name":"agent","checkpoint":"c",
        "marker_nonce":"m","staging":[],"started_at":"t"}"#;
    let parse = |text: &str| checkpoint_format::parse_json(text).unwrap();
    let reclaim = ReclaimInfo::from_json(&parse(reclaim)).unwrap();
    let restore = RestoreInfo::from_json(&parse(restore)).unwrap();
    let mut places: Vec<(&str, Record)> = Vec::new();
    let mut record = two.record();
    record.reclaim = Some(ReclaimInfo {
        trash_path: two.text(".ckpt-trash/o"),
        ..reclaim
    });
    places.push((".ckpt-trash/o", record));
    let mut record = two.record();
    record.restore = Some(RestoreInfo {
        target: two.text("elsewhere"),
        staging: vec![two.text("container")],
        staging_left: vec![two.text("older")],
        ..restore
    });
    places.push(("elsewhere", record.clone()));
    places.push(("container/tree", record.clone()));
    places.push(("older/tree", record));
    let create = r#"{"op":"o","phase":"intent","method":"fast","rev":"HEAD","commit":"c",
        "common_dir":"","marker_nonce":"m","started_at":"t"}"#;
    let mut record = two.record();
    record.create = Some(CreateInfo {
        staging: Some(two.text("new")),
        ..CreateInfo::from_json(&parse(create)).unwrap()
    });
    places.push(("new/tree", record));
    for (place, record) in places {
        assert_eq!(two.at("copy").owner(&record), Owner::Ours, "{place}");
        two.mark(&two.0.join(place), "ws-00ff", &first);
        let another = Owner::Another(first.clone());
        assert_eq!(two.at("copy").owner(&record), another, "{place}");
        assert_eq!(two.at("first").owner(&record), Owner::Ours, "{place}");
        fs::remove_dir_all(two.0.join(place)).unwrap();
    }
}

/// A recycle that stopped may have put the marker of the new workspace there.
#[test]
fn the_marker_of_the_workspace_that_a_recycle_makes_counts() {
    let two = Two::new("recycled");
    let recycle = r#"{"op":"o","phase":"intent","into_id":"ws-0aa0","into_name":"next",
        "rev":"HEAD","commit":"c","checkpoint":"c","common_dir":"","staging":"",
        "marker_nonce":"m","rescue_checkpoints":["c"],"ignore_digest":"d","dir_identity":"1:2",
        "started_at":"t"}"#;
    let recycle = checkpoint_format::parse_json(recycle).unwrap();
    let mut record = two.record();
    record.recycle = Some(RecycleInfo::from_json(&recycle).unwrap());
    two.mark(&two.0.join("tree"), "ws-0aa0", &two.store("first"));
    let another = Owner::Another(two.store("first"));
    assert_eq!(two.at("copy").owner(&record), another);
    assert_eq!(two.at("first").owner(&record), Owner::Ours);
}

#[test]
fn a_store_that_is_gone_or_does_not_know_the_workspace_was_moved_away_from() {
    let two = Two::new("gone");
    two.mark(&two.0.join("tree"), "ws-00ff", &two.store("first"));
    let record = two.record();
    let theirs = two.store("first").join("workspaces/ws-00ff.json");
    // Also one that cannot be read is a record.
    fs::write(&theirs, "torn").unwrap();
    assert!(matches!(two.at("copy").owner(&record), Owner::Another(_)));
    fs::remove_file(&theirs).unwrap();
    assert_eq!(two.at("copy").owner(&record), Owner::Ours);
    fs::remove_dir_all(two.store("first").join("workspaces")).unwrap();
    assert_eq!(two.at("copy").owner(&record), Owner::Ours);
    fs::remove_dir_all(two.0.join("first")).unwrap();
    assert_eq!(two.at("copy").owner(&record), Owner::Ours);
    fs::write(two.0.join("first"), "a file").unwrap();
    assert_eq!(two.at("copy").owner(&record), Owner::Ours);
}

#[test]
fn what_is_not_attached_is_not_gone() {
    let two = Two::new("unattached");
    let away = if cfg!(windows) {
        r"\\ckpt-no-such-host.invalid\share\proj\.checkpoints"
    } else if cfg!(target_os = "macos") {
        "/Volumes/ckpt no such disk/proj/.checkpoints"
    } else {
        "/media/nobody/ckpt-no-such-disk/proj/.checkpoints"
    };
    let mut record = two.record();
    record.store = Some(away.into());
    let copy = two.at("copy");
    assert!(unknown(&copy.owner(&record)));
    assert_eq!(copy.refuse_anothers(&record), Ok(()));
    let refused = copy.refuse_unless_ours(&record).unwrap_err();
    assert_eq!(refused.code, "ws/cannot-tell");
    // The last look does not make it this store's.
    copy.settle_owner(&mut record).unwrap();
    assert_eq!(record.store.as_deref(), Some(away));
    // Nor does the record get what is not known.
    two.mark(&two.0.join("tree"), "ws-00ff", Path::new(away));
    record.store = None;
    copy.settle_owner(&mut record).unwrap();
    assert_eq!(record.store, None);
    // What was settled before that disk went stays so.
    copy.name_store(&mut record);
    assert_eq!(copy.owner(&record), Owner::Ours);
    // A path that is not UTF-8 was written down as another, which is not there.
    record.store = Some(two.text("caf\u{fffd}/.checkpoints"));
    fs::remove_dir_all(two.0.join("tree")).unwrap();
    assert!(unknown(&copy.owner(&record)));
}

#[cfg(unix)]
#[test]
fn what_cannot_be_read_is_not_gone() {
    use std::os::unix::fs::PermissionsExt;
    if checkpoint_fs::account::effective_uid() == Some(0) {
        eprintln!("SKIPPED what_cannot_be_read_is_not_gone: root reads everything");
        return;
    }
    let two = Two::new("unreadable");
    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let copy = two.at("copy");
    let tree = two.0.join("tree");
    two.mark(&tree, "ws-00ff", &two.store("first"));
    let mut record = two.record();
    for shut in [two.0.join("first"), two.store("first"), tree.clone()] {
        mode(&shut, 0o000);
        let owner = copy.owner(&record);
        mode(&shut, 0o755);
        assert!(unknown(&owner), "{}: {owner:?}", shut.display());
    }
    // What the record says is enough where the tree cannot be asked.
    copy.name_store(&mut record);
    mode(&tree, 0o000);
    let owner = copy.owner(&record);
    mode(&tree, 0o755);
    assert_eq!(owner, Owner::Ours);
}

/// Neither a marker nor the record says it: the projects of its repository do.
#[test]
fn an_older_record_is_told_by_the_projects_of_its_repository() {
    let two = Two::new("older");
    let common = two.0.join("first/.git");
    let mut record = two.record();
    record.state = STATE_RECLAIMED.into();
    let reclaim = format!(
        r#"{{"op":"o","phase":"deleting","trash_path":{0},"started_at":"t",
        "saved_files":0,"saved_bytes":0,"ignored_files":0,"ignored_bytes":0,
        "git":{{"layout":"linked_worktree","common_dir":{1}}}}}"#,
        checkpoint_format::canonicalize(&JsonValue::from(two.text("trash"))).unwrap(),
        checkpoint_format::canonicalize(&JsonValue::from(common.to_str().unwrap())).unwrap(),
    );
    let reclaim = checkpoint_format::parse_json(&reclaim).unwrap();
    record.reclaim = Some(ReclaimInfo::from_json(&reclaim).unwrap());
    // Not that it is the other's: a project whose store is in a folder of the
    // repository, or outside of it, looks the same as a copy.
    let owner = two.at("copy").owner(&record);
    assert!(unknown(&owner), "{owner:?}");
    assert_eq!(two.at("first").owner(&record), Owner::Ours);
    // Both are projects of it: then neither can say.
    let entry = common.join("worktrees/copy");
    fs::create_dir_all(&entry).unwrap();
    let dotgit = two.0.join("copy/.git");
    fs::write(entry.join("gitdir"), format!("{}\n", dotgit.display())).unwrap();
    let nobody = || {
        for project in ["first", "copy"] {
            assert!(unknown(&two.at(project).owner(&record)), "{project}");
        }
    };
    nobody();
    // Git can write it relative to the entry (`worktree.useRelativePaths`).
    fs::write(entry.join("gitdir"), "../../../../copy/.git\n").unwrap();
    nobody();
    // One of them cannot be looked at: that is no answer either.
    fs::remove_file(two.store("copy").join("workspaces/ws-00ff.json")).unwrap();
    assert_eq!(two.at("first").owner(&record), Owner::Ours);
    let away = if cfg!(windows) {
        r"\\ckpt-no-such-host.invalid\share\wt\.git"
    } else {
        "/run/media/nobody/ckpt-no-such-disk/wt/.git"
    };
    fs::write(entry.join("gitdir"), away).unwrap();
    assert!(unknown(&two.at("first").owner(&record)));
}

/// A look that hangs ends, and is no answer.
#[test]
fn a_look_that_takes_too_long_is_given_up() {
    assert_eq!(in_time(|| 1), Some(1));
    let (hold, held) = std::sync::mpsc::channel::<()>();
    let hung = in_time_of(std::time::Duration::from_millis(20), move || held.recv());
    assert!(hung.is_none());
    drop(hold);
}

/// Two folders that are not UTF-8 can be written down as one path.
#[cfg(target_os = "linux")]
#[test]
fn a_store_that_is_not_utf_8_is_not_taken_for_another_one() {
    use std::os::unix::ffi::OsStrExt;
    let two = Two::new("not-utf-8");
    let at = |byte: u8| two.0.join(std::ffi::OsStr::from_bytes(&[b'p', byte]));
    fs::rename(two.0.join("first"), at(0x80)).unwrap();
    let store = |byte| at(byte).join(".checkpoints");
    let mut record = two.record();
    record.store = Some(store(0x80).to_string_lossy().into_owned());
    let mine = Registry::open(store(0x80));
    // The only one there is: this one's, and another's for the copy.
    assert_eq!(mine.owner(&record), Owner::Ours);
    assert!(matches!(two.at("copy").owner(&record), Owner::Another(_)));
    fs::rename(two.0.join("copy"), at(0x81)).unwrap();
    assert!(unknown(&mine.owner(&record)));
    assert!(unknown(&Registry::open(store(0x81)).owner(&record)));
}

/// A record gets the store with its next change, from a binary that knows it;
/// a copy's is not changed at all.
#[test]
fn a_change_names_the_store_and_one_of_a_copy_is_refused() {
    let two = Two::new("settle");
    two.mark(&two.0.join("tree"), "ws-00ff", &two.store("first"));
    for project in ["first", "copy"] {
        let file = two.store(project).join("workspaces/ws-00ff.json");
        fs::write(&file, canonical_bytes(&two.record().to_json()).unwrap()).unwrap();
    }
    let first = two.at("first");
    let (record, ()) = first.update("test", "ws-00ff", |_| Ok(())).unwrap();
    assert_eq!(record.store.as_deref(), two.store("first").to_str());
    assert_eq!(first.resolve("ws-00ff").unwrap(), record);
    let file = two.store("copy").join("workspaces/ws-00ff.json");
    let before = fs::read(&file).unwrap();
    let refused = two
        .at("copy")
        .update("test", "ws-00ff", |_| -> Result<(), _> {
            panic!("asked before anything is done")
        });
    assert_eq!(refused.unwrap_err().code, "ws/other-store");
    assert_eq!(fs::read(&file).unwrap(), before);
}

/// One device and inode number may be two directories (overlayfs).
#[cfg(target_os = "linux")]
#[test]
fn one_number_is_one_directory_only_where_the_mounts_say_so() {
    let table = b"21 1 8:1 / / rw - ext4 /dev/a rw\n\
        30 21 8:1 /home/proj /srv/proj rw - ext4 /dev/a rw\n\
        31 21 0:50 / /merged rw - overlay overlay rw\n";
    let same = |a: (u64, &str), b: (u64, &str)| {
        one_place(table, (a.0, Path::new(a.1)), (b.0, Path::new(b.1)))
    };
    assert_eq!(same((21, "/home/proj/s"), (30, "/srv/proj/s")), Some(true));
    assert_eq!(same((31, "/merged/a/s"), (31, "/merged/b/s")), Some(false));
    assert_eq!(same((21, "/home/copy/s"), (30, "/srv/proj/s")), Some(false));
    assert_eq!(same((21, "/home/proj/s"), (99, "/srv/proj/s")), None);
}

#[cfg(not(windows))]
#[test]
fn a_file_system_of_fstab_that_is_not_mounted_is_found() {
    let table = b"# a comment /data\n\nUUID=1 / ext4 defaults 0 1\n/dev/b\t/data\text4 x 0 2\n\
        UUID=2 none swap sw 0 0\nUUID=3 /with\\040space ext4 x 0 2\n";
    let find = |mounted: &[&str], path: &str| {
        let mounted: Vec<PathBuf> = mounted.iter().map(PathBuf::from).collect();
        unmounted(table, &mounted, Path::new(path))
    };
    assert_eq!(find(&["/"], "/data/p/.checkpoints"), Some("/data".into()));
    assert_eq!(find(&["/", "/data"], "/data/p/.checkpoints"), None);
    assert_eq!(find(&["/"], "/database/p"), None);
    assert_eq!(find(&["/"], "/home/p"), None);
    let space = find(&["/"], "/with space/p");
    assert_eq!(space, Some("/with space".into()));
    // Without the mount table nothing is said.
    assert_eq!(find(&[], "/data/p"), None);
}
