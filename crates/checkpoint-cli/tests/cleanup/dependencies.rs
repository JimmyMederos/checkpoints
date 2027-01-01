//! A real binary can be an installed runtime dependency. The explicit
//! archive reviewer remains available for owners who need that option.
use super::*;
use checkpoint_workspace::{inventory, protect::Project};
use std::os::unix::fs::PermissionsExt;

const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";
const CARGO: &str = "target/debug/deps/libparser.rlib";

fn write(w: &World, rel: &str, data: impl AsRef<[u8]>) {
    let path = w.tree.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
}

fn environment() -> World {
    let w = World::new();
    write(&w, ".gitignore", "target/\nnode_modules/\n.env/\ncache/\n");
    write(&w, "package.json", "{}");
    write(&w, "Cargo.toml", "[workspace]\n");
    git(&w.tree, &["add", "."]);
    git(&w.tree, &["commit", "-qm", "mixed-language checkout"]);
    git(
        &w.tree,
        &["update-ref", "refs/remotes/origin/topic", "HEAD"],
    );
    write(&w, ".env/pyvenv.cfg", "home = /usr/bin\n");
    let mut data = vec![7; 1 << 20];
    data[..20].copy_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\x3e\0");
    write(&w, "node_modules/native/lib.node", &data);
    write(&w, ".env/lib/site-packages/module.so", &data);
    write(&w, "cache/CACHEDIR.TAG", TAG);
    write(&w, "cache/unknown.so", &data);
    w
}

fn add_build(w: &World) {
    write(w, "target/CACHEDIR.TAG", TAG);
    write(w, "target/.rustc_info.json", "{}");
    let mut data = vec![3; 1 << 20];
    data[..8].copy_from_slice(b"!<arch>\n");
    write(w, CARGO, data);
}

#[test]
fn installed_and_ambiguous_roots_stay_out_even_when_detection_sees_a_cache_tag() {
    let w = environment();
    let p = Project {
        dir: w.main.clone(),
        common: w.main.join(".git"),
    };
    let suggested = || {
        inventory::inspect_recommended(&p, &w.tree)
            .unwrap()
            .binaries
    };
    let broad = || inventory::inspect_archives(&p, &w.tree).unwrap().binaries;
    assert_eq!(broad().len(), 3);
    assert!(suggested().is_empty());
    write(&w, ".env/CACHEDIR.TAG", TAG);
    write(&w, "node_modules/CACHEDIR.TAG", TAG);
    add_build(&w);
    assert_eq!(broad().len(), 4);
    let only = suggested();
    assert_eq!(only.len(), 1);
    assert_eq!(only[0].path, CARGO);

    // The installation marker is under an already detected outer target.
    // An eligible binary sorts both before and after it.
    write(&w, "target/z/lib.a", fs::read(w.tree.join(CARGO)).unwrap());
    assert_eq!(suggested().len(), 2);
    for path in [
        "target/nested/pyvenv.cfg",
        "target/nested/node_modules/native/addon.node",
        "target/nested/site-packages/module.so",
        "target/nested/vendor/modules.txt",
        "target/nested/package.json",
        "target/nested/addon.node",
    ] {
        write(&w, path, "marker");
        assert_eq!(broad().len(), 5);
        assert!(suggested().is_empty(), "{path}");
        fs::remove_dir_all(w.tree.join("target/nested")).unwrap();
    }
}

#[test]
fn approval_rechecks_dependencies_and_only_archives_the_independent_build() {
    let w = environment();
    if reason(&w.only(), "stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        return;
    }
    let recommend = || w.run(&["cleanup", "recommend", "--idle", "0s"], &[0]);
    assert!(array(&recommend(), "actions").is_empty());
    let expert = archive_plan(&w);
    let row = &array(&expert, "worktrees")[0];
    assert_eq!(array(get(row, &["evidence"]), "archive_files").len(), 3);
    assert!(!get(row, &["selection"]).is_null());
    let kept = ["node_modules", ".env", "cache"].map(|d| w.tree.join(d));
    let before = kept.each_ref().map(|d| snapshot(d));
    add_build(&w);
    let preview = recommend();
    let rows = array(&preview, "actions");
    assert_eq!(rows.len(), 1, "{preview:?}");
    let files = array(&rows[0], "files");
    assert_eq!(files.len(), 1);
    assert_eq!(text(&files[0], &["path"]), CARGO);
    let extra = "target/sub/pyvenv.cfg";
    write(&w, extra, "home = /usr/bin\n");
    let changed = w.run(&argv(&preview, "apply_argv")[1..], &[1]);
    assert_eq!(text(&changed, &["code"]), "cleanup/changed");
    assert!(w.tree.join(CARGO).exists());
    fs::remove_file(w.tree.join(extra)).unwrap();
    let result = w.run(&argv(&recommend(), "apply_argv")[1..], &[0]);
    assert_eq!(
        text(&array(&result, "actions")[0], &["result"]),
        "output_archived"
    );
    assert!(!w.tree.join(CARGO).exists());
    assert_eq!(kept.each_ref().map(|d| snapshot(d)), before);
    w.pristine();
}
