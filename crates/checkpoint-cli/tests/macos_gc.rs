//! Exercise the compiled collector on both staged APFS volumes. The head
//! alias cases also run on Windows, whose NTFS `heads/` folds case.
#![cfg(any(target_os = "macos", target_os = "linux", windows))]
// Windows builds only the head alias cases.
#![cfg_attr(windows, allow(dead_code, unused_imports))]

#[allow(dead_code)]
mod macos_support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use checkpoint_cas::pack::encode_pack;
use checkpoint_format::{canonical_bytes, parse_json, sha256_hex, stamp_config, JsonValue};
use checkpoint_history::StoreReader;
use checkpoint_store::heads::{CreateOptions, HeadStore};
use checkpoint_store::Publisher;
use macos_support::{listing, ok, Scratch};

const LIVE: &[u8] = b"saved contents";
const ORPHAN: &[u8] = b"unreachable loose blob";
const PACKED: &[u8] = b"unreachable packed blob";

struct Project {
    scratch: Scratch,
    tree: PathBuf,
    store: PathBuf,
}

impl Project {
    fn new(tag: &str) -> Self {
        let scratch = Scratch::new(tag);
        let tree = scratch.0.join("tree");
        let store = scratch.0.join("store");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("file"), LIVE).unwrap();
        let project = Self {
            scratch,
            tree,
            store,
        };
        project.ok(&["init", "--project", "mac-gc"]);
        project.ok(&[
            "save",
            "-m",
            "initial",
            "--root",
            project.tree.to_str().unwrap(),
        ]);
        project
    }

    fn ok(&self, args: &[&str]) -> macos_support::Outcome {
        let mut words = args.to_vec();
        words.extend(["--store", self.store.to_str().unwrap()]);
        ok(&self.tree, &words)
    }

    fn gc(&self, args: &[&str]) -> JsonValue {
        let mut words = vec!["gc", "--json", "--project", "mac-gc"];
        words.extend(args);
        parse_json(&self.ok(&words).stdout).unwrap()
    }

    fn loose(&self) -> PathBuf {
        let hash = sha256_hex(ORPHAN);
        let shard = self.store.join("objects").join(&hash[..2]);
        fs::create_dir_all(&shard).unwrap();
        let path = shard.join(hash);
        fs::write(&path, ORPHAN).unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        path
    }

    fn pack(&self) -> PathBuf {
        let (bytes, name) = encode_pack(&[(LIVE, 1), (PACKED, 1)]);
        let dir = self.store.join("objects/pack");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{name}.pack"));
        fs::write(&path, bytes).unwrap();
        path
    }

    fn configure_rescues(&self) {
        self.rescue("zz-retained", false);
        self.set_config(
            "retention",
            parse_json(r#"{"max_rescue_heads":1}"#).unwrap(),
        );
    }

    fn set_config(&self, key: &str, value: JsonValue) {
        let path = self.store.join("store.json");
        let mut config = read_json(&path).into_object().unwrap();
        config.set(key, value);
        let stamped = stamp_config(&config).unwrap();
        fs::write(path, canonical_bytes(&JsonValue::Object(stamped)).unwrap()).unwrap();
    }

    fn rescue(&self, name: &str, promoted: bool) {
        let reader = StoreReader::new(&self.store);
        let root = reader.heads.read("main").unwrap();
        let publisher = Publisher::open(&self.store).unwrap();
        HeadStore::new(&publisher)
            .with_now_epoch_ms(|| 1)
            .create(
                name,
                field(&root, "checkpoint_id").as_str().unwrap(),
                &CreateOptions {
                    promoted,
                    forked_from: None,
                    rescue: true,
                },
            )
            .unwrap();
    }

    fn crash(&self, args: &[&str], seam: &str) {
        let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
            .args(args)
            .arg("--store")
            .arg(&self.store)
            .current_dir(&self.tree)
            .env_remove("CHECKPOINT_ENV_KEY")
            .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
            .env("CHECKPOINT_CRASH_AT", seam)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !output.status.success() && stdout.contains(&format!("CRASH-POINT {seam}")),
            "{output:?}"
        );
    }
}

fn field<'a>(value: &'a JsonValue, name: &str) -> &'a JsonValue {
    value.as_object().unwrap().get(name).unwrap()
}

fn read_json(path: &Path) -> JsonValue {
    parse_json(&fs::read_to_string(path).unwrap()).unwrap()
}

#[cfg(unix)]
#[test]
fn gc_frees_loose_objects_and_rewrites_a_mixed_pack() {
    let project = Project::new("gc-sweep");
    let loose = project.loose();
    let pack = project.pack();
    let tree = listing(&project.tree);

    let result = project.gc(&["--yes"]);
    let sweep = field(&result, "sweep");
    assert_eq!(field(sweep, "swept_objects").as_int(), Some(2));
    assert!(!loose.exists());
    assert!(!pack.exists());
    let (_, survivor) = encode_pack(&[(LIVE, 1)]);
    assert!(project
        .store
        .join(format!("objects/pack/{survivor}.pack"))
        .is_file());
    let run = field(sweep, "run").as_str().unwrap();
    let receipts = project.store.join("gc").join(run);
    assert!(receipts.join("decisions.jsonl").is_file());
    assert_eq!(
        fs::read_to_string(receipts.join("swept.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert!(receipts.join("done.json").is_file());
    assert!(!project.store.join("lock.json").exists());
    assert_eq!(listing(&project.tree), tree);
    project.ok(&["verify"]);
}

#[cfg(unix)]
#[test]
fn dry_run_reports_garbage_without_changing_the_store() {
    let project = Project::new("gc-dry-run");
    let _loose = project.loose();
    let _pack = project.pack();
    project.rescue("scratch/Rescue", false);
    project.configure_rescues();
    let before = listing(&project.scratch.0);
    for args in [&[][..], &["--dry-run"]] {
        let preview = project.gc(args);
        assert_eq!(field(&preview, "consented").as_bool(), Some(false));
        assert_eq!(field(&preview, "collectable").as_array().unwrap().len(), 2);
        let closing = field(field(&preview, "rescue_heads"), "will_close")
            .as_array()
            .unwrap();
        assert_eq!(field(&closing[0], "name").as_str(), Some("scratch/Rescue"));
        assert_eq!(listing(&project.scratch.0), before);
    }
    for flags in [&["--dry-run", "--yes"][..], &["--yes=false"]] {
        let mut args = vec!["gc", "--store", project.store.to_str().unwrap()];
        args.extend(flags);
        let usage = macos_support::ckpt(&project.tree, &args);
        assert_eq!(usage.code, 2, "{}", usage.stderr);
        assert_eq!(listing(&project.scratch.0), before);
    }
}

#[cfg(unix)]
#[test]
fn interrupted_pack_and_loose_removals_resume_with_a_fresh_mark() {
    for (tag, seam) in [
        ("gc-crash-pack", "gc:pack-old-staged-unfinished"),
        ("gc-crash-loose", "gc:blob-deleted-index-unwritten"),
    ] {
        let project = Project::new(tag);
        let loose = project.loose();
        let pack = project.pack();
        project.crash(&["gc", "--yes"], seam);
        let gc_dir = project.store.join("gc");
        let runs: Vec<_> = fs::read_dir(&gc_dir)
            .unwrap()
            .map(|run| run.unwrap().path())
            .collect();
        assert_eq!(runs.len(), 1);
        let interrupted = &runs[0];
        assert!(!interrupted.join("done.json").exists());
        assert!(project.store.join("lock.json").is_file());
        assert!(!pack.exists());
        if tag == "gc-crash-pack" {
            assert!(loose.is_file());
            let staged = interrupted.join("removals").join(format!(
                "pack-{}",
                pack.file_stem().unwrap().to_str().unwrap()
            ));
            assert!(fs::metadata(staged).unwrap().len() > 0);
        } else {
            assert!(!loose.exists());
        }
        let before = listing(&project.scratch.0);
        project.gc(&["--dry-run"]);
        assert_eq!(listing(&project.scratch.0), before);

        let result = project.gc(&["--yes"]);
        let resumed = field(field(&result, "sweep"), "run").as_str().unwrap();
        assert_eq!(
            field(&read_json(&interrupted.join("done.json")), "superseded_by").as_str(),
            Some(resumed)
        );
        if tag == "gc-crash-loose" {
            assert!(interrupted.join("swept.jsonl").is_file());
        }
        assert!(gc_dir.join(resumed).join("done.json").is_file());
        assert!(!pack.exists());
        assert!(!loose.exists());
        assert!(!project.store.join("lock.json").exists());
        project.ok(&["verify"]);
    }
}

#[cfg(unix)]
#[test]
fn promoted_and_in_flight_rescues_survive_collection() {
    let project = Project::new("gc-retention-roots");
    project.configure_rescues();
    project.rescue("pre-pinned", true);
    project.rescue("pre-expired", false);
    let file = project.tree.join("file");
    fs::write(&file, b"unsaved work").unwrap();
    project.crash(
        &[
            "load",
            "main",
            "--yes",
            "--confirm-unusual",
            "--root",
            project.tree.to_str().unwrap(),
        ],
        "restore:mid-write",
    );
    let intent = project.store.join("restore/restore-intent.json");
    let intent_before = fs::read(&intent).unwrap();
    let head = read_json(&intent);
    let rescue = field(&head, "rescue_head").as_str().unwrap();
    let reader = StoreReader::new(&project.store);
    let rescue_before = reader.heads.read(rescue).unwrap();
    let pin_before = reader.heads.read("pre-pinned").unwrap();
    let tree_before = listing(&project.tree);
    let result = project.gc(&["--yes"]);
    let closed = field(field(&result, "rescue_heads"), "closed")
        .as_array()
        .unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(field(&closed[0], "name").as_str(), Some("pre-expired"));
    assert_eq!(reader.heads.read(rescue).unwrap(), rescue_before);
    assert_eq!(reader.heads.read("pre-pinned").unwrap(), pin_before);
    assert_eq!(fs::read(&intent).unwrap(), intent_before);
    assert_eq!(listing(&project.tree), tree_before);

    project.ok(&["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(fs::read(file).unwrap(), b"unsaved work");
}

#[cfg(unix)]
#[test]
fn broker_pins_refuse_before_any_collection() {
    let project = Project::new("gc-broker-pins");
    let _loose = project.loose();
    project.set_config("broker_pins", JsonValue::Bool(true));
    fs::write(project.store.join("broker-pins.json"), b"{}").unwrap();
    let before = listing(&project.scratch.0);
    for mode in ["--dry-run", "--yes"] {
        let output = macos_support::ckpt(
            &project.tree,
            &["gc", mode, "--store", project.store.to_str().unwrap()],
        );
        assert_eq!(output.code, 1, "{}", output.stderr);
        assert!(
            output.stderr.contains("REFUSED [broker/pins-unavailable]"),
            "{}",
            output.stderr
        );
        assert_eq!(listing(&project.scratch.0), before);
    }
}

#[cfg(unix)]
#[test]
fn invalid_clock_refuses_before_taking_the_lock() {
    let project = Project::new("gc-invalid-clock");
    project.configure_rescues();
    project.rescue("pre-expired", false);
    let before = listing(&project.scratch.0);
    for clock in ["-1", "nan", "inf"] {
        let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
            .args(["gc", "--yes", "--json", "--store"])
            .arg(&project.store)
            .current_dir(&project.tree)
            .env("CHECKPOINT_RS_NOW_MS", clock)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let refusal = parse_json(&String::from_utf8(output.stdout).unwrap()).unwrap();
        assert_eq!(field(&refusal, "code").as_str(), Some("gc/cannot-assess"));
        assert_eq!(
            field(field(&refusal, "details"), "reason").as_str(),
            Some("invalid-clock")
        );
        assert_eq!(listing(&project.scratch.0), before);
    }
}

#[cfg(any(target_os = "macos", windows))]
#[test]
fn mismatched_rescue_filename_refuses_before_closing_heads() {
    let project = Project::new("gc-alias-head");
    project.configure_rescues();
    project.rescue("pre-other", false);
    project.rescue("pre-rescue", false);
    let heads = project.store.join("heads");
    let temporary = heads.join("temporary");
    fs::rename(heads.join("pre-rescue.json"), &temporary).unwrap();
    fs::rename(temporary, heads.join("PRE-RESCUE.json")).unwrap();

    let before = listing(&heads);
    for mode in ["--dry-run", "--yes"] {
        let output = macos_support::ckpt(
            &project.tree,
            &["gc", mode, "--store", project.store.to_str().unwrap()],
        );
        assert_eq!(output.code, 1, "{}", output.stderr);
        assert!(
            output.stderr.contains("REFUSED [gc/cannot-assess]"),
            "{}",
            output.stderr
        );
        assert!(
            output.stderr.contains("PRE-RESCUE.json"),
            "{}",
            output.stderr
        );
        assert_eq!(listing(&heads), before);
        assert!(!project.store.join("gc").exists());
    }
}

#[cfg(any(target_os = "macos", windows))]
#[test]
fn current_head_alias_cannot_be_erased_by_closing_its_rescue() {
    let project = Project::new("gc-alias-current");
    project.configure_rescues();
    project.rescue("pre-current", false);
    let heads = project.store.join("heads");
    let alias = heads.join("PRE-CURRENT.json");
    let current = project.store.join("current-head.json");
    let mut data = read_json(&current).into_object().unwrap();
    data.set("name", JsonValue::from("PRE-CURRENT"));
    fs::write(current, canonical_bytes(&JsonValue::Object(data)).unwrap()).unwrap();

    if alias.exists() {
        let before = listing(&heads);
        let output = macos_support::ckpt(
            &project.tree,
            &["gc", "--yes", "--store", project.store.to_str().unwrap()],
        );
        assert_eq!(output.code, 1, "{}", output.stderr);
        assert!(
            output.stderr.contains("different spelling"),
            "{}",
            output.stderr
        );
        assert_eq!(listing(&heads), before);
        assert!(!project.store.join("gc").exists());
    } else {
        project.gc(&["--yes"]);
        assert!(!heads.join("pre-current.json").exists());
    }
}

#[cfg(target_os = "macos")]
fn attach_exfat(project: &Project, mount: &Path) -> macos_support::Attached {
    use macos_support::{hdiutil, Attached};

    let image = project.scratch.0.join("exfat.dmg");
    let image = image.to_str().unwrap();
    hdiutil(&[
        "create", "-size", "64m", "-layout", "NONE", "-fs", "ExFAT", "-volname", "CKPTGC", image,
    ]);
    hdiutil(&[
        "attach",
        "-nobrowse",
        "-mountpoint",
        mount.to_str().unwrap(),
        image,
    ]);
    Attached(mount.to_path_buf())
}

#[cfg(target_os = "macos")]
fn image_tests_enabled(test: &str) -> bool {
    if std::env::var_os("CKPT_TEST_HDIUTIL").is_some_and(|value| value == "1") {
        return true;
    }
    println!("SKIPPED {test}: set CKPT_TEST_HDIUTIL=1 to let it attach a disk image");
    false
}

#[cfg(target_os = "macos")]
#[test]
fn gc_reads_exfat_but_refuses_to_write_it() {
    if !image_tests_enabled("gc_reads_exfat_but_refuses_to_write_it") {
        return;
    }
    let _images = macos_support::one_image_test_at_a_time();
    let project = Project::new("gc-exfat-store");
    let _pack = project.pack();
    let mountpoint = project.scratch.0.join("volume");
    fs::create_dir(&mountpoint).unwrap();
    let mount = attach_exfat(&project, &mountpoint);
    let store = mount.0.join("store");
    let copy = Command::new("cp")
        .arg("-RX")
        .arg(&project.store)
        .arg(&store)
        .output()
        .unwrap();
    assert!(copy.status.success(), "{copy:?}");
    assert_eq!(listing(&store), listing(&project.store));

    let before = listing(&store);
    let store_text = store.to_str().unwrap();
    let preview = ok(
        &project.tree,
        &["gc", "--dry-run", "--json", "--store", store_text],
    );
    let preview = parse_json(&preview.stdout).unwrap();
    assert_eq!(field(&preview, "collectable").as_array().unwrap().len(), 1);
    let collect = macos_support::ckpt(
        &project.tree,
        &["gc", "--yes", "--json", "--store", store_text],
    );
    assert_eq!(collect.code, 1, "{}{}", collect.stdout, collect.stderr);
    let refusal = parse_json(&collect.stdout).unwrap();
    assert_eq!(
        field(&refusal, "code").as_str(),
        Some("store/unsupported-filesystem")
    );
    assert_eq!(
        field(field(&refusal, "details"), "filesystem").as_str(),
        Some("exfat")
    );
    assert_eq!(listing(&store), before);
}

#[cfg(target_os = "macos")]
#[test]
fn gc_refuses_a_mount_inside_the_store() {
    if !image_tests_enabled("gc_refuses_a_mount_inside_the_store") {
        return;
    }
    let _images = macos_support::one_image_test_at_a_time();
    let project = Project::new("gc-nested-mount");
    let loose = project.loose();
    let path = project.store.join("gc");
    fs::create_dir_all(&path).unwrap();
    let mounted = attach_exfat(&project, &path);
    let sentinel = mounted.0.join("sentinel");
    fs::write(&sentinel, b"outside the store").unwrap();
    let before = listing(&mounted.0);

    let output = macos_support::ckpt(
        &project.tree,
        &["gc", "--yes", "--store", project.store.to_str().unwrap()],
    );
    assert_eq!(output.code, 1, "{}", output.stderr);
    assert!(
        output.stderr.contains("REFUSED [fs/mount-boundary]"),
        "{}",
        output.stderr
    );
    assert_eq!(listing(&mounted.0), before);
    assert!(loose.is_file());
}
