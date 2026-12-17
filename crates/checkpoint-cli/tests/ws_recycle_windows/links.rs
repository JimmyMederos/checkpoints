//! Files that have another name outside the tree, and junctions (W59): nothing
//! outside is changed, not a byte, a time, an attribute or who may use it.

use super::*;

/// Everything of a file that a careless step could change.
fn all_of(path: &Path) -> (Vec<u8>, u128, i64, i64, u32, String) {
    let facts = facts(path);
    (
        std::fs::read(path).unwrap(),
        facts.file_id,
        facts.last_write_time,
        facts.creation_time,
        facts.attributes,
        run("icacls", &[&path]),
    )
}

/// One that goes, one that is replaced, one that stays and one of the build
/// output, each read-only too. The change time and the number of names are the
/// only things that the removal of a name changes.
#[test]
fn a_file_with_a_name_outside_keeps_everything_there() {
    for read_only in [false, true] {
        let (w, _, c2) = setup("links-outside");
        let tree = w.ws("agent-1");
        let mut outside = Vec::new();
        for (entry, stays) in [
            (".env", false),
            ("two.txt", false),
            ("src/main.rs", false),
            ("keep/k05.txt", false),
            ("target/debug/app", true),
        ] {
            let name = w.base.join(entry.replace('/', "-"));
            std::fs::hard_link(tree.join(entry), &name).unwrap();
            if read_only {
                run("attrib", &[&"+R", &name]);
            }
            outside.push((all_of(&name), name, stays));
        }
        recycled(&w, &c2);
        for (was, name, stays) in &outside {
            assert_eq!(&all_of(name), was, "{}", name.display());
            let names = if *stays { 2 } else { 1 };
            assert_eq!(facts(name).links, names, "{}", name.display());
        }
        // A tracked file that stays is one of its own, as Git writes it.
        assert_eq!(facts(&tree.join("keep/k05.txt")).links, 1);
        assert_exact(&w, &tree, &c2, "links");
        assert_rescued(&w, "links");
    }
}

/// Build output with two names inside it, as Cargo makes it, stays that.
#[test]
fn hard_links_in_the_build_output_stay() {
    let (w, _, c2) = setup("links-inside");
    let tree = w.ws("agent-1");
    let (app, dep) = (
        tree.join("target/debug/app"),
        tree.join("target/debug/deps/app-1"),
    );
    std::fs::create_dir_all(dep.parent().unwrap()).unwrap();
    std::fs::hard_link(&app, &dep).unwrap();
    let was = identity(&app);
    recycled(&w, &c2);
    assert_eq!((identity(&app), identity(&dep)), (was, was));
    assert_eq!(facts(&app).links, 2);
}

/// pnpm: `node_modules` full of junctions into its own store folder, and some
/// that lead out of the tree. They are carried, and not entered: neither what
/// they lead to nor its times matter.
#[test]
fn junctions_in_the_build_output_are_carried_and_not_entered() {
    let (w, _, c2) = setup("links-junctions");
    let tree = w.ws("agent-1");
    let modules = tree.join("target/node_modules");
    write(
        &modules,
        ".pnpm/pad@1/node_modules/pad/index.js",
        "module.exports = 1\n",
    );
    ws_sandbox::link_dir(
        &modules.join(".pnpm/pad@1/node_modules/pad"),
        &modules.join("pad"),
    );
    let shared = w.base.join("shared");
    write(&shared, "lib.js", "shared\n");
    // Written "in the future": of no concern, it is not in the tree.
    let ahead = std::time::SystemTime::now() + std::time::Duration::from_secs(86_400);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(shared.join("lib.js"));
    file.unwrap().set_modified(ahead).unwrap();
    ws_sandbox::link_dir(&shared, &modules.join("shared"));
    // And one that leads nowhere any more.
    let gone = w.base.join("gone");
    std::fs::create_dir(&gone).unwrap();
    ws_sandbox::link_dir(&gone, &modules.join("gone"));
    std::fs::remove_dir(&gone).unwrap();
    let before = (everything(&modules), everything(&shared));
    recycled(&w, &c2);
    same(&everything(&modules), &before.0);
    same(&everything(&shared), &before.1);
    assert_eq!(
        std::fs::read_to_string(modules.join("pad/index.js")).unwrap(),
        "module.exports = 1\n"
    );
    assert_exact(&w, &tree, &c2, "junctions");
    for link in ["pad", "shared", "gone"] {
        ws_sandbox::unlink_dir(&modules.join(link));
    }
}

/// A build folder that is itself a junction, to another disk say: `git` may not
/// ignore it as it does a folder, and it is not ckpt's to hand on.
#[test]
fn a_build_folder_that_is_a_junction_is_refused() {
    let (w, _, c2) = setup("links-root");
    let tree = w.ws("agent-1");
    let elsewhere = w.base.join("elsewhere");
    std::fs::rename(tree.join("target"), &elsewhere).unwrap();
    ws_sandbox::link_dir(&elsewhere, &tree.join("target"));
    let before = everything(&elsewhere);
    let tree_before = everything(&tree);
    let out = from_agent(&w, &c2, &[]);
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    eprintln!("{}{}", out.stdout, out.stderr);
    unchanged(&w, &tree_before);
    same(&everything(&elsewhere), &before);
    ws_sandbox::unlink_dir(&tree.join("target"));
}

/// A junction among the files: no checkpoint holds it, so nothing begins.
#[test]
fn a_junction_among_the_files_is_refused() {
    let (w, _, c2) = setup("links-data");
    let outside = w.base.join("outside");
    write(&outside, "keep.txt", "not the workspace's\n");
    let link = w.ws("agent-1").join("notes/away");
    ws_sandbox::link_dir(&outside, &link);
    let said = refused(&w, &c2, "fs/link-unsupported");
    assert!(said.contains("notes/away"), "{said}");
    assert!(outside.join("keep.txt").exists());
    ws_sandbox::unlink_dir(&link);
}
