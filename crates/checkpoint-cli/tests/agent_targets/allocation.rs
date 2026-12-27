//! No test uses an installed binary or the account's real build parents.
use super::*;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

fn target(doc: &Value) -> &Path {
    Path::new(text(doc, &["session", "target"]))
}

fn configure(w: &World, flag: &str) -> Value {
    check(
        w.cmd("builds").args(["add", "."]).arg(&w.parent).arg(flag),
        0,
    )
}

fn linked(w: &World, name: &str) -> PathBuf {
    let tree = w.base.join(name);
    git(
        &w.main,
        &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
    );
    tree
}

fn mark(dir: &Path) {
    fs::write(dir.join(".rustc_info.json"), "{}").unwrap();
}

fn run(w: &World) -> Value {
    check(w.cmd("agent").args(["run", "--", "true"]), 0)
}

#[test]
fn first_job_needs_no_setup_and_never_enables_writes_to_discovery_parents() {
    let w = World::new();
    let other = w.base.join("fresh");
    project(&other);
    let cache = w.base.join("cache home");
    let job = check(
        w.cmd("agent").current_dir(&other).args([
            "run",
            "--register",
            "--allocate",
            "--",
            "sh",
            "-c",
            r#"test -d "$CARGO_TARGET_DIR" && echo '{}' > "$CARGO_TARGET_DIR/.rustc_info.json""#,
        ]),
        0,
    );
    assert_eq!(get(&job, &["registered"]), &true.into());
    assert_eq!(text(&job, &["target_source"]), "allocated");
    let first = target(&job);
    assert_eq!(first.parent().unwrap().parent(), Some(cache.as_path()));
    assert_eq!(
        fs::metadata(first).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let again = check(w.start().current_dir(&other).arg("--allocate"), 0);
    assert_eq!(text(&again, &["target_source"]), "reused");
    assert_eq!(target(&again), first);
    assert_eq!(text(&again, &["env", TARGET]), first.to_str().unwrap());
    w.finish(&again);
    let plain = check(w.start().current_dir(&other), 0);
    assert!(get(&plain, &["session", "target"]).is_null());
    w.finish(&plain);
    let main = check(w.start().arg("--allocate"), 0);
    assert_ne!(target(&main).parent(), first.parent());
    assert_eq!(fs::read_dir(&w.parent).unwrap().count(), 1);
    w.finish(&main);
}

#[test]
fn persistent_opt_in_respects_existing_environment_explicit_choices_and_opt_out() {
    let w = World::new();
    assert_eq!(text(&run(&w), &["target_source"]), "none");
    assert_eq!(
        get(&configure(&w, "--allocate"), &["changed"]),
        &true.into()
    );
    assert_eq!(
        get(&configure(&w, "--allocate"), &["changed"]),
        &false.into()
    );
    let first = run(&w);
    assert_eq!(target(&first).parent(), Some(w.parent.as_path()));
    assert_ne!(target(&first), w.target);
    let bypass = check(w.start().arg("--no-allocate"), 0);
    assert!(get(&bypass, &["session", "target"]).is_null());
    w.finish(&bypass);
    let unmanaged = check(w.start().env(TARGET, "elsewhere"), 0);
    assert_eq!(text(&unmanaged, &["target_source"]), "unregistered");
    w.finish(&unmanaged);
    let inherited = check(w.start().env(BUILD, &w.target), 0);
    assert_eq!(target(&inherited), w.target);
    w.finish(&inherited);
    let explicit = check(w.start().arg("--target").arg(&w.target), 0);
    assert_eq!(text(&explicit, &["target_source"]), "explicit");
    w.finish(&explicit);
    let forced = check(
        w.cmd("agent")
            .env(BUILD, &w.target)
            .env(TARGET, "elsewhere")
            .args([
                "run",
                "--allocate",
                "--",
                "sh",
                "-c",
                r#"test -d "$CARGO_TARGET_DIR" && test -z "$CARGO_BUILD_TARGET_DIR""#,
            ]),
        0,
    );
    assert_eq!(target(&forced), target(&first));
    assert_eq!(
        get(&configure(&w, "--no-allocate"), &["allocate"]),
        &false.into()
    );
    assert_eq!(text(&run(&w), &["target_source"]), "none");
    assert!(target(&first).is_dir());
    assert_eq!(w.claims().len(), 2);
}

#[test]
fn concurrent_worktrees_get_distinct_targets_then_prefer_their_own_release() {
    let w = World::new();
    configure(&w, "--allocate");
    let initial = run(&w);
    let trees = [
        linked(&w, "one"),
        linked(&w, "two"),
        linked(&w, "three"),
        linked(&w, "four"),
    ];
    let children = trees
        .iter()
        .map(|tree| {
            w.start()
                .current_dir(tree)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect::<Vec<_>>();
    let sessions = children
        .into_iter()
        .map(|child| {
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{out:?}");
            parse_json_bytes(&out.stdout).unwrap()
        })
        .collect::<Vec<_>>();
    let distinct: std::collections::BTreeSet<_> = sessions.iter().map(target).collect();
    assert_eq!(distinct.len(), trees.len());
    assert!(distinct.contains(target(&initial)));
    assert_eq!(w.claims().len(), 4);
    for session in &sessions {
        mark(target(session));
        w.finish(session);
    }
    for (tree, prior) in trees.iter().zip(sessions) {
        let next = check(w.start().current_dir(tree), 0);
        assert_eq!(target(&next), target(&prior));
        assert_ne!(
            get(&next, &["session", "claim_id"]),
            get(&prior, &["session", "claim_id"])
        );
        w.finish(&next);
    }
}

#[test]
fn changed_replaced_and_mixed_targets_are_preserved() {
    for why in [
        "write",
        "replacement",
        "notes",
        "hardlink",
        "symlink",
        "no Cargo marker",
    ] {
        let w = World::new();
        configure(&w, "--allocate");
        let first = check(&mut w.start(), 0);
        let path = target(&first);
        if why != "no Cargo marker" {
            mark(path);
        }
        if why == "notes" {
            fs::write(path.join("notes"), "draft").unwrap();
        }
        if why == "no Cargo marker" {
            fs::create_dir(path.join("debug")).unwrap();
        }
        if why == "hardlink" {
            fs::hard_link(path.join(".rustc_info.json"), w.base.join("shared")).unwrap();
        }
        if why == "symlink" {
            symlink(&w.main, path.join("debug")).unwrap();
        }
        w.finish(&first);
        if why == "write" {
            fs::File::options()
                .write(true)
                .open(path.join(".rustc_info.json"))
                .unwrap()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3))
                .unwrap();
        }
        if why == "replacement" {
            fs::rename(path, w.base.join("saved")).unwrap();
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let next = run(&w);
        assert_ne!(target(&next), path, "{why}");
        assert!(path.is_dir());
        assert_eq!(w.claims().len(), 2);
    }
}

#[test]
fn held_and_locked_targets_are_skipped_then_warm_output_beats_an_empty_directory() {
    for locked in [true, false] {
        let w = World::new();
        configure(&w, "--allocate");
        let first = check(&mut w.start(), 0);
        let path = target(&first);
        mark(path);
        let profile = path.join("debug");
        fs::create_dir(&profile).unwrap();
        let file =
            fs::File::create(profile.join(if locked { ".cargo-lock" } else { "open" })).unwrap();
        w.finish(&first);
        if locked {
            file.try_lock().unwrap();
        }
        let next = run(&w);
        assert_ne!(target(&next), path);
        assert!(path.join(".rustc_info.json").exists());
        drop(file);
        assert_eq!(target(&run(&w)), path);
    }
}

#[test]
fn compiled_output_never_moves_to_a_different_checkout_or_a_replacement_at_the_same_path() {
    let w = World::new();
    configure(&w, "--allocate");
    let tree = linked(&w, "topic");
    let first = check(w.start().current_dir(&tree), 0);
    mark(target(&first));
    w.finish(&first);
    let second = check(&mut w.start(), 0);
    assert_ne!(target(&second), target(&first));
    mark(target(&second));
    w.finish(&second);
    git(&w.main, &["worktree", "remove", tree.to_str().unwrap()]);
    let new_tree = linked(&w, "topic");
    let third = check(w.start().current_dir(new_tree), 0);
    assert_ne!(target(&third), target(&first));
    assert_ne!(target(&third), target(&second));
    w.finish(&third);
}

#[test]
fn manually_claimed_targets_and_lookalike_names_are_never_adopted() {
    let w = World::new();
    let lookalike = w.parent.join("ckpt-target-abc-1234");
    fs::create_dir(&lookalike).unwrap();
    let claim = check(w.start().arg("--target").arg(&w.target), 0);
    mark(&w.target);
    w.finish(&claim);
    configure(&w, "--allocate");
    let next = run(&w);
    assert_ne!(target(&next), w.target);
    assert_ne!(target(&next), lookalike);
    assert_eq!(text(&next, &["target_source"]), "allocated");
}

#[test]
fn spawn_failures_undo_only_the_reservation_and_empty_fresh_target() {
    let w = World::new();
    configure(&w, "--allocate");
    let fail = || check(w.cmd("agent").args(["run", "--", "/no/such/executable"]), 1);
    fail();
    w.no_reservations();
    assert_eq!(fs::read_dir(&w.parent).unwrap().count(), 1);
    let first = run(&w);
    let before = w.claims();
    fail();
    assert_eq!(w.claims(), before);
    assert!(target(&first).is_dir());
    assert_eq!(target(&run(&w)), target(&first));
}

#[test]
fn configuration_and_path_errors_never_start_a_command() {
    let w = World::new();
    for args in [
        &["run", "--allocate", "--no-allocate", "--", "touch", "wrong"][..],
        &[
            "run",
            "--allocate",
            "--target",
            w.target.to_str().unwrap(),
            "--",
            "touch",
            "wrong",
        ],
        &["list", "--allocate"],
        &["status", "--no-allocate"],
    ] {
        check(w.cmd("agent").args(args), 2);
    }
    check(
        w.cmd("builds")
            .args(["add", ".", "--allocate", "--no-allocate"])
            .arg(&w.parent),
        2,
    );
    check(w.cmd("builds").args(["list", "--allocate"]), 2);
    let alias = w.base.join("alias");
    symlink(&w.parent, &alias).unwrap();
    for dir in [&alias, &w.main, &w.parent, &w.base.join("state/ckpt")] {
        check(
            w.cmd("agent").env("XDG_CACHE_HOME", dir).args([
                "run",
                "--allocate",
                "--",
                "touch",
                "wrong",
            ]),
            1,
        );
    }
    configure(&w, "--allocate");
    let other = w.base.join("other");
    fs::create_dir(&other).unwrap();
    check(
        w.cmd("builds").args(["add", ".", "--allocate"]).arg(&other),
        1,
    );
    fs::rename(&w.parent, w.base.join("saved")).unwrap();
    symlink(&other, &w.parent).unwrap();
    check(w.cmd("agent").args(["run", "--", "touch", "wrong"]), 1);
    assert!(!w.main.join("wrong").exists());
    assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
    w.no_reservations();
}

#[test]
fn an_interrupted_job_keeps_its_assigned_target_until_reconciliation() {
    let w = World::new();
    configure(&w, "--allocate");
    let job = check(
        w.cmd("agent")
            .args(["run", "--", "sh", "-c", "kill -TERM $$"]),
        143,
    );
    assert_eq!(get(&job, &["release_pending"]), &true.into());
    assert_eq!(text(&job, &["target_source"]), "allocated");
    check(w.start().arg("--allocate"), 1);
    let other = linked(&w, "concurrent");
    let next = check(w.start().current_dir(other), 0);
    assert_ne!(target(&job), target(&next));
    assert_eq!(
        w.claims()
            .iter()
            .filter(|c| get(c, &["released_at"]).is_null())
            .count(),
        2
    );
    w.finish(&job);
    assert_eq!(target(&run(&w)), target(&job));
    w.finish(&next);
}

#[test]
fn cache_creation_refuses_a_path_nested_in_a_discovery_only_parent() {
    let w = World::new();
    let inside = w.parent.join("cache");
    check(
        w.start().arg("--allocate").env("XDG_CACHE_HOME", &inside),
        1,
    );
    assert!(!inside.exists());
    assert!(w.claims().is_empty());
}
