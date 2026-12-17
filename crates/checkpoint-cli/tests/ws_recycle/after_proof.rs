//! Changes made after the proof: kept, and the run stopped.

use super::*;

// ------------------------------------------------- written after the proof

/// A file written into the tree after it was proven, met right before the
/// first removal, stops the run and is kept; `--continue` saves it into the
/// rescue first, then finishes exactly; `ws restore` brings it back.
#[test]
fn a_file_written_after_the_proof_is_kept_and_stops_the_run() {
    if !sudo_ok("a_file_written_after_the_proof_is_kept_and_stops_the_run") {
        return;
    }
    let (w, c1, c2) = world("late");
    let ws = agent_day(&w, "agent-1", &c1);
    let pause = w.base.join("pause");
    fs::create_dir_all(&pause).unwrap();
    let signal = pause.join("signal");
    let release = pause.join("release");
    let mut command = w.ckpt_command(&[
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        &c2,
    ]);
    command
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env(
            "CHECKPOINT_PAUSE_AT",
            "ws-recycle:staged-before-last-checks",
        )
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = command.spawn().unwrap();
    let deadline = std::time::Instant::now() + LIMIT;
    while !signal.exists() {
        assert!(std::time::Instant::now() < deadline, "never paused");
        std::thread::sleep(Duration::from_millis(20));
    }
    // The previous agent writes once more.
    write(&ws, "notes/LATE.md", "written after the proof\n");
    fs::write(&release, "").unwrap();
    let output = child.wait_with_output().unwrap();
    let out = Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-changed-after-proof");
    assert_eq!(
        fs::read_to_string(ws.join("notes/LATE.md")).unwrap(),
        "written after the proof\n"
    );
    // --continue saves it first, then finishes.
    let doc = ok(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c2);
    let old = record_by_name(&w, "agent-1");
    let parts = get(&old, &["reclaim", "rescue_checkpoints"])
        .as_array()
        .unwrap()
        .len();
    assert_eq!(parts, 2, "the late file was saved as a second rescue part");
    let back = w.base.join("back");
    let id = text(&old, &["workspace_id"]).to_string();
    let out = ck(
        &w,
        &[
            "ws",
            "restore",
            &id,
            "--to",
            back.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join("notes/LATE.md")).unwrap(),
        "written after the proof\n"
    );
    assert_eq!(
        fs::read_to_string(back.join(".env")).unwrap(),
        "SECRET=hunter2\n"
    );
}

/// A tracked file the new commit keeps, edited after the proof, stops the
/// run too (its edit is kept), and `--continue` saves the edit first.
#[test]
fn a_kept_file_edited_after_the_proof_stops_the_run() {
    if !sudo_ok("a_kept_file_edited_after_the_proof_stops_the_run") {
        return;
    }
    let (w, c1, c2) = world("late-edit");
    let ws = agent_day(&w, "agent-1", &c1);
    let pause = w.base.join("pause");
    fs::create_dir_all(&pause).unwrap();
    let (signal, release) = (pause.join("signal"), pause.join("release"));
    let mut command = w.ckpt_command(&[
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        &c2,
    ]);
    command
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env(
            "CHECKPOINT_PAUSE_AT",
            "ws-recycle:staged-before-last-checks",
        )
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = command.spawn().unwrap();
    let deadline = std::time::Instant::now() + LIMIT;
    while !signal.exists() {
        assert!(std::time::Instant::now() < deadline, "never paused");
        std::thread::sleep(Duration::from_millis(20));
    }
    write(&ws, "keep/k30.txt", "an edit after the proof\n");
    fs::write(&release, "").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        fs::read_to_string(ws.join("keep/k30.txt")).unwrap(),
        "an edit after the proof\n"
    );
    let doc = ok(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c2);
    let back = w.base.join("back");
    let id = text(&record_by_name(&w, "agent-1"), &["workspace_id"]).to_string();
    let out = ck(
        &w,
        &[
            "ws",
            "restore",
            &id,
            "--to",
            back.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join("keep/k30.txt")).unwrap(),
        "an edit after the proof\n"
    );
}

/// Changes staged after the recycle looked live only in the index it is
/// about to replace: the run stops before git is switched, the index kept;
/// once they are unstaged (or committed), `--continue` finishes.
#[test]
fn changes_staged_after_the_look_stop_the_switch() {
    if !sudo_ok("changes_staged_after_the_look_stop_the_switch") {
        return;
    }
    let (w, c1, c2) = world("late-stage");
    let ws = agent_day(&w, "agent-1", &c1);
    let out = paused_recycle(&w, &c2, || {
        w.git(&ws, &["add", "keep/k07.txt", "-f"]);
        write(&ws, "keep/k07.txt", "staged edit\n");
        w.git(&ws, &["add", "keep/k07.txt"]);
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    // The staged change is seen right before the first removal, before the
    // clearing is recorded (review rounds 2 and 3): refused and undone, the
    // old workspace released and ready again, the index kept.
    assert_eq!(out.code_word(), "ws/recycle-staged");
    let staged = w.git(&ws, &["diff", "--cached", "--name-only"]);
    assert_eq!(staged.trim(), "keep/k07.txt", "the index was kept");
    assert_eq!(text(&record_by_name(&w, "agent-1"), &["state"]), "ready");
    w.git(&ws, &["commit", "-q", "-m", "the staged edit"]);
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c2);
}

/// A commit that tracks a path `.ckptignore` names cannot be written or
/// verified by a recycle: named, it refuses; picked, a fresh workspace.
#[test]
fn a_commit_tracking_an_ignored_path_is_not_recycled_into() {
    if !sudo_ok("a_commit_tracking_an_ignored_path_is_not_recycled_into") {
        return;
    }
    let (w, _, _) = world("tracked-ignored");
    let proj = w.proj();
    write(&proj, ".ckptignore", "target/\nnode_modules/\ndist/\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "ignore dist"]);
    let c1 = head(&w, "HEAD");
    let ws = agent_day(&w, "agent-1", &c1);
    let before = snapshot(&ws);
    let records = w.records().len();
    write(&proj, "dist/bundle.js", "tracked output\n");
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "dist"]);
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "a2",
            "--recycle-from",
            "agent-1",
            "--sudo-scan",
        ],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-path-conflict");
    assert_untouched(&w, &ws, &before, records);
}

#[test]
fn both_recycle_previews_leave_the_eligible_tree_git_and_store_untouched() {
    if !sudo_ok("both_recycle_previews_leave_the_eligible_tree_git_and_store_untouched") {
        return;
    }
    let (w, c1, c2) = world("dry");
    agent_day(&w, "agent-1", &c1);
    let before = dry_run_snapshot::snapshot(&w.base);
    for mode in [&["--recycle"][..], &["--recycle-from", "agent-1"]] {
        let args = [
            &[
                "ws",
                "new",
                "agent-2",
                "--rev",
                &c2,
                "--dry-run",
                "--sudo-scan",
            ][..],
            mode,
        ]
        .concat();
        let doc = ok(&w, &args);
        assert_eq!(text(&doc, &["action"]), "recycle");
        assert_eq!(text(&doc, &["recycle_from", "name"]), "agent-1");
        assert!(get(&doc, &["tool_state"]).as_array().unwrap().len() >= 2);
        dry_run_snapshot::unchanged(&w.base, &before, &args);
    }
}

/// A build that ends after the files were staged, and before the last look at
/// who uses the tree: it was of the old sources, so what is placed has to be
/// later than its output (H154).
#[test]
fn a_build_that_ended_after_the_staging_is_older_than_what_is_placed() {
    if !sudo_ok("a_build_that_ended_after_the_staging_is_older_than_what_is_placed") {
        return;
    }
    let (w, c1, c2) = world("late-build");
    let ws = agent_day(&w, "agent-1", &c1);
    let built = ws.join("target/debug/late");
    let out = paused_recycle(&w, &c2, || {
        std::thread::sleep(Duration::from_millis(50));
        fs::write(&built, "of the old sources\n").unwrap();
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let written = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
    let before = snapshot(&ws);
    assert!(before.iter().any(|(path, _)| path == "target/debug/late"));
    let placed = w.git(&ws, &["diff", "--name-only", "--diff-filter=d", &c1, &c2]);
    for path in placed.lines() {
        let path = ws.join(path);
        if fs::symlink_metadata(&path).unwrap().is_file() {
            assert!(written(&path) > written(&built), "{}", path.display());
        }
    }
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}

/// What came after the proof is data, whatever the ignore rules say: only
/// what the proof saw is carried (W60). An empty folder goes; a file, a link,
/// or a folder that Git does not ignore stops the clearing, is kept, and
/// `--continue` proves the tree again.
#[test]
fn what_came_after_the_proof_is_data_whatever_the_ignore_rules_say() {
    if !sudo_ok("what_came_after_the_proof_is_data_whatever_the_ignore_rules_say") {
        return;
    }
    // An empty folder, also where the new commit has a file.
    let (w, c1, c2) = world("late-empty");
    let ws = agent_day(&w, "agent-1", &c1);
    let out = paused_recycle(&w, &c2, || {
        fs::create_dir(ws.join("notes/target")).unwrap();
        fs::create_dir_all(ws.join("src/deep/target")).unwrap();
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_exact(&w, &ws, &c2);
    // What stops it.
    for late in ["file", "link", "not ignored by git"] {
        let (w, c1, c2) = world("late-entry");
        let ws = agent_day(&w, "agent-1", &c1);
        if late == "not ignored by git" {
            fs::write(ws.join(".ckptignore"), "target/\nnode_modules/\ncache/\n").unwrap();
        }
        let at = match late {
            "not ignored by git" => ws.join("cache/x.o"),
            _ => ws.join("notes/target"),
        };
        let out = paused_recycle(&w, &c2, || match late {
            #[cfg(unix)]
            "link" => std::os::unix::fs::symlink(&w.base, &at).unwrap(),
            #[cfg(windows)]
            "link" => std::os::windows::fs::symlink_dir(&w.base, &at).unwrap(),
            _ => write(
                at.parent().unwrap(),
                at.file_name().unwrap().to_str().unwrap(),
                "late\n",
            ),
        });
        let said = format!("{late}: {}{}", out.stdout, out.stderr);
        assert_eq!(out.code_word(), "ws/recycle-changed-after-proof", "{said}");
        assert!(fs::symlink_metadata(&at).is_ok(), "{said}");
        assert!(said.contains("at phase clearing"), "{said}");
        assert_ne!(
            text(&record_by_name(&w, "agent-2"), &["state"]),
            "ready",
            "{said}"
        );
    }
}
