//! `ckpt ws save` refuses while a restore is interrupted (docs/HAZARDS.md R7):
//! a workspace may be the very tree the restore was into, and saving it would
//! record a half-switched tree on the workspace's line. (macOS does not run
//! `ws save` yet.)
#![cfg(any(target_os = "linux", windows))]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use ws_sandbox::Sandbox;

#[test]
fn ws_save_refuses_while_a_restore_into_the_workspace_is_interrupted() {
    let sb = Sandbox::new("ws-save-guard");
    let tree = sb.tree("w1");
    sb.adopt(&tree);
    std::fs::write(tree.join("src/lib.rs"), "pub fn edited() {}\n").unwrap();
    std::fs::write(tree.join("docs/notes.md"), "edited notes\n").unwrap();
    // A real interruption: a restore of the project's checkpoint into the
    // workspace tree, killed after its first write.
    let killed = sb.ckpt_crash(
        "restore:mid-write",
        &[
            "restore-files",
            "main",
            "--root",
            tree.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    assert!(sb.store().join("restore/restore-intent.json").exists());

    let before = std::fs::read_dir(sb.store().join("heads")).unwrap().count();
    let out = sb.ckpt(&["ws", "save", "w1"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/interrupted-restore-present"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("--continue"), "{}", out.stderr);
    assert_eq!(
        std::fs::read_dir(sb.store().join("heads")).unwrap().count(),
        before,
        "no head was written"
    );

    // Resolved, it saves.
    let done = sb.ckpt(&["restore-files", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    let saved = sb.ckpt(&["ws", "save", "w1"]);
    assert_eq!(saved.code, 0, "{}{}", saved.stdout, saved.stderr);
}

/// HAZARDS H135: an interrupted restore into one workspace no longer
/// freezes `ws save` of another; the interrupted one still refuses.
#[test]
fn ws_save_of_another_workspace_runs_beside_an_interrupted_restore() {
    let sb = Sandbox::new("ws-save-beside");
    let w1 = sb.tree("w1");
    let w2 = sb.tree("w2");
    sb.adopt(&w1);
    sb.adopt(&w2);
    std::fs::write(w1.join("src/lib.rs"), "pub fn edited() {}\n").unwrap();
    std::fs::write(w2.join("src/lib.rs"), "pub fn other() {}\n").unwrap();
    let killed = sb.ckpt_crash(
        "restore:mid-write",
        &[
            "restore-files",
            "main",
            "--root",
            w1.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_ne!(killed.code, 0, "{}", killed.stderr);
    assert!(sb.store().join("restore/restore-intent.json").exists());

    let beside = sb.ckpt(&["ws", "save", "w2"]);
    assert_eq!(beside.code, 0, "{}{}", beside.stdout, beside.stderr);
    let over = sb.ckpt(&["ws", "save", "w1"]);
    assert_eq!(over.code, 1, "{}{}", over.stdout, over.stderr);
    assert!(
        over.stderr.contains("ws/interrupted-restore-present"),
        "{}",
        over.stderr
    );
}

/// `ckpt ws reclaim alpha --yes --json`, paused right before the rename;
/// `during` runs while it waits there. Returns the exit code and all it said.
fn reclaim_paused_before_rename(sb: &Sandbox, during: impl FnOnce()) -> (Option<i32>, String) {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let signal = sb.0.join("pause.signal");
    let release = sb.0.join("pause.release");
    let _ = std::fs::remove_file(&signal);
    let _ = std::fs::remove_file(&release);
    let child = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(["ws", "reclaim", "alpha", "--yes", "--json"])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env(
            "CHECKPOINT_PAUSE_AT",
            "ws-reclaim:intent-recorded-before-rename",
        )
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ckpt");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "the pause seam never engaged");
        std::thread::sleep(Duration::from_millis(5));
    }
    during();
    std::fs::write(&release, b"go\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.code(), said)
}

/// The reclaim stopped with the tree where it was and nothing in the trash.
fn tree_not_moved(sb: &Sandbox, tree: &std::path::Path) {
    assert!(tree.join("src/lib.rs").exists(), "the tree was not moved");
    let trash = sb.ws_dir().join(".ckpt-trash");
    let moved = std::fs::read_dir(&trash).map_or(0, |entries| entries.count());
    assert_eq!(moved, 0, "nothing was moved into the trash area");
}

/// HAZARDS R19 (PR #26 review 1, item 2): `ws reclaim --yes` reads the restore
/// record through the shared restore guard it holds, when it plans and in its
/// last look before the rename, and a record it cannot inspect refuses the
/// reclaim (it used to read as "no restore", and the tree was moved). Paused
/// before the rename, the record's name in the held `restore/` is made a
/// directory: the reclaim stops, with the tree where it was.
#[test]
fn ws_reclaim_refuses_when_the_restore_record_cannot_be_inspected() {
    let sb = Sandbox::new("reclaim-record-uninspectable");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    let (code, said) = reclaim_paused_before_rename(&sb, || {
        std::fs::create_dir_all(sb.store().join("restore/restore-intent.json")).unwrap();
    });
    assert_eq!(code, Some(3), "{said}");
    assert!(said.contains("ws/cannot-tell"), "{said}");
    assert!(said.contains("cannot be inspected"), "{said}");
    tree_not_moved(&sb, &tree);
}

/// PR #26 review 2, item 1: a torn restore record (here, cut off mid-JSON) is
/// not "no restore". It may be the record of a restore into this workspace,
/// and `--continue`/`--abort` refuse it, so the reclaim refuses too
/// (`ws/cannot-tell`, exit 3), when it plans and in its last look before the
/// rename, and the workspace stays.
#[test]
fn ws_reclaim_refuses_a_torn_restore_record() {
    let sb = Sandbox::new("reclaim-record-torn");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    let record = sb.store().join("restore/restore-intent.json");
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    // At the plan.
    std::fs::write(&record, b"{\"record_type\": \"restore-in").unwrap();
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(said.contains("ws/cannot-tell"), "{said}");
    assert!(
        said.contains("cannot be read as a restore record"),
        "{said}"
    );
    tree_not_moved(&sb, &tree);
    // And `load --continue` refuses the same record: neither side takes it
    // for nothing.
    let resolve = sb.ckpt(&["load", "--continue", "--dry-run"]);
    assert_ne!(resolve.code, 0, "{}{}", resolve.stdout, resolve.stderr);
    assert!(
        resolve.stderr.contains("restore/intent-unreadable"),
        "{}",
        resolve.stderr
    );
    // In the last look before the rename.
    std::fs::remove_file(&record).unwrap();
    let (code, said) = reclaim_paused_before_rename(&sb, || {
        std::fs::write(&record, b"{\"record_type\": \"restore-in").unwrap();
    });
    assert_eq!(code, Some(3), "{said}");
    assert!(said.contains("ws/cannot-tell"), "{said}");
    assert!(
        said.contains("cannot be read as a restore record"),
        "{said}"
    );
    tree_not_moved(&sb, &tree);
}

/// PR #26 review 2, item 4a: the last look reads the record in the `restore/`
/// the hold was taken in, not whatever is at `<store>/restore` now. Paused
/// before the rename, the held `restore/` is renamed aside (a torn record put
/// in it) and a clean, empty `restore/` put in its place. A read by path finds
/// nothing there and lets the rename through; the read through the hold finds
/// the torn record and refuses.
// Windows: the held directory cannot be renamed, so it cannot be swapped.
#[cfg(not(windows))]
#[test]
fn ws_reclaim_reads_the_held_restore_directory_after_a_swap() {
    let sb = Sandbox::new("reclaim-record-swapped");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    let control = sb.store().join("restore");
    let held = sb.store().join("restore.held");
    let (code, said) = reclaim_paused_before_rename(&sb, || {
        std::fs::rename(&control, &held).unwrap();
        std::fs::write(
            held.join("restore-intent.json"),
            b"{\"record_type\": \"restore-in",
        )
        .unwrap();
        std::fs::create_dir(&control).unwrap();
    });
    assert_eq!(code, Some(3), "{said}");
    assert!(said.contains("ws/cannot-tell"), "{said}");
    assert!(
        said.contains("cannot be read as a restore record"),
        "{said}"
    );
    tree_not_moved(&sb, &tree);
}

/// HAZARDS H64: a folder inside a workspace is a part of the workspace, however
/// the store and the folder are named: its files do not go onto the project's
/// head. (They did: only the workspace's own top was recognised.)
#[test]
fn a_folder_inside_a_workspace_is_not_saved_onto_the_projects_head() {
    let sb = Sandbox::new("save-inside");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let marker = tree.join(".checkpoint-workspace");
    let aside = sb.0.join("aside");
    let store = sb.store();
    let main = || sb.head("main");
    let before = main();
    assert!(before.is_some());
    let refused = |what: &str| {
        for inner in ["src", "target/deep"] {
            let inner = tree.join(inner);
            let root = ["save", "--files", "--root", inner.to_str().unwrap()];
            for stated in [&[][..], &["--store", store.to_str().unwrap()]] {
                let out = sb.ckpt(&[&root[..], stated].concat());
                assert_eq!(out.code, 1, "{what}: {}{}", out.stdout, out.stderr);
                assert!(
                    out.stderr.starts_with("REFUSED [save/workspace-tree]"),
                    "{what}: {}",
                    out.stderr
                );
                assert!(
                    out.stderr.contains(tree.to_str().unwrap()),
                    "{}",
                    out.stderr
                );
                assert_eq!(main(), before, "{what}: the project's head moved");
            }
        }
    };
    refused("registered and marked");
    std::fs::rename(&marker, &aside).unwrap();
    refused("registered");
    std::fs::rename(&aside, &marker).unwrap();
    let record = store.join("workspaces").join(format!("{id}.json"));
    std::fs::rename(&record, &aside).unwrap();
    refused("marked");
    std::fs::rename(&aside, &record).unwrap();
}

/// What the rule above leaves alone: a project with a store of its own inside a
/// workspace, a folder in a workspace of another store that the user pairs with
/// a store by name, a folder of the project, and a folder where a workspace was.
#[test]
fn a_folder_that_is_no_part_of_a_workspace_of_this_store_is_saved_as_stated() {
    let sb = Sandbox::new("save-stated");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    // A project inside the workspace, with its store.
    let inner = tree.join("inner");
    ws_sandbox::write(&inner, "src/a.txt", "a\n");
    let own = inner.join(".checkpoints");
    let (inner, own) = (inner.to_str().unwrap(), own.to_str().unwrap());
    let runs: [&[&str]; 4] = [
        &["init", "--project", "inner", "--store", own],
        &["save", "--files", "--root", inner, "--store", own],
        &[
            "save",
            "--files",
            "--root",
            &format!("{inner}/src"),
            "--store",
            own,
        ],
        &[
            "init",
            "--project",
            "other",
            "--store",
            &format!("{}/other", sb.0.display()),
        ],
    ];
    for args in runs {
        let out = sb.ckpt(args);
        assert_eq!(out.code, 0, "{args:?}: {}{}", out.stdout, out.stderr);
    }
    // Also where the folder above is a workspace of that project's own store.
    let outer = sb.ws_dir().join("outer");
    let project = outer.join("proj");
    ws_sandbox::write(&project, "src/a.txt", "a\n");
    let own = project.join(".checkpoints");
    let named = ["--store", own.to_str().unwrap()];
    let out = sb.ckpt(&[&["init", "--project", "proj"][..], &named].concat());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let store = own.to_str().unwrap().replace('\\', "\\\\");
    let marker = format!(
        "{{\"marker_nonce\":\"0123\",\"schema\":1,\"store\":\"{store}\",\"workspace_id\":\"ws-0123\"}}\n"
    );
    ws_sandbox::write(&outer, ".checkpoint-workspace", &marker);
    ws_sandbox::write(&outer, "beside/b.txt", "b\n");
    for (root, code) in [("proj", 0), ("proj/src", 0), ("beside", 1)] {
        let root = outer.join(root);
        let save = ["save", "--files", "--root", root.to_str().unwrap()];
        let out = sb.ckpt(&[&save[..], &named].concat());
        assert_eq!(out.code, code, "{root:?}: {}{}", out.stdout, out.stderr);
    }
    // A folder of the workspace, stated to be another store's.
    let other = sb.0.join("other");
    let part = tree.join("src");
    let save = |root: &std::path::Path, store: &std::path::Path| {
        let (root, store) = (root.to_str().unwrap(), store.to_str().unwrap());
        let out = sb.ckpt(&["save", "--files", "--root", root, "--store", store]);
        assert_eq!(out.code, 0, "{root}: {}{}", out.stdout, out.stderr);
    };
    save(&part, &other);
    // A folder of the project itself.
    ws_sandbox::write(&sb.project(), "part/b.txt", "b\n");
    save(&sb.project().join("part"), &sb.store());
    // History claims no path: the workspace is gone, and something else is
    // where it was.
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
    if out.code == 0 {
        ws_sandbox::write(&tree, "new/c.txt", "c\n");
        save(&tree.join("new"), &sb.store());
        save(&tree, &sb.store());
    } else {
        panic!("{}{}", out.stdout, out.stderr);
    }
}

/// Two at once, of one workspace: they wait for each other, and its head holds
/// the tree.
#[test]
fn two_saves_of_one_workspace_at_the_same_time() {
    let sb = Sandbox::new("save-twice");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    for round in 0..3 {
        std::fs::write(tree.join("src/lib.rs"), format!("pub fn r{round}() {{}}\n")).unwrap();
        let outs: Vec<_> = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..2)
                .map(|_| scope.spawn(|| sb.ckpt(&["ws", "save", "alpha", "--json"])))
                .collect();
            runs.into_iter().map(|run| run.join().unwrap()).collect()
        });
        let mut did: Vec<String> = Vec::new();
        for out in &outs {
            assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
            did.push(ws_sandbox::text(&ws_sandbox::json(out), &["action"]).to_string());
        }
        did.sort();
        assert_eq!(did, ["saved", "unchanged"], "round {round}");
        let held = sb.restored(&id, &sb.0.join(format!("held-{round}")));
        let lib = held.iter().find(|(path, _)| path == "src/lib.rs").unwrap();
        assert_eq!(lib.1, format!("pub fn r{round}() {{}}\n"));
    }
    assert_eq!(sb.ckpt(&["verify"]).code, 0);
}

/// Windows does not tell `.checkpoints` from `.CHECKPOINTS`: the folder the
/// store is in is its project, whichever the command or the folder has.
#[cfg(windows)]
#[test]
fn the_stores_name_is_read_without_regard_to_case() {
    let sb = Sandbox::bare("save-case");
    let store = sb.project().join(".CHECKPOINTS");
    let named = ["--store", store.to_str().unwrap()];
    // No save yet: the project is the only folder that needs no --root.
    let out = sb.ckpt(&[&["save", "--files"][..], &named].concat());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(sb.head("main").is_some());
    // The project itself may carry a marker.
    ws_sandbox::write(&sb.project(), ".checkpoint-workspace", "{}\n");
    let project = sb.project();
    let root = ["save", "--files", "--root", project.to_str().unwrap()];
    let out = sb.ckpt(&[&root[..], &named].concat());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}
