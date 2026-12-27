use super::*;
use std::os::unix::fs::{symlink, MetadataExt};
use std::process::Stdio;

fn dir(w: &World) -> PathBuf {
    w.base.join("build roots")
}
fn target(w: &World) -> PathBuf {
    dir(w).join("job 42")
}
fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}
fn init() -> World {
    let w = World::new();
    fs::create_dir_all(target(&w).join("debug")).unwrap();
    fs::write(target(&w).join(".rustc_info.json"), b"{}").unwrap();
    fs::write(target(&w).join("debug/test"), [3; 8192]).unwrap();
    w.run(&["projects", "add", "."], &[0]);
    w.run(&["builds", "add", ".", s(&dir(&w))], &[0]);
    w
}
fn cmd(w: &World) -> Command {
    let mut c = Command::new(BIN);
    c.current_dir(&w.main)
        .env("HOME", &*w.base)
        .env("XDG_STATE_HOME", w.base.join("state"))
        .env_remove("CKPT_SUDO_SCAN")
        .args(["builds", "--json"]);
    c
}
fn scan(w: &World) -> Value {
    w.run(&["builds", "scan", "--idle", "0s"], &[0, 3])
}
fn claim(w: &World) -> String {
    text(
        &w.run(
            &["builds", "claim", s(&w.tree), s(&target(w)), "agent 7"],
            &[0],
        ),
        &["claim", "claim_id"],
    )
    .into()
}
fn release(w: &World, id: &str) -> Value {
    w.run(&["builds", "release", id], &[0])
}

#[test]
fn discovery_is_one_level_read_only_and_never_selects_a_target() {
    let w = init();
    let other = dir(&w).join("target-pr2");
    fs::create_dir_all(other.join("nested")).unwrap();
    fs::write(other.join("nested/.rustc_info.json"), b"{}").unwrap();
    fs::write(other.join("CACHEDIR.TAG"), b"unrelated").unwrap();
    let outside = w.base.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join(".rustc_info.json"), b"{}").unwrap();
    symlink(outside, dir(&w).join("linked")).unwrap();
    fs::hard_link(
        target(&w).join("debug/test"),
        target(&w).join("debug/test2"),
    )
    .unwrap();
    let before = snapshot(&dir(&w));
    let doc = w.run(&["builds", "scan"], &[0]);
    assert_eq!(array(&doc, "targets").len(), 1);
    let row = &array(&doc, "targets")[0];
    assert_eq!(text(row, &["path"]), s(&target(&w)));
    assert_eq!(text(row, &["verdict"]), "recent");
    assert_eq!(
        int(row, &["hardlinked_bytes"]),
        fs::metadata(target(&w).join("debug/test"))
            .unwrap()
            .blocks() as i64
            * 512
    );
    assert_eq!(int(&doc, &["review_bytes"]), 0);
    assert!(row.as_object().unwrap().get("selection").is_none());
    assert_eq!(snapshot(&dir(&w)), before);
    w.pristine();
}

#[test]
fn serialized_claims_and_old_releases_cannot_steal_a_directory() {
    let w = init();
    let path = target(&w);
    let mut runners = Vec::new();
    for id in 0..6 {
        runners.push(
            cmd(&w)
                .args(["claim", s(&w.tree), s(&path), &format!("owner-{id}")])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
    }
    let mut ids = Vec::new();
    for runner in runners {
        let out = runner.wait_with_output().unwrap();
        let doc = checkpoint_format::parse_json_bytes(&out.stdout).unwrap();
        if out.status.success() {
            ids.push(text(&doc, &["claim", "claim_id"]).to_string())
        } else {
            assert!(matches!(
                text(&doc, &["code"]),
                "builds/claimed" | "ws/busy"
            ))
        }
    }
    assert_eq!(ids.len(), 1);
    w.run(&["builds", "remove", s(&dir(&w))], &[1]);
    let first = release(&w, &ids[0]);
    assert_eq!(first, release(&w, &ids[0]));
    let second = claim(&w);
    assert_ne!(ids[0], second);
    w.run(&["builds", "release", &ids[0]], &[1]);
    let doc = scan(&w);
    let row = &array(&doc, "targets")[0];
    assert_eq!(text(row, &["agent"]), "agent 7");
    assert_eq!(text(row, &["checkout"]), s(&w.tree));
    assert_eq!(text(row, &["verdict"]), "in_use");
    release(&w, &second);
    let doc = scan(&w);
    let verdict = text(&array(&doc, "targets")[0], &["verdict"]);
    if std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_some() {
        assert_eq!(verdict, "review_released", "{doc:?}");
    } else {
        assert!(matches!(verdict, "unknown" | "review_released"), "{doc:?}");
    }
    w.run(&["builds", "remove", s(&dir(&w))], &[0]);
    assert!(path.join("debug/test").is_file());
    assert!(array(&w.run(&["builds", "list"], &[0]), "claims").is_empty());
}

#[test]
fn runner_keeps_child_text_out_of_json_and_preserves_nonzero_exit() {
    let w = init();
    let out = cmd(&w)
        .args([
            "run",
            s(&w.tree),
            s(&target(&w)),
            "dev",
            "--",
            "sh",
            "-c",
            r#"echo noise; echo err >&2; pwd > "$CARGO_TARGET_DIR/debug/where"; exit 17"#,
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(17), "{out:?}");
    let doc = checkpoint_format::parse_json_bytes(&out.stdout).unwrap();
    assert_eq!(int(&doc, &["exit_code"]), 17);
    assert!(!text(&doc, &["claim", "released_at"]).is_empty());
    assert_eq!(String::from_utf8(out.stderr).unwrap(), "noise\nerr\n");
    assert_eq!(
        fs::read_to_string(target(&w).join("debug/where"))
            .unwrap()
            .trim_end(),
        s(&w.tree)
    );
}

#[test]
fn replacing_target_or_parent_invalidates_evidence() {
    let w = init();
    let old = claim(&w);
    fs::rename(target(&w), w.base.join("moved")).unwrap();
    let doc = scan(&w);
    assert_eq!(array(&doc, "errors").len(), 1);
    fs::create_dir(target(&w)).unwrap();
    fs::write(target(&w).join(".rustc_info.json"), b"{}").unwrap();
    release(&w, &old);
    let doc = scan(&w);
    assert_eq!(array(&doc, "errors").len(), 1);
    assert!(array(&doc, "targets").is_empty());
    fs::rename(dir(&w), w.base.join("old")).unwrap();
    fs::create_dir(dir(&w)).unwrap();
    assert_eq!(array(&scan(&w), "errors").len(), 1);
}

#[test]
fn a_claim_withdraws_the_cached_checkout_and_build_but_keeps_unrelated_rows() {
    let w = init();
    let other = w.base.join("other");
    git(&w.main, &["worktree", "add", "-q", "--detach", s(&other)]);
    let refresh = || w.run(&["cleanup", "scan", "--idle", "0s"], &[0, 3]);
    let doc = refresh();
    assert_eq!(array(get(&doc, &["builds"]), "targets").len(), 1);
    let doc = w.run(&["cleanup", "status"], &[0, 3]);
    let id = claim(&w);
    let cached = w.run(&["cleanup", "status"], &[3]);
    let before = array(&doc, "worktrees");
    assert_eq!(before.len(), 2);
    let other_row = before
        .iter()
        .find(|r| text(r, &["path"]) == s(&other))
        .unwrap();
    assert_eq!(array(&cached, "worktrees"), std::slice::from_ref(other_row));
    assert_eq!(get(&cached, &["builds", "stale"]), &true.into());
    assert!(array(get(&cached, &["builds"]), "targets").is_empty());
    refresh();
    let doc = w.run(&["cleanup", "status"], &[0, 3]);
    let tree = array(&doc, "worktrees")
        .iter()
        .find(|r| text(r, &["path"]) == s(&w.tree))
        .unwrap();
    assert_eq!(get(tree, &["reused"]), &false.into());
    assert_eq!(text(tree, &["recommendation"]), "keep");
    assert_eq!(text(tree, &["assessment"]), "active");
    assert!(array(tree, "reasons").contains(&"cleanup/claimed".into()));
    let row = &array(get(&doc, &["builds"]), "targets")[0];
    assert_eq!(text(row, &["verdict"]), "in_use");
    assert_eq!(text(row, &["agent"]), "agent 7");
    assert!(!format!("{doc:?}").contains(&id));
}

#[test]
fn parent_and_claim_scope_are_explicit() {
    let w = init();
    let link = w.base.join("link");
    symlink(dir(&w), &link).unwrap();
    for path in [&w.tree, &w.main, &link, &target(&w)] {
        w.run(&["builds", "add", ".", s(path)], &[1]);
    }
    w.run(
        &["builds", "claim", ".", s(&link.join("job 42")), "x"],
        &[1],
    );
    w.run(&["builds", "claim", s(&dir(&w)), s(&target(&w)), "x"], &[1]);
    w.run(
        &["builds", "claim", ".", s(&target(&w).join("debug")), "x"],
        &[1],
    );
    w.run(
        &["builds", "claim", ".", s(&target(&w)), "x", "--idle", "0s"],
        &[2],
    );
    w.run(&["builds", "run", ".", s(&target(&w)), "x"], &[2]);
    assert!(array(&w.run(&["builds", "list"], &[0]), "claims").is_empty());
    w.run(&["projects", "remove", "."], &[0]);
    assert_eq!(array(&scan(&w), "errors").len(), 1);
    w.run(&["builds", "claim", ".", s(&target(&w)), "x"], &[1]);
}

#[test]
fn corrupt_state_is_never_silently_overwritten() {
    let w = init();
    let path = w.base.join("state/ckpt/builds.json");
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    fs::write(&path, b"{}").unwrap();
    w.run(&["builds", "add", ".", s(&dir(&w))], &[1]);
    let doc = w.run(&["cleanup", "plan", ".", "--idle", "0s"], &[1]);
    assert_eq!(text(&doc, &["code"]), "builds/invalid");
    w.run(&["cleanup", "history"], &[0]);
    assert_eq!(fs::read(&path).unwrap(), b"{}");
}

#[test]
fn nested_repositories_and_links_cannot_be_recommended() {
    let w = init();
    let dir = target(&w).join("debug");
    symlink(&w.tree, dir.join("other")).unwrap();
    assert_eq!(array(&scan(&w), "errors").len(), 1);
    fs::remove_file(dir.join("other")).unwrap();
    fs::write(dir.join(".git"), "unreadable").unwrap();
    let doc = scan(&w);
    assert!(array(&doc, "targets").is_empty());
    assert_eq!(array(&doc, "errors").len(), 1);
}

#[test]
fn killing_the_wrapper_leaves_a_claim_that_an_operator_can_reconcile() {
    use std::io::{BufRead, BufReader, Read};
    // Synchronize over a pipe. The child exits on EOF even if this test fails.
    let w = init();
    let mut runner = cmd(&w)
        .args([
            "run",
            s(&w.tree),
            s(&target(&w)),
            "interrupt",
            "--",
            "sh",
            "-c",
            "echo ready >&2; read answer; echo finished >&2",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = BufReader::new(runner.stderr.take().unwrap());
    let mut message = String::new();
    input.read_line(&mut message).unwrap();
    assert_eq!(message, "ready\n");
    runner.kill().unwrap();
    runner.wait().unwrap();
    input.read_to_string(&mut message).unwrap();
    assert!(message.ends_with("finished\n"));
    let listing = w.run(&["builds", "list"], &[0]);
    let c = &array(&listing, "claims")[0];
    assert_eq!(get(c, &["released_at"]), &Value::Null);
    w.run(&["builds", "claim", ".", s(&target(&w)), "new"], &[1]);
    release(&w, text(c, &["claim_id"]));
    assert_eq!(claim(&w).len(), 38);
}

#[test]
fn a_live_holder_overrides_release_and_an_unclaimed_tree_never_gets_a_handoff() {
    let w = init();
    let id = claim(&w);
    release(&w, &id);
    let file = fs::File::open(target(&w).join("debug/test")).unwrap();
    let doc = scan(&w);
    let t = &array(&doc, "targets")[0];
    assert_eq!(text(t, &["verdict"]), "in_use", "{doc:?}");
    assert!(int(t, &["holders"]) >= 1);
    assert_eq!(int(&doc, &["groups", "in_use", "count"]), 1);
    assert_eq!(int(&doc, &["review_bytes"]), 0);
    drop(file);
    w.run(&["builds", "remove", s(&dir(&w))], &[0]);
    w.run(&["builds", "add", ".", s(&dir(&w))], &[0]);
    let doc = scan(&w);
    let t = &array(&doc, "targets")[0];
    assert!(matches!(text(t, &["verdict"]), "unknown" | "needs_owner"));
    assert_eq!(int(&doc, &["review_bytes"]), 0);
}

#[test]
fn mixed_content_after_release_is_preserved_and_never_in_worktree_apply() {
    let w = init();
    let id = claim(&w);
    release(&w, &id);
    fs::write(target(&w).join("unpublished-notes"), b"keep").unwrap();
    let plan = w.run(&["cleanup", "plan", "--idle", "0s"], &[0, 3]);
    let builds = get(&plan, &["builds"]);
    assert_eq!(int(builds, &["review_bytes"]), 0);
    assert!(matches!(
        text(&array(builds, "targets")[0], &["verdict"]),
        "unknown" | "preserve"
    ));
    assert_eq!(array(&plan, "worktrees").len(), 1);
    let scoped = w.run(&["cleanup", "plan", "."], &[0, 3]);
    assert!(scoped.as_object().unwrap().get("builds").is_none());
    w.run(&["cleanup", "apply", &id, "--yes"], &[2]);
    assert_eq!(
        fs::read(target(&w).join("unpublished-notes")).unwrap(),
        b"keep"
    );
}

#[test]
fn runner_cannot_start_until_claim_and_checkout_are_valid() {
    let w = init();
    let id = claim(&w);
    let result = cmd(&w)
        .args([
            "run",
            ".",
            s(&target(&w)),
            "second",
            "--",
            "sh",
            "-c",
            "touch SHOULD_NOT_RUN",
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(!w.main.join("SHOULD_NOT_RUN").exists());
    release(&w, &id);
    let escaped = w.base.join("elsewhere");
    fs::create_dir(&escaped).unwrap();
    git(&escaped, &["init", "-q"]);
    w.run(&["builds", "claim", s(&escaped), s(&target(&w)), "x"], &[1]);
    w.run(&["builds", "add", ".", s(&w.base)], &[1]);
}

fn assert_claimed(row: &Value) {
    assert!(reason(row, "cleanup/claimed"), "{row:?}");
    assert_eq!(text(row, &["assessment"]), "active");
    assert!(get(row, &["selection"]).is_null());
    assert_eq!(get(row, &["merged_handoff"]), &false.into());
    assert_eq!(get(row, &["recommended"]), &false.into());
    assert!(row.as_object().unwrap().get("apply_argv").is_none());
}

#[test]
fn claim_prevents_handoff_and_release_does_not_revive_the_old_approval() {
    let w = init();
    let before = w.only();
    let id = claim(&w);
    assert_claimed(&w.only());
    let scoped = w.run(&["cleanup", "plan", ".", "--idle", "0s"], &[0, 3]);
    assert_claimed(&array(&scoped, "worktrees")[0]);
    if reason(&before, "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    let args = argv(&before, "apply_argv");
    let stale = || assert_eq!(text(&w.run(&args[1..], &[1]), &["code"]), "cleanup/changed");
    stale();
    release(&w, &id);
    let after = w.only();
    assert_eq!(text(&after, &["verdict"]), "handoff_required");
    assert_ne!(text(&after, &["selection"]), text(&before, &["selection"]));
    stale();
    // Forgetting a build root must not rewind the ownership generation.
    w.run(&["builds", "remove", s(&dir(&w))], &[0]);
    stale();
    w.pristine();
    assert!(w.tree.join("tracked").is_file());
}

#[test]
fn cleanup_guard_excludes_claims_and_ownership_covers_output_and_archive() {
    let w = init();
    let file = cargo_output(&w);
    let guard = fs::File::open(&w.tree).unwrap();
    guard.try_lock().unwrap();
    let doc = w.run(
        &["builds", "claim", s(&w.tree), s(&target(&w)), "agent"],
        &[1],
    );
    assert_eq!(text(&doc, &["code"]), "ws/busy");
    assert!(array(&w.run(&["builds", "list"], &[0]), "claims").is_empty());
    drop(guard);
    claim(&w);
    for flag in ["--output-only", "--archive-output"] {
        let doc = w.run(&["cleanup", "plan", flag, "--idle", "0s"], &[0, 3]);
        assert_claimed(&array(&doc, "worktrees")[0]);
    }
    assert!(file.is_file());
}

#[test]
fn explicit_workspace_release_does_not_override_an_active_build() {
    let w = init();
    w.run(&["protect"], &[0]);
    w.run(&["ws", "adopt", s(&w.tree)], &[0]);
    let managed = w.only();
    w.run(&["ws", "release", text(&managed, &["workspace_id"])], &[0]);
    claim(&w);
    let row = w.only();
    assert_eq!(text(&row, &["released"]), "explicit");
    assert_claimed(&row);
}

#[test]
fn moving_a_checkout_either_side_of_claim_protects_old_and_new_paths() {
    let mut w = init();
    w.run(&["cleanup", "scan", "--idle", "0s"], &[0, 3]);
    let renamed = w.base.join("renamed");
    git(&w.main, &["worktree", "move", s(&w.tree), s(&renamed)]);
    w.tree = renamed;
    claim(&w);
    // The cached observation and current claim refer to different paths.
    let stale = w.run(&["cleanup", "status"], &[3]);
    assert!(array(&stale, "worktrees").is_empty());
    let again = w.base.join("moved again");
    git(&w.main, &["worktree", "move", s(&w.tree), s(&again)]);
    let row = w.only();
    assert_eq!(text(&row, &["path"]), s(&again));
    assert_claimed(&row);
}

#[test]
fn a_claim_and_release_between_refreshes_force_fresh_evidence() {
    let w = init();
    let refresh = || w.run(&["cleanup", "scan", "--idle", "0s"], &[0, 3]);
    let before = refresh();
    assert_eq!(
        get(
            &array(&before, "worktrees")[0],
            &["merged_into_main_checkout"]
        ),
        &true.into()
    );
    let id = claim(&w);
    release(&w, &id);
    let after = refresh();
    assert_eq!(int(&after, &["inspected"]), 1);
    assert_eq!(int(&after, &["reused"]), 0);
}

#[test]
fn legacy_claim_without_identity_cannot_be_bypassed_by_moving_the_tree() {
    use checkpoint_format::{canonical_bytes, parse_json_bytes, sha256_hex};
    let w = init();
    let id = claim(&w);
    let path = w.base.join("state/ckpt/builds.json");
    let mut v1 = parse_json_bytes(&fs::read(&path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    for field in ["checksum", "sessions", "generation"] {
        v1.remove(field);
    }
    v1.set("schema", 1.into());
    let Some(Value::Array(mut claims)) = v1.remove("claims") else {
        panic!()
    };
    let Value::Object(claim) = &mut claims[0] else {
        panic!()
    };
    claim.remove("checkout_id");
    v1.set("claims", Value::Array(claims));
    v1.set(
        "checksum",
        sha256_hex(&canonical_bytes(&v1.clone().into()).unwrap()).into(),
    );
    fs::write(&path, canonical_bytes(&v1.into()).unwrap()).unwrap();
    let moved = w.base.join("renamed");
    git(&w.main, &["worktree", "move", s(&w.tree), s(&moved)]);
    assert_claimed(&w.only());
    release(&w, &id);
    assert!(!reason(&w.only(), "cleanup/claimed"));
    let data = scan(&w);
    let row = &array(&data, "targets")[0];
    assert_eq!(text(row, &["checkout_status"]), "unavailable");
    assert_ne!(text(row, &["verdict"]), "review_released");
    assert_eq!(int(&w.plan(), &["review", "unverified_checkouts"]), 1);
}

#[test]
fn build_runner_retains_the_claim_after_a_signal_or_replaced_target() {
    for (script, code) in [
        ("kill -TERM $$", 143),
        (
            r#"mv "$CARGO_TARGET_DIR" "$CARGO_TARGET_DIR.moved" && mkdir "$CARGO_TARGET_DIR""#,
            0,
        ),
    ] {
        let w = init();
        let out = cmd(&w)
            .args([
                "run",
                ".",
                s(&target(&w)),
                "builder",
                "--",
                "sh",
                "-c",
                script,
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let doc = checkpoint_format::parse_json_bytes(&out.stdout).unwrap();
        assert_eq!(get(&doc, &["release_pending"]), &true.into());
        assert!(get(&doc, &["claim", "released_at"]).is_null());
        let id = text(&doc, &["claim", "claim_id"]);
        release(&w, id);
    }
}
