use std::fs;

use super::support::{node, rust, tree_bytes, World, BIN, C1};

fn live_tree(world: &World) {
    fs::create_dir(world.root.join("src")).unwrap();
    fs::write(world.root.join("readme.md"), b"changed tree text\n").unwrap();
    fs::write(world.root.join("src/new.txt"), b"new\0binary").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("readme.md", world.root.join("readme-link")).unwrap();
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn live_tree_json_and_text_match_node_on_ascii_ordinary_facts() {
    let world = World::new("tree-twin");
    live_tree(&world);
    let before = tree_bytes(&world.root);
    for json in [false, true] {
        let mut args = vec!["diff", C1, "--root", world.root.to_str().unwrap()];
        if json {
            args.push("--json");
        }
        let mine = rust(&world, &args);
        let frozen = node(&world, &args);
        assert_eq!(
            (mine.code, &mine.stdout, &mine.stderr),
            (frozen.code, &frozen.stdout, &frozen.stderr)
        );
    }
    assert_eq!(tree_bytes(&world.root), before);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn deterministic_non_ascii_ordering_is_explicitly_adapted() {
    let world = World::new("unicode-order");
    fs::write(world.root.join("\u{10000}"), b"a").unwrap();
    fs::write(world.root.join("\u{e000}"), b"b").unwrap();
    let mine = rust(&world, &["diff", C1, "--detail", "files", "--json"]);
    assert_eq!(mine.code, 0, "{}", mine.stderr);
    let first_astral = mine.stdout.find("\u{10000}").unwrap();
    let first_bmp = mine.stdout.find("\u{e000}").unwrap();
    assert!(
        first_astral < first_bmp,
        "Rust uses deterministic UTF-16 order"
    );
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn files_detail_and_tight_budget_remain_zero_write() {
    let world = World::new("budget-zero");
    live_tree(&world);
    let before = tree_bytes(&world.root);
    for args in [
        vec!["diff", C1, "--detail", "files", "--json"],
        vec!["diff", C1, "--budget", "1.5", "--json"],
    ] {
        let out = rust(&world, &args);
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(out.stdout.contains("\"budget\""));
        assert_eq!(tree_bytes(&world.root), before);
    }
}

#[cfg(unix)]
#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn mode_only_and_special_file_tree_facts_match_frozen_node() {
    use std::os::unix::fs::PermissionsExt;

    let world = World::new("mode-special");
    fs::write(world.root.join("keep.txt"), b"never changes\n").unwrap();
    fs::set_permissions(
        world.root.join("keep.txt"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    for json in [false, true] {
        let mut args = vec!["diff", C1, "--root", world.root.to_str().unwrap()];
        if json {
            args.push("--json");
        }
        let mine = rust(&world, &args);
        let frozen = node(&world, &args);
        assert_eq!(
            (mine.code, &mine.stdout, &mine.stderr),
            (frozen.code, &frozen.stdout, &frozen.stderr)
        );
    }

    let fifo = world.root.join("named-pipe");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success());
    let mine = rust(
        &world,
        &["diff", C1, "--root", world.root.to_str().unwrap()],
    );
    let frozen = node(
        &world,
        &["diff", C1, "--root", world.root.to_str().unwrap()],
    );
    assert_eq!(mine.code, 0, "{}", mine.stderr);
    assert_eq!(frozen.code, 0, "{}", frozen.stderr);
    assert!(mine
        .stdout
        .contains("named-pipe: a special file this checkpoint cannot claim (fifo) sits here"));
    assert!(!frozen.stdout.contains("named-pipe"));
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn rooted_authority_survives_a_live_root_path_swap_without_writing() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let world = World::new("root-swap");
    let live = world.root.join("live");
    fs::create_dir(&live).unwrap();
    fs::write(live.join("old.txt"), b"observed before swap\n").unwrap();
    let signal = world.root.join("pause.signal");
    let release = world.root.join("pause.release");
    let child = Command::new(BIN)
        .args([
            "--store",
            world.store.to_str().unwrap(),
            "diff",
            C1,
            "--root",
            live.to_str().unwrap(),
            "--json",
        ])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", "diff:tree-observed-before-compare")
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "diff pause seam did not engage");
        std::thread::sleep(Duration::from_millis(10));
    }
    let observed = world.root.join("observed-root");
    fs::rename(&live, &observed).unwrap();
    fs::create_dir(&live).unwrap();
    fs::write(live.join("attacker.txt"), b"arrived after observation\n").unwrap();
    fs::write(live.join("old.txt"), b"ATTACKER REPLACEMENT\n").unwrap();
    let before_release = tree_bytes(&world.root);
    fs::write(&release, b"release\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("old.txt"));
    assert!(!stdout.contains("attacker.txt"));
    assert!(stdout.contains("observed before swap"));
    assert!(!stdout.contains("ATTACKER REPLACEMENT"));
    let mut after = tree_bytes(&world.root);
    after.retain(|(path, _)| !path.ends_with("pause.release"));
    let mut before = before_release;
    before.retain(|(path, _)| !path.ends_with("pause.release"));
    assert_eq!(after, before);
}
