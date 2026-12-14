use super::*;

#[test]
fn aliased_store_path_cannot_bypass_the_held_control_walk() {
    use std::os::unix::fs::symlink;

    let mut restore = Restore::new();
    let alias = restore.scratch.0.join("alias");
    let outside = restore.scratch.0.join("outside");
    let store = restore.scratch.0.join("store");
    fs::create_dir(&outside).unwrap();
    symlink(&restore.scratch.0, &alias).unwrap();
    symlink(&outside, store.join("outer")).unwrap();
    restore.control_relative = "outer/restore";
    restore.control = alias.join("store").join(restore.control_relative);

    let wanted = plan(
        &[],
        vec![Write::File {
            path: "file".into(),
            digest: sha256_hex(BYTES),
            size: BYTES.len() as u64,
            mode: None,
        }],
    );
    let error = restore.run(&wanted, None).unwrap_err();
    assert_eq!(error.code, "restore/intent-inspect-failed", "{error}");
    assert!(error.message.contains("fs/type-mismatch"), "{error}");
    assert!(!outside.join("restore").exists());
    assert!(!restore.tree.join("file").exists());

    fs::remove_file(store.join("outer")).unwrap();
    let store_id = directory(&store);
    let (_hook, syncs) = observe_syncs(None);
    restore.run(&wanted, None).unwrap();
    assert_eq!(selected_syncs(&syncs, &[store_id]), [store_id]);
    restore.assert_complete();
}

#[test]
fn a_new_control_path_syncs_each_parent_before_writing_the_intent() {
    check_control_path_syncs(false);
}

#[test]
fn retry_syncs_the_store_after_an_earlier_nested_control_path_failure() {
    check_control_path_syncs(true);
}

fn check_control_path_syncs(retry: bool) {
    use std::os::unix::fs::MetadataExt;

    let mut restore = Restore::new();
    let store = restore.control.parent().unwrap().to_path_buf();
    let parents = [
        store.clone(),
        store.join("outer"),
        store.join("outer/inner"),
    ];
    restore.control_relative = "outer/inner/restore";
    restore.control = store.join(restore.control_relative);
    assert!(!parents[1].exists());
    let selected = restore.tree.join("file");
    let mut wanted = plan(
        &[],
        vec![Write::File {
            path: "file".into(),
            digest: sha256_hex(BYTES),
            size: BYTES.len() as u64,
            mode: None,
        }],
    );
    if retry {
        let store_id = directory(&store);
        let (_hook, syncs) = observe_syncs(Some(store_id));
        let error = restore.run(&wanted, None).unwrap_err();
        assert_eq!(error.code, "restore/intent-record-failed");
        assert!(error.message.contains("EIO"), "{error}");
        assert_eq!(selected_syncs(&syncs, &[store_id]), [store_id]);
        assert!(parents[1].is_dir());
        assert!(!parents[2].exists());
        assert!(!selected.exists());
        assert!(matches!(
            inspect_intent(&restore.control).unwrap(),
            RestoreInspection::None
        ));
    } else {
        wanted.store_root_real = Some(store);
    }
    let observations = Arc::new(Mutex::new(Vec::new()));
    let _hook = observe({
        let observations = Arc::clone(&observations);
        let intent_path = restore.control.join(RESTORE_INTENT_FILE);
        let selected = selected.clone();
        move |id| {
            for (index, path) in parents.iter().enumerate() {
                if fs::metadata(path)
                    .is_ok_and(|meta| id.device == meta.dev() && id.inode == u128::from(meta.ino()))
                {
                    observations.lock().unwrap().push((
                        index,
                        intent_path.exists(),
                        selected.exists(),
                    ));
                }
            }
            Ok(())
        }
    });

    restore.run(&wanted, None).unwrap();
    assert_eq!(
        *observations.lock().unwrap(),
        [(0, false, false), (1, false, false), (2, false, false)]
    );
    assert_eq!(fs::read(selected).unwrap(), BYTES);
    restore.assert_complete();
}

#[test]
fn failed_complete_sync_returns_success_with_one_typed_warning() {
    for verb in [checkpoint_reconcile::VERB_TAKE, VERB_RESTORE_FILES] {
        check_complete_sync_warning(verb);
    }
}

fn check_complete_sync_warning(verb: &str) {
    use checkpoint_format::late_warnings::{take_late_warnings, LateWarning};

    let restore = Restore::new();
    fs::create_dir(&restore.control).unwrap();
    let control_id = directory(&restore.control);
    let tree_id = directory(&restore.tree);
    let control = restore.control.clone();
    let barrier_seen = AtomicBool::new(false);
    let _hook = observe(move |dir| {
        if dir == tree_id || dir == control_id {
            let intent = inspect_intent(&control).unwrap();
            if dir == tree_id
                && matches!(intent, RestoreInspection::Incomplete(ref intent)
                if intent.lineage.as_ref().is_some_and(|lineage| lineage.durability_unconfirmed))
            {
                barrier_seen.store(true, Ordering::Relaxed);
            }
            if dir == control_id && matches!(intent, RestoreInspection::Complete(_)) {
                assert!(barrier_seen.load(Ordering::Relaxed));
                return Err(io::Error::from_raw_os_error(5)); // EIO
            }
        }
        Ok(())
    });
    let wanted = plan(
        &[],
        vec![Write::File {
            path: "file".into(),
            digest: sha256_hex(BYTES),
            size: BYTES.len() as u64,
            mode: None,
        }],
    );

    assert!(take_late_warnings().is_empty());
    let mut restore_target = target("main".into());
    restore_target.verb = verb.to_string();
    if verb == checkpoint_reconcile::VERB_TAKE {
        restore_target.scope = Some(vec!["file".into()]);
    }
    let context = RestoreContext {
        target: Some(restore_target),
        supersede: None,
    };
    let outcome = restore
        .run_as(&wanted, &context, &ScanRescue, false)
        .unwrap();
    assert_eq!(outcome.written, ["file"]);
    restore.assert_complete();
    assert_eq!(fs::read(restore.tree.join("file")).unwrap(), BYTES);
    let warnings = take_late_warnings();
    let [LateWarning::Typed(warning)] = warnings.as_slice() else {
        panic!("expected one typed warning, got {warnings:?}");
    };
    assert_eq!(warning.code, "restore/intent-not-durable");
    assert_eq!(warning.detail.get("cause"), Some(&JsonValue::from("EIO")));
    assert!(warning.message.contains("may not survive a crash"));
    let store = restore.control.parent().unwrap().to_str().unwrap();
    let recovery = format!(
        "ckpt {verb} --continue --store={} --yes",
        checkpoint_format::shell_quote(store)
    );
    assert_eq!(
        warning.detail.get("recover"),
        Some(&JsonValue::from(recovery.as_str()))
    );
    assert!(warning
        .message
        .contains(&format!("run `{recovery}` to finish it")));
}
