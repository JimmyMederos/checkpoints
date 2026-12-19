//! Review round 3 regressions.

use super::*;

// ------------------------------------------------------------- review round 3

/// R3-A: `sync_files` opened every placed file at once and dropped the ones
/// it could not open (EMFILE included), so under a low open-file limit most
/// placed files were never fdatasync'ed, yet the run succeeded. Run under
/// `prlimit --nofile=128`: the run succeeds and reports every regular file
/// it placed as synced (`synced_files`).
#[cfg(target_os = "linux")]
#[test]
fn review_r3_sync_silently_skips_files_it_cannot_open() {
    if !sudo_ok("review_r3_sync_silently_skips_files_it_cannot_open") {
        return;
    }
    if std::process::Command::new("prlimit")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("SKIPPED: no prlimit");
        return;
    }
    let (w, c1, c2) = world("rv3-emfile");
    agent_day(&w, "agent-1", &c1);
    let inner = w.ckpt_command(&[
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--sudo-scan",
        "--rev",
        &c2,
        "--json",
    ]);
    let mut command = std::process::Command::new("prlimit");
    command
        .arg("--nofile=128:128")
        .arg("--")
        .arg(inner.get_program())
        .args(inner.get_args());
    if let Some(dir) = inner.get_current_dir() {
        command.current_dir(dir);
    }
    for (k, v) in inner.get_envs() {
        match v {
            Some(v) => command.env(k, v),
            None => command.env_remove(k),
        };
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    eprintln!(
        "exit {:?}: {stdout}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    // The barrier threads are bounded by the open-file limit, so the run
    // has the descriptors it needs and succeeds (review of d027d844,
    // finding 4: 64 threads under this limit ran out of them).
    assert_eq!(output.status.code(), Some(0), "{stdout}");
    let doc = checkpoint_format::parse_json(&stdout).unwrap();
    let int = |key: &str| get(&doc, &[key]).as_int().unwrap();
    // c1 -> c2 writes two links (main-link, keep/k00.txt), which hold no
    // bytes to sync.
    assert!(
        int("synced_files") >= int("written") - 2,
        "{} files were placed but only {} were synced, and the run succeeded",
        int("written"),
        int("synced_files")
    );
}

/// R3-C: a branch of the new name made between the plan and the switch is
/// asked about only in `switch_git`, after the clearing and the placing: the
/// tree is converted, then the run refuses, HEAD and the index still the old
/// commit's (`before_clearing` does not ask it).
#[test]
fn review_r3_a_branch_made_meanwhile_is_seen_only_after_the_clearing() {
    if !sudo_ok("review_r3_a_branch_made_meanwhile_is_seen_only_after_the_clearing") {
        return;
    }
    let (w, c1, c2) = world("rv3-branch-late");
    let ws = agent_day(&w, "agent-1", &c1);
    let before = snapshot(&ws);
    let records = w.records().len();
    let out = paused_recycle(&w, &c2, || {
        w.git(&w.proj(), &["branch", "agent-2", &c1]);
    });
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_eq!(out.code, 1);
    eprintln!("code {}", out.code_word());
    eprintln!(
        "status lines now: {}",
        w.git(&ws, &["status", "--porcelain"]).lines().count()
    );
    eprintln!(
        "old record now {}",
        text(&record_by_name(&w, "agent-1"), &["state"])
    );
    // A refusal before the clearing would leave the tree as it was.
    assert_eq!(
        snapshot(&ws),
        before,
        "the tree was converted before the refusal"
    );
    assert_eq!(w.records().len(), records);
}

/// R3-D: an `index.lock` already in the tree's admin directory (a git that
/// crashed there) is met only when the index is written, after HEAD moved:
/// nothing before the clearing looks for it.
#[test]
fn review_r3_a_stale_index_lock_is_met_only_after_head_moved() {
    if !sudo_ok("review_r3_a_stale_index_lock_is_met_only_after_head_moved") {
        return;
    }
    let (w, c1, c2) = world("rv3-stale-lock");
    let ws = agent_day(&w, "agent-1", &c1);
    let admin = PathBuf::from(
        w.git(&ws, &["rev-parse", "--absolute-git-dir"])
            .trim()
            .to_string(),
    );
    fs::write(admin.join("index.lock"), "").unwrap();
    let before = snapshot(&ws);
    let out = ck(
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
    eprintln!("exit {}: {}{}", out.code, out.stdout, out.stderr);
    eprintln!(
        "HEAD now {}",
        w.git(&ws, &["symbolic-ref", "-q", "HEAD"]).trim()
    );
    assert_ne!(out.code, 0);
    assert_eq!(snapshot(&ws), before, "converted, HEAD moved, then refused");
}

/// R3-G: `before_clearing()` runs AFTER `clearing` is recorded, so a
/// refusal there (HEAD moved, staged, root not ignored) is not undone like
/// every earlier refusal: the old workspace stays `recycling`. When what
/// made it refuse also changed a file (an edit committed in the released
/// tree), `--abandon` no longer finds the tree equal to its rescue, so it
/// takes the after-the-clearing path although nothing was removed: the old
/// workspace becomes `recycled` history and the tree is let go of
/// (unregistered, marker removed).
#[test]
fn review_r3_a_refusal_right_before_the_clearing_is_not_undone() {
    if !sudo_ok("review_r3_a_refusal_right_before_the_clearing_is_not_undone") {
        return;
    }
    let (w, c1, c2) = world("rv3-late-refusal");
    let ws = agent_day(&w, "agent-1", &c1);
    let out = paused_recycle(&w, &c2, || {
        write(
            &ws,
            "keep/k07.txt",
            "a fix committed in the released tree\n",
        );
        w.git(&ws, &["commit", "-q", "-am", "late fix"]);
    });
    eprintln!("run: exit {}: {}{}", out.code, out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-head-moved");
    let state = text(&record_by_name(&w, "agent-1"), &["state"]).to_string();
    eprintln!("old record after the refusal: {state}");
    let out = ck(&w, &["ws", "new", "agent-2", "--abandon"]);
    eprintln!("abandon: exit {}: {}{}", out.code, out.stdout, out.stderr);
    let after = text(&record_by_name(&w, "agent-1"), &["state"]).to_string();
    eprintln!("old record after the abandon: {after}");
    assert_eq!(
        (state.as_str(), after.as_str()),
        ("ready", "ready"),
        "nothing was removed, yet the old workspace was not put back"
    );
}
