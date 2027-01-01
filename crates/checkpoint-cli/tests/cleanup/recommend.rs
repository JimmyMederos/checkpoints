use super::*;
use std::os::unix::fs::PermissionsExt;

fn recommend(w: &World) -> Value {
    w.run(&["cleanup", "recommend", "--idle", "0s"], &[0, 3])
}

fn can_inspect(w: &World) -> bool {
    if reason(&w.only(), "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return false;
    }
    true
}

fn artifact(w: &World) -> PathBuf {
    let target = w.tree.join("target");
    let file = target.join("deps/a/lib.a");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        target.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    let mut contents = vec![3; 2 << 20];
    contents[..8].copy_from_slice(b"!<arch>\n");
    fs::write(&file, contents).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    file
}

#[test]
fn detected_artifacts_leave_no_partial_archive_when_a_later_member_fails() {
    let w = World::new();
    if !can_inspect(&w) {
        return;
    }
    let good = artifact(&w);
    let later = good.with_file_name("z.a");
    let mut data = fs::read(&good).unwrap();
    let mut seed = 43_u32;
    for byte in &mut data[20..] {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        *byte = seed as u8;
    }
    fs::write(&later, &data).unwrap();
    let preview = recommend(&w);
    let action = &array(&preview, "actions")[0];
    assert_eq!(array(action, "files").len(), 2);
    let dir = text(action, &["archive_directory"]);
    let before = snapshot(&w.tree);
    let failed = w.run(&argv(&preview, "apply_argv")[1..], &[1]);
    assert_eq!(
        text(&array(&failed, "actions")[0], &["code"]),
        "cleanup/archive"
    );
    assert_eq!(snapshot(&w.tree), before);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    let history = w.run(&["cleanup", "history"], &[0]);
    assert!(array(&array(&history, "projects")[0], "archives").is_empty());
}

#[test]
fn a_mixed_approval_rechecks_every_target_and_reports_storage_growth() {
    let w = World::new();
    if !can_inspect(&w) {
        return;
    }
    let clean = w.base.join("clean");
    git(
        &w.main,
        &["worktree", "add", "-q", "--detach", clean.to_str().unwrap()],
    );
    fs::write(w.tree.join("tracked"), "local work").unwrap();
    git(&w.tree, &["commit", "-qam", "mine"]);
    let file = artifact(&w);
    let original = fs::read(&file).unwrap();
    let index = w.main.join(".git/worktrees");
    let indices = || {
        fs::read_dir(&index)
            .unwrap()
            .map(|e| e.unwrap().path().join("index"))
            .filter(|p| p.exists())
            .map(|p| fs::read(p).unwrap())
            .collect::<Vec<_>>()
    };
    let before = indices();
    let kept = file.with_file_name("notes");
    fs::write(&kept, "hand written").unwrap();
    let both = recommend(&w);
    assert_eq!(array(&both, "actions").len(), 2, "{both:?}");
    let apply = argv(&both, "apply_argv");
    let no_owner: Vec<_> = apply[1..]
        .iter()
        .copied()
        .filter(|s| *s != "--handoff")
        .collect();
    assert_eq!(
        text(&w.run(&no_owner, &[1]), &["code"]),
        "cleanup/handoff-required"
    );
    let mut late = original.clone();
    late[512] = 0;
    fs::write(&file, &late).unwrap();
    assert_eq!(
        text(&w.run(&apply[1..], &[1]), &["code"]),
        "cleanup/changed"
    );
    assert!(clean.exists());
    assert_eq!(fs::read(&file).unwrap(), late);
    let current = recommend(&w);
    let applied = w.run(&argv(&current, "apply_argv")[1..], &[0]);
    assert_eq!(get(&applied, &["combined"]), &true.into());
    let store = &array(&applied, "stores")[0];
    assert_eq!(int(store, &["allocated_before"]), 0);
    assert_eq!(
        int(store, &["allocated_after"]),
        int(store, &["change_bytes"])
    );
    assert!(int(store, &["change_bytes"]) > 0);
    assert!(array(&applied, "filesystems")[0]
        .as_object()
        .unwrap()
        .contains_key("change_bytes"));
    assert!(!clean.exists());
    assert!(!file.exists());
    assert_eq!(fs::read_to_string(kept).unwrap(), "hand written");
    assert_eq!(
        fs::read_to_string(w.tree.join("tracked")).unwrap(),
        "local work"
    );
    for i in indices() {
        assert!(before.contains(&i));
    }
    let row = array(&applied, "actions")
        .iter()
        .find(|v| text(v, &["result"]) == "output_archived")
        .unwrap();
    assert_eq!(int(row, &["archive", "schema"]), 2);
    let recovery = argv(row, "recovery_argv");
    w.run(&recovery[1..], &[0]);
    let copy = w
        .main
        .join(recovery.last().unwrap())
        .join("target/deps/a/lib.a");
    assert_eq!(fs::read(&copy).unwrap(), late);
    assert_eq!(
        fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
        0o644
    );

    // Neither a damaged copy nor a changed receipt may publish a partial tree.
    let dir = Path::new(text(row, &["archive", "directory"]));
    let member = dir.join(text(&array(get(row, &["archive"]), "files")[0], &["gzip"]));
    let output = w.main.join("new-copy");
    let args = ["cleanup", "recover", dir.to_str().unwrap(), "new-copy"];
    let receipt = dir.join("manifest.json");
    let manifest = fs::read_to_string(&receipt).unwrap();
    fs::write(
        &receipt,
        manifest.replace("target/deps/a/lib.a", "../outside"),
    )
    .unwrap();
    w.run(&args, &[1]);
    assert!(!output.exists());
    fs::write(&receipt, manifest).unwrap();
    fs::write(&member, b"truncated").unwrap();
    w.run(&args, &[1]);
    assert!(!output.exists());
    assert_eq!(fs::read(&copy).unwrap(), late);
}

#[test]
fn a_detected_artifact_is_independent_of_unpushed_commits_but_staging_blocks_it() {
    let w = World::new();
    if !can_inspect(&w) {
        return;
    }
    let file = artifact(&w);
    git(&w.tree, &["commit", "--allow-empty", "-qm", "local"]);
    assert!(reason(&w.only(), "ws/unpushed-commits"));
    let trim = w.run(&["cleanup", "--idle", "0s", "--output-only"], &[0, 3]);
    assert!(get(&array(&trim, "worktrees")[0], &["selection"]).is_null());
    let p = archive_plan(&w);
    let row = &array(&p, "worktrees")[0];
    assert_eq!(text(row, &["verdict"]), "handoff_required");
    let args = argv(row, "apply_argv");
    let wrong: Vec<_> = args[1..]
        .iter()
        .map(|s| {
            if *s == "--archive-output" {
                "--output-only"
            } else {
                *s
            }
        })
        .collect();
    w.run(&wrong, &[1]);
    git(&w.tree, &["add", "-f", "target/deps/a/lib.a"]);
    let changed = archive_plan(&w);
    assert!(get(&array(&changed, "worktrees")[0], &["selection"]).is_null());
    w.run(&args[1..], &[1]);
    assert!(file.exists());
    w.pristine();
}

#[test]
fn never_recommend_raw_output_or_dirty_worktrees_or_guess_a_file_by_name() {
    let w = World::new();
    if !can_inspect(&w) {
        return;
    }
    let file = artifact(&w);
    let original = fs::read(&file).unwrap();
    fs::write(&file, vec![3; original.len()]).unwrap();
    assert!(array(&recommend(&w), "actions").is_empty());
    fs::write(&file, original).unwrap();
    let link = file.with_file_name("linked");
    fs::hard_link(&file, &link).unwrap();
    assert!(array(&recommend(&w), "actions").is_empty());
    fs::remove_file(link).unwrap();
    assert_eq!(array(&recommend(&w), "actions").len(), 1);
    fs::write(w.tree.join("my-draft"), "now dirty").unwrap();
    assert!(array(&recommend(&w), "actions").is_empty());
    assert!(file.exists());
    w.pristine();
}

#[test]
fn malformed_recommendation_ids_fail_before_project_discovery() {
    let w = World::new();
    let before = snapshot(&w.base);
    for id in ["bad", &"z".repeat(64)] {
        let out = w.run(
            &[
                "cleanup",
                "recommend",
                "missing-project",
                "--pick",
                id,
                "--yes",
            ],
            &[2],
        );
        assert_eq!(text(&out, &["code"]), "cli/usage");
    }
    assert_eq!(snapshot(&w.base), before);
}

#[test]
fn budget_is_per_device_and_never_grants_permission() {
    let w = World::new();
    w.run(&["projects", "add", "."], &[0]);
    let before = snapshot(&w.base);
    for bad in ["0", "-1", "2GB", "999999999999999999999"] {
        w.run(&["cleanup", "space", "--budget", bad], &[2]);
    }
    w.run(&["cleanup", "recommend", "--yes"], &[2]);
    w.run(&["cleanup", "recommend", "--output-only"], &[2]);
    w.run(&["cleanup", "recommend", "--budget", "1"], &[2]);
    let read = |raw| w.run(&["cleanup", "space", "--budget", raw], &[0, 3]);
    let over = read("1");
    let vol = &array(&over, "filesystems")[0];
    assert_eq!(text(vol, &["budget", "status"]), "over");
    assert_eq!(
        int(vol, &["allocated_bytes"]) - 1,
        int(vol, &["budget", "measured_over_bytes"])
    );
    let large = read("1000000000");
    assert_eq!(
        text(&array(&large, "filesystems")[0], &["budget", "status"]),
        if get(&large, &["incomplete"]) == &true.into() {
            "unknown"
        } else {
            "within"
        }
    );
    assert_eq!(snapshot(&w.base), before);
}

#[test]
fn a_managed_checkout_keeps_its_local_commits_when_archiving() {
    let w = World::new();
    if !can_inspect(&w) {
        return;
    }
    w.run(&["protect"], &[0]);
    w.run(&["ws", "adopt", w.tree.to_str().unwrap()], &[0]);
    git(&w.tree, &["commit", "--allow-empty", "-qm", "local"]);
    let file = artifact(&w);
    // Adding a detected root changes the saved exclusion policy. The
    // unpushed exception must never override this independent blocker.
    assert!(reason(
        &array(&archive_plan(&w), "worktrees")[0],
        "ws/policy-changed"
    ));
    assert!(array(&recommend(&w), "actions").is_empty());
    let id = text(&w.only(), &["workspace_id"]).to_owned();
    w.run(&["ws", "save", &id], &[0]);
    let before = w.only();
    assert!(reason(&before, "ws/unpushed-commits"));
    let plan = recommend(&w);
    assert_eq!(array(&plan, "actions").len(), 1, "{:?}", archive_plan(&w));
    let applied = w.run(&argv(&plan, "apply_argv")[1..], &[0]);
    assert_eq!(
        text(&array(&applied, "actions")[0], &["result"]),
        "output_archived"
    );
    assert!(!file.exists());
    let after = w.only();
    assert_eq!(text(&after, &["head"]), text(&before, &["head"]));
    assert_eq!(
        text(&after, &["workspace_id"]),
        text(&before, &["workspace_id"])
    );
    assert!(reason(&after, "ws/unpushed-commits"));
}
