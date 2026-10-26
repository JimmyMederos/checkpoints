//! Linux subprocess controls for scoped mutation-lock retention.
use super::*;

// These controls exercise the real public mutators in other OS processes.
// The helper alone is ignored; its parents launch it by exact test name.
#[test]
#[ignore]
fn retained_scope_subprocess() {
    let root = PathBuf::from(std::env::var_os("CKPT_RETENTION_CONTROL_ROOT").unwrap());
    let mode = std::env::var("CKPT_RETENTION_CONTROL_MODE").unwrap();
    let publisher = Publisher::open(&root).unwrap();
    // Open was already qualified by the parent. Construct this module-private
    // handle so the contender reaches its named mutator, not `open`'s lock.
    let pins = BrokerPins {
        publisher: &publisher,
        instance_id: "instance".into(),
    };
    let config = read_config(&root, publisher.rooted()).unwrap();
    let registry = load(publisher.rooted(), &config, Some("instance")).unwrap();
    let receipt = registry
        .operations
        .iter()
        .find(|op| op.id == "operation")
        .unwrap()
        .receipt();
    let id = std::env::var("CKPT_RETENTION_CONTROL_ID").unwrap();
    if mode == "holder" {
        let receipt = pins.snapshot("operation").unwrap();
        pins.with_retained_membership(&receipt, |retained| -> Result<(), CheckpointError> {
            retained.check()?;
            std::fs::write(
                std::env::var_os("CKPT_RETENTION_CONTROL_READY").unwrap(),
                b"held",
            )
            .unwrap();
            // Parent kills this process while the actual store lock is held.
            std::thread::sleep(std::time::Duration::from_secs(30));
            panic!("parent did not kill holder before the control deadline");
        })
        .unwrap();
        return;
    }
    if mode == "profile" {
        let receipt = pins.snapshot("operation").unwrap();
        checkpoint_fs::profile::enable();
        pins.with_retained_membership(&receipt, |retained| {
            retained.check()?;
            // Actual durable callback work must not inherit a pin/lock sync
            // context. An outer PinLocked span around the callback breaks it.
            publisher.rooted().create_file_exclusive_durable(
                "retention-callback-probe",
                b"outside retention scopes",
            )?;
            Ok(())
        })
        .unwrap();
        let summary = checkpoint_fs::profile::summary().unwrap();
        assert_eq!(summary.get("complete"), Some(&JsonValue::Bool(true)));
        assert_eq!(summary.get("inconsistent"), Some(&JsonValue::Bool(false)));
        assert_eq!(summary.get("truncated"), Some(&JsonValue::Bool(false)));
        let rows = summary
            .get("metrics")
            .and_then(JsonValue::as_array)
            .unwrap();
        assert_eq!(rows.len(), 37);
        let count = |name: &str| {
            rows.iter()
                .find_map(|row| {
                    let row = row.as_object()?;
                    (row.get("name") == Some(&JsonValue::from(name)))
                        .then(|| row.get("count").and_then(JsonValue::as_int).unwrap())
                })
                .unwrap()
        };
        assert_eq!(count("pin_membership"), 4);
        assert_eq!(count("pin_locked"), 4);
        assert_eq!(count("lock_acquire_waiting"), 1);
        assert_eq!(count("lock_acquire"), 1);
        assert_eq!(count("lock_release"), 1);
        assert!(count("lock_file_sync") > 0);
        assert!(count("lock_directory_sync") > 0);
        assert_eq!(count("pin_file_sync"), 0);
        assert_eq!(count("pin_directory_sync"), 0);
        assert!(count("file_sync") > 0);
        assert!(count("directory_sync") > 0);
        return;
    }
    let error = match mode.as_str() {
        "gc" => garbage_collect(GcRequest {
            root,
            consented: true,
            project_id: Some("project".into()),
        })
        .unwrap_err(),
        "begin" => pins.begin("competitor", &[id]).unwrap_err(),
        "extend" => pins
            .extend("operation", receipt.generation, &[id])
            .unwrap_err(),
        "finish" => pins.finish("operation").unwrap_err(),
        _ => panic!("unknown retention control"),
    };
    assert_eq!(
        error.code, "lock/held",
        "contender must reach actual lock exclusion"
    );
}

struct RetentionChild(Option<std::process::Child>);

impl RetentionChild {
    fn spawn(root: &Path, mode: &str, id: &str, ready: &Path) -> Self {
        Self(Some(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "broker_pins::managed::tests::retention_cohort::retained_scope_subprocess",
                    "--nocapture",
                ])
                .env("CKPT_RETENTION_CONTROL_ROOT", root)
                .env("CKPT_RETENTION_CONTROL_MODE", mode)
                .env("CKPT_RETENTION_CONTROL_ID", id)
                .env("CKPT_RETENTION_CONTROL_READY", ready)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        ))
    }

    fn finish(mut self) -> std::process::Output {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while self.0.as_mut().unwrap().try_wait().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "retention contender exceeded deadline"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for RetentionChild {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn retained_cohort_profile_attributes_real_syncs_and_excludes_callback_work() {
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
    let (a, _) = record(&publisher, b"profile rescue");
    pins.begin("operation", std::slice::from_ref(&a)).unwrap();
    let output =
        RetentionChild::spawn(&fixture.root(), "profile", &a, &fixture.base.join("unused"))
            .finish();
    assert!(output.status.success(), "profile helper: {output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[test]
fn retained_cohort_excludes_actual_gc_begin_extend_and_release_then_admits_them() {
    for mode in ["gc", "begin", "extend", "finish"] {
        let fixture = Fixture::new();
        let publisher = fixture.publisher();
        let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
        let (a, blob) = record(&publisher, b"rescue retained across contender");
        let (b, _) = record(&publisher, b"prospective extension");
        let verified = pins.begin("operation", std::slice::from_ref(&a)).unwrap();
        terminal(&publisher, &verified, "removed");
        age_objects(&fixture.root());
        let before = std::fs::read(fixture.root().join(REGISTRY_FILE)).unwrap();
        pins.with_retained_membership(&verified, |retained| {
            retained.check()?;
            let output =
                RetentionChild::spawn(&fixture.root(), mode, &b, &fixture.base.join("unused"))
                    .finish();
            assert!(output.status.success(), "{mode}: {output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains("1 passed"),
                "exact helper must actually execute: {stdout}"
            );
            assert_eq!(
                std::fs::read(fixture.root().join(REGISTRY_FILE)).unwrap(),
                before
            );
            assert_eq!(
                std::fs::read(&blob).unwrap(),
                b"rescue retained across contender"
            );
            retained.check()
        })
        .unwrap();
        // The same operations must become usable after the scoped exclusion.
        match mode {
            "gc" => {
                fixture.gc(true).unwrap();
            }
            "begin" => {
                pins.begin("competitor", &[b]).unwrap();
            }
            "extend" => {
                assert_eq!(pins.extend("operation", 1, &[b]).unwrap().generation, 2);
            }
            "finish" => {
                pins.finish("operation").unwrap();
                fixture.gc(true).unwrap();
                assert!(!blob.exists(), "actual release permits later collection");
            }
            _ => unreachable!(),
        }
        if mode != "finish" {
            assert_eq!(
                std::fs::read(&blob).unwrap(),
                b"rescue retained across contender"
            );
        }
    }
}

#[test]
fn retained_cohort_dead_holder_is_reclaimed_without_losing_active_rescue() {
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
    let (a, blob) = record(&publisher, b"rescue survives holder death");
    let verified = pins.begin("operation", std::slice::from_ref(&a)).unwrap();
    age_objects(&fixture.root());
    let registry = std::fs::read(fixture.root().join(REGISTRY_FILE)).unwrap();
    let ready = fixture.base.join("holder-ready");
    let mut child = RetentionChild::spawn(&fixture.root(), "holder", &a, &ready);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready.exists() {
        assert!(
            child.0.as_mut().unwrap().try_wait().unwrap().is_none(),
            "holder exited before taking lock"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "holder readiness exceeded deadline"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(fixture.gc(true).unwrap_err().code, "lock/held");
    child.0.as_mut().unwrap().kill().unwrap();
    let output = child.finish();
    assert!(!output.status.success());
    assert!(
        fixture.root().join(crate::lock::LOCK_FILE).is_file(),
        "killed scope leaves conservative owner stamp"
    );
    fixture.gc(true).unwrap();
    assert_eq!(
        std::fs::read(fixture.root().join(REGISTRY_FILE)).unwrap(),
        registry
    );
    assert_eq!(
        std::fs::read(&blob).unwrap(),
        b"rescue survives holder death"
    );
    assert_eq!(pins.snapshot("operation").unwrap(), verified);
    assert!(!fixture.root().join(crate::lock::LOCK_FILE).exists());
}

#[test]
fn retained_cohort_requires_fresh_exact_authority_and_releases_after_refusal() {
    let fixture = Fixture::new();
    let publisher = fixture.publisher();
    let pins = BrokerPins::enable_fresh(&publisher, "instance").unwrap();
    let (a, _) = record(&publisher, b"first");
    let first = pins.begin("operation", &[a]).unwrap();
    let error = pins
        .with_retained_membership(&first, |_| {
            Err::<(), _>(pin_error("intentional cohort refusal"))
        })
        .unwrap_err();
    assert_eq!(error.message, "intentional cohort refusal");
    assert_eq!(pins.snapshot("operation").unwrap(), first);
    let (b, _) = record(&publisher, b"second");
    let second = pins.extend("operation", 1, &[b]).unwrap();
    let entered = std::cell::Cell::new(false);
    assert!(pins
        .with_retained_membership(&first, |_| {
            entered.set(true);
            Ok(())
        })
        .is_err());
    assert!(!entered.get(), "stale generation cannot enter the cohort");
    assert_eq!(pins.snapshot("operation").unwrap(), second);
    pins.with_retained_membership(&second, |retained| {
        let path = fixture.root().join(REGISTRY_FILE);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"{torn").unwrap();
        assert!(
            retained.check().is_err(),
            "every check rereads registry authority"
        );
        std::fs::write(&path, bytes).unwrap();
        retained.check()?;
        let config_path = fixture.root().join(STORE_FILE);
        let config_bytes = std::fs::read(&config_path).unwrap();
        let config = read_config(&fixture.root(), publisher.rooted())?;
        let stripped = checkpoint_format::omit(config.value(), &[CONFIG_KEY]);
        std::fs::write(
            &config_path,
            canonical_bytes(&JsonValue::Object(stamp_config(&stripped)?))?,
        )
        .unwrap();
        assert!(
            retained.check().is_err(),
            "every check rereads the enrolled config marker"
        );
        std::fs::write(&config_path, config_bytes).unwrap();
        retained.check()?;
        let moved = fixture.base.join("moved-store");
        std::fs::rename(fixture.root(), &moved).unwrap();
        std::fs::create_dir(fixture.root()).unwrap();
        assert!(
            retained.check().is_err(),
            "held root does not authorize a replacement path"
        );
        std::fs::remove_dir(fixture.root()).unwrap();
        std::fs::rename(moved, fixture.root()).unwrap();
        retained.check()
    })
    .unwrap();
    terminal(&publisher, &second, "removed");
    pins.finish("operation").unwrap();
    assert!(pins
        .with_retained_membership(&second, |_| {
            entered.set(true);
            Ok(())
        })
        .is_err());
    assert!(
        !entered.get(),
        "released generation cannot enter the cohort"
    );
}
