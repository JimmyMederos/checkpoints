//! More of the route `ws new` takes with no route flag (review round 1 of
//! PR #172): refusals at plan time, a run stopped after it changed the
//! tree, several candidates, two runs at once, a folder only a new tree
//! needs, the project's build time read badly, and build output ckpt
//! detects with no `.ckptignore`.

use super::auto_route::{considered, route, still_released, warm};
use super::*;

/// `ckpt <args>` held at the pause right before the last checks, with
/// `meanwhile` done there.
fn paused(w: &World, args: &[&str], meanwhile: impl FnOnce()) -> Out {
    let pause = w.base.join("pause");
    fs::create_dir_all(&pause).unwrap();
    let (signal, release) = (pause.join("signal"), pause.join("release"));
    let mut command = w.ckpt_command(args);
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
    meanwhile();
    fs::write(&release, "").unwrap();
    let output = child.wait_with_output().unwrap();
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// A warm released `agent-1` at `c1`, and the project saying its builds
/// are long (so a recycle into `c2` pays off too).
fn warm_world(tag: &str) -> (World, String, String, PathBuf) {
    let (w, c1, c2) = world(tag);
    let ws = agent_day(&w, "agent-1", &c1);
    warm(&ws);
    w.git(&w.proj(), &["config", "ckpt.buildSeconds", "3600"]);
    (w, c1, c2, ws)
}

fn row<'a>(
    rows: &'a [checkpoint_format::JsonValue],
    name: &str,
) -> &'a checkpoint_format::JsonValue {
    rows.iter()
        .find(|r| text(r, &["name"]) == name)
        .unwrap_or_else(|| panic!("{name} was not considered: {rows:?}"))
}

/// Staged changes and a process in the tree refuse it at plan time on the
/// automatic route as with `--recycle`: a fresh tree, the row's code, the
/// warm build lost, and the tree untouched.
#[test]
fn staged_changes_and_a_tree_in_use_are_refused_at_plan_time() {
    if !sudo_ok("staged_changes_and_a_tree_in_use_are_refused_at_plan_time") {
        return;
    }
    let (w, c1, _c2, ws) = warm_world("route-refused");
    write(&ws, "staged.txt", "staged, never committed\n");
    w.git(&ws, &["add", "staged.txt"]);
    let doc = ok(&w, &["ws", "new", "agent-2", "--rev", &c1, "--sudo-scan"]);
    assert_eq!(text(route(&doc), &["taken"]), "fresh");
    let rows = considered(&doc);
    assert_eq!(text(row(&rows, "agent-1"), &["code"]), "ws/recycle-staged");
    assert_eq!(
        get(row(&rows, "agent-1"), &["eligible"]).as_bool(),
        Some(false)
    );
    assert_eq!(
        get(&doc, &["route", "warm_build_lost"]).as_bool(),
        Some(true)
    );
    still_released(&w, &ws);
    w.git(&ws, &["reset", "-q"]);

    #[cfg(target_os = "linux")]
    {
        let mut holder = std::process::Command::new("sleep")
            .arg("120")
            .current_dir(&ws)
            .spawn()
            .unwrap();
        let doc = ok(&w, &["ws", "new", "agent-3", "--rev", &c1, "--sudo-scan"]);
        let _ = holder.kill();
        let _ = holder.wait();
        assert_eq!(text(route(&doc), &["taken"]), "fresh");
        let rows = considered(&doc);
        assert_eq!(text(row(&rows, "agent-1"), &["code"]), "ws/recycle-in-use");
        still_released(&w, &ws);
    }
}

/// A tree passed over before its checks ran is not said to be eligible:
/// its staged changes would have refused it.
#[test]
fn a_tree_passed_over_before_its_checks_is_not_called_eligible() {
    let (w, c1, c2, ws) = warm_world("route-unchecked");
    write(&ws, "staged.txt", "staged\n");
    w.git(&ws, &["add", "staged.txt"]);
    w.git(&w.proj(), &["config", "ckpt.buildSeconds", "1"]);
    let doc = ok(&w, &["ws", "new", "agent-2", "--rev", &c2, "--dry-run"]);
    let rows = considered(&doc);
    let agent = row(&rows, "agent-1");
    assert_eq!(text(agent, &["code"]), "ws/recycle-slower");
    assert!(get(agent, &["eligible"]).is_null(), "{agent:?}");
    assert!(get(agent, &["estimate", "carried_bytes"]).is_null());
    let _ = c1;
}

/// A recycle that fails after it began removing files is interrupted as
/// any recycle is: the automatic route refuses, never makes a fresh tree
/// under that name, and `--continue` finishes it.
#[test]
fn a_recycle_stopped_after_the_clearing_began_stays_interrupted() {
    if !sudo_ok("a_recycle_stopped_after_the_clearing_began_stays_interrupted") {
        return;
    }
    let (w, _c1, c2, ws) = warm_world("route-interrupted");
    let out = paused(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--sudo-scan",
            "--rev",
            &c2,
            "--json",
        ],
        || write(&ws, "notes/LATE.md", "written after the proof\n"),
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-changed-after-proof");
    assert_eq!(text(&record_by_name(&w, "agent-2"), &["state"]), "creating");
    assert_eq!(
        text(&record_by_name(&w, "agent-1"), &["state"]),
        "recycling"
    );
    // Only the interrupted run's way on: a plain rerun refuses.
    let again = ck(&w, &["ws", "new", "agent-2", "--sudo-scan", "--rev", &c2]);
    assert_eq!(again.code, 1, "{}{}", again.stdout, again.stderr);
    assert_eq!(again.code_word(), "ws/new-interrupted");
    let doc = ok(&w, &["ws", "new", "agent-2", "--continue", "--sudo-scan"]);
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c2);
}

/// With several released trees the warmest one that pays is taken: one
/// without build output is passed over, one far from the commit is not
/// preferred.
#[test]
fn of_several_released_trees_the_best_one_is_taken() {
    if !sudo_ok("of_several_released_trees_the_best_one_is_taken") {
        return;
    }
    let (w, c1, c2) = world("route-several");
    let far = agent_day(&w, "far", &c2);
    warm(&far);
    let cold = agent_day(&w, "cold", &c1);
    let best = agent_day(&w, "best", &c1);
    warm(&best);
    w.git(&w.proj(), &["config", "ckpt.buildSeconds", "3600"]);
    let doc = ok(
        &w,
        &["ws", "new", "next", "--rev", &c1, "--sudo-scan", "--json"],
    );
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_eq!(text(&record_by_name(&w, "best"), &["state"]), "recycled");
    assert_eq!(w.ws("next"), best);
    let rows = considered(&doc);
    assert_eq!(rows.len(), 3, "{rows:?}");
    // `cold` and `best` differ in nothing from c1; `far` in many paths.
    assert!(get(row(&rows, "far"), &["drift"]).as_int().unwrap() > 0);
    for name in ["far", "cold"] {
        let record = record_by_name(&w, name);
        assert_eq!(text(&record, &["state"]), "ready", "{name}");
    }
    let _ = (far, cold);
}

/// Two runs for one released tree: the one that holds it recycles it, the
/// other makes a fresh tree and says why. Neither refuses.
#[test]
fn two_runs_at_once_one_recycles_and_the_other_goes_fresh() {
    if !sudo_ok("two_runs_at_once_one_recycles_and_the_other_goes_fresh") {
        return;
    }
    let (w, _c1, c2, ws) = warm_world("route-race");
    let mut second = None;
    let first = paused(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--sudo-scan",
            "--rev",
            &c2,
            "--json",
        ],
        || {
            second = Some(ok(
                &w,
                &["ws", "new", "agent-3", "--sudo-scan", "--rev", &c2],
            ))
        },
    );
    assert_eq!(first.code, 0, "{}{}", first.stdout, first.stderr);
    let first = first.json();
    assert_eq!(text(&first, &["action"]), "recycled");
    assert_eq!(text(route(&first), &["taken"]), "recycled");
    let second = second.unwrap();
    assert_eq!(text(route(&second), &["taken"]), "fresh");
    // The tree is being recycled, so it is not a released one any more.
    assert_eq!(
        text(route(&second), &["reason"]),
        "no workspace of this project is released"
    );
    assert_eq!(w.ws("agent-2"), ws);
    assert_ne!(w.ws("agent-3"), ws);
    assert_eq!(text(&record_by_name(&w, "agent-3"), &["state"]), "ready");
}

/// What only a new tree needs (its default folder) does not stop a
/// recycle: with `<project>.ws` taken by a file, a released tree elsewhere
/// is still recycled, as `--recycle` would.
#[test]
fn a_blocked_workspaces_folder_does_not_stop_a_recycle() {
    if !sudo_ok("a_blocked_workspaces_folder_does_not_stop_a_recycle") {
        return;
    }
    let (w, c1, c2) = world("route-blocked");
    let alt = w.base.join("alt").join("agent-1");
    fs::create_dir_all(alt.parent().unwrap()).unwrap();
    ok(
        &w,
        &[
            "ws",
            "new",
            "agent-1",
            "--rev",
            &c1,
            "--path",
            alt.to_str().unwrap(),
        ],
    );
    warm(&alt);
    assert_eq!(ck(&w, &["ws", "release", "agent-1"]).code, 0);
    w.git(&w.proj(), &["config", "ckpt.buildSeconds", "3600"]);
    let slots = w.proj().with_file_name("proj.ws");
    if slots.is_dir() {
        fs::remove_dir(&slots).unwrap();
    }
    fs::write(&slots, "blocker\n").unwrap();
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--rev",
            &c2,
            "--sudo-scan",
            "--dry-run",
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycle");
    assert_eq!(text(route(&doc), &["taken"]), "recycled");
    let doc = ok(&w, &["ws", "new", "agent-2", "--rev", &c2, "--sudo-scan"]);
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_eq!(w.ws("agent-2"), alt);
    // A fresh tree still needs the folder, and says so.
    let out = ck(&w, &["ws", "new", "agent-3", "--fresh"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
}

/// `ckpt.buildSeconds` that is not a whole number of seconds: the default
/// is used, and the reason says what was read.
#[test]
fn a_bad_build_seconds_falls_back_to_the_default_and_says_so() {
    if !sudo_ok("a_bad_build_seconds_falls_back_to_the_default_and_says_so") {
        return;
    }
    let (w, c1, _c2, _ws) = warm_world("route-bad-seconds");
    w.git(&w.proj(), &["config", "ckpt.buildSeconds", "1.5"]);
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--rev",
            &c1,
            "--sudo-scan",
            "--dry-run",
        ],
    );
    assert_eq!(text(route(&doc), &["taken"]), "recycled");
    let estimate = get(&doc, &["route", "estimate"]);
    assert_eq!(get(estimate, &["build_seconds"]).as_int(), Some(20));
    assert_eq!(
        get(estimate, &["build_seconds_configured"]).as_bool(),
        Some(false)
    );
    let reason = text(route(&doc), &["reason"]);
    assert!(
        reason.contains("ckpt.buildSeconds is \"1.5\", not a whole number"),
        "{reason}"
    );
}

/// The number of carried entries decides, not their size (which the plan
/// does not measure everywhere): many small outputs, far under a megabyte,
/// are real build output.
#[test]
fn many_small_outputs_count_as_build_output() {
    if !sudo_ok("many_small_outputs_count_as_build_output") {
        return;
    }
    let (w, c1, _c2) = world("route-small-outputs");
    let ws = agent_day(&w, "agent-1", &c1);
    for i in 0..20 {
        write(&ws, &format!("target/debug/deps/u{i:02}.d"), "dep\n");
    }
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--rev",
            &c1,
            "--sudo-scan",
            "--dry-run",
        ],
    );
    assert_eq!(text(route(&doc), &["taken"]), "recycled", "{doc:?}");
    let estimate = get(&doc, &["route", "estimate"]);
    assert!(get(estimate, &["carried_files"]).as_int().unwrap() >= 16);
    if let Some(bytes) = get(estimate, &["carried_bytes"]).as_int() {
        assert!(bytes < 1 << 20, "{bytes}");
    }
}

/// A project with no `.ckptignore` anywhere, so the policy is the one
/// ckpt detects (#170), and a released `agent-1` at `c1` holding a large
/// ignored `build/` without any toolchain fingerprint.
fn detected_world(tag: &str) -> (World, String, PathBuf) {
    let w = World::new(tag);
    let proj = w.proj();
    write(&proj, ".gitignore", "target/\nbuild/\n");
    as_committed(&w);
    w.git(&proj, &["add", "-A"]);
    w.git(&proj, &["commit", "-q", "-m", "c1"]);
    let c1 = head(&w, "HEAD");
    assert!(!proj.join(".ckptignore").exists(), "no starter file here");
    let out = ck(&w, &["save", "-m", "project"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    ok(&w, &["ws", "new", "agent-1", "--rev", &c1, "--no-sync"]);
    let ws = w.ws("agent-1");
    for i in 0..40 {
        write(&ws, &format!("build/notes/n{i:02}.md"), "by hand\n");
    }
    (w, c1, ws)
}

/// With no `.ckptignore`, build output ckpt detects counts toward the gate:
/// a tree whose only build output is a detected `target/` is recycled, and
/// only the detected entries are counted (not the larger ignored `build/`
/// that no toolchain marks).
#[test]
fn detected_build_output_is_worth_recycling_on_the_automatic_route() {
    if !sudo_ok("detected_build_output_is_worth_recycling_on_the_automatic_route") {
        return;
    }
    let (w, c1, ws) = detected_world("route-detected");
    write(&ws, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    for i in 0..20 {
        write(&ws, &format!("target/debug/deps/u{i:02}.o"), "object\n");
    }
    ok(&w, &["ws", "release", "agent-1"]);
    let built = identity(&ws.join("target/debug/deps/u00.o"));
    let args = ["ws", "new", "agent-2", "--rev", &c1, "--sudo-scan"];

    let preview = ck(&w, &[&args[..], &["--dry-run"]].concat());
    assert_eq!(preview.code, 0, "{}{}", preview.stdout, preview.stderr);
    assert!(
        preview
            .stdout
            .contains("policy: auto-detected build output (1 root; "),
        "{}",
        preview.stdout
    );

    let doc = ok(&w, &args);
    assert_eq!(text(route(&doc), &["taken"]), "recycled", "{doc:?}");
    assert_eq!(text(route(&doc), &["by"]), "ckpt");
    let carried = get(&doc, &["route", "estimate", "carried_files"])
        .as_int()
        .unwrap();
    assert!((16..40).contains(&carried), "{carried}: {doc:?}");
    assert_eq!(identity(&ws.join("target/debug/deps/u00.o")), built);
    assert!(!ws.join("build").exists(), "not build output: rescued");
}

/// The same tree without the fingerprint: what git ignores is not build
/// output ckpt would carry, so the automatic route makes a fresh tree and
/// says the tree carries none, and the released tree stays as it was.
#[test]
fn ignored_files_ckpt_does_not_detect_are_not_worth_recycling() {
    if !sudo_ok("ignored_files_ckpt_does_not_detect_are_not_worth_recycling") {
        return;
    }
    let (w, c1, ws) = detected_world("route-undetected");
    ok(&w, &["ws", "release", "agent-1"]);
    let doc = ok(&w, &["ws", "new", "agent-2", "--rev", &c1, "--sudo-scan"]);
    assert_eq!(text(route(&doc), &["taken"]), "fresh", "{doc:?}");
    let rows = considered(&doc);
    assert_eq!(
        text(row(&rows, "agent-1"), &["code"]),
        "ws/recycle-no-output"
    );
    assert_eq!(
        get(&doc, &["route", "warm_build_lost"]).as_bool(),
        Some(false)
    );
    still_released(&w, &ws);
    assert!(ws.join("build/notes/n00.md").exists());
}

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
    # This file is a cache directory tag created by cargo.\n";
