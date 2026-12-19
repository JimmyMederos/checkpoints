//! The route `ckpt ws new <name>` takes with no route flag: it recycles a
//! released workspace when the estimate says the recycle pays off, and
//! otherwise makes a fresh tree and says why (`route`). Nothing on that
//! route refuses. `--fresh` and `--path` take a fresh tree without looking;
//! `--recycle` takes a tree the estimate would pass over.

use super::*;

/// Build output worth recycling (more than the 16 entries a tree must
/// carry) in the tree at `ws`.
pub(super) fn warm(ws: &Path) {
    let dir = ws.join("target/debug/deps");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("libbig.rlib"), vec![7u8; 2 << 20]).unwrap();
    for i in 0..24 {
        fs::write(dir.join(format!("unit{i:02}.o")), format!("object {i}\n")).unwrap();
    }
}

pub(super) fn route(doc: &checkpoint_format::JsonValue) -> &checkpoint_format::JsonValue {
    get(doc, &["route"])
}

pub(super) fn considered(doc: &checkpoint_format::JsonValue) -> Vec<checkpoint_format::JsonValue> {
    get(doc, &["route", "considered"])
        .as_array()
        .unwrap()
        .to_vec()
}

/// The released `agent-1` is still released and ready, at its path.
pub(super) fn still_released(w: &World, ws: &Path) {
    let record = record_by_name(w, "agent-1");
    assert_eq!(text(&record, &["state"]), "ready");
    assert!(!get(&record, &["released_at"]).is_null());
    assert!(ws.join(".git").exists());
}

#[test]
fn with_nothing_released_ws_new_makes_a_fresh_tree_without_looking() {
    let (w, _c1, _c2) = world("route-none");
    let doc = ok(&w, &["ws", "new", "agent-1"]);
    assert_eq!(text(route(&doc), &["taken"]), "fresh");
    assert_eq!(text(route(&doc), &["by"]), "ckpt");
    assert_eq!(
        text(route(&doc), &["reason"]),
        "no workspace of this project is released"
    );
    assert!(considered(&doc).is_empty());
    assert!(get(&doc, &["route", "estimate"]).is_null());
    assert_eq!(
        get(&doc, &["route", "warm_build_lost"]).as_bool(),
        Some(false)
    );
    assert!(!doc.as_object().unwrap().contains_key("recycle"), "{doc:?}");
    // A workspace that is not released is not looked at either.
    let out = ck(&w, &["ws", "new", "agent-2", "--dry-run"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout
            .contains("route    fresh, ckpt's choice: no workspace of this project is released"),
        "{}",
        out.stdout
    );
}

#[test]
fn ws_new_recycles_a_released_tree_when_the_estimate_says_it_pays() {
    if !sudo_ok("ws_new_recycles_a_released_tree_when_the_estimate_says_it_pays") {
        return;
    }
    let (w, c1, c2) = world("route-pays");
    let ws = agent_day(&w, "agent-1", &c1);
    warm(&ws);

    // The same commit: nothing differs, the default build time is saved.
    let preview = ok(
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
    assert_eq!(text(&preview, &["action"]), "recycle");
    assert_eq!(text(route(&preview), &["taken"]), "recycled");
    assert_eq!(text(route(&preview), &["by"]), "ckpt");
    let estimate = get(&preview, &["route", "estimate"]);
    assert_eq!(text(estimate, &["verdict"]), "pays");
    assert_eq!(get(estimate, &["drift"]).as_int(), Some(0));
    assert_eq!(get(estimate, &["saving_ms"]).as_int(), Some(20_000));
    // The count decides; the bytes are reported only where the plan
    // measured them.
    assert!(get(estimate, &["carried_files"]).as_int().unwrap() >= 25);
    assert!(
        get(estimate, &["gap_ms"]).as_int().unwrap() < 20_000,
        "{estimate:?}"
    );
    assert_eq!(
        get(estimate, &["build_seconds_configured"]).as_bool(),
        Some(false)
    );
    assert!(
        text(route(&preview), &["reason"]).starts_with("agent-1 is taken: a warm build saves"),
        "{}",
        text(route(&preview), &["reason"])
    );
    still_released(&w, &ws);
    let out = ck(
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
    assert!(
        out.stdout
            .contains("route    recycled, ckpt's choice: agent-1 is taken"),
        "{}",
        out.stdout
    );

    // Most of the tree differs at c2: the project says its build is long.
    w.git(&w.proj(), &["config", "ckpt.buildSeconds", "3600"]);
    let doc = ok(&w, &["ws", "new", "agent-2", "--rev", &c2, "--sudo-scan"]);
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_eq!(text(route(&doc), &["taken"]), "recycled");
    let estimate = get(&doc, &["route", "estimate"]);
    assert_eq!(get(estimate, &["build_seconds"]).as_int(), Some(3600));
    assert_eq!(
        get(estimate, &["build_seconds_configured"]).as_bool(),
        Some(true)
    );
    assert_eq!(
        text(&record_by_name(&w, "agent-2"), &["path"]),
        text(&record_by_name(&w, "agent-1"), &["path"])
    );
    assert_eq!(text(&record_by_name(&w, "agent-1"), &["state"]), "recycled");
    assert_exact(&w, &ws, &c2);
    assert!(ws.join("target/debug/deps/libbig.rlib").exists());
}

#[test]
fn a_tree_without_build_output_is_not_worth_a_recycle() {
    if !sudo_ok("a_tree_without_build_output_is_not_worth_a_recycle") {
        return;
    }
    let (w, c1, _c2) = world("route-no-output");
    // Three entries of build output only, and nothing differs.
    let ws = agent_day(&w, "agent-1", &c1);
    let doc = ok(&w, &["ws", "new", "agent-2", "--rev", &c1, "--sudo-scan"]);
    assert_eq!(text(route(&doc), &["taken"]), "fresh");
    assert_eq!(text(route(&doc), &["by"]), "ckpt");
    let rows = considered(&doc);
    assert_eq!(rows.len(), 1);
    assert_eq!(text(&rows[0], &["code"]), "ws/recycle-no-output");
    assert_eq!(get(&rows[0], &["eligible"]).as_bool(), Some(true));
    assert_eq!(text(&rows[0], &["estimate", "verdict"]), "no-output");
    let reason = text(route(&doc), &["reason"]);
    assert!(
        reason.starts_with("no released tree is worth recycling: for agent-1, it carries"),
        "{reason}"
    );
    assert!(
        reason.contains("entries of build output, fewer than the 16 worth recycling"),
        "{reason}"
    );
    assert_eq!(
        get(&doc, &["route", "warm_build_lost"]).as_bool(),
        Some(false)
    );
    still_released(&w, &ws);
    assert_ne!(w.ws("agent-2"), ws);
}

#[test]
fn quick_builds_are_not_worth_a_recycle_and_need_no_deep_look() {
    // No --sudo-scan: the estimate passes the tree over before its holder
    // scan, which could not inspect every process without it.
    let (w, c1, c2) = world("route-quick");
    let ws = agent_day(&w, "agent-1", &c1);
    warm(&ws);
    w.git(&w.proj(), &["config", "ckpt.buildSeconds", "1"]);
    let doc = ok(&w, &["ws", "new", "agent-2", "--rev", &c2]);
    assert_eq!(text(route(&doc), &["taken"]), "fresh");
    let rows = considered(&doc);
    assert_eq!(text(&rows[0], &["code"]), "ws/recycle-slower");
    let estimate = get(&rows[0], &["estimate"]);
    assert_eq!(text(estimate, &["verdict"]), "slower");
    assert!(get(estimate, &["carried_bytes"]).is_null(), "{estimate:?}");
    assert_eq!(get(estimate, &["build_seconds"]).as_int(), Some(1));
    let reason = text(route(&doc), &["reason"]);
    assert!(reason.contains("ckpt.buildSeconds = 1"), "{reason}");
    assert!(reason.contains("a fresh tree is sooner"), "{reason}");
    assert!(get(&doc, &["route", "next"]).as_array().unwrap().is_empty());
    still_released(&w, &ws);

    // 0: the automatic recycle is off. No tree is looked at, so none is
    // said to be lost, even one a check would refuse.
    w.git(&w.proj(), &["config", "ckpt.buildSeconds", "0"]);
    w.git(&w.proj(), &["config", "core.symlinks", "false"]);
    let doc = ok(&w, &["ws", "new", "agent-3", "--rev", &c1, "--dry-run"]);
    assert_eq!(text(route(&doc), &["taken"]), "fresh");
    assert!(considered(&doc).is_empty(), "{doc:?}");
    assert_eq!(
        get(&doc, &["route", "warm_build_lost"]).as_bool(),
        Some(false)
    );
    assert_eq!(
        text(route(&doc), &["reason"]),
        "ckpt.buildSeconds is 0, so ckpt does not recycle on its own (--recycle does)"
    );
    let out = ck(&w, &["ws", "new", "agent-3", "--rev", &c1, "--dry-run"]);
    assert!(!out.stdout.contains("NOT recycled"), "{}", out.stdout);
}

#[test]
fn fresh_and_path_take_a_fresh_tree_without_looking() {
    let (w, c1, _c2) = world("route-fresh");
    let ws = agent_day(&w, "agent-1", &c1);
    warm(&ws);
    let doc = ok(&w, &["ws", "new", "agent-2", "--rev", &c1, "--fresh"]);
    assert_eq!(text(route(&doc), &["taken"]), "fresh");
    assert_eq!(text(route(&doc), &["by"]), "flag");
    assert_eq!(text(route(&doc), &["reason"]), "--fresh asks for one");
    assert!(considered(&doc).is_empty());
    still_released(&w, &ws);

    let elsewhere = w.base.join("elsewhere");
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-3",
            "--rev",
            &c1,
            "--path",
            elsewhere.to_str().unwrap(),
        ],
    );
    assert_eq!(text(route(&doc), &["by"]), "flag");
    assert!(
        text(route(&doc), &["reason"]).starts_with("--path puts the tree there"),
        "{doc:?}"
    );
    assert!(elsewhere.join(".git").exists());
    still_released(&w, &ws);

    for flags in [&["--recycle"][..], &["--recycle-from", "agent-1"]] {
        let args = [&["ws", "new", "agent-4", "--fresh"][..], flags].concat();
        let out = ck(&w, &args);
        assert_eq!(out.code, 2, "{flags:?}: {}{}", out.stdout, out.stderr);
        assert!(out.stderr.contains("contradict"), "{}", out.stderr);
    }
    let out = ck(&w, &["ws", "new", "agent-4", "--fresh", "--continue"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
}

#[test]
fn recycle_asked_for_takes_a_tree_the_estimate_would_pass_over() {
    if !sudo_ok("recycle_asked_for_takes_a_tree_the_estimate_would_pass_over") {
        return;
    }
    let (w, c1, c2) = world("route-asked");
    let ws = agent_day(&w, "agent-1", &c1);
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--rev",
            &c2,
            "--sudo-scan",
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_eq!(text(route(&doc), &["taken"]), "recycled");
    assert_eq!(text(route(&doc), &["by"]), "flag");
    assert!(get(&doc, &["route", "estimate"]).is_null());
    assert!(
        text(route(&doc), &["reason"]).starts_with("--recycle takes agent-1"),
        "{doc:?}"
    );
    assert_exact(&w, &ws, &c2);
}

/// What the holder scan cannot inspect stops the automatic route's recycle:
/// a fresh tree, the warm build lost, and what to run, never a refusal.
#[cfg(target_os = "linux")]
#[test]
fn an_uninspectable_process_makes_the_automatic_route_fresh() {
    use super::sudo_scan::{no_helper, strings, Undumpable};
    let (w, c1, _c2) = world("route-uninspectable");
    let ws = agent_day(&w, "agent-1", &c1);
    warm(&ws);
    let Some(agent) = Undumpable::start(&w) else {
        return;
    };
    let env = [no_helper(&w)];
    let args = ["ws", "new", "agent-2", "--rev", &c1, "--dry-run", "--json"];
    let out = w.ckpt_within(&env, &args, LIMIT);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(text(route(&doc), &["taken"]), "fresh");
    assert_eq!(text(route(&doc), &["by"]), "ckpt");
    assert_eq!(
        get(&doc, &["route", "warm_build_lost"]).as_bool(),
        Some(true)
    );
    assert!(!doc.as_object().unwrap().contains_key("recycle"), "{doc:?}");
    let row = &considered(&doc)[0];
    assert_eq!(text(row, &["code"]), "ws/cannot-tell");
    assert!(get(row, &["uninspectable"])
        .as_array()
        .unwrap()
        .iter()
        .any(|p| get(p, &["pid"]).as_int() == Some(agent.pid())));
    let reason = text(route(&doc), &["reason"]);
    assert!(
        reason.contains("cannot be inspected without privilege"),
        "{reason}"
    );
    let mut again = vec!["ckpt".to_string()];
    again.extend(args.iter().map(|a| a.to_string()));
    again.push("--sudo-scan".to_string());
    assert_eq!(
        strings(&doc, &["route", "next"]),
        ["ckpt ws setup-holder-scan".to_string(), again.join(" ")]
    );

    let out = w.ckpt_within(&env, &["ws", "new", "agent-2", "--rev", &c1], LIMIT);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("route    NOT recycled, ckpt's choice"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .contains("run: ckpt ws new <next-name> --recycle --sudo-scan"),
        "{}",
        out.stdout
    );
    still_released(&w, &ws);
    assert_ne!(w.ws("agent-2"), ws);
}

/// A recycle the last look stops (a process came to the tree while the
/// files were staged) changed nothing: the automatic route makes a fresh
/// tree instead of refusing.
#[cfg(target_os = "linux")]
#[test]
fn a_recycle_stopped_before_it_changed_anything_becomes_a_fresh_tree() {
    if !sudo_ok("a_recycle_stopped_before_it_changed_anything_becomes_a_fresh_tree") {
        return;
    }
    let (w, c1, c2) = world("route-stopped");
    let ws = agent_day(&w, "agent-1", &c1);
    warm(&ws);
    w.git(&w.proj(), &["config", "ckpt.buildSeconds", "3600"]);
    let before = snapshot(&ws);
    let pause = w.base.join("pause");
    fs::create_dir_all(&pause).unwrap();
    let (signal, release) = (pause.join("signal"), pause.join("release"));
    let mut command = w.ckpt_command(&[
        "ws",
        "new",
        "agent-2",
        "--sudo-scan",
        "--rev",
        &c2,
        "--json",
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
    let mut holder = std::process::Command::new("sleep")
        .arg("120")
        .current_dir(&ws)
        .spawn()
        .unwrap();
    fs::write(&release, "").unwrap();
    let output = child.wait_with_output().unwrap();
    let _ = holder.kill();
    let _ = holder.wait();
    let out = Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(text(route(&doc), &["taken"]), "fresh");
    let reason = text(route(&doc), &["reason"]);
    assert!(
        reason.starts_with("the recycle of agent-1 stopped before it changed anything"),
        "{reason}"
    );
    assert!(reason.contains("[ws/recycle-in-use]"), "{reason}");
    // The recycle imported the commit before it stopped; the fresh tree
    // is planned after that, so it does not import it again.
    assert_eq!(get(&doc, &["imported"]).as_bool(), Some(false), "{doc:?}");
    // The tree's row says what stopped it: not eligible any more.
    let rows = considered(&doc);
    let row = rows
        .iter()
        .find(|r| text(r, &["name"]) == "agent-1")
        .expect("agent-1 was considered");
    assert_eq!(text(row, &["code"]), "ws/recycle-in-use", "{row:?}");
    assert_eq!(get(row, &["eligible"]).as_bool(), Some(false));
    assert_eq!(
        get(&doc, &["route", "warm_build_lost"]).as_bool(),
        Some(true)
    );
    still_released(&w, &ws);
    assert_eq!(snapshot(&ws), before, "the released tree changed");
    assert_ne!(w.ws("agent-2"), ws);
    assert_eq!(text(&record_by_name(&w, "agent-2"), &["state"]), "ready");
}
