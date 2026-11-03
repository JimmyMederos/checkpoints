//! `ckpt materialize <ref> <new-dir>` through the compiled binary: the new
//! directory is exactly the checkpoint (bytes, modes, links, odd names; no
//! empty directories, which no manifest records), whatever the thread count
//! or the umask; an existing target, a missing parent, a target in the store
//! are refused untouched; a damaged object (packed or loose) refuses with no
//! target and no staging; a target that appears or a parent that is swapped
//! for a link while the tree is staged wins, and nothing is placed.
#![cfg(target_os = "linux")]

#[path = "cli/materialize_support.rs"]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use checkpoint_format::JsonValue;
use support::{code_of, names, snapshot, Paused, World};

const PAUSE_STAGED: &str = "fresh-tree:staged-before-place";

fn arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn a_new_directory_is_exactly_the_checkpoint() {
    let world = World::new("exact");
    let target = world.out().join("tree");
    let out = world.run(&["materialize", "main", &arg(&target), "--json"]);
    assert_eq!(out.code, 0, "{}", out.all());
    assert_eq!(snapshot(&target), world.expected());
    assert_eq!(names(&world.out()), vec!["tree"], "no staging is left");
    let doc = checkpoint_format::parse_json(out.stdout.trim()).unwrap();
    let doc = doc.as_object().unwrap();
    let int = |k: &str| doc.get(k).and_then(JsonValue::as_int).unwrap();
    assert_eq!(int("schema"), 1);
    assert_eq!(int("files"), 68);
    assert_eq!(int("links"), 2);
    assert_eq!(doc.get("durable"), Some(&JsonValue::Bool(true)));
    assert_eq!(doc.get("synced"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        doc.get("target").and_then(JsonValue::as_str),
        Some(arg(&target).as_str())
    );
    // The store is untouched: no head moved, nothing saved.
    let heads = world.run(&["heads", "--all", "--json"]).stdout;
    assert!(!heads.contains("pre-"), "{heads}");
}

#[test]
fn threads_and_durability_do_not_change_the_tree() {
    let world = World::new("threads");
    for (name, extra) in [
        ("one", vec!["--threads", "1"]),
        ("eight", vec!["--threads", "8"]),
        ("nosync", vec!["--no-sync"]),
    ] {
        let target = world.out().join(name);
        let mut args = vec!["materialize", "main"];
        let t = arg(&target);
        args.push(&t);
        args.extend(extra.iter());
        let out = world.run(&args);
        assert_eq!(out.code, 0, "{}", out.all());
        assert_eq!(snapshot(&target), world.expected(), "{name}");
        if name == "nosync" {
            assert!(
                out.stdout.contains("--no-sync: not synced"),
                "{}",
                out.stdout
            );
        }
    }
    let out = world.run(&["materialize", "main", "x", "--threads", "0"]);
    assert_eq!(out.code, 2, "{}", out.all());
}

#[test]
fn modes_survive_a_restrictive_umask() {
    let world = World::new("umask");
    let target = world.out().join("tree");
    let script = format!(
        "umask 077 && exec \"$0\" materialize main '{}'",
        arg(&target)
    );
    let status = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&script)
        .arg(support::BIN)
        .current_dir(world.proj())
        .env("HOME", world.base.join("home"))
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    // Files and links exactly; directories are made under the umask, as
    // any new directory is (manifests record no directory modes).
    let entries = |tree: std::collections::BTreeMap<String, support::Seen>| {
        tree.into_iter()
            .filter(|(_, seen)| !matches!(seen, support::Seen::Dir))
            .collect::<Vec<_>>()
    };
    assert_eq!(entries(snapshot(&target)), entries(world.expected()));
    let mode = fs::metadata(target.join("shared/group-writable.txt"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o664);
}

#[test]
fn an_existing_target_a_missing_parent_and_the_store_are_refused() {
    let world = World::new("refusals");
    fs::create_dir(world.out().join("emptydir")).unwrap();
    fs::write(world.out().join("file"), b"keep").unwrap();
    std::os::unix::fs::symlink("/nonexistent", world.out().join("dangling")).unwrap();
    for name in ["emptydir", "file", "dangling"] {
        let out = world.run(&[
            "materialize",
            "main",
            &arg(&world.out().join(name)),
            "--json",
        ]);
        assert_eq!(out.code, 1, "{}", out.all());
        assert_eq!(code_of(&out), "materialize/target-exists", "{name}");
    }
    assert!(names(&world.out().join("emptydir")).is_empty());
    assert_eq!(fs::read(world.out().join("file")).unwrap(), b"keep");
    assert_eq!(names(&world.out()), vec!["dangling", "emptydir", "file"]);

    let out = world.run(&[
        "materialize",
        "main",
        &arg(&world.out().join("no/such/parent")),
        "--json",
    ]);
    assert_eq!(code_of(&out), "materialize/no-parent", "{}", out.all());

    let store = world.proj().join(".checkpoints/inside");
    let out = world.run(&["materialize", "main", &arg(&store), "--json"]);
    assert_eq!(
        code_of(&out),
        "materialize/target-in-store",
        "{}",
        out.all()
    );
    assert!(!store.exists());

    let out = world.run(&["materialize", "no-such-head", &arg(&world.out().join("t"))]);
    assert_eq!(out.code, 1, "{}", out.all());
    assert!(!world.out().join("t").exists());

    let out = world.run(&["materialize", "main"]);
    assert_eq!(out.code, 2);
    let out = world.run(&["materialize", "main", "a", "b"]);
    assert_eq!(out.code, 2);
    let out = world.run(&["materialize", "main", "a", "--into", "b"]);
    assert_eq!(out.code, 2, "a flag materialize does not take");
}

/// Flip one byte of `needle`'s first occurrence in any object file.
fn damage(world: &World, needle: &[u8]) {
    let mut stack = vec![world.proj().join(".checkpoints/objects")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let mut bytes = fs::read(&path).unwrap();
            if let Some(at) = bytes.windows(needle.len()).position(|w| w == needle) {
                bytes[at] ^= 0x20;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
                fs::write(&path, bytes).unwrap();
                return;
            }
        }
    }
    panic!("no object holds the needle");
}

#[test]
fn a_damaged_packed_object_refuses_with_no_target_and_no_staging() {
    let world = World::new("damaged-pack");
    damage(&world, b"pub fn a() {}");
    let target = world.out().join("tree");
    for threads in ["1", "8"] {
        let out = world.run(&[
            "materialize",
            "main",
            &arg(&target),
            "--json",
            "--threads",
            threads,
        ]);
        assert_eq!(out.code, 1, "{}", out.all());
        assert_eq!(code_of(&out), "cas/corrupt-object", "{}", out.all());
        assert!(names(&world.out()).is_empty(), "{:?}", names(&world.out()));
    }
}

#[test]
fn a_damaged_loose_object_refuses_with_no_target_and_no_staging() {
    let world = World::new("damaged-loose");
    let big: Vec<u8> = (0..64).map(|i| (i % 253) as u8).collect();
    // The big file is the one object stored loose; damage it far in.
    let mut needle = big.clone();
    needle.extend((64..96).map(|i| (i % 253) as u8));
    damage(&world, &needle);
    let target = world.out().join("tree");
    let out = world.run(&["materialize", "main", &arg(&target), "--json"]);
    assert_eq!(out.code, 1, "{}", out.all());
    assert!(code_of(&out).starts_with("cas/"), "{}", out.all());
    assert!(names(&world.out()).is_empty());
}

#[test]
fn a_target_that_appears_while_the_tree_is_staged_wins() {
    let world = World::new("appears");
    let target = world.out().join("tree");
    let held = Paused::start(
        &world,
        PAUSE_STAGED,
        &["materialize", "main", &arg(&target), "--json"],
    );
    fs::create_dir(&target).unwrap();
    fs::write(target.join("theirs"), b"theirs").unwrap();
    let out = held.release();
    assert_eq!(out.code, 1, "{}", out.all());
    assert_eq!(
        code_of(&out),
        "materialize/target-appeared",
        "{}",
        out.all()
    );
    assert_eq!(names(&target), vec!["theirs"]);
    assert_eq!(names(&world.out()), vec!["tree"], "the staging was removed");
}

#[test]
fn a_parent_swapped_for_a_link_while_staged_places_nothing() {
    let world = World::new("swapped");
    let parent = world.out().join("parent");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(world.out().join("decoy")).unwrap();
    let target = parent.join("tree");
    let held = Paused::start(
        &world,
        PAUSE_STAGED,
        &["materialize", "main", &arg(&target), "--json"],
    );
    fs::rename(&parent, world.out().join("moved")).unwrap();
    std::os::unix::fs::symlink(world.out().join("decoy"), &parent).unwrap();
    let out = held.release();
    assert_eq!(out.code, 1, "{}", out.all());
    assert_eq!(code_of(&out), "materialize/parent-moved", "{}", out.all());
    assert!(
        names(&world.out().join("decoy")).is_empty(),
        "nothing went through the link"
    );
    assert!(
        names(&world.out().join("moved")).is_empty(),
        "staging removed, nothing placed"
    );
}

#[test]
fn a_world_writable_parent_is_refused() {
    let world = World::new("unsafe");
    let open = world.out().join("open");
    fs::create_dir(&open).unwrap();
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).unwrap();
    let out = world.run(&["materialize", "main", &arg(&open.join("t")), "--json"]);
    assert_eq!(code_of(&out), "materialize/parent-unsafe", "{}", out.all());
    assert!(names(&open).is_empty());
    // Sticky (like /tmp) is fine.
    fs::set_permissions(&open, fs::Permissions::from_mode(0o1777)).unwrap();
    let out = world.run(&["materialize", "main", &arg(&open.join("t"))]);
    assert_eq!(out.code, 0, "{}", out.all());
}

#[test]
fn the_pause_slice_is_what_this_suite_arms() {
    assert_eq!(
        checkpoint_format::seam::FRESH_TREE_PAUSE_POINTS,
        &[PAUSE_STAGED]
    );
    assert!(checkpoint_format::seam::PAUSE_POINTS.contains(&PAUSE_STAGED));
}

#[test]
fn the_help_page_names_the_verb_and_its_flags() {
    let world = World::new("help");
    let out = world.run(&["help", "materialize"]);
    assert_eq!(out.code, 0);
    assert!(out.stdout.contains("ckpt materialize <ref> <new-dir>"));
    assert!(out.stdout.contains("--no-sync"));
    assert!(out.stdout.contains("--threads"));
    let overview = world.run(&["--help"]).stdout;
    assert!(overview.contains("materialize"), "{overview}");
}
