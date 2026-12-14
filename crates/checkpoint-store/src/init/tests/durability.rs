use super::*;

#[cfg(target_os = "macos")]
#[test]
fn init_probes_the_deepest_existing_directory_once_before_creating_anything() {
    use checkpoint_fs::{HandleIdentity, PlatformRootedDir};
    use std::cell::Cell;
    use std::{fs, io};

    struct FilesystemProbe {
        calls: Cell<u32>,
        expected: HandleIdentity,
        fail: bool,
    }

    impl InitAuthorityProbe for FilesystemProbe {
        fn filesystem_type(&self, directory: &PlatformRootedDir) -> io::Result<String> {
            assert_eq!(directory.identity(), self.expected);
            assert_eq!(self.calls.replace(1), 0, "only one admission probe");
            if self.fail {
                return Err(io::Error::from_raw_os_error(5));
            }
            directory.filesystem_type()
        }
    }

    let base = TempRoot::new("filesystem-admission");
    fs::create_dir(base.path()).unwrap();
    let parent = PlatformRootedDir::open(base.path()).unwrap();
    for suffix in ["store", "missing/ancestors/store"] {
        let root = base.path().join(suffix);
        let probe = FilesystemProbe {
            calls: Cell::new(0),
            expected: parent.identity(),
            fail: true,
        };
        let error = init_store_with_probe(&root, "proj", "root", || FIXED_MS, &probe)
            .err()
            .expect("failed probe must refuse");
        assert_eq!(probe.calls.get(), 1);
        assert_eq!(error.code, "store/unsupported-filesystem");
        assert_eq!(error.detail.get("filesystem"), Some(&JsonValue::Null));
        assert!(error.message.contains("Nothing was changed"));
        assert!(fs::read_dir(base.path()).unwrap().next().is_none());
    }

    let root = base.path().join("new/ancestors/store");
    let probe = FilesystemProbe {
        calls: Cell::new(0),
        expected: parent.identity(),
        fail: false,
    };
    assert!(
        init_store_with_probe(&root, "proj", "root", || FIXED_MS, &probe)
            .unwrap()
            .created
    );
    assert_eq!(probe.calls.get(), 1);
}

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
                        inode: u128::from(meta.ino()),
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
                    inode: u128::from(meta.ino()),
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

#[test]
fn deep_init_succeeds_with_a_64_descriptor_limit() {
    const TEST: &str = "init::tests::durability::deep_init_succeeds_with_a_64_descriptor_limit";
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
