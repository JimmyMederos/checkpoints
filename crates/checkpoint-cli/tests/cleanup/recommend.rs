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

#[test]
fn device_and_exact_subset_bind_approval_to_the_reviewed_actions() {
    let w = World::new();
    if !can_inspect(&w) {
        return;
    }
    let file = artifact(&w);
    let clean = w.base.join("excluded from selection");
    git(
        &w.main,
        &["worktree", "add", "-q", "--detach", clean.to_str().unwrap()],
    );
    fs::create_dir(w.main.join("--volume")).unwrap();
    let drive = w.main.to_str().unwrap();
    let before = snapshot(&w.base);
    let proposal = w.run(
        &["cleanup", "recommend", "--idle", "0s", "--drive", drive],
        &[0],
    );
    let rows = array(&proposal, "actions");
    assert_eq!(rows.len(), 2);
    assert_eq!(text(&rows[0], &["action"]), "archive_output");
    let id = text(&rows[0], &["selection"]);
    assert_eq!(
        get(
            &array(&proposal, "filesystems")[0],
            &["archive_write_bytes"]
        ),
        &Value::Null
    );
    let subset = [
        "cleanup",
        "recommend",
        "--idle",
        "0s",
        "--drive=--volume",
        "--only",
        id,
        "--estimate",
    ];
    let narrowed = w.run(&subset, &[0]);
    assert_eq!(array(&narrowed, "actions").len(), 1);
    let volume = &array(&narrowed, "filesystems")[0];
    assert_eq!(text(&narrowed, &["scope", "only"]), id);
    assert_eq!(
        get(&narrowed, &["scope", "source_device"]),
        get(volume, &["device"])
    );
    assert!(argv(&narrowed, "apply_argv").contains(&"--drive=--volume"));
    assert!(int(volume, &["estimated_net_now_bytes"]) > 1 << 20);
    assert_eq!(
        int(volume, &["temporary_budget_bytes"]),
        int(volume, &["archive_write_bytes"])
    );
    assert_eq!(int(volume, &["after_purge_additional_bytes"]), 0);
    assert_eq!(snapshot(&w.base), before);
    let apply = argv(&narrowed, "apply_argv");
    // Omitting the scope cannot extend approval to all eligible actions.
    let mut wider = argv(&proposal, "apply_argv");
    let token = wider.iter().position(|x| *x == "--pick").unwrap() + 1;
    wider[token] = text(&narrowed, &["pick"]);
    assert_eq!(
        text(&w.run(&wider[1..], &[1]), &["code"]),
        "cleanup/changed"
    );
    assert!(clean.is_dir() && file.exists());
    // Unrelated changes shouldn't invalidate this selection.
    fs::write(clean.join("draft"), "keep").unwrap();
    let outcome = w.run(&apply[1..], &[0]);
    assert_eq!(array(&outcome, "actions").len(), 1);
    assert_eq!(fs::read_to_string(clean.join("draft")).unwrap(), "keep");
    assert!(!file.exists());
    assert_eq!(
        text(&w.run(&apply[1..], &[1]), &["code"]),
        "cleanup/changed"
    );
}

#[test]
fn a_missing_repeated_or_stale_tree_never_falls_back_to_the_whole_proposal() {
    let w = World::new();
    let id = "tree-0123456789abcdef01234567";
    for invalid in ["bad", &format!("{id},{id}"), &format!("{id},")] {
        w.run(&["cleanup", "recommend", "--only", invalid], &[2]);
    }
    w.run(
        &["cleanup", "recommend", "--drive", ".", "--drive", "."],
        &[2],
    );
    w.run(&["cleanup", "recommend", "--only", id, "--only", id], &[2]);
    w.run(&["cleanup", "recommend", "--drive", "no-such-dir"], &[1]);
    w.run(&["cleanup", "plan", "--estimate"], &[2]);
    if !can_inspect(&w) {
        return;
    }
    let file = artifact(&w);
    let d = recommend(&w);
    let selected = text(&array(&d, "actions")[0], &["selection"]);
    let only = [
        "cleanup",
        "recommend",
        "--idle",
        "0s",
        "--only",
        selected,
        "--estimate",
    ];
    let reviewed = w.run(&only, &[0]);
    let mut data = fs::read(&file).unwrap();
    data[800] = 5;
    fs::write(&file, &data).unwrap();
    let stopped = w.run(&argv(&reviewed, "apply_argv")[1..], &[1]);
    assert_eq!(text(&stopped, &["code"]), "cleanup/changed");
    assert_eq!(fs::read(&file).unwrap(), data);
    w.pristine();
}

#[test]
fn incompressible_tree_is_identified_without_losing_other_priced_choices() {
    let w = World::new();
    if !can_inspect(&w) {
        return;
    }
    let good = artifact(&w);
    for tree in ["../clean", "../noise"] {
        git(&w.main, &["worktree", "add", "-q", "--detach", tree]);
    }
    let noise = w.base.join("noise/target");
    fs::create_dir(&noise).unwrap();
    fs::copy(
        w.tree.join("target/CACHEDIR.TAG"),
        noise.join("CACHEDIR.TAG"),
    )
    .unwrap();
    let mut bytes = fs::read(&good).unwrap();
    let mut seed = 43_u32;
    for byte in &mut bytes[20..] {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        *byte = seed as u8;
    }
    fs::write(noise.join("large.a"), bytes).unwrap();
    let before = snapshot(&w.base);
    let all = recommend(&w);
    assert_eq!(array(&all, "actions").len(), 3);
    let preview = w.run(
        &[
            "cleanup",
            "recommend",
            "--idle",
            "0s",
            "--drive",
            ".",
            "--estimate",
        ],
        &[0],
    );
    let kept = array(&preview, "actions");
    assert_eq!(kept.len(), 2);
    assert_eq!(text(&kept[0], &["action"]), "archive_output");
    assert_eq!(text(&kept[1], &["action"]), "quarantine");
    let skipped = array(&preview, "estimate_exclusions");
    assert_eq!(skipped.len(), 1);
    assert_eq!(text(&skipped[0], &["reason"]), "insufficient_compression");
    assert_eq!(
        Path::new(text(&skipped[0], &["path"])),
        w.base.join("noise")
    );
    let id = text(&skipped[0], &["selection"]);
    let refused = w.run(
        &[
            "cleanup",
            "recommend",
            "--idle",
            "0s",
            "--estimate",
            "--only",
            id,
        ],
        &[1],
    );
    assert_eq!(text(&refused, &["code"]), "cleanup/estimate");
    assert_eq!(snapshot(&w.base), before);
    w.run(&argv(&preview, "apply_argv")[1..], &[0]);
    assert!(noise.join("large.a").exists());
    assert!(!good.exists() && !w.base.join("clean").exists());
}

#[test]
fn a_changed_sharing_cost_invalidates_json_and_terminal_approvals() {
    let w = World::new();
    if !can_inspect(&w) {
        return;
    }
    w.run(&["init"], &[0]);
    // Make a real project head that lacks one of the selected tree's blobs.
    fs::write(w.main.join("tracked"), "different\n").unwrap();
    w.run(&["save", "--files"], &[0]);
    fs::write(w.main.join("tracked"), "base\n").unwrap();
    let all = recommend(&w);
    let id = text(&array(&all, "actions")[0], &["selection"]);
    let args = [
        "cleanup",
        "recommend",
        "--idle",
        "0s",
        "--drive",
        ".",
        "--estimate",
        "--only",
        id,
    ];
    let initial = w.run(&args, &[0]);
    let cost = |doc: &Value| int(&array(doc, "filesystems")[0], &["incremental_rescue_bytes"]);
    assert!(cost(&initial) > 0);
    // Publish that blob while the terminal waits. The changed price is the
    // only change in the proposal. Both forms of confirmation must stop.
    let script = r#"
import os, pty, select, subprocess, sys
master, slave = pty.openpty()
with subprocess.Popen([*sys.argv[1:], '-i'], stdin=slave, stdout=slave, stderr=slave) as prompt:
    os.close(slave)
    try:
        buf = b''
        while b'anything else to cancel:' not in buf:
            assert select.select([master], [], [], 30)[0], buf
            buf += os.read(master, 8192)
        subprocess.run([sys.argv[1], 'save', '--files'], check=True, timeout=30)
        os.write(master, b'handoff yes\n')
        assert prompt.wait(timeout=30) == 1, buf
    finally:
        if prompt.poll() is None:
            prompt.kill()
        os.close(master)
"#;
    let run = Command::new("python3")
        .current_dir(&w.main)
        .env("HOME", &*w.base)
        .env("XDG_STATE_HOME", w.base.join("state"))
        .env_remove("CKPT_SUDO_SCAN")
        .args(["-I", "-c", script, BIN])
        .args(args)
        .output();
    match run {
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none() =>
        {
            w.run(&["save", "--files"], &[0]);
        }
        other => {
            let out = other.unwrap();
            assert!(out.status.success(), "{out:?}");
        }
    }
    let updated = w.run(&args, &[0]);
    assert_eq!(cost(&updated), 0);
    assert_eq!(array(&initial, "actions"), array(&updated, "actions"));
    assert_ne!(text(&initial, &["pick"]), text(&updated, &["pick"]));
    let stopped = w.run(&argv(&initial, "apply_argv")[1..], &[1]);
    assert_eq!(text(&stopped, &["code"]), "cleanup/changed");
    assert!(w.tree.join("tracked").exists());
}
