//! A recycle is exact, and the warmest tree is the one picked.

use super::*;

// ------------------------------------------------------------------ main

/// The whole promise on one tree: c1 -> c2 (every kind of change), the
/// build output kept by inode and mtime, the previous agent's files saved
/// and removed and restorable elsewhere, its branch untouched.
#[test]
fn recycling_is_exact_keeps_build_output_and_rescues_the_rest() {
    if !sudo_ok("recycling_is_exact_keeps_build_output_and_rescues_the_rest") {
        return;
    }
    let (w, c1, c2) = world("main");
    let ws = agent_day(&w, "agent-1", &c1);
    // Generated local build routing is owner configuration, not output.
    // Even when ignored by Git it must be rescued, then cleared.
    let exclude = w.git(&ws, &["rev-parse", "--git-path", "info/exclude"]);
    let exclude = std::path::PathBuf::from(exclude.trim());
    let exclude = if exclude.is_absolute() {
        exclude
    } else {
        ws.join(exclude)
    };
    use std::io::Write as _;
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(exclude)
            .unwrap(),
        "/.cargo/config.toml"
    )
    .unwrap();
    fs::create_dir_all(ws.join(".cargo")).unwrap();
    let generated = "[build]\ntarget-dir = \"../slot-build-output\"\n";
    fs::write(ws.join(".cargo/config.toml"), generated).unwrap();
    let built = identity(&ws.join("target/debug/app"));
    let module = identity(&ws.join("node_modules/left-pad/index.js"));
    let unchanged = identity(&ws.join("keep/k05.txt"));
    let changed = identity(&ws.join("src/main.rs"));
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--sudo-scan",
            "--rev",
            &c2,
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled", "{doc:?}");
    assert_eq!(text(&doc, &["workspace", "path"]), ws.to_str().unwrap());
    assert_eq!(text(&doc, &["workspace", "state"]), "ready");
    // A durable recycle reports its barriers: every file it synced before
    // placing is one, and the touched directories and records add more.
    let barrier = |key: &str| get(&doc, &["barriers", key]).as_int().unwrap();
    assert!(
        barrier("files") >= get(&doc, &["synced_files"]).as_int().unwrap(),
        "{doc:?}"
    );
    assert!(barrier("directories") > 0, "{doc:?}");
    assert_eq!(
        barrier("total"),
        barrier("files") + barrier("directories") + barrier("filesystems")
    );
    assert_eq!(
        text(&doc, &["workspace", "recycled_from", "name"]),
        "agent-1"
    );
    assert_exact(&w, &ws, &c2);
    // Warm: the build output is the very same files.
    assert_eq!(identity(&ws.join("target/debug/app")), built);
    assert_eq!(identity(&ws.join("node_modules/left-pad/index.js")), module);
    assert!(ws.join("target/debug/.fingerprint/app/dep").is_file());
    // An unchanged tracked file kept its inode and mtime; a changed one is
    // a new file with a new mtime.
    assert_eq!(identity(&ws.join("keep/k05.txt")), unchanged);
    let now = identity(&ws.join("src/main.rs"));
    assert_ne!(now.0, changed.0);
    assert!(now.1 > changed.1);
    // The previous agent's files are gone from the tree.
    for gone in [
        ".env",
        "settings.local",
        ".claude",
        "notes",
        ".cargo/config.toml",
    ] {
        assert!(!ws.join(gone).exists(), "{gone} is still there");
    }
    // The branch and the records.
    assert_eq!(w.git(&ws, &["branch", "--show-current"]).trim(), "agent-2");
    assert_eq!(head(&w, "refs/heads/agent-1"), c1, "the old branch moved");
    let old = record_by_name(&w, "agent-1");
    assert_eq!(text(&old, &["state"]), "recycled");
    assert_eq!(text(&old, &["recycle", "into_name"]), "agent-2");
    let new = record_by_name(&w, "agent-2");
    assert_eq!(text(&new, &["backend"]), "recycled");
    let marker = fs::read_to_string(ws.join(".checkpoint-workspace")).unwrap();
    assert!(marker.contains(text(&new, &["workspace_id"])), "{marker}");
    // ws list shows both for what they are.
    let out = ck(&w, &["ws", "list", "--all"]);
    assert!(out.stdout.contains("RECYCLED"), "{}", out.stdout);
    // ws status of the new one is clean of anything unsaved but its own.
    let out = ck(&w, &["ws", "path", "agent-2"]);
    assert_eq!(out.stdout.trim(), ws.to_str().unwrap());
    // The previous agent's work comes back elsewhere, whole.
    let back = w.base.join("agent-1-back");
    let id = text(&old, &["workspace_id"]).to_string();
    let out = ck(
        &w,
        &[
            "ws",
            "restore",
            &id,
            "--to",
            back.to_str().unwrap(),
            "--yes",
            "--json",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(back.join(".env")).unwrap(),
        "SECRET=hunter2\n"
    );
    assert_eq!(
        fs::read_to_string(back.join(".claude/settings.local.json")).unwrap(),
        "{\"agent\": \"one\"}\n"
    );
    assert_eq!(
        fs::read_to_string(back.join("notes/HANDOFF.md")).unwrap(),
        "what I was doing\n"
    );
    assert_eq!(
        fs::read_to_string(back.join("README.md")).unwrap(),
        "the project, edited and not committed\n"
    );
    assert!(fs::read_to_string(back.join("settings.local")).is_ok());
    assert_eq!(
        fs::read_to_string(back.join(".cargo/config.toml")).unwrap(),
        generated
    );
    assert!(
        !back.join("target").exists(),
        "build output is never rescued"
    );
    // Back on its own branch, with its edit showing.
    assert_eq!(
        w.git(&back, &["branch", "--show-current"]).trim(),
        "agent-1"
    );
    assert!(w
        .git(&back, &["status", "--porcelain"])
        .contains(" M README.md"));
}

/// The same commit: nothing is rewritten, every tracked file keeps its
/// inode; only the previous agent's own files go.
#[test]
fn the_same_commit_rewrites_nothing() {
    if !sudo_ok("the_same_commit_rewrites_nothing") {
        return;
    }
    let (w, c1, _) = world("same");
    let ws = agent_day(&w, "agent-1", &c1);
    // The uncommitted edit makes README.md the one file to rewrite.
    write(&ws, "README.md", "the project\n");
    let before = identity(&ws.join("src/main.rs"));
    let touched = ws.join("keep/k05.txt");
    fs::File::options()
        .write(true)
        .open(&touched)
        .unwrap()
        // An hour ahead: the stamp stays inside the racy margin (2 s before
        // the proof walk starts) however long the run takes to get there.
        // Five seconds was not enough under a loaded full suite: a slow
        // holder scan put the walk past it and the stamp was rightly trusted.
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))
        .unwrap();
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--sudo-scan",
            "--rev",
            &c1,
        ],
    );
    assert_eq!(get(&doc, &["written"]).as_int(), Some(0), "{doc:?}");
    // Review round 1, finding 8: a kept file changed (here touched, its
    // bytes the same) within the racy margin of the proof is read again,
    // not trusted by its stamp.
    assert!(get(&doc, &["rehashed"]).as_int().unwrap() > 0, "{doc:?}");
    assert_exact(&w, &ws, &c1);
    assert_eq!(identity(&ws.join("src/main.rs")), before);
}

/// c2 -> c1: every change the other way (directories back to files and
/// files back to directories, modes, links, a bulk delete).
#[test]
fn the_other_way_round_is_exact_too() {
    if !sudo_ok("the_other_way_round_is_exact_too") {
        return;
    }
    let (w, c1, c2) = world("reverse");
    let ws = agent_day(&w, "agent-1", &c2);
    let doc = ok(
        &w,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--sudo-scan",
            "--rev",
            &c1,
            "--detach",
        ],
    );
    assert_eq!(text(&doc, &["action"]), "recycled");
    assert_exact(&w, &ws, &c1);
    assert!(w.git(&ws, &["branch", "--show-current"]).trim().is_empty());
    assert_eq!(head(&w, "refs/heads/agent-1"), c2);
}

// ------------------------------------------------------------- choosing

/// Auto-pick takes the released tree whose commit differs least.
#[test]
fn the_warmest_tree_is_picked() {
    if !sudo_ok("the_warmest_tree_is_picked") {
        return;
    }
    let (w, c1, c2) = world("pick");
    let far = agent_day(&w, "far", &c1);
    let near = agent_day(&w, "near", &c2);
    let doc = ok(&w, &["ws", "new", "next", "--recycle", "--sudo-scan"]);
    assert_eq!(text(&doc, &["workspace", "path"]), near.to_str().unwrap());
    assert_eq!(text(&doc, &["workspace", "recycled_from", "name"]), "near");
    assert_eq!(text(&record_by_name(&w, "far"), &["state"]), "ready");
    assert!(far.join(".env").is_file(), "the other tree is untouched");
    assert_exact(&w, &near, &c2);
}

/// Nothing released: a fresh workspace, and the output says why;
/// `--no-fallback` and `--recycle-from` refuse instead.
#[test]
fn nothing_to_recycle_makes_a_fresh_workspace() {
    if !sudo_ok("nothing_to_recycle_makes_a_fresh_workspace") {
        return;
    }
    let (w, c1, _) = world("fallback");
    ok(&w, &["ws", "new", "busy", "--rev", &c1, "--no-sync"]);
    let out = ck(
        &w,
        &[
            "ws",
            "new",
            "x",
            "--recycle",
            "--sudo-scan",
            "--no-fallback",
        ],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-none");
    let out = ck(
        &w,
        &["ws", "new", "x", "--recycle-from", "busy", "--sudo-scan"],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(out.code_word(), "ws/recycle-not-released");
    let doc = ok(&w, &["ws", "new", "x", "--recycle", "--sudo-scan"]);
    assert_eq!(get(&doc, &["recycle", "fallback"]).as_bool(), Some(true));
    let method = if cfg!(windows) { "git" } else { "fast" };
    assert_eq!(text(&doc, &["method"]), method);
    assert_eq!(
        text(&doc, &["workspace", "path"]),
        w.slot("slot-02").to_str().unwrap()
    );
}

/// An ignored old configuration cannot shadow the target commit's tracked
/// configuration, and the old owner's custom settings remain in the rescue.
#[test]
fn tracked_target_cargo_configuration_replaces_rescued_local_configuration() {
    if !sudo_ok("tracked_target_cargo_configuration_replaces_rescued_local_configuration") {
        return;
    }
    let (w, c1, _) = world("cargo-config");
    use std::io::Write as _;
    writeln!(
        fs::OpenOptions::new()
            .append(true)
            .open(w.proj().join(".git/info/exclude"))
            .unwrap(),
        "/.cargo/config.toml"
    )
    .unwrap();
    let target = "[build]\njobs = 2\n";
    write(&w.proj(), ".cargo/config.toml", target);
    w.git(&w.proj(), &["add", "-f", ".cargo/config.toml"]);
    w.git(
        &w.proj(),
        &["commit", "-q", "-m", "tracked cargo configuration"],
    );
    let commit = head(&w, "HEAD");
    let ws = agent_day(&w, "before", &c1);
    let local = "[build]\ntarget-dir = \"../old-output\"\n[alias]\nquick = \"check\"\n";
    write(&ws, ".cargo/config.toml", local);
    ok(
        &w,
        &[
            "ws",
            "new",
            "after",
            "--recycle-from",
            "before",
            "--sudo-scan",
            "--rev",
            &commit,
        ],
    );
    assert_exact(&w, &ws, &commit);
    assert_eq!(
        fs::read_to_string(ws.join(".cargo/config.toml")).unwrap(),
        target
    );
    let old = record_by_name(&w, "before");
    let id = text(&old, &["workspace_id"]);
    let back = w.base.join("configuration-rescue");
    ok(
        &w,
        &["ws", "restore", id, "--to", back.to_str().unwrap(), "--yes"],
    );
    assert_eq!(
        fs::read_to_string(back.join(".cargo/config.toml")).unwrap(),
        local
    );
}
