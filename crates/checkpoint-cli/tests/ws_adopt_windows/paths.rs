//! One folder is one workspace, however its path is written.

use super::*;

/// A free drive letter that leads to `folder`, until this is dropped.
struct Subst(String);

impl Subst {
    fn of(folder: &Path) -> Subst {
        for letter in ('G'..='Z').rev() {
            let drive = format!("{letter}:");
            if Path::new(&format!("{drive}\\")).exists() {
                continue;
            }
            let args: [&dyn AsRef<std::ffi::OsStr>; 2] = [&drive, &folder];
            let mut command = std::process::Command::new("subst");
            let out = command.args(args.map(AsRef::as_ref)).output().unwrap();
            if out.status.success() {
                return Subst(drive);
            }
        }
        panic!("no drive letter is free");
    }
}

impl Drop for Subst {
    fn drop(&mut self) {
        let mut command = std::process::Command::new("subst");
        let _ = command.args([&self.0, "/D"]).output();
    }
}

/// Every way to write the path of `tree`, and what each is.
fn spellings(sb: &Sandbox, tree: &Path, drives: &[&Subst; 2]) -> Vec<(&'static str, String)> {
    let full = path_text(tree);
    let name = tree.file_name().unwrap().to_str().unwrap();
    let (parent, leaf) = full.rsplit_once('\\').unwrap();
    vec![
        ("as it is", full.to_string()),
        ("other letter case", full.to_uppercase()),
        ("verbatim", format!(r"\\?\{full}")),
        ("forward slashes", full.replace('\\', "/")),
        ("a trailing separator", format!(r"{full}\")),
        ("a trailing dot", format!(r"{full}\.")),
        ("through a folder and back", format!(r"{full}\src\..")),
        ("relative", format!(r"..\ws\{name}")),
        (
            "a drive that leads to its parent",
            format!(r"{}\{name}", drives[0].0),
        ),
        ("a drive that leads to it", format!(r"{}\", drives[1].0)),
        (
            "a junction above it",
            path_text(&sb.0.join("junction").join(leaf)).to_string(),
        ),
        ("a short name", format!(r"{parent}\{}", "ALPHAL~1")),
    ]
}

/// Set the 8.3 name of `folder`, which no volume need make by itself. Only an
/// elevated process may: `false` (and said) when this one is not.
fn short_name(folder: &Path, short: &str) -> bool {
    let set = std::process::Command::new("fsutil")
        .args(["file", "setshortname"])
        .args([folder.as_os_str(), short.as_ref()])
        .output()
        .unwrap();
    if !set.status.success() {
        let why = String::from_utf8_lossy(&set.stdout).trim().to_string();
        eprintln!("SKIP-LOUD: no right to give a short name ({why}); that leg did not run");
    }
    set.status.success()
}

#[test]
fn every_way_to_write_a_path_is_one_workspace() {
    let sb = Sandbox::new("paths-spelled");
    let tree = sb.tree("alpha long name");
    let short = short_name(&tree, "ALPHAL~1");
    ws_sandbox::link_dir(&sb.ws_dir(), &sb.0.join("junction"));
    let drives = [&Subst::of(&sb.ws_dir()), &Subst::of(&tree)];
    let mut ways = spellings(&sb, &tree, &drives);
    ways.retain(|(what, _)| short || *what != "a short name");
    // Each registers it first once: the record has the folder's own path.
    for (what, given) in &ways {
        let made = adopts(&sb, given);
        assert_eq!(text(&made, &["action"]), "registered", "{what}");
        assert_eq!(
            text(&made, &["workspace", "path"]),
            path_text(&tree),
            "{what}"
        );
        assert_eq!(
            text(&made, &["workspace", "name"]),
            "alpha long name",
            "{what}"
        );
        let id = text(&made, &["workspace", "workspace_id"]).to_string();
        for (again, given) in &ways {
            let found = adopts(&sb, given);
            let action = text(&found, &["action"]);
            assert_eq!(action, "already_registered", "{what}, then {again}");
            assert_eq!(text(&found, &["workspace", "workspace_id"]), id);
            // The other verbs take it by each of them too.
            let out = sb.ckpt(&["ws", "save", given, "--json"]);
            assert_eq!(out.code, 0, "{again}: {}{}", out.stdout, out.stderr);
            assert_eq!(text(&json(&out), &["head"]), id, "{again}");
        }
        let ready = records(&sb);
        assert_eq!(ready.len(), 1, "{what}");
        // Take the folder out of the registry again.
        std::fs::remove_file(sb.store().join("workspaces").join(format!("{id}.json"))).unwrap();
        std::fs::remove_file(tree.join(MARKER)).unwrap();
    }
    ws_sandbox::unlink_dir(&sb.0.join("junction"));
}

/// A folder above it was moved, and a link left in its place: the old path
/// still leads to the tree, which is the same workspace at its new path.
#[test]
fn a_workspace_whose_old_path_still_leads_to_it_is_followed_not_made_twice() {
    for marked in [true, false] {
        let sb = Sandbox::new("paths-left-link");
        let tree = sb.0.join("old").join("alpha");
        write(&tree, "a.txt", "a\n");
        let made = adopts(&sb, path_text(&tree));
        let id = text(&made, &["workspace", "workspace_id"]).to_string();
        std::fs::rename(sb.0.join("old"), sb.0.join("new")).unwrap();
        ws_sandbox::link_dir(&sb.0.join("new"), &sb.0.join("old"));
        let now = sb.0.join("new").join("alpha");
        if !marked {
            std::fs::remove_file(now.join(MARKER)).unwrap();
        }
        // A reclaim says so, and the command it gives does it.
        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        let commands = shell::advised(&out.stderr, "ws adopt");
        assert_eq!(commands.len(), 1, "{}", out.stderr);
        let done = shell::pasted(&sb.0, commands[0]);
        assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
        if marked {
            assert!(done.stdout.contains("moved here from"), "{}", done.stdout);
        } else {
            // The command names the path that is registered.
            assert_eq!(
                text(&adopts(&sb, path_text(&now)), &["action"]),
                "already_registered"
            );
        }
        assert_eq!(text(&sb.record(&id), &["path"]), path_text(&now));
        assert_eq!(records(&sb).len(), 1);
        let dry = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run"]);
        assert_eq!(dry.code, 0, "{}{}", dry.stdout, dry.stderr);
        ws_sandbox::unlink_dir(&sb.0.join("old"));
    }
}

/// A copy gets its own identity, and a workspace that was renamed in letter
/// case only is the one it was.
#[test]
fn a_copy_is_another_workspace_and_a_case_rename_is_not() {
    let sb = Sandbox::new("paths-copy");
    let tree = sb.tree("alpha");
    let id = text(
        &adopts(&sb, path_text(&tree)),
        &["workspace", "workspace_id"],
    )
    .to_string();
    let copy = sb.ws_dir().join("copy");
    std::fs::create_dir(&copy).unwrap();
    std::fs::copy(tree.join(MARKER), copy.join(MARKER)).unwrap();
    let copied = adopts(&sb, path_text(&copy));
    assert_eq!(text(&copied, &["action"]), "copied");
    assert_eq!(text(&copied, &["of"]), id);
    assert_ne!(text(&copied, &["workspace", "workspace_id"]), id);
    let upper = sb.ws_dir().join("ALPHA");
    std::fs::rename(&tree, &upper).unwrap();
    let found = adopts(&sb, path_text(&upper));
    assert_eq!(text(&found, &["action"]), "already_registered");
    assert_eq!(text(&found, &["workspace", "workspace_id"]), id);
    assert_eq!(records(&sb).len(), 2);
}

/// A disk that is away, or a folder that may not be read, is not a workspace
/// that moved.
#[test]
fn a_workspace_that_cannot_be_looked_at_has_not_moved() {
    let sb = Sandbox::new("paths-unread");
    let tree = sb.0.join("closed").join("alpha");
    write(&tree, "a.txt", "a\n");
    let id = text(
        &adopts(&sb, path_text(&tree)),
        &["workspace", "workspace_id"],
    )
    .to_string();
    let copy = sb.ws_dir().join("copy");
    std::fs::create_dir(&copy).unwrap();
    std::fs::copy(tree.join(MARKER), copy.join(MARKER)).unwrap();
    let record = sb.record(&id);
    let guard = ws_sandbox::unreadable(&tree.join(MARKER)).unwrap();
    let out = adopt(&sb, path_text(&copy), &[]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&json(&out), &["code"]), "ws/cannot-tell");
    assert_eq!(sb.record(&id), record);
    drop(guard);
    assert_eq!(text(&adopts(&sb, path_text(&copy)), &["action"]), "copied");
}
