//! Auto-detected build output, through the compiled binary.
//!
//! A linked worktree with no `.ckptignore` anywhere: what git ignores AND
//! carries a toolchain fingerprint is build output; everything else git
//! ignores (`.env`, `.claude/`, notes, a `build/` with no fingerprint) is
//! project data, rescued and restorable. The one detected policy drives the
//! status, the plan, the rescue, the measurement and the delete, and a
//! resumed reclaim refuses when it changed.
#![cfg(any(target_os = "linux", windows))]

use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;

use super::ws_sandbox::{get, git, git_available, int, json, text, with_origin, write, Sandbox};

const GITIGNORE: &str =
    "target/\nnode_modules/\n.env\n.claude/\nbuild/\nnotes/\nsrc/App/bin/\nsrc/App/obj/\n";
const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
    # This file is a cache directory tag created by cargo.\n";

/// A project repository with no `.ckptignore` (pushed to an origin) and a
/// linked worktree of it, `<ws>/<name>`, holding build output of three
/// toolchains and the git-ignored files that are not build output.
fn world(tag: &str, name: &str) -> Option<(Sandbox, PathBuf)> {
    if !git_available() {
        return None;
    }
    let sb = Sandbox::new(tag);
    let tree = tree_in(&sb, name);
    Some((sb, tree))
}

/// [`world`]'s repository and tree, in `sb`.
fn tree_in(sb: &Sandbox, name: &str) -> PathBuf {
    let main = sb.0.join("repos").join("main");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    write(&main, ".gitignore", GITIGNORE);
    write(&main, "package.json", "{}\n");
    write(&main, "src/lib.rs", "pub fn a() {}\n");
    write(&main, "src/App/App.csproj", "<Project Sdk=\"x\"/>\n");
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-q", "-m", "one"]);
    with_origin(sb, &main, "main");
    let tree = sb.ws_dir().join(name);
    git(
        &main,
        &["worktree", "add", "-q", "-b", name, tree.to_str().unwrap()],
    );
    // Build output, each with its fingerprint: 3 + 2 + 2 files.
    write(&tree, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&tree, "target/debug/app", &"x".repeat(100_000));
    write(&tree, "target/debug/deps/a.rlib", &"y".repeat(20_000));
    write(&tree, "node_modules/left-pad/index.js", &"z".repeat(3_000));
    write(&tree, "node_modules/left-pad/package.json", "{}\n");
    write(&tree, "src/App/obj/project.assets.json", "{}\n");
    write(&tree, "src/App/bin/Debug/App.dll", &"d".repeat(5_000));
    // Ignored by git, never build output.
    write(&tree, ".env", "SECRET=1\n");
    write(&tree, ".claude/settings.local.json", "{}\n");
    write(&tree, "notes/todo.md", "remember the milk\n");
    write(&tree, "build/report.md", "hand-written, no fingerprint\n");
    tree
}

fn status(sb: &Sandbox, tree: &Path, json_out: bool) -> super::ws_sandbox::Out {
    let store = sb.store();
    let mut args = vec![
        "ws",
        "status",
        tree.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ];
    if json_out {
        args.push("--json");
    }
    sb.ckpt(&args)
}

fn roots(doc: &JsonValue) -> Vec<(String, String)> {
    get(doc, &["policy", "roots"])
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                text(r, &["path"]).to_string(),
                text(r, &["kind"]).to_string(),
            )
        })
        .collect()
}

const WANT_ROOTS: [(&str, &str); 4] = [
    ("/node_modules", "node"),
    ("/src/App/bin", "dotnet-bin"),
    ("/src/App/obj", "dotnet-obj"),
    ("/target", "cachedir-tag"),
];

fn want_roots() -> Vec<(String, String)> {
    WANT_ROOTS
        .iter()
        .map(|(p, k)| (p.to_string(), k.to_string()))
        .collect()
}

#[test]
fn status_names_the_detected_policy_and_each_root() {
    let Some((sb, tree)) = world("auto-status", "alpha") else {
        return;
    };
    let out = status(&sb, &tree, true);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["policy", "source"]), "auto", "{doc:?}");
    assert_eq!(get(&doc, &["policy", "file"]), &JsonValue::Null);
    assert_eq!(int(&doc, &["policy", "patterns"]), 4);
    assert_eq!(roots(&doc), want_roots());
    // Marked as a detection's: no `.ckptignore`'s hash (bare hex) equals it.
    let hash = text(&doc, &["policy", "hash"]);
    let hex = hash
        .strip_prefix("auto-sha256:")
        .unwrap_or_else(|| panic!("{hash}"));
    assert_eq!(hex.len(), 64, "{hash}");
    // 7 files of build output; .env, .claude/, notes/ and build/ are data.
    assert_eq!(int(&doc, &["classes", "ignored", "files"]), 7, "{doc:?}");
    assert_eq!(
        int(&doc, &["classes", "ignored", "bytes"]),
        (CACHEDIR_TAG.len() + 100_000 + 20_000 + 3_000 + 3 + 3 + 5_000) as i64
    );

    let human = status(&sb, &tree, false);
    assert!(
        human
            .stdout
            .contains("policy: auto-detected build output (4 roots; no .ckptignore in the tree, and none at the project root"),
        "{}",
        human.stdout
    );
    assert!(
        human
            .stdout
            .contains(")\n  /node_modules  (package.json beside it)\n"),
        "{}",
        human.stdout
    );
    assert!(
        human.stdout.contains("  /target  (CACHEDIR.TAG)\n"),
        "{}",
        human.stdout
    );
}

#[test]
fn an_empty_ckptignore_turns_detection_off() {
    let Some((sb, tree)) = world("auto-empty", "beta") else {
        return;
    };
    write(&tree, ".ckptignore", "");
    let doc = json(&status(&sb, &tree, true));
    assert_eq!(text(&doc, &["policy", "source"]), "tree");
    assert_eq!(int(&doc, &["classes", "ignored", "files"]), 0);
    assert!(get(&doc, &["policy", "roots"])
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn reclaim_frees_only_the_detected_output_and_rescues_what_git_ignores_besides() {
    let Some((sb, tree)) = world("auto-reclaim", "gamma") else {
        return;
    };
    let id = sb.adopt(&tree);
    let dry = sb.ckpt(&["ws", "reclaim", "gamma", "--dry-run", "--json"]);
    assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
    let plan = json(&dry);
    assert_eq!(text(&plan, &["policy", "source"]), "auto");
    assert_eq!(roots(&plan), want_roots());
    assert_eq!(int(&plan, &["ignored", "files"]), 7);
    let human = sb.ckpt(&["ws", "reclaim", "gamma", "--dry-run"]);
    assert!(
        human
            .stdout
            .contains("  policy: auto-detected build output (4 roots; "),
        "{}",
        human.stdout
    );
    assert!(
        human
            .stdout
            .contains("    /src/App/obj  (project.assets.json, App.csproj beside it)\n"),
        "{}",
        human.stdout
    );

    let done = sb.ckpt(&["ws", "reclaim", "gamma", "--yes", "--json"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(!tree.exists(), "the tree must be gone");
    let restored = sb.restored(&id, &sb.0.join("restored"));
    let names: Vec<&str> = restored.iter().map(|(n, _)| n.as_str()).collect();
    for kept in [
        ".env",
        ".claude/settings.local.json",
        "notes/todo.md",
        "build/report.md",
        "src/lib.rs",
        "src/App/App.csproj",
    ] {
        assert!(names.contains(&kept), "{kept} was not rescued: {names:?}");
    }
    for (root, _) in WANT_ROOTS {
        let prefix = format!("{}/", &root[1..]);
        assert!(
            names.iter().all(|n| !n.starts_with(&prefix)),
            "the rescue held build output under {root}: {names:?}"
        );
    }
    let record = sb.record(&id);
    assert_eq!(int(&record, &["reclaim", "ignored_files"]), 7);
    assert_eq!(
        text(&record, &["policy_hash"]),
        text(&plan, &["policy", "hash"])
    );
}

/// A repository inside what would be output makes it no output at all: its
/// working files are project data, and a reclaim refuses the repository
/// (H2), never deleting it. (Before, `node_modules/` was still detected and
/// only the reclaim's H2 check stood between the fork and its deletion.)
#[test]
fn a_repository_inside_would_be_output_is_never_detected() {
    let Some((sb, tree)) = world("auto-nested", "delta") else {
        return;
    };
    let inner = tree.join("node_modules/forked");
    fs::create_dir_all(&inner).unwrap();
    git(&inner, &["init", "-q", "-b", "main"]);
    write(&inner, "work.js", "// my fork\n");
    let doc = status_in(&sb, &tree, &sb.store());
    let found: Vec<String> = roots(&doc).into_iter().map(|(p, _)| p).collect();
    assert_eq!(found, ["/src/App/bin", "/src/App/obj", "/target"]);
    sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "reclaim", "delta", "--yes"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/nested-vcs") && out.stderr.contains("node_modules/forked/.git"),
        "{}",
        out.stderr
    );
    assert!(inner.join("work.js").exists(), "nothing may be deleted");
}

#[test]
fn a_resumed_reclaim_refuses_when_the_detected_output_changed_since_it_began() {
    let Some((sb, tree)) = world("auto-resume", "eps") else {
        return;
    };
    let id = sb.adopt(&tree);
    let plan = json(&sb.ckpt(&["ws", "reclaim", "eps", "--dry-run", "--json"]));
    let began = text(&plan, &["policy", "hash"]).to_string();
    let crashed = sb.ckpt_crash(
        "ws-reclaim:renamed-to-trash-unverified",
        &["ws", "reclaim", "eps", "--yes"],
    );
    assert_ne!(crashed.code, 0, "the seam must abort the run");
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "reclaiming");
    assert_eq!(
        text(&record, &["policy_hash"]),
        began,
        "the intent records it"
    );
    let trash = PathBuf::from(text(&record, &["reclaim", "trash_path"]));

    // target/ is no longer recognisable as Cargo's: refuse, delete nothing.
    let tag = trash.join("target/CACHEDIR.TAG");
    fs::remove_file(&tag).unwrap();
    let refused = sb.ckpt(&["ws", "reclaim", "eps", "--yes"]);
    assert_ne!(refused.code, 0, "{}{}", refused.stdout, refused.stderr);
    assert!(
        refused.stderr.contains("ws/policy-changed"),
        "{}",
        refused.stderr
    );
    assert!(trash.join("target/debug/app").exists());
    assert!(trash.join(".env").exists());

    // The same detection again, and the same command finishes.
    fs::write(&tag, CACHEDIR_TAG).unwrap();
    let done = sb.ckpt(&["ws", "reclaim", "eps", "--yes"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(!trash.exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

/// A plain copy of a directory tree.
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Status of `tree` against the store at `store`, as JSON.
fn status_in(sb: &Sandbox, tree: &Path, store: &Path) -> JsonValue {
    let out = sb.ckpt(&[
        "ws",
        "status",
        tree.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        (out.code == 0 || out.code == 1) && out.stdout.contains("\"policy\""),
        "{}{}",
        out.stdout,
        out.stderr
    );
    json(&out)
}

/// A project root that cannot be confirmed may hold a `.ckptignore`, even an
/// empty one that opts out of detection, so nothing is detected: the tree
/// is all project data, and a reclaim frees nothing unsaved. (Before, the
/// moved project's empty `.ckptignore` was passed over and `target/` was
/// freed unsaved, its notes included.)
#[test]
fn an_unconfirmed_project_root_turns_detection_off() {
    let Some((sb, tree)) = world("auto-unconfirmed", "zeta") else {
        return;
    };
    write(&tree, "target/irreplaceable-notes.txt", "DO NOT DELETE\n");
    // The project, store and all, copied elsewhere: its head was saved from
    // the old root, so the copy's root is not confirmed.
    let moved = sb.0.join("moved");
    copy_dir(&sb.project(), &moved);
    write(&moved, ".ckptignore", "");
    let store = moved.join(".checkpoints");
    let doc = status_in(&sb, &tree, &store);
    assert_eq!(text(&doc, &["policy", "source"]), "none", "{doc:?}");
    assert_eq!(int(&doc, &["classes", "ignored", "files"]), 0);
    let note = text(&doc, &["policy", "note"]);
    assert!(note.contains("not detected"), "{note}");

    let out = sb.ckpt(&[
        "ws",
        "adopt",
        tree.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let dry = sb.ckpt(&[
        "ws",
        "reclaim",
        "zeta",
        "--store",
        store.to_str().unwrap(),
        "--dry-run",
        "--json",
    ]);
    assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
    let plan = json(&dry);
    assert_eq!(text(&plan, &["policy", "source"]), "none");
    assert_eq!(
        int(&plan, &["ignored", "files"]),
        0,
        "nothing freed unsaved"
    );

    // A store with no saved project cannot confirm its root either.
    let bare = Sandbox::bare("auto-unconfirmed-bare");
    let other = tree_in(&bare, "eta");
    write(&bare.project(), ".ckptignore", "");
    let doc = status_in(&bare, &other, &bare.store());
    assert_eq!(text(&doc, &["policy", "source"]), "none", "{doc:?}");
    assert_eq!(int(&doc, &["classes", "ignored", "files"]), 0);
}

/// The project's `.ckptignore` comes before detection, an empty one too.
#[test]
fn a_projects_ckptignore_beats_detection() {
    let Some((sb, tree)) = world("auto-project", "theta") else {
        return;
    };
    write(&sb.project(), ".ckptignore", "");
    let doc = status_in(&sb, &tree, &sb.store());
    assert_eq!(text(&doc, &["policy", "source"]), "project");
    assert_eq!(int(&doc, &["classes", "ignored", "files"]), 0);
    assert!(get(&doc, &["policy", "roots"])
        .as_array()
        .unwrap()
        .is_empty());
    write(&sb.project(), ".ckptignore", "notes/\n");
    let doc = status_in(&sb, &tree, &sb.store());
    assert_eq!(text(&doc, &["policy", "source"]), "project");
    assert_eq!(int(&doc, &["classes", "ignored", "files"]), 1);
}

/// `ws save` keeps the detected output out of the store and names the
/// policy; `ws list --status` names it with every root.
#[test]
fn ws_save_and_ws_list_status_name_the_detected_policy() {
    let Some((sb, tree)) = world("auto-save", "iota") else {
        return;
    };
    let id = sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "save", "iota", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = json(&out);
    assert_eq!(text(&doc, &["policy", "source"]), "auto");
    assert_eq!(roots(&doc), want_roots());
    let saved = sb.restored(&id, &sb.0.join("saved"));
    let names: Vec<&str> = saved.iter().map(|(n, _)| n.as_str()).collect();
    assert!(
        names.contains(&".env") && names.contains(&"build/report.md"),
        "{names:?}"
    );
    assert!(
        names
            .iter()
            .all(|n| !n.starts_with("target/") && !n.starts_with("node_modules/")),
        "{names:?}"
    );
    let human = sb.ckpt(&["ws", "save", "iota"]);
    assert!(
        human
            .stdout
            .contains("policy: auto-detected build output (4 roots; ")
            && human.stdout.contains("  /target  (CACHEDIR.TAG)"),
        "{}",
        human.stdout
    );

    let list = sb.ckpt(&["ws", "list", "--status"]);
    assert_eq!(list.code, 0, "{}{}", list.stdout, list.stderr);
    assert!(
        list.stdout
            .contains("      policy: auto-detected build output (4 roots; ")
            && list.stdout.contains("        /src/App/bin  ("),
        "{}",
        list.stdout
    );
    let doc = json(&sb.ckpt(&["ws", "list", "--status", "--json"]));
    let first = &get(&doc, &["workspaces"]).as_array().unwrap()[0];
    assert_eq!(text(first, &["status", "policy", "source"]), "auto");
}

/// The plan names what it frees by the policy that frees it, and never says
/// that nothing is ignored. (Before, it said both.)
#[test]
fn the_reclaim_plan_says_what_frees_the_detected_output() {
    let Some((sb, tree)) = world("auto-plan", "kappa") else {
        return;
    };
    sb.adopt(&tree);
    let human = sb.ckpt(&["ws", "reclaim", "kappa", "--dry-run"]);
    assert_eq!(human.code, 0, "{}{}", human.stdout, human.stderr);
    assert!(
        !human.stdout.contains("nothing is ignored")
            && !human.stdout.contains("(.ckptignore)")
            && human
                .stdout
                .contains("NOT saved (auto-detected build output), freed without rescue")
            && human
                .stdout
                .contains("policy        auto-detected build output: "),
        "{}",
        human.stdout
    );
}

/// A link below an ignored directory is not followed: what it leads to is
/// no output of this tree. (On Windows `ws status` refuses any link in the
/// tree, `fs/link-unsupported`; detection through a junction is tested in
/// `policy::detect::tests`.)
#[cfg(unix)]
#[test]
fn nothing_is_detected_through_a_linked_directory() {
    let Some((sb, tree)) = world("auto-link", "lambda") else {
        return;
    };
    let elsewhere = sb.0.join("elsewhere");
    write(&elsewhere, "inner/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&elsewhere, "inner/work.txt", "real work\n");
    let hop = tree.join("build/hop");
    super::ws_sandbox::link_dir(&elsewhere, &hop);
    let doc = status_in(&sb, &tree, &sb.store());
    assert_eq!(roots(&doc), want_roots(), "nothing through build/hop");
    super::ws_sandbox::unlink_dir(&hop);
}
