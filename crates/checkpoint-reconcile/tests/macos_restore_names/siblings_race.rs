use super::*;

#[test]
fn a_sibling_created_after_listing_refuses_the_write() {
    const ROOT: &str = "CKPT_APFS_SIBLING_LIST_RACE_ROOT";
    const SEAM: &str = "restore:apfs-siblings-listed";
    if let Some(root) = std::env::var_os(ROOT) {
        let fixture = Fixture::open(PathBuf::from(root));
        let plan = fixture.plan(vec![write("Widget")], &[]);
        let token = confirm_plan(
            &fixture.authority,
            &plan,
            None,
            DEFAULT_DELETE_THRESHOLDS,
            true,
        )
        .unwrap();
        let error = execute_restore(
            &fixture.authority,
            &plan,
            &ExecuteArgs::in_store(
                &fixture.store_root,
                "restore",
                fixture.store.join("restore"),
                false,
            ),
            Some(&token),
            Some(&fixture),
            Some(&fixture.blobs),
            None,
            DEFAULT_DELETE_THRESHOLDS,
        )
        .expect_err("the directory changed after its sibling list was read");
        assert_eq!(error.code, "restore/apfs-name-unproven", "{error}");
        return;
    }

    let fixture = Fixture::new("sibling-list-race");
    let target = fixture.tree.join("Widget");
    fs::write(&target, b"before").unwrap();
    let parent = fs::File::open(&fixture.tree).unwrap();
    let old_mtime = parent.metadata().unwrap().modified().unwrap();
    let signal = fixture.store.join("list-signal");
    let release = fixture.store.join("list-release");
    let stderr = fixture.store.join("list-stderr");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "siblings_race::a_sibling_created_after_listing_refuses_the_write",
            "--nocapture",
        ])
        .env(ROOT, &fixture.tree)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", SEAM)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stderr(Stdio::from(fs::File::create(&stderr).unwrap()))
        .spawn()
        .unwrap();

    wait_for_pause(&mut child, &signal, SEAM, &stderr);
    let sibling = fixture.tree.join("late");
    fs::write(&sibling, b"concurrent").unwrap();
    parent
        .set_times(fs::FileTimes::new().set_modified(old_mtime))
        .unwrap();
    assert_eq!(parent.metadata().unwrap().modified().unwrap(), old_mtime);
    fs::write(release, b"continue").unwrap();
    assert_restore_child_succeeded(&mut child, &stderr);
    assert_eq!(fs::read(target).unwrap(), b"before");
    assert_eq!(fs::read(sibling).unwrap(), b"concurrent");
}
