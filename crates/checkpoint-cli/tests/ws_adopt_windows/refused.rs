//! What a later reclaim must not touch, or could not remove, is refused. The
//! folder, the registry and the heads are then as they were.

use super::bindlink::bind_or_skip;
use super::holder::ForeignPoint;
use super::*;

/// `given`, whose tree is `tree`, is refused `code`, with a name and without,
/// and nothing anywhere has changed. Returns the message.
fn refused_with(
    sb: &Sandbox,
    env: &[(&str, &str)],
    given: &str,
    tree: &Path,
    store: &[&str],
    code: &str,
) -> String {
    let (before, stored_before) = (seen(tree), stored(sb));
    let mut message = String::new();
    for more in [&[][..], &["--name", "mine"]] {
        let args = [&["ws", "adopt", given, "--json"], store, more].concat();
        let out = sb.ckpt_env(env, &args);
        let exit = if code == "ws/cannot-tell" { 3 } else { 1 };
        assert_eq!(out.code, exit, "{given}: {}{}", out.stdout, out.stderr);
        let doc = json(&out);
        assert_eq!(text(&doc, &["code"]), code, "{given}: {}", out.stdout);
        message = text(&doc, &["message"]).to_string();
        assert!(!message.contains("  "), "{message}");
        // Nothing is advised that Windows refuses, or that is a Linux command.
        // (`--abandon` is right only for a restore, in another store.)
        let abandon = message.contains("--abandon") && code != "ws/other-store";
        assert!(!abandon, "{message}");
        for wrong in ["--continue", "rm -", "mv ", "<"] {
            assert!(!message.contains(wrong), "{message}");
        }
    }
    unchanged(&seen(tree), &before);
    assert_eq!(stored(sb), stored_before, "{given}: the store");
    message
}

fn refused(sb: &Sandbox, tree: &Path, code: &str) -> String {
    refused_with(sb, &[], path_text(tree), tree, &[], code)
}

/// It is fine once `undo` has been done: the refusal was for that one thing.
fn then_adopted(sb: &Sandbox, tree: &Path, undo: impl FnOnce()) {
    undo();
    assert_eq!(
        text(&adopts(sb, path_text(tree)), &["action"]),
        "registered"
    );
}

#[test]
fn entries_of_another_account() {
    for entry in ["src/lib.rs", "target/deep/er", ""] {
        let sb = Sandbox::new("adopt-owner");
        let tree = sb.tree("alpha");
        let entry = tree.join(entry);
        let entry = path_text(&entry).trim_end_matches('\\');
        // SYSTEM, whoever runs this.
        run("icacls", &[&entry, &"/setowner", &"*S-1-5-18"]);
        let said = refused(&sb, &tree, "ws/adopt-foreign-owner");
        assert!(
            said.contains("1 entry") && said.contains("S-1-5-18"),
            "{said}"
        );
        // The way out that it names.
        let takeown = said
            .split('`')
            .find(|part| part.starts_with("takeown "))
            .expect("the command");
        let out = shell::pasted(&sb.0, &format!("{takeown} | Out-Null"));
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        then_adopted(&sb, &tree, || {});
    }
}

#[test]
fn a_parent_that_others_can_change() {
    let sb = Sandbox::new("adopt-parent");
    let tree = sb.ws_dir().join("open").join("alpha");
    std::fs::create_dir_all(&tree).unwrap();
    let parent = tree.parent().unwrap();
    for right in ["(F)", "(DC)", "(WDAC)", "(WO)", "(OI)(CI)(IO)(F)"] {
        let grant = format!("*S-1-1-0:{right}");
        run("icacls", &[&parent, &"/grant", &grant]);
        let said = refused(&sb, &tree, "ws/adopt-parent-unsafe");
        assert!(said.contains(path_text(parent)), "{right}: {said}");
        run("icacls", &[&parent, &"/remove", &"*S-1-1-0"]);
    }
    // As for `ws new`: what most folders of a second drive have (W28).
    then_adopted(&sb, &tree, || {
        run("icacls", &[&parent, &"/grant", &"*S-1-1-0:(OI)(CI)(M)"]);
    });
}

/// The same folder through a network share is on a network file system.
#[test]
fn a_folder_that_is_not_on_a_local_volume() {
    let sb = Sandbox::new("adopt-share");
    let tree = sb.tree("alpha");
    let (drive, rest) = path_text(&tree).split_once(":\\").unwrap();
    let share = format!(r"\\localhost\{drive}$\{rest}");
    if std::fs::metadata(&share).is_err() {
        eprintln!("SKIP-LOUD: {share} is not reachable; the network leg did not run");
        return;
    }
    // Nothing there can be shown to be no bind link, which is asked first.
    let code = "fs/mount-guard-unavailable";
    let said = refused_with(&sb, &[], &share, &tree, &[], code);
    assert!(said.contains("NTFS volumes"), "{said}");
}

#[test]
fn a_folder_that_a_sync_client_keeps() {
    for marked in ["synced", "synced/alpha"] {
        let sb = Sandbox::new("adopt-cloud");
        let tree = sb.ws_dir().join("synced").join("alpha");
        write(&tree, "a.txt", "a\n");
        let marked = sb.ws_dir().join(marked);
        run("attrib", &[&"+O", &marked]);
        let said = refused(&sb, &tree, "ws/adopt-cloud-sync");
        assert!(said.contains("OneDrive"), "{said}");
        then_adopted(&sb, &tree, || {
            run("attrib", &[&"-O", &marked]);
        });
    }
}

fn exact_names(folder: &Path, on: &str) {
    let args: [&dyn AsRef<std::ffi::OsStr>; 4] = [&"file", &"setCaseSensitiveInfo", &folder, &on];
    run("fsutil", &args);
}

#[test]
fn case_sensitive_folders() {
    for exact in ["", "alpha", "alpha/target/deep"] {
        let sb = Sandbox::new("adopt-case");
        let exact = sb.ws_dir().join(exact);
        std::fs::create_dir_all(&exact).unwrap();
        exact_names(&exact, "enable");
        let tree = sb.tree("alpha");
        let deep = exact.starts_with(&tree) && exact != tree;
        let code = match deep {
            true => "fs/case-sensitive-directory",
            false => "ws/adopt-case-sensitive",
        };
        // Each folder in turn: `er`, made in `deep`, took it over.
        for at in ["target/deep", "target/deep/er"] {
            let said = refused(&sb, &tree, code);
            if !deep {
                break;
            }
            assert!(said.contains(&format!("{at}\"")), "{said}");
            let command = said
                .split('`')
                .find(|part| part.starts_with("fsutil "))
                .expect("the command");
            let out = shell::pasted(&sb.0, command);
            assert_eq!(out.code, 0, "{command}: {}{}", out.stdout, out.stderr);
        }
        if deep {
            then_adopted(&sb, &tree, || {});
        }
    }
}

/// The folder itself is like any other, and the one it is in is not.
#[test]
fn a_case_sensitive_parent_of_an_ordinary_folder() {
    let sb = Sandbox::new("adopt-case-parent");
    let parent = sb.ws_dir().join("exact");
    let tree = parent.join("alpha");
    std::fs::create_dir_all(&parent).unwrap();
    exact_names(&parent, "enable");
    std::fs::create_dir(&tree).unwrap();
    exact_names(&tree, "disable");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    let said = refused(&sb, &tree, "ws/adopt-case-sensitive");
    assert!(!said.contains(path_text(&tree)), "{said}");
}

#[test]
fn bind_links() {
    // At the top, below it, and on the way to it.
    for at in ["alpha", "alpha/target/bound", "above"] {
        let sb = Sandbox::new("adopt-bind");
        let outside = sb.0.join("outside");
        write(&outside, "keep.txt", "somebody's\n");
        write(&outside, "below/keep.txt", "somebody's\n");
        let tree = sb.tree("alpha");
        let at = sb.ws_dir().join(at);
        std::fs::create_dir_all(&at).unwrap();
        let before = seen(&outside);
        let Some(link) = bind_or_skip(&at, &outside, false) else {
            return;
        };
        if at.ends_with("above") {
            let behind = at.join("below");
            let out = adopt(&sb, path_text(&behind), &[]);
            assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
            assert_eq!(text(&json(&out), &["code"]), "fs/mount-boundary");
        } else {
            let out = adopt(&sb, path_text(&tree), &[]);
            assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
            assert_eq!(text(&json(&out), &["code"]), "fs/mount-boundary");
            assert!(records(&sb).is_empty());
        }
        drop(link);
        unchanged(&seen(&outside), &before);
        assert!(!tree.join(MARKER).exists() && records(&sb).is_empty());
        then_adopted(&sb, &tree, || {});
    }
}

/// A junction or a link that is named itself, however it ends.
#[test]
fn a_link_as_the_folder() {
    let sb = Sandbox::new("adopt-link");
    let tree = sb.tree("alpha");
    let junction = sb.ws_dir().join("junction");
    ws_sandbox::link_dir(&tree, &junction);
    let symlink = sb.ws_dir().join("symlink");
    std::os::windows::fs::symlink_dir(&tree, &symlink).unwrap();
    for link in [&junction, &symlink] {
        for end in ["", r"\", r"\.", r"\src\.."] {
            let given = format!("{}{end}", path_text(link));
            let said = refused_with(&sb, &[], &given, &tree, &[], "ws/adopt-link");
            // The command it gives is for the folder.
            let command = shell::advised(&said, "--store=");
            assert_eq!(command.len(), 1, "{said}");
            assert!(command[0].contains(path_text(&tree)), "{said}");
        }
    }
    let said = refused_with(&sb, &[], path_text(&junction), &tree, &[], "ws/adopt-link");
    let out = shell::pasted(&sb.0, shell::advised(&said, "--store=")[0]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&records(&sb)[0], &["path"]), path_text(&tree));
    ws_sandbox::unlink_dir(&junction);
    std::fs::remove_dir(&symlink).unwrap();
}

#[test]
fn the_project_and_its_folders() {
    let sb = Sandbox::new("adopt-project");
    let project = sb.project();
    write(&project, "part/a.txt", "a\n");
    for given in [
        path_text(&project).to_string(),
        path_text(&project).to_uppercase(),
        format!("{}/", path_text(&project).replace('\\', "/")),
        ".".to_string(),
    ] {
        refused_with(&sb, &[], &given, &project, &[], "ws/adopt-project-root");
    }
    let part = project.join("part");
    refused(&sb, &part, "ws/adopt-project-folder");
    refused(&sb, &sb.store(), "ws/inside-store");
    refused(&sb, &sb.store().join("heads"), "ws/inside-store");
    // What holds the project holds the store.
    refused(&sb, &sb.0, "ws/store-inside-tree");
    // One with a repository of its own is a working tree, also there.
    git(&part, &["init", "-q"]);
    then_adopted(&sb, &part, || {});
}

/// A store that is not in its project: where that is, its last save says.
#[test]
fn the_project_of_a_store_that_is_elsewhere() {
    let sb = Sandbox::new("adopt-elsewhere");
    let store = sb.0.join("stores").join("demo");
    let project = sb.0.join("holds").join("the-project");
    write(&project, "part/a.txt", "a\n");
    let store = path_text(&store);
    let of_store = ["--store", store];
    for args in [
        &["init", "--project", "demo", "--store", store][..],
        &["save", "--root", path_text(&project), "--store", store],
    ] {
        let out = sb.ckpt(args);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    }
    let before = everything(Path::new(store));
    for (tree, code) in [
        (project.clone(), "ws/adopt-project-root"),
        (project.join("part"), "ws/adopt-project-folder"),
        (
            project.parent().unwrap().to_path_buf(),
            "ws/contains-workspace",
        ),
    ] {
        refused_with(&sb, &[], path_text(&tree), &tree, &of_store, code);
    }
    let now = everything(Path::new(store));
    let heads = |all: &BTreeMap<String, Entry>| -> Vec<_> {
        let heads = all.iter().filter(|(path, _)| path.starts_with("heads"));
        heads.map(|(p, e)| (p.clone(), e.clone())).collect()
    };
    assert_eq!(heads(&now), heads(&before));
    assert!(now.keys().all(|path| !path.starts_with("workspaces/ws-")));
}

#[test]
fn a_folder_of_or_around_another_workspace() {
    let sb = Sandbox::new("adopt-nested");
    let tree = sb.tree("alpha");
    adopts(&sb, path_text(&tree));
    let said = refused(&sb, &tree.join("src"), "ws/inside-workspace");
    assert!(said.contains("the workspace alpha"), "{said}");
    let said = refused(&sb, &sb.ws_dir(), "ws/contains-workspace");
    assert!(said.contains(MARKER), "{said}");
    // Its marker is gone, and the registry knows it all the same.
    std::fs::remove_file(tree.join(MARKER)).unwrap();
    let said = refused(&sb, &sb.ws_dir(), "ws/contains-workspace");
    assert!(said.contains("the workspace alpha"), "{said}");
}

/// Workspaces and stores of somebody else, which this store knows nothing of.
#[test]
fn what_belongs_to_another_store() {
    let sb = Sandbox::new("adopt-other");
    let other = Sandbox::new("adopt-other-store");
    let tree = sb.ws_dir().join("theirs").join("alpha");
    write(&tree, "a.txt", "a\n");
    let id = text(
        &adopts(&other, path_text(&tree)),
        &["workspace", "workspace_id"],
    )
    .to_string();
    let said = refused(&sb, &tree, "ws/other-store");
    assert!(said.contains(path_text(&other.store())), "{said}");
    refused(&sb, tree.parent().unwrap(), "ws/contains-workspace");
    // Moved: still that workspace.
    let moved = sb.ws_dir().join("moved");
    std::fs::rename(&tree, &moved).unwrap();
    refused(&sb, &moved, "ws/other-store");
    std::fs::rename(&moved, &tree).unwrap();
    // A copy is not, while the workspace stands.
    let copy = sb.ws_dir().join("copy");
    std::fs::create_dir(&copy).unwrap();
    std::fs::copy(tree.join(MARKER), copy.join(MARKER)).unwrap();
    assert_eq!(
        text(&adopts(&sb, path_text(&copy)), &["action"]),
        "registered"
    );
    assert_eq!(text(&other.record(&id), &["state"]), "ready");
    assert_eq!(records(&other).len(), 1);

    // The store is gone: nobody can tell, and the way out works.
    drop(other);
    let said = refused(&sb, &tree, "ws/other-store");
    let remove = said
        .split('`')
        .find(|part| part.starts_with("[IO.File]::Delete("))
        .expect("the command");
    assert_eq!(shell::pasted(&sb.0, remove).code, 0);
    then_adopted(&sb, &tree, || {});

    // Another project, with its store, at the top or below it.
    let theirs = sb.ws_dir().join("their-project");
    for at in [theirs.clone(), theirs.join("deep/er")] {
        write(&at, ".CHECKPOINTS/store.json", "{}\n");
        let said = refused(&sb, &theirs, "ws/contains-workspace");
        assert!(said.contains(".CHECKPOINTS"), "{said}");
        std::fs::remove_dir_all(at.join(".CHECKPOINTS")).unwrap();
    }
}

/// A restore of another store has put its tree there and is not finished: its
/// record has the marker's nonce under the restore, not as its own yet.
#[test]
fn a_tree_that_another_store_is_restoring() {
    let sb = Sandbox::new("adopt-restored");
    let other = Sandbox::new("adopt-restored-other");
    let tree = sb.ws_dir().join("theirs").join("alpha");
    write(&tree, "a.txt", "a\n");
    let made = adopts(&other, path_text(&tree));
    let id = text(&made, &["workspace", "workspace_id"]).to_string();
    let out = other.ckpt(&["ws", "reclaim", &id, "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let seam = "ws-restore:placed-record-unfinished";
    let out = other.ckpt_crash(seam, &["ws", "restore", &id, "--yes"]);
    assert!(out.stdout.contains(seam), "{}{}", out.stdout, out.stderr);
    let said = refused(&sb, &tree, "ws/other-store");
    let finish = shell::advised(&said, "--yes");
    assert_eq!(finish.len(), 1, "{said}");
    assert_eq!(shell::pasted(&sb.0, finish[0]).code, 0, "{said}");
    assert_eq!(text(&other.record(&id), &["state"]), "ready");
}

#[test]
fn a_home_folder_and_what_holds_one() {
    let sb = Sandbox::new("adopt-home");
    let home = sb.ws_dir().join("users").join("me");
    write(&home, "work/alpha/a.txt", "a\n");
    let short = path_text(&home).to_uppercase();
    for var in ["USERPROFILE", "HOME"] {
        let env = [(var, short.as_str())];
        for tree in [&home, &home.parent().unwrap().to_path_buf()] {
            let given = path_text(tree);
            refused_with(&sb, &env, given, tree, &[], "ws/adopt-home");
        }
    }
    let drive = [
        ("HOMEDRIVE", &path_text(&home)[..2]),
        ("HOMEPATH", &path_text(&home)[2..]),
    ];
    refused_with(&sb, &drive, path_text(&home), &home, &[], "ws/adopt-home");
    // A folder in it is like any other.
    let work = home.join("work").join("alpha");
    let args = ["ws", "adopt", path_text(&work)];
    let out = sb.ckpt_env(&[("USERPROFILE", short.as_str())], &args);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

/// A drive whose root is some folder is that folder; the root of a real one is
/// refused in `registry::adopt_windows`, where no test writes to one.
#[test]
fn ckpts_own_folders() {
    let sb = Sandbox::new("adopt-own");
    for name in [".ckpt-trash", ".ckpt-wsnew-ws-1-2"] {
        let tree = sb.ws_dir().join(name).join("0123456789abcdef");
        write(&tree, "a.txt", "a\n");
        refused(&sb, &tree, "ws/adopt-ckpt-folder");
    }
}

/// Reparse points that are no links, and placeholders, deep in the part that
/// nothing saves: the removal would stop there.
#[test]
fn what_a_removal_would_stop_at() {
    let sb = Sandbox::new("adopt-foreign");
    let tree = sb.tree("alpha");
    for entry in ["target/debug/big.bin", "target/deep", "src/lib.rs"] {
        let point = ForeignPoint::set(&tree.join(entry));
        // `seen` reads it like the rest.
        let said = refused(&sb, &tree, "fs/reparse-point-refused");
        assert!(said.contains(entry), "{said}");
        drop(point);
    }
    let env = [
        ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
        ("CHECKPOINT_TEST_OFFLINE_IS_RECALLED", "1"),
    ];
    let cloud = tree.join("target/deep/er/y.o");
    run("attrib", &[&"+O", &cloud]);
    let code = "fs/reparse-point-refused";
    refused_with(&sb, &env, path_text(&tree), &tree, &[], code);
    run("attrib", &[&"-O", &cloud]);
    then_adopted(&sb, &tree, || {});
}

#[test]
fn what_cannot_be_looked_at() {
    let sb = Sandbox::new("adopt-unread");
    let tree = sb.tree("alpha");
    let before = seen(&tree);
    let guard = ws_sandbox::unreadable(&tree.join("target/deep")).unwrap();
    let stored_before = stored(&sb);
    let out = adopt(&sb, path_text(&tree), &[]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["code"]), "ws/cannot-tell");
    assert!(text(&doc, &["message"]).contains("target/deep"), "{doc:?}");
    assert_eq!(stored(&sb), stored_before);
    drop(guard);
    assert!(!tree.join(MARKER).exists());
    same(
        &everything(&tree),
        &before
            .into_iter()
            .filter(|(p, _)| p != ".")
            .map(|(p, s)| (p, s.0))
            .collect(),
    );
    then_adopted(&sb, &tree, || {});
}

/// Streams are in no checkpoint, but they do not stop a removal that a person
/// asks for, whose plan counts them: the folder is taken, and they are told.
#[test]
fn named_streams_are_told_and_do_not_refuse() {
    let sb = Sandbox::new("adopt-streams");
    let tree = sb.tree("alpha");
    std::fs::write(
        tree.join("src/lib.rs:Zone.Identifier"),
        "[ZoneTransfer]\r\n",
    )
    .unwrap();
    let plain = adopts(&sb, path_text(&tree));
    assert_eq!(ws_sandbox::int(&plain, &["named_streams", "entries"]), 0);
    std::fs::write(tree.join("target/deep/er/y.o:late"), "x").unwrap();
    let told = adopts(&sb, path_text(&tree));
    assert_eq!(ws_sandbox::int(&told, &["named_streams", "entries"]), 1);
    let out = sb.ckpt(&["ws", "adopt", path_text(&tree)]);
    assert!(
        out.stdout.contains("target/deep/er/y.o: late")
            && out.stdout.contains("`ws save` does not save those"),
        "{}",
        out.stdout
    );
}

/// The tree of a workspace that a stale reclaim took away is not made another
/// one, at its own path or where somebody moved it.
#[test]
fn the_tree_of_a_quarantined_workspace() {
    let sb = Sandbox::new("adopt-quarantined");
    let tree = sb.tree("alpha");
    let id = text(
        &adopts(&sb, path_text(&tree)),
        &["workspace", "workspace_id"],
    )
    .to_string();
    let args = [
        "ws", "reclaim", "--stale", "--yes", "--idle", "0s", "--json",
    ];
    let out = sb.ckpt(&args);
    assert_eq!(
        text(&sb.record(&id), &["state"]),
        "quarantined",
        "{}",
        out.stdout
    );
    // Something new at its path.
    write(&tree, "new.txt", "new\n");
    let said = refused(&sb, &tree, "ws/quarantined");
    let back = shell::advised(&said, "--move-back");
    assert_eq!(back.len(), 1, "{said}");
    std::fs::remove_dir_all(&tree).unwrap();
    // The tree itself, moved by hand.
    let held = ws_sandbox::trash_of(&sb.ws_dir());
    let moved = sb.ws_dir().join("by-hand");
    std::fs::rename(&held, &moved).unwrap();
    refused(&sb, &moved, "ws/quarantined");
    std::fs::rename(&moved, &held).unwrap();
    let out = shell::pasted(&sb.0, back[0]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
    assert_eq!(
        text(&adopts(&sb, path_text(&tree)), &["action"]),
        "already_registered"
    );
}
