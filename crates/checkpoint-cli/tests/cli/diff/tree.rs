use std::fs;

use super::support::{node, rust, tree_bytes, World, C1};

fn live_tree(world: &World) {
    fs::create_dir(world.root.join("src")).unwrap();
    fs::write(world.root.join("readme.md"), b"changed tree text\n").unwrap();
    fs::write(world.root.join("src/new.txt"), b"new\0binary").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("readme.md", world.root.join("readme-link")).unwrap();
}

#[test]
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
