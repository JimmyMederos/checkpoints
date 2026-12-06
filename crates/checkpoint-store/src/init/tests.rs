#![cfg(test)]

use super::*;
use crate::record::{MintArgs, RecordWriter};
use checkpoint_format::config::stamp_config;
use checkpoint_format::{canonical_bytes, hash_canonical, omit};
use checkpoint_fs::{ContentExpectation, PublishOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-store-init-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        TempRoot(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn store_json_bytes(&self) -> Vec<u8> {
        std::fs::read(self.0.join(STORE_FILE)).unwrap()
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const FIXED_MS: u64 = 1_787_000_000_000; // 2026-08-17T20:53:20.000Z

fn init_at(root: &Path) -> InitOutcome {
    init_store(root, "proj", "root", || FIXED_MS).unwrap()
}

/// Double init is idempotent AND byte-stable: the second open rewrites
/// nothing, so both reads see identical store.json bytes.
#[test]
fn double_init_returns_the_same_config_bytes() {
    let root = TempRoot::new("double");
    let first = init_at(root.path());
    assert!(first.created);
    let after_first = root.store_json_bytes();

    let second = init_at(root.path());
    assert!(!second.created);
    assert_eq!(root.store_json_bytes(), after_first);
    assert_eq!(second.store.project_id(), Some("proj"));
    assert_eq!(second.store.root_id(), Some("root"));
}

#[cfg(unix)]
#[test]
fn init_rechecks_visible_ancestors_before_publishing_config() {
    use checkpoint_fs::{directory_sync_test::observe, HandleIdentity};
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;

    let base = TempRoot::new("parent-sync");
    std::fs::create_dir(base.path()).unwrap();
    let outer = base.path().join("outer");
    let inner = outer.join("inner");
    let store = inner.join("store");
    let config = store.join(STORE_FILE);
    let init = || init_store(&store, "proj", "root", || FIXED_MS);
    assert!(!outer.exists());
    let state = Arc::new(Mutex::new((true, Vec::new())));
    let _hook = {
        let state = Arc::clone(&state);
        let path = [
            base.path().to_path_buf(),
            outer.clone(),
            inner,
            store.clone(),
        ];
        let guard = store.join(crate::lock::GUARD_FILE);
        observe(move |dir| {
            for (index, path) in path.iter().enumerate() {
                let Ok(meta) = std::fs::metadata(path) else {
                    continue;
                };
                if dir
                    != (HandleIdentity {
                        device: meta.dev(),
                        inode: meta.ino(),
                    })
                {
                    continue;
                }
                let mut state = state.lock().unwrap();
                // Exclude the store-root fsync from creating the lock guard.
                if !guard.exists() {
                    state.1.push(index);
                }
                if index == 0 && state.0 {
                    return Err(std::io::Error::from_raw_os_error(5)); // EIO
                }
            }
            Ok(())
        })
    };

    assert_eq!(init().err().unwrap().code, "EIO");
    assert!(!config.exists());
    assert!(outer.is_dir(), "failed init leaves the newly created entry");
    let other_file = outer.join("other-file");
    std::fs::write(&other_file, b"from another writer").unwrap();
    for _ in 0..2 {
        assert_eq!(init().err().unwrap().code, "EIO");
        assert!(!config.exists());
    }
    assert_eq!(*state.lock().unwrap(), (true, vec![0, 0, 0]));

    *state.lock().unwrap() = (false, Vec::new());
    assert!(init().unwrap().created);
    assert_eq!(*state.lock().unwrap(), (false, vec![0, 1, 2, 3]));
    assert_eq!(std::fs::read(other_file).unwrap(), b"from another writer");

    state.lock().unwrap().0 = true;
    assert_eq!(init().err().unwrap().code, "EIO");
    state.lock().unwrap().0 = false;
    assert!(!init().unwrap().created);
}

#[cfg(unix)]
#[test]
fn init_retries_the_store_root_barrier_for_a_visible_config() {
    use checkpoint_fs::{directory_sync_test::observe, HandleIdentity, PlatformRootedDir};
    use std::os::unix::fs::MetadataExt;
    use std::sync::Arc;

    let base = TempRoot::new("config-sync");
    std::fs::create_dir(base.path()).unwrap();
    let store = base.path().join("store");
    let config = store.join(STORE_FILE);
    let init = || init_store(&store, "proj", "root", || FIXED_MS);
    let attempts = Arc::new(AtomicU64::new(0));
    let hook = {
        let attempts = Arc::clone(&attempts);
        let store = store.clone();
        let config = config.clone();
        observe(move |dir| {
            if config.is_file() {
                let meta = std::fs::metadata(&store).unwrap();
                let root = HandleIdentity {
                    device: meta.dev(),
                    inode: meta.ino(),
                };
                if dir == root {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    return Err(std::io::Error::from_raw_os_error(5)); // EIO
                }
            }
            Ok(())
        })
    };

    assert_eq!(init().err().unwrap().code, "EIO");
    let bytes = std::fs::read(&config).unwrap();
    let first_attempts = attempts.load(Ordering::SeqCst);
    assert!(first_attempts > 0);
    assert_eq!(init().err().unwrap().code, "EIO");
    assert_eq!(attempts.load(Ordering::SeqCst), first_attempts + 1);
    drop(hook);

    let parent_id = PlatformRootedDir::open(base.path()).unwrap().identity();
    let hook = observe(move |dir| {
        if dir == parent_id {
            return Err(std::io::Error::from_raw_os_error(5));
        }
        Ok(())
    });
    assert_eq!(init().err().unwrap().code, "EIO");
    drop(hook);

    assert!(!init().unwrap().created);
    assert_eq!(std::fs::read(&config).unwrap(), bytes);
}

#[cfg(unix)]
#[test]
fn init_syncs_config_published_after_the_initial_barriers() {
    use checkpoint_fs::{directory_sync_test::observe, PlatformRootedDir};
    use std::io::Write;
    use std::sync::Arc;

    struct PublishConfig<'a> {
        root: &'a Path,
        bytes: &'a [u8],
    }

    impl InitAuthorityProbe for PublishConfig<'_> {
        fn on_layout_synced(&self) {
            // Model the other initializer at its rename, before it syncs
            // the destination directory.
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let staging = self.root.join("tmp/other-config");
                        let mut file = std::fs::File::create(&staging).unwrap();
                        file.write_all(self.bytes).unwrap();
                        file.sync_all().unwrap();
                        std::fs::rename(staging, self.root.join(STORE_FILE)).unwrap();
                    })
                    .join()
                    .unwrap();
            });
        }
    }

    for (project, fail_late_sync, error_code) in [
        ("proj", false, None),
        ("proj", true, Some("EIO")),
        ("foreign", false, Some("store/foreign-store")),
    ] {
        let base = TempRoot::new("publish-after-layout-sync");
        let store = base.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let parent_id = PlatformRootedDir::open(base.path()).unwrap().identity();
        let store_id = PlatformRootedDir::open(&store).unwrap().identity();
        let config = store.join(STORE_FILE);
        let syncs = Arc::new(Mutex::new(Vec::new()));
        let hook = {
            let config = config.clone();
            let syncs = Arc::clone(&syncs);
            observe(move |dir| {
                if dir == parent_id || dir == store_id {
                    let visible = config.is_file();
                    syncs.lock().unwrap().push((dir, visible));
                    if fail_late_sync && dir == store_id && visible {
                        return Err(std::io::Error::from_raw_os_error(5)); // EIO
                    }
                }
                Ok(())
            })
        };
        let stamped = stamp_config(&fresh_config(project, "root", FIXED_MS).unwrap()).unwrap();
        let bytes = canonical_bytes(&JsonValue::Object(stamped)).unwrap();
        let published = PublishConfig {
            root: &store,
            bytes: &bytes,
        };
        let result = init_store_with_probe(&store, "proj", "root", || FIXED_MS, &published);
        drop(hook);

        if let Some(code) = error_code {
            assert_eq!(result.err().unwrap().code, code);
        } else {
            let outcome = result.unwrap();
            assert!(!outcome.created);
            assert_eq!(outcome.store.project_id(), Some("proj"));
        }
        let mut expected = vec![(parent_id, false), (store_id, false)];
        if project == "proj" {
            expected.extend([(parent_id, true), (store_id, true)]);
        }
        assert_eq!(*syncs.lock().unwrap(), expected);
        assert_eq!(std::fs::read(config).unwrap(), bytes);
    }
}

#[cfg(unix)]
#[test]
fn deep_init_succeeds_with_a_64_descriptor_limit() {
    const TEST: &str = "init::tests::deep_init_succeeds_with_a_64_descriptor_limit";
    const CHILD_ROOT: &str = "CKPT_TEST_LOW_FD_INIT_ROOT";
    if let Some(path) = std::env::var_os(CHILD_ROOT) {
        let path = PathBuf::from(path);
        assert!(init_at(&path).created);
        assert!(!init_at(&path).created);
        return;
    }

    let base = TempRoot::new("low-fd");
    let deep = (0..96).fold(base.path().to_path_buf(), |path, _| path.join("d"));
    std::fs::create_dir_all(&deep).unwrap();
    let root = deep.join("store");
    let output = std::process::Command::new("sh")
        .args(["-c", "ulimit -n 64 && exec \"$0\" \"$@\""])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--test-threads", "4"])
        .env(CHILD_ROOT, &root)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "init probe failed: {}\n{}",
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(root.join(STORE_FILE).is_file());
}

/// Persisted-bytes claim: the config on disk is the canonical form of the
/// pinned field set, stamped with integrity over config − ["integrity"],
/// independently recomputed here.
#[test]
fn fresh_config_is_canonical_integrity_stamped_and_lane_shaped() {
    let root = TempRoot::new("bytes");
    init_at(root.path());
    let text = String::from_utf8(root.store_json_bytes()).unwrap();
    let parsed = checkpoint_format::parse_json(&text).unwrap();
    let object = parsed.as_object().unwrap();

    // Field set and pinned values.
    assert_eq!(object.get("schema_version"), Some(&JsonValue::from("2.0")));
    assert_eq!(
        object.get("record_schema_version"),
        Some(&JsonValue::from("1.0"))
    );
    assert_eq!(object.get("project_id"), Some(&JsonValue::from("proj")));
    assert_eq!(object.get("root_id"), Some(&JsonValue::from("root")));
    assert_eq!(
        object.get("created_at"),
        Some(&JsonValue::from(iso_ms_utc(FIXED_MS as i64)))
    );
    let kdf = object
        .get("settings")
        .and_then(JsonValue::as_object)
        .unwrap()
        .get("env_key_kdf")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(kdf.get("algorithm"), Some(&JsonValue::from("scrypt")));
    assert_eq!(kdf.get("N"), Some(&JsonValue::Int(DEFAULT_SCRYPT_N)));
    assert_eq!(kdf.get("r"), Some(&JsonValue::Int(8)));
    assert_eq!(kdf.get("p"), Some(&JsonValue::Int(1)));
    // b64(16 random bytes) is exactly 24 chars ending "==".
    let salt = kdf.get("salt").and_then(JsonValue::as_str).unwrap();
    assert_eq!(salt.len(), 24);
    assert!(salt.ends_with("=="));

    // lanes = the engine registry snapshot: env/files/state sorted, v1.
    let lanes = object.get("lanes").and_then(JsonValue::as_array).unwrap();
    let names: Vec<&str> = lanes
        .iter()
        .filter_map(|lane| lane.as_object())
        .filter_map(|lane| lane.get("name"))
        .filter_map(JsonValue::as_str)
        .collect();
    assert_eq!(names, ["env", "files", "state"]);
    let state = lanes
        .iter()
        .find(|lane| lane.as_object().unwrap().get("name") == Some(&JsonValue::from("state")))
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(state.get("codec_version"), Some(&JsonValue::Int(1)));
    let caps = state
        .get("capabilities")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(caps.get("restorable"), Some(&JsonValue::Bool(false)));
    assert_eq!(caps.get("report_only"), Some(&JsonValue::Bool(true)));
    assert_eq!(caps.get("scopes"), Some(&JsonValue::Array(Vec::new())));

    // Integrity independently recomputed over config − ["integrity"].
    let claimed = object.get("integrity").and_then(JsonValue::as_str).unwrap();
    let actual = hash_canonical(&JsonValue::Object(omit(object, &["integrity"]))).unwrap();
    assert_eq!(claimed, actual);

    // And the whole file is the canonical rendering (no extra whitespace,
    // keys sorted) — parse-and-re-serialize must be a fixed point.
    assert_eq!(canonicalize(&parsed).unwrap(), text);
}

/// Layout law: objects/, records/, heads/, tmp/ exist; quarantine/ does
/// not (it appears only after an actual quarantine).
#[test]
fn init_creates_four_dirs_and_not_quarantine() {
    let root = TempRoot::new("layout");
    init_at(root.path());
    for dir in ["objects", "records", "heads", "tmp"] {
        assert!(root.path().join(dir).is_dir(), "{dir} must exist");
    }
    assert!(
        !root.path().join("quarantine").exists(),
        "quarantine must not exist on a fresh store"
    );
}

/// Reopening a FOREIGN store (different project/root ids) refuses, like
/// loadConfig's ownership arm.
#[test]
fn foreign_store_refuses_on_reopen() {
    let root = TempRoot::new("foreign");
    init_at(root.path());
    let Err(err) = init_store(root.path(), "other", "root", || FIXED_MS) else {
        panic!("foreign store must refuse");
    };
    assert_eq!(err.code, "store/foreign-store");
}

/// Seeded helper: rewrite store.json WITHOUT env_key_kdf but with a valid
/// stamp — the "salt lost" shape the salt-refusal guards against.
fn drop_salt(root: &Path) {
    let text = String::from_utf8(std::fs::read(root.join(STORE_FILE)).unwrap()).unwrap();
    let mut object = checkpoint_format::parse_json(&text)
        .unwrap()
        .into_object()
        .unwrap();
    let mut settings = object
        .get("settings")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap();
    settings.remove("env_key_kdf");
    object.set("settings", JsonValue::Object(settings));
    let stamped = stamp_config(&object).unwrap();
    std::fs::write(
        root.join(STORE_FILE),
        canonical_bytes(&JsonValue::Object(stamped)).unwrap(),
    )
    .unwrap();
}

/// Seed one record through the crate's own mint.
fn seed_record(root: &Path) {
    let publisher = Publisher::open(root).unwrap();
    let writer = RecordWriter::new(&publisher);
    writer
        .mint(&MintArgs::new("proj", "root", "seed-ts"))
        .unwrap();
}

/// On an EMPTY store, a lost salt is repaired silently…
#[test]
fn lost_salt_repairs_when_no_records_exist() {
    let root = TempRoot::new("salt-repair");
    init_at(root.path());
    drop_salt(root.path());
    let outcome = init_at(root.path());
    assert!(outcome.created, "repair writes a new config");
    let text = String::from_utf8(root.store_json_bytes()).unwrap();
    let object = checkpoint_format::parse_json(&text)
        .unwrap()
        .into_object()
        .unwrap();
    assert!(object
        .get("settings")
        .and_then(JsonValue::as_object)
        .is_some_and(|s| s.contains_key("env_key_kdf")));
}

/// …but on a store WITH history, minting a new salt would make every
/// sealed value permanently unopenable — refuse loudly.
#[test]
fn lost_salt_refuses_once_records_exist() {
    let root = TempRoot::new("salt-refusal");
    init_at(root.path());
    seed_record(root.path());
    drop_salt(root.path());
    let Err(err) = init_store(root.path(), "proj", "root", || FIXED_MS) else {
        panic!("lost salt with history must refuse");
    };
    assert_eq!(err.code, "store/kdf-salt-missing");
    assert!(err.message.contains("permanently unopenable"));
    assert!(err.detail.contains_key("recover"));
}

/// On a store WITH history the unstamped config refuses rather than
/// laundering whatever an editor changed.
#[test]
fn unstamped_config_refuses_only_with_records() {
    let root = TempRoot::new("unstamped-empty");
    init_at(root.path());
    // Drop the integrity FIELD entirely (decode tolerates absence).
    let text = String::from_utf8(root.store_json_bytes()).unwrap();
    let mut object = checkpoint_format::parse_json(&text)
        .unwrap()
        .into_object()
        .unwrap();
    object.remove("integrity");
    std::fs::write(
        root.path().join(STORE_FILE),
        canonical_bytes(&JsonValue::Object(object)).unwrap(),
    )
    .unwrap();

    // Empty store: re-stamped honestly.
    let outcome = init_at(root.path());
    assert!(outcome.created);

    // Now with history: refuse.
    let root = TempRoot::new("unstamped-history");
    init_at(root.path());
    seed_record(root.path());
    let text = String::from_utf8(root.store_json_bytes()).unwrap();
    let mut object = checkpoint_format::parse_json(&text)
        .unwrap()
        .into_object()
        .unwrap();
    object.remove("integrity");
    std::fs::write(
        root.path().join(STORE_FILE),
        canonical_bytes(&JsonValue::Object(object)).unwrap(),
    )
    .unwrap();
    let Err(err) = init_store(root.path(), "proj", "root", || FIXED_MS) else {
        panic!("unstamped config with history must refuse");
    };
    assert_eq!(err.code, "store/config-unstamped");
    assert!(err.message.contains("has history"));
    assert!(err.detail.contains_key("recover"));
}

// -----------------------------------------------------------------------
// Ancestor acquisition + receipts.
// -----------------------------------------------------------------------

/// Deep nonexistent ancestor chains are still created — but THROUGH the
/// handle chain, one level at a time: every component on the parent path
/// is a REAL directory afterwards (never a link), and the store
/// bootstraps idempotently as before.
#[test]
fn deep_missing_ancestor_chain_is_created_through_handles() {
    let base = TempRoot::new("deep-chain");
    let store_root = base.path().join("a/b/c/store");

    let outcome = init_store(&store_root, "proj", "root", || FIXED_MS).unwrap();
    assert!(outcome.created);

    for prefix in ["a", "a/b", "a/b/c", "a/b/c/store"] {
        let path = base.path().join(prefix);
        let meta = std::fs::symlink_metadata(&path).expect(prefix);
        assert!(
            meta.is_dir(),
            "{prefix} must be a real directory (not a symlink)"
        );
    }
    for dir in ["objects", "records", "heads", "tmp"] {
        assert!(store_root.join(dir).is_dir(), "{dir} must exist");
    }

    // Idempotent reopen over the freshly built chain.
    let again = init_store(&store_root, "proj", "root", || FIXED_MS).unwrap();
    assert!(!again.created);
}

/// A symlink planted at ANY missing-component position of the parent
/// chain refuses typed (`store/parent-symlink`) and nothing is created
/// past it: the link target stays untouched, no sibling is born.
#[cfg(unix)]
#[test]
fn symlink_at_any_missing_ancestor_position_refuses_typed() {
    use std::os::unix::fs::symlink;

    const CHAIN: [&str; 3] = ["a", "b", "c"];
    for position in 0..CHAIN.len() {
        let base = TempRoot::new("sym-pos");
        std::fs::create_dir_all(base.path()).unwrap();

        // Real directories up to (not including) `position`.
        let mut seeded = base.path().to_path_buf();
        for component in &CHAIN[..position] {
            seeded = seeded.join(component);
            std::fs::create_dir_all(&seeded).unwrap();
        }
        // The hostile link at the missing position, pointing OUTSIDE.
        let outside = base.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("sentinel"), b"untouched").unwrap();
        symlink(&outside, seeded.join(CHAIN[position])).unwrap();

        let store_root = base.path().join("a/b/c/store");
        let Err(err) = init_store(&store_root, "proj", "root", || FIXED_MS) else {
            panic!("position {position}: symlinked ancestor must refuse");
        };
        assert_eq!(err.code, "store/parent-symlink", "{err} (at {position})");

        // The link target was never followed or populated.
        assert_eq!(
            std::fs::read(outside.join("sentinel")).unwrap(),
            b"untouched"
        );
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            1,
            "nothing may be created through the link"
        );
        // Nothing appeared beyond the linked name either.
        let around = base
            .path()
            .join(CHAIN[..position].iter().collect::<PathBuf>());
        if position > 0 {
            assert_eq!(
                std::fs::read_dir(around).unwrap().count(),
                1,
                "no sibling beyond the symlink at position {position}"
            );
        }
        assert!(!store_root.exists());
    }
}

/// An EXISTING non-directory on the parent path refuses with the fs
/// type vocabulary — it is never clobbered or bypassed.
#[test]
fn non_directory_existing_ancestor_refuses_type_mismatch() {
    let base = TempRoot::new("file-ancestor");
    std::fs::create_dir_all(base.path()).unwrap();
    std::fs::write(base.path().join("a"), b"i am not a directory").unwrap();

    let Err(err) = init_store(&base.path().join("a/b/store"), "proj", "root", || FIXED_MS) else {
        panic!("non-directory ancestor must refuse");
    };
    assert_eq!(err.code, "fs/type-mismatch", "{err}");
    assert_eq!(
        std::fs::read(base.path().join("a")).unwrap(),
        b"i am not a directory"
    );
}

/// An INTERMEDIATE ancestor swapped between creation steps (here:
/// deterministically at the established post-pin seam, the one window
/// acquisition cannot itself observe) refuses typed: the pinned
/// identity is the deepest chain component resolved THROUGH the created
/// handles, so renaming an intermediate away and planting a decoy chain
/// changes what the parent path resolves to. Nothing is written through
/// either path.
// Windows-target builds compile this unix-only race fixture but never
// run it (acquisition proof is cfg(unix)) — dead-code expected (review F6).
#[cfg_attr(windows, allow(dead_code))]
struct SwapAncestorRace {
    base: PathBuf,
}

impl InitAuthorityProbe for SwapAncestorRace {
    fn on_parent_pinned(&self, _parent: &Path) {
        let intermediate = self.base.join("a/b");
        std::fs::rename(&intermediate, self.base.join("b-away")).expect("swap rename");
        std::fs::create_dir_all(intermediate.join("c")).expect("plant decoy chain");
    }
}

#[cfg(unix)]
#[test]
fn intermediate_ancestor_swapped_between_steps_refuses_and_writes_nothing() {
    let base = TempRoot::new("anc-swap");
    let probe = SwapAncestorRace {
        base: base.path().to_path_buf(),
    };

    let Err(err) = init_store_with_probe(
        &base.path().join("a/b/c/store"),
        "proj",
        "root",
        || FIXED_MS,
        &probe,
    ) else {
        panic!("swapped intermediate ancestor must refuse");
    };
    assert_eq!(err.code, "store/parent-swapped", "{err}");

    // The decoy chain holds NOTHING: no layout leaked into it.
    assert!(
        std::fs::read_dir(base.path().join("a/b/c"))
            .unwrap()
            .next()
            .is_none(),
        "decoy chain must stay empty"
    );
    // The renamed-away tree holds nothing either.
    assert!(
        std::fs::read_dir(base.path().join("b-away/c"))
            .unwrap()
            .next()
            .is_none(),
        "renamed-away chain must stay empty"
    );
}

/// COMPLETENESS (store.json): with the exact option shape
/// `write_config` now carries (`expected_content` under the
/// `store-config` role), a final-name swap between the promotion rename
/// and the verification refuses typed — the bootstrap never earns a
/// receipt for attacker bytes at `store.json`.
#[test]
fn store_json_final_name_swapped_between_rename_and_verification_refuses() {
    use checkpoint_format::sha256_hex;
    use std::sync::Mutex;

    let base = TempRoot::new("config-swap");
    let store = base.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let publisher = Publisher::open(&store).unwrap();

    let bytes = br#"{"staged":"config-bytes"}"#;
    let expected_sha256 = sha256_hex(bytes);
    let final_path = store.join(STORE_FILE);

    let swap = Mutex::new(Some(final_path.clone()));
    let on_boundary = move |name: &str| {
        if name == "save:promoted" {
            let path = swap.lock().unwrap().take().expect("fired twice");
            std::fs::remove_file(&path).unwrap();
            std::fs::write(&path, b"attacker bytes").unwrap();
        }
    };
    let options = PublishOptions {
        fsync: true,
        on_boundary: Some(&on_boundary),
        on_pre_promote: None,
        expected_content: Some(ContentExpectation {
            sha256_hex: &expected_sha256,
            budget: ByteBudget::STORE_CONFIG,
        }),
    };

    let err = publisher
        .rooted()
        .stage_named_publication("tmp", "write-probe.tmp", bytes, options)
        .unwrap()
        .promote("", STORE_FILE, options)
        .unwrap_err();
    assert_eq!(err.code, "fs/promote-unverified", "{err}");
    match err.detail.get("reason") {
        Some(JsonValue::Str(reason)) => {
            assert!(
                matches!(reason.as_str(), "identity" | "content"),
                "{reason}"
            );
        }
        other => panic!("no machine-readable reason in {err}: {other:?}"),
    }
    assert_eq!(std::fs::read(&final_path).unwrap(), b"attacker bytes");
}

// -----------------------------------------------------------------------
// REV 3 blocker correction: lexical normalization of the store path.
// -----------------------------------------------------------------------

/// Serializes tests that change the PROCESS working directory —
/// `std::env::set_current_dir` is process-global, and the rest of the
/// suite runs on parallel threads (all using absolute temp paths, so
/// they are indifferent to cwd as long as it is restored).
static CWD_LOCK: Mutex<()> = Mutex::new(());

/// Scoped cwd switch: restores the previous directory on drop (so the
/// `TempRoot` cleanup can remove the tree we chdir'd into).
struct ChDir(PathBuf);

impl ChDir {
    fn new(path: &Path) -> Self {
        let old = std::env::current_dir().expect("read cwd");
        std::env::set_current_dir(path).expect("chdir");
        ChDir(old)
    }
}

impl Drop for ChDir {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.0).expect("restore cwd");
    }
}

/// The pure normalization function, for the shape tables below.
fn norm(path: &str) -> PathBuf {
    normalize_absolute_lexical(Path::new(path)).unwrap()
}

/// A store layout landed EXACTLY at the expected absolute location:
/// four working dirs plus a stamped store.json.
fn assert_store_at(dir: &Path) {
    assert!(dir.is_dir(), "{} must be a directory", dir.display());
    assert!(
        dir.join(STORE_FILE).is_file(),
        "config at {}",
        dir.display()
    );
    for sub in ["objects", "records", "heads", "tmp"] {
        assert!(dir.join(sub).is_dir(), "{sub} under {}", dir.display());
    }
}

/// "../store" from a cwd-relative position: the store must land at the
/// LEXICALLY NORMALIZED absolute location (`<base>/store`), and no
/// decoy sibling may be created inside the cwd itself.
#[test]
fn cwd_relative_parent_traversal_lands_at_normalized_location() {
    let _cwd = CWD_LOCK.lock().unwrap();
    let base = TempRoot::new("dotdot-cwd");
    std::fs::create_dir_all(base.path()).unwrap();
    let deep = base.path().join("deep");
    std::fs::create_dir(&deep).unwrap();

    let _guard = ChDir::new(&deep);
    let outcome = init_store(Path::new("../store"), "proj", "root", || FIXED_MS).unwrap();
    drop(_guard);
    assert!(outcome.created);

    assert_store_at(&base.path().join("store"));
    // No decoy: nothing named "store" inside the cwd.
    assert!(
        !deep.join("store").exists(),
        "the old bug placed the store INSIDE the traversal origin"
    );
}

/// "a/../store": the ParentDir component pops the pushed "a" instead of
/// being silently dropped — normalized to `<base>/store`, and NOTHING
/// is created at `<base>/a`.
#[test]
fn inner_dotdot_component_pops_the_pushed_normal() {
    let _cwd = CWD_LOCK.lock().unwrap();
    let base = TempRoot::new("dotdot-inner");
    std::fs::create_dir_all(base.path()).unwrap();

    let _guard = ChDir::new(base.path());
    let outcome = init_store(Path::new("a/../store"), "proj", "root", || FIXED_MS).unwrap();
    drop(_guard);
    assert!(outcome.created);

    assert_store_at(&base.path().join("store"));
    assert!(
        !base.path().join("a").exists(),
        "no intermediate 'a' may be born just to be traversed out of"
    );
}

/// "./store", ".//store", and repeated/trailing separators all collapse
/// to the same plain placement.
#[test]
fn curdir_and_redundant_separators_collapse() {
    let _cwd = CWD_LOCK.lock().unwrap();
    for (tag, requested) in [
        ("dot", "./store"),
        ("dotslashslash", ".//store"),
        ("multi-sep", "a//b///c/store"),
    ] {
        let base = TempRoot::new(tag);
        std::fs::create_dir_all(base.path()).unwrap();

        let _guard = ChDir::new(base.path());
        let outcome = init_store(Path::new(requested), "proj", "root", || FIXED_MS).unwrap();
        drop(_guard);
        assert!(outcome.created, "{requested}");

        let expected = match tag {
            "multi-sep" => base.path().join("a/b/c/store"),
            _ => base.path().join("store"),
        };
        assert_store_at(&expected);
    }
}

/// ".."-chains reaching past the filesystem root clamp AT THE ROOT
/// without error ("/.. == /"), per POSIX; Windows prefix roots behave
/// identically via pop()'s no-op-at-root semantics.
///
/// Unix spelling: `/` is a root there. On Windows `/..` is drive-relative
/// (it resolves against the current drive, `E:\`), so the Windows twin is
/// `normalization_shape_table_windows_prefix_rows` (`C:\..` clamps at `C:\`).
#[cfg(unix)]
#[test]
fn dotdot_chain_clamps_at_filesystem_root() {
    assert_eq!(norm("/.."), PathBuf::from("/"));
    assert_eq!(norm("/../.."), PathBuf::from("/"));
    assert_eq!(norm("/a/b/c/../../../.."), PathBuf::from("/"));
    // And one step short still lands one level deep.
    assert_eq!(norm("/a/b/c/../.."), PathBuf::from("/a"));
}

/// End-to-end: a long-but-not-root-clamping ".."-chain from a deep cwd
/// lands exactly where the arithmetic says, creating only the real
/// chain components through the handle walk.
#[test]
fn long_dotdot_chain_from_deep_cwd_lands_exactly() {
    let _cwd = CWD_LOCK.lock().unwrap();
    let base = TempRoot::new("dotdot-long");
    let deep = base.path().join("a/b/c/d");
    std::fs::create_dir_all(&deep).unwrap();

    // d → c → b → a, then "store".
    let _guard = ChDir::new(&deep);
    let outcome = init_store(Path::new("../../../../store"), "proj", "root", || FIXED_MS).unwrap();
    drop(_guard);
    assert!(outcome.created);
    assert_store_at(&base.path().join("store"));
    for prefix in ["a/b/c/d", "a"] {
        assert!(base.path().join(prefix).is_dir(), "{prefix} must remain");
    }
    // Nothing extra appeared anywhere along the walked chain: exactly
    // the traversed 'a' chain plus the store itself.
    let mut names: Vec<String> = std::fs::read_dir(base.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["a", "store"]);
}

/// A symlink sitting IN THE NORMALIZED parent chain refuses typed
/// (`store/parent-symlink`) and its target stays untouched.
#[cfg(unix)]
#[test]
fn symlink_in_normalized_parent_chain_refuses_typed() {
    use std::os::unix::fs::symlink;

    let base = TempRoot::new("sym-norm-chain");
    let parent = base.path().join("real");
    std::fs::create_dir_all(&parent).unwrap();
    let outside = base.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join(".sentinel"), b"untouched").unwrap();
    symlink(&outside, parent.join("link")).unwrap();

    let Err(err) = init_store(&parent.join("link/store"), "proj", "root", || FIXED_MS) else {
        panic!("symlink in the parent chain must refuse");
    };
    assert_eq!(err.code, "store/parent-symlink", "{err}");
    // The link target was never followed or populated.
    assert_eq!(
        std::fs::read(outside.join(".sentinel")).unwrap(),
        b"untouched"
    );
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    assert!(!parent.join("link/store.json").exists());
}

/// WHY LEXICAL IS CORRECT HERE: an UNNORMALIZED input whose `..`
/// cancels a symlinked component ("link/../store") normalizes the
/// link AWAY without ever resolving it — the store lands at
/// `<base>/store` and the link target stays untouched. Resolving
/// symlinks during normalization would have followed the link AND
/// defeated the typed refusal that protects every remaining link.
#[cfg(unix)]
#[test]
fn lexical_normalization_never_resolves_cancelled_symlinks() {
    use std::os::unix::fs::symlink;

    let _cwd = CWD_LOCK.lock().unwrap();
    let base = TempRoot::new("sym-cancelled");
    std::fs::create_dir_all(base.path()).unwrap();
    let target = base.path().join("target");
    std::fs::create_dir(&target).unwrap();
    symlink(&target, base.path().join("link")).unwrap();
    std::fs::write(target.join(".sentinel"), b"untouched").unwrap();

    let _guard = ChDir::new(base.path());
    let outcome = init_store(Path::new("link/../store"), "proj", "root", || FIXED_MS).unwrap();
    drop(_guard);
    assert!(outcome.created);
    assert_store_at(&base.path().join("store"));
    // The link's target saw NO traffic through the cancellation.
    assert_eq!(
        std::fs::read(target.join(".sentinel")).unwrap(),
        b"untouched"
    );
    assert_eq!(std::fs::read_dir(&target).unwrap().count(), 1);
}

/// Pure-function table, PORTABLE rows (POSIX shapes; asserted here on
/// Linux and anywhere with Unix path semantics).
#[cfg(unix)]
#[test]
fn normalization_shape_table_portable_rows() {
    assert_eq!(norm("/a/b/../c"), PathBuf::from("/a/c"));
    assert_eq!(norm("/a/../.."), PathBuf::from("/"));
    assert_eq!(norm("/."), PathBuf::from("/"));
    assert_eq!(norm("/a/."), PathBuf::from("/a"));
    assert_eq!(norm("/a//b///c"), PathBuf::from("/a/b/c"));
    assert_eq!(norm("//a//b"), PathBuf::from("/a/b")); // POSIX leaves "//" special; Rust components do not
    assert_eq!(norm("/a/b/./../c/./d"), PathBuf::from("/a/c/d"));

    // Relative rows depend on the cwd — pinned under the lock, and
    // compared against the OBSERVED cwd (current_dir is canonical, so
    // this stays honest even when $TMPDIR contains a symlink).
    let _cwd = CWD_LOCK.lock().unwrap();
    let base = TempRoot::new("norm-table");
    std::fs::create_dir_all(base.path()).unwrap();
    let guard = ChDir::new(base.path());
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(norm("a/../b"), cwd.join("b"));
    assert_eq!(norm("."), cwd);
    assert_eq!(norm(".."), cwd.parent().unwrap());
    assert_eq!(norm("a/./b//c/"), cwd.join("a/b/c"));
    drop(guard);
}

/// Pure-function table, UNPORTABLE-ON-LINUX rows (Windows prefix
/// shapes): DOCUMENTED here, ASSERTED only under cfg(windows).
///
/// | input                          | expected output              |
/// |--------------------------------|------------------------------|
/// | `C:\a\..\b`                    | `C:\b`                       |
/// | `C:\..`                        | `C:\` (clamps at drive root) |
/// | `C:\`                          | `C:\`                        |
/// | `\\?\C:\a\..\`                 | `\\?\C:\`                    |
/// | `\\?\UNC\srv\share\a\..\b`     | `\\?\UNC\srv\share\b`        |
/// | `C:a\..\b`                     | `C:b` (drive-relative kept)  |
#[cfg(windows)]
#[test]
fn normalization_shape_table_windows_prefix_rows() {
    assert_eq!(norm(r"C:\a\..\b"), PathBuf::from(r"C:\b"));
    assert_eq!(norm(r"C:\.."), PathBuf::from(r"C:\"));
    assert_eq!(norm(r"C:\"), PathBuf::from(r"C:\"));
    assert_eq!(norm(r"\\?\C:\a\..\"), PathBuf::from(r"\\?\C:\"));
    assert_eq!(
        norm(r"\\?\UNC\srv\share\a\..\b"),
        PathBuf::from(r"\\?\UNC\srv\share\b")
    );
    assert_eq!(
        norm(r"\\?\UNC\srv\share\.."),
        PathBuf::from(r"\\?\UNC\srv\share\")
    );
}

/// Relative WINDOWS inputs with a drive prefix are an honestly
/// unportable edge: push() semantics replace the process cwd, so such
/// inputs stay DRIVE-relative lexically. Documented, not asserted off
/// Windows.
#[cfg(windows)]
#[test]
fn windows_drive_relative_inputs_stay_drive_relative() {
    assert_eq!(norm(r"C:a\..\b"), PathBuf::from(r"C:b"));
}
