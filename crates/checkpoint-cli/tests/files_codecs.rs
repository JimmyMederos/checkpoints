//! Both codecs of the files lane, through the real program: what codec 1
//! stored is read by every command, a store may hold both, and a file list
//! that cannot be read is never an empty or an unchanged one.
#![cfg(unix)]

#[allow(dead_code)]
#[path = "../../checkpoint-integrity/tests/verify/support.rs"]
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_format::files_list::List;
use checkpoint_format::{ContentHash, JsonValue, RecordId};
use checkpoint_history::StoreReader;
use checkpoint_testdir::damage_stored;
use support::{
    copy_dir, corpus_fixtures, object_path, put, set_lane_of_tip, tip_with_list_in_parts,
};

struct Out {
    code: i32,
    text: String,
}

struct World {
    dir: checkpoint_testdir::TestDir,
}

impl World {
    fn empty(tag: &str) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-codecs-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("project")).unwrap();
        World {
            dir: checkpoint_testdir::TestDir::adopt(dir),
        }
    }

    /// A project whose store is a copy of a golden one.
    fn golden(fixture: &str) -> World {
        let world = World::empty(fixture);
        copy_dir(&corpus_fixtures().join(fixture), &world.store());
        world
    }

    fn project(&self) -> PathBuf {
        self.dir.join("project")
    }

    fn store(&self) -> PathBuf {
        self.project().join(".checkpoints")
    }

    fn ckpt(&self, args: &[&str]) -> Out {
        self.run(args, None)
    }

    /// When nothing is too young to be collected.
    fn gc_in_2100(&self) -> Out {
        self.run(&["gc", "--yes"], Some("4102444800000"))
    }

    fn run(&self, args: &[&str], now: Option<&str>) -> Out {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ckpt"));
        command.env_remove("CHECKPOINT_RS_NOW_MS");
        command.envs(now.map(|now| ("CHECKPOINT_RS_NOW_MS", now)));
        let out = command
            .current_dir(self.project())
            .args(args)
            .output()
            .unwrap();
        Out {
            code: out.status.code().unwrap_or(-1),
            text: String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
        }
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.ckpt(args);
        assert_eq!(out.code, 0, "{args:?}: {}", out.text);
        out.text
    }

    /// `ckpt save` with the pairing stated: a golden store names no directory
    /// of this machine.
    fn save(&self) -> String {
        let (root, store) = (self.project(), self.store());
        let [root, store] = [&root, &store].map(|path| path.to_str().unwrap());
        self.ok(&["save", "--root", root, "--store", store])
    }

    /// The files of `at`, as `materialize` writes them.
    fn files_of(&self, at: &str, tag: &str) -> BTreeMap<String, Vec<u8>> {
        let out = self.dir.join(tag);
        self.ok(&["materialize", at, out.to_str().unwrap()]);
        tree(&out)
    }

    /// Simulate the schema a previous version used, keeping a valid stamp.
    fn with_schema(&self, version: &str) {
        let path = self.store().join("store.json");
        let mut config = checkpoint_format::parse_json_bytes(&fs::read(&path).unwrap())
            .unwrap()
            .into_object()
            .unwrap();
        config.set("schema_version", JsonValue::from(version));
        let stamped = checkpoint_format::stamp_config(&config).unwrap();
        fs::write(
            path,
            checkpoint_format::canonical_bytes(&JsonValue::Object(stamped)).unwrap(),
        )
        .unwrap();
    }

    /// Every checkpoint's id, and the codec of its files lane.
    fn codecs(&self) -> BTreeMap<String, i64> {
        let store = StoreReader::new(self.store());
        let ids = store.records.list_ids().unwrap();
        ids.into_iter()
            .map(|id| {
                let record = store.records.read(&RecordId::new(id.clone()).unwrap());
                let record = record.unwrap();
                let files = record.lanes().unwrap().get("files").unwrap();
                let codec = files.as_object().unwrap().get("codec_version");
                (id, codec.and_then(JsonValue::as_int).unwrap())
            })
            .collect()
    }

    /// `checkpoint-recover` shares no store code with `ckpt`.
    fn recover(&self, id: &str, tag: &str) -> BTreeMap<String, Vec<u8>> {
        let out = self.dir.join(tag);
        let policy = checkpoint_fs::budget::BudgetPolicy::new();
        let store = self.store();
        let done =
            checkpoint_recover::recover::recover(&store, id, Some(&out), false, &policy, false);
        let done = done.unwrap_or_else(|error| panic!("{id}: {error}"));
        assert_eq!(done.exit_code, 0, "{}", done.receipt_json);
        tree(&out)
    }
}

/// The files and links under `root`, without a store.
fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().display().to_string();
            let kind = fs::symlink_metadata(&path).unwrap().file_type();
            if kind.is_symlink() {
                let to = fs::read_link(&path).unwrap();
                found.insert(name, format!("-> {}", to.display()).into_bytes());
            } else if kind.is_file() {
                found.insert(name, fs::read(&path).unwrap());
            } else if name != ".checkpoints" {
                dirs.push(path);
            }
        }
    }
    found
}

#[test]
fn every_command_reads_what_codec_1_stored() {
    for fixture in [
        "branched-graph",
        "diff-and-fork",
        "link-modes",
        "scoped-save",
    ] {
        let world = World::golden(fixture);
        assert!(world.codecs().values().all(|codec| *codec == 1));
        let files = world.files_of("main", "main");
        assert!(!files.is_empty());
        let some = files.keys().next().unwrap();
        let empty = world.dir.join("empty");
        fs::create_dir(&empty).unwrap();
        let empty = empty.to_str().unwrap();

        world.ok(&["verify"]);
        world.ok(&["gc"]);
        world.ok(&["gc", "--yes"]);
        world.ok(&["heads"]);
        world.ok(&["show", "main"]);
        world.ok(&["prove", "main", "--no-tree"]);
        let log = world.ok(&["log", "--all"]);
        assert!(!log.contains("files unknown"), "{log}");
        let main = world.dir.join("main");
        let same = world.ok(&["diff", "main", "--root", main.to_str().unwrap()]);
        assert!(!same.contains(some.as_str()), "{fixture}: {same}");
        world.ok(&["diff", "main", "main"]);
        let other = ["--accept-different-root", "--dry-run"];
        world.ok(&[&["load", "main"], &other[..]].concat());
        world.ok(&[&["take", "main"], &other[..], &["--", some]].concat());
        world.ok(&[&["restore-files", "main", "--root", empty], &other[..]].concat());
        for (at, id) in world.codecs().into_keys().enumerate() {
            let recovered = world.recover(&id, &format!("recovered-{at}"));
            assert_eq!(recovered, world.files_of(&id, &format!("written-{at}")));
        }
    }
}

#[test]
fn an_ordinary_save_keeps_an_old_stores_codec_until_explicit_upgrade() {
    for version in ["1.0", "2.0"] {
        let world = World::golden("diff-and-fork");
        world.with_schema(version);
        let before = world.codecs();
        let config = world.store().join("store.json");
        let original = fs::read(&config).unwrap();
        world.ok(&["upgrade", "--dry-run"]);
        for at in 0..80 {
            fs::write(world.project().join(format!("new-{at}")), format!("{at}")).unwrap();
        }
        world.save();
        let after = world.codecs();
        assert_eq!(before.len() + 1, after.len());
        assert!(
            after.values().all(|codec| *codec == 1),
            "{version}: {after:?}"
        );
        assert_eq!(fs::read(&config).unwrap(), original);
        assert_eq!(
            world.store().join("objects/pack").exists(),
            version == "2.0"
        );
        world.ok(&["verify"]);
        world.ok(&["upgrade"]);
        assert_eq!(
            world.codecs(),
            after,
            "upgrade must leave records unchanged"
        );
        world.save();
        let latest = world.codecs();
        assert_eq!(latest.values().filter(|&&codec| codec == 2).count(), 1);
        world.ok(&["verify"]);
    }
}

#[test]
fn a_newer_supported_minor_is_never_reported_as_downgraded() {
    let world = World::golden("diff-and-fork");
    world.with_schema("3.4");
    let config = world.store().join("store.json");
    let original = fs::read(&config).unwrap();
    for args in [&["upgrade", "--dry-run"][..], &["upgrade"]] {
        let report = world.ok(args);
        assert!(report.contains("already schema 3.4"), "{report}");
        assert_eq!(fs::read(&config).unwrap(), original);
    }
}

#[test]
fn a_development_store_with_codec_two_under_schema_two_is_readable_across_upgrade() {
    let world = World::empty("dev-store");
    world.ok(&["init"]);
    fs::write(world.project().join("kept"), "still here").unwrap();
    world.save();
    let before = world.codecs();
    assert_eq!(before.values().copied().collect::<Vec<_>>(), [2]);
    world.with_schema("2.0");
    world.ok(&["verify"]);
    let files = world.files_of("main", "before");
    world.ok(&["upgrade"]);
    assert_eq!(world.codecs(), before);
    world.ok(&["verify"]);
    assert_eq!(world.files_of("main", "after"), files);
}

#[test]
fn a_store_with_both_codecs_is_one_history_to_every_command() {
    let world = World::golden("diff-and-fork");
    let old = world.files_of("main", "old");
    let side = world.files_of("side", "side");
    let v1: Vec<String> = world.codecs().into_keys().collect();

    world.ok(&["upgrade"]);
    // The same files again: the first save in codec 2 is a new checkpoint.
    let main = world.dir.join("old");
    copy_dir(&main, &world.project());
    world.save();
    let same = world.codecs();
    assert_eq!(same.len(), v1.len() + 1);
    let border = same.into_iter().find(|(id, _)| !v1.contains(id)).unwrap();
    assert_eq!(border.1, 2);
    assert_eq!(world.files_of("main", "border"), old);
    world.save();
    assert_eq!(world.codecs().len(), v1.len() + 1, "nothing changed");
    let log = world.ok(&["log", "--all"]);
    assert!(log.contains("no files changed"), "{log}");

    // More rows than the manifest itself holds.
    for at in 0..40 {
        fs::write(
            world.project().join(format!("new-{at:02}")),
            format!("{at}\n"),
        )
        .unwrap();
    }
    world.save();
    let new = tree(&world.project());
    let log = world.ok(&["log", "--all"]);
    assert!(log.contains("40 files changed"), "{log}");
    assert!(!log.contains("files unknown"), "{log}");

    let checked = |world: &World, tag: &str| {
        world.ok(&["gc", "--yes"]);
        world.ok(&["verify"]);
        assert_eq!(world.files_of("main", &format!("{tag}-main")), new);
        assert_eq!(world.files_of(&border.0, &format!("{tag}-border")), old);
        assert_eq!(world.files_of("side", &format!("{tag}-side")), side);
        for (at, id) in world.codecs().into_keys().enumerate() {
            let recovered = world.recover(&id, &format!("{tag}-recovered-{at}"));
            assert_eq!(recovered, world.files_of(&id, &format!("{tag}-{at}")));
        }
    };
    checked(&world, "mixed");

    // Across the border, both ways round.
    let v1_main = v1.iter().find(|id| world.files_of(id, &id[..8]) == old);
    let v1_main = v1_main.unwrap().as_str();
    for pair in [[v1_main, "main"], ["main", v1_main]] {
        let diff = world.ok(&["diff", pair[0], pair[1], "--detail", "files"]);
        assert_eq!(diff.matches("new-").count(), 40, "{diff}");
    }
    let none = world.ok(&["diff", v1_main, &border.0, "--detail", "files"]);
    assert!(
        old.keys().all(|path| !none.contains(path.as_str())),
        "{none}"
    );

    let yes = ["--yes", "--accept-different-root", "--confirm-unusual"];
    world.ok(&[&["load", "side"], &yes[..]].concat());
    assert_eq!(tree(&world.project()), side);
    world.ok(&[&["load", "main"], &yes[..]].concat());
    assert_eq!(tree(&world.project()), new);
    world.ok(&["undo"]);
    world.ok(&["redo"]);
    assert_eq!(tree(&world.project()), new);
    let taken = side.keys().next().unwrap();
    world.ok(&[&["take", "side"], &yes[..], &["--", taken]].concat());
    assert_eq!(tree(&world.project())[taken], side[taken]);
    world.ok(&[&["restore-files", "main"], &yes[..]].concat());
    assert_eq!(tree(&world.project()), new);
    world.ok(&["prove", "main"]);

    world.ok(&["upgrade", "--repack"]);
    checked(&world, "packed");
    fs::write(world.project().join("new-07"), "edited\n").unwrap();
    world.save();
    world.ok(&["verify"]);
    assert_eq!(world.files_of("main", "edited"), tree(&world.project()));
}

/// Commands that need the list, with a tip whose list they cannot have.
fn refused(world: &World) -> Vec<(String, String)> {
    let commands: [&[&str]; 7] = [
        &["diff", "side", "main"],
        &["diff", "main", "side"],
        &["materialize", "main", "../out"],
        &["prove", "main", "--no-tree"],
        &["load", "main", "--dry-run", "--accept-different-root"],
        &[
            "restore-files",
            "main",
            "--dry-run",
            "--accept-different-root",
        ],
        &[
            "take",
            "main",
            "--dry-run",
            "--accept-different-root",
            "--",
            "dir",
        ],
    ];
    commands
        .iter()
        .map(|args| {
            let out = world.ckpt(args);
            assert_ne!(out.code, 0, "{args:?}: {}", out.text);
            assert!(!world.dir.join("out").exists());
            (args.join(" "), out.text)
        })
        .collect()
}

#[test]
fn a_missing_part_an_unknown_part_and_an_unknown_codec_read_as_three_things() {
    let in_parts = |hash: &str| {
        format!(r#"{{"ignore":{{"patterns":[]}},"parts":[{{"first":"dir/a","hash":"{hash}"}}]}}"#)
    };
    for (code, verify) in [
        ("cas/missing-object", 1),
        ("files/unknown-part", 1),
        ("lane/codec-too-new", 3),
    ] {
        let world = World::golden("diff-and-fork");
        let store = world.store();
        match code {
            "cas/missing-object" => {
                let parts = tip_with_list_in_parts(&store, 60);
                fs::remove_file(object_path(&store, &parts[1])).unwrap();
            }
            "files/unknown-part" => {
                let part = put(&store, br#"{"rows":[]}"#);
                set_lane_of_tip(&store, "files", 2, &in_parts(&part));
            }
            _ => set_lane_of_tip(&store, "files", 3, &in_parts(&"ab".repeat(32))),
        }
        for (command, said) in refused(&world) {
            assert!(said.contains(code), "{command}: {said}");
            let names = said.contains("the files from \"dir/");
            assert_eq!(names, verify == 1, "{command}: {said}");
        }
        let gc = world.ckpt(&["gc", "--yes"]);
        assert_ne!(gc.code, 0);
        assert!(gc.text.contains("gc/cannot-assess"), "{}", gc.text);
        let log = world.ok(&["log", "--all"]);
        assert!(log.contains("files unknown"), "{log}");
        assert!(!log.contains("no files changed"), "{log}");
        let seen = world.ckpt(&["verify"]);
        assert_eq!(seen.code, verify, "{code}: {}", seen.text);
        let names = seen.text.contains("the files from \"dir/");
        assert_eq!(names, verify == 1, "{}", seen.text);
    }
}

/// A project of 90 files with one checkpoint of them.
fn ninety(tag: &str) -> World {
    let world = World::empty(tag);
    world.ok(&["init"]);
    for at in 0..90 {
        fs::write(world.project().join(format!("{at:02}")), format!("{at}\n")).unwrap();
    }
    world.ok(&["save"]);
    world
}

/// Of the only checkpoint: the bytes of its manifest, and of the first part of
/// its list that has files.
fn manifest_and_part(world: &World) -> [Vec<u8>; 2] {
    let store = StoreReader::new(world.store());
    let id = world.codecs().into_keys().next().unwrap();
    let record = store.records.read(&RecordId::new(id).unwrap()).unwrap();
    let files = record.lanes().unwrap().get("files").unwrap();
    let manifest = files.as_object().unwrap().get("manifest_hash").unwrap();
    let manifest = ContentHash::new(manifest.as_str().unwrap()).unwrap();
    let lane =
        checkpoint_history::lanes::open_lane(&store.blobs, &store.registry, &record, "files");
    let mut list = lane.unwrap().list.unwrap();
    let mut part = Vec::new();
    while let List::Parts(parts) = list {
        part = store.blobs.read_bytes(&parts[0].hash).unwrap();
        let below = checkpoint_format::parse_json_bytes(&part).unwrap();
        list = List::take_from(&mut below.into_object().unwrap()).unwrap();
    }
    [store.blobs.read_bytes(&manifest).unwrap(), part]
}

#[test]
fn a_save_onto_a_list_with_a_damaged_part_goes_through_and_repairs_it() {
    let world = ninety("repair");
    let [_, part] = manifest_and_part(&world);
    assert_eq!(damage_stored(&world.store(), &part), 1);

    let seen = world.ckpt(&["verify"]);
    assert_eq!(seen.code, 1);
    assert!(seen.text.contains("the files from \""), "{}", seen.text);
    assert!(seen.text.contains("the next `ckpt save`"), "{}", seen.text);
    assert_ne!(world.ckpt(&["gc", "--yes"]).code, 0);

    world.ok(&["save"]);
    assert_eq!(world.codecs().len(), 1, "nothing changed");
    world.ok(&["verify"]);
    world.ok(&["gc", "--yes"]);
    world.ok(&["verify"]);
    assert_eq!(world.files_of("main", "after"), tree(&world.project()));
}

/// The damaged copy stays in its pack after the repair. When that pack has
/// something to collect, the collection has to write it anew.
#[test]
fn gc_collects_from_the_pack_that_a_repair_left_a_damaged_part_in() {
    let world = ninety("repair-gc");
    let [_, part] = manifest_and_part(&world);
    // A second line, and nothing that keeps the first: what is left of one
    // whose head was deleted long ago.
    for name in ["heads/main.json", "current-head.json", "journal.jsonl"] {
        fs::remove_file(world.store().join(name)).unwrap();
    }
    fs::write(world.project().join("89"), "edited\n").unwrap();
    world.ok(&["save"]);
    assert_eq!(damage_stored(&world.store(), &part), 1);
    assert_eq!(world.ckpt(&["verify"]).code, 1);
    world.ok(&["save"]);
    world.ok(&["verify"]);
    let before = world.codecs().len();

    let gc = world.gc_in_2100();
    assert_eq!(gc.code, 0, "{}", gc.text);
    assert_eq!((before, world.codecs().len()), (2, 1), "{}", gc.text);
    world.ok(&["verify"]);
    assert_eq!(world.files_of("main", "after"), tree(&world.project()));
}

/// One checkpoint names a sound part in a wrong place. While something needs
/// that checkpoint nothing is collected; without it, everything that the
/// checkpoint which has the part right needs is kept.
#[test]
fn gc_never_takes_content_of_a_part_that_another_checkpoint_misplaces() {
    let world = World::golden("diff-and-fork");
    let (store, objects) = (world.store(), world.store().join("objects"));
    let parts = tip_with_list_in_parts(&store, 60);
    world.ok(&["verify"]);
    let good = world.files_of("main", "good");
    let head = fs::read_to_string(store.join("heads/main.json")).unwrap();
    let other = head.replace("\"name\":\"main\"", "\"name\":\"good\"");
    assert_ne!(head, other);
    for part in &parts {
        fs::write(store.join("heads/good.json"), &other).unwrap();
        fs::write(store.join("heads/main.json"), &head).unwrap();
        let payload =
            format!(r#"{{"ignore":{{"patterns":[]}},"parts":[{{"first":"0","hash":"{part}"}}]}}"#);
        set_lane_of_tip(&store, "files", 2, &payload);
        let before = tree(&objects);
        let gc = world.gc_in_2100();
        assert!(gc.text.contains("gc/cannot-assess"), "{}", gc.text);
        assert_eq!(tree(&objects), before, "nothing was deleted");

        fs::write(store.join("heads/main.json"), &head).unwrap();
        fs::remove_file(store.join("heads/good.json")).unwrap();
        let gc = world.gc_in_2100();
        assert_eq!(gc.code, 0, "{}", gc.text);
        assert!(tree(&objects).len() < before.len(), "{}", gc.text);
        world.ok(&["verify"]);
        assert_eq!(world.files_of("main", &part[..8]), good);
    }
}

/// The object that begins the list says which directory was saved. When it is
/// damaged, `save` says what to run, and that mends it.
#[test]
fn a_save_onto_a_damaged_manifest_prints_the_command_that_repairs_it() {
    let world = ninety("it's a top");
    let [manifest, _] = manifest_and_part(&world);
    assert_eq!(damage_stored(&world.store(), &manifest), 1);
    let refused = world.ckpt(&["save"]);
    assert_eq!(refused.code, 1, "{}", refused.text);
    assert!(
        refused.text.contains("cas/corrupt-object"),
        "{}",
        refused.text
    );
    let command = refused.text.split('`').nth(1).unwrap();
    assert!(command.starts_with("ckpt save --root "), "{command}");
    let command = command.replacen("ckpt", env!("CARGO_BIN_EXE_ckpt"), 1);
    let done = Command::new("sh").args(["-c", &command]).output().unwrap();
    assert!(done.status.success(), "{command}: {done:?}");
    assert_eq!(world.codecs().len(), 1, "nothing changed");
    world.ok(&["verify"]);
    world.ok(&["save"]);
}
