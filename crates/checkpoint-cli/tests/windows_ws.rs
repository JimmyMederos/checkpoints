//! The workspace verbs Windows ships today (`ws new`, `ws status`), against
//! real NTFS behaviour:
//!
//! - W28: `ws new` refuses a parent directory in which someone other than
//!   this user, the administrators or the system may delete or rename
//!   entries, and accepts an ordinary one.
//! - W29: `ws status` measures ignored paths through held directory handles,
//!   so a directory named with a trailing dot (which Win32 path calls cannot
//!   open) is counted, and a bind link is named with the mounts, not counted.
//! - W31: `ws new` refuses a path a workspace holds, in any letter case.
//! - W32: `ws new` refuses a case-sensitive parent folder, and one inside a
//!   folder a cloud sync client keeps.
//! - W28 (B5): `ws new` builds the tree in private staging, so nobody but
//!   this user and SYSTEM can rename or delete it while it is written.
//!   `ckpt materialize` is not a workspace: its folder has its parent's
//!   permissions.

#![cfg(windows)]

mod windows_common;

#[path = "../../checkpoint-fs/tests/support/bindlink.rs"]
mod bindlink;

use std::path::{Path, PathBuf};
use std::process::Command;

use bindlink::bind_or_skip;
use checkpoint_format::{parse_json, JsonValue};
use windows_common::{ckpt, must_succeed, Scratch};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=ckpt-test",
            "-c",
            "user.email=ckpt-test@example.invalid",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A git project with one commit and a store, ignoring `build/`.
fn git_project(scratch: &Scratch) -> PathBuf {
    git_project_at(scratch.path("proj"))
}

fn git_project_at(project: PathBuf) -> PathBuf {
    std::fs::create_dir_all(&project).unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    std::fs::write(project.join("a.txt"), "one").unwrap();
    std::fs::write(project.join(".gitignore"), "build/\n").unwrap();
    std::fs::write(project.join(".ckptignore"), "build/\n").unwrap();
    git(&project, &["add", "-A"]);
    git(&project, &["commit", "-q", "-m", "init"]);
    must_succeed(ckpt(&project, &["init"]));
    project
}

/// `\\?\` + the path: Win32 leaves names such as `CON` and `d.` alone.
fn verbatim(path: &Path) -> PathBuf {
    PathBuf::from(format!(r"\\?\{}", path.display()))
}

fn get<'a>(value: &'a JsonValue, path: &[&str]) -> &'a JsonValue {
    path.iter().fold(value, |v, key| {
        v.as_object()
            .and_then(|o| o.get(key))
            .unwrap_or_else(|| panic!("no {key} in {v:?}"))
    })
}

/// NTFS does not tell `.checkpoints` from `.CHECKPOINTS`, whichever the command
/// or the folder has.
#[test]
fn ws_new_finds_the_project_whatever_the_case_of_the_stores_name() {
    let scratch = Scratch::new("ws-store-case");
    let project = git_project(&scratch);
    let store = project.join(".CHECKPOINTS");
    let args = ["ws", "new", "alpha", "--store", store.to_str().unwrap()];
    must_succeed(ckpt(&project, &args));
    assert!(scratch.path("proj.ws/slot-01/a.txt").is_file());
}

#[test]
fn ws_new_refuses_a_parent_others_may_rename_entries_in_and_accepts_an_ordinary_one() {
    let scratch = Scratch::new("ws-parent");
    let project = git_project(&scratch);
    let shared = scratch.path("shared");
    std::fs::create_dir(&shared).unwrap();
    let granted = Command::new("icacls")
        .arg(&shared)
        .args(["/grant", "*S-1-1-0:(DC)"])
        .output()
        .unwrap();
    assert!(granted.status.success(), "{granted:?}");
    let target = shared.join("w2");
    let outcome = ckpt(
        &project,
        &["ws", "new", "w2", "--path", target.to_str().unwrap()],
    );
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    assert!(
        outcome.stderr.contains("REFUSED [ws/new-parent-unsafe]")
            && outcome.stderr.contains("Everyone")
            && outcome.stderr.contains("icacls"),
        "{}",
        outcome.text()
    );
    assert!(!target.exists());

    // The default place beside the project (an ordinary folder) is fine.
    must_succeed(ckpt(&project, &["ws", "new", "w1"]));
}

/// W32 (D7): a case-sensitive parent folder (a new tree would inherit the
/// flag) refuses before anything is made; so does the default `.ws` folder
/// beside a project in one.
#[test]
fn ws_new_refuses_a_case_sensitive_parent() {
    let scratch = Scratch::new("ws-case");
    let project = git_project(&scratch);
    let exact = scratch.path("exact");
    std::fs::create_dir(&exact).unwrap();
    let set = Command::new("fsutil")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&exact)
        .arg("enable")
        .output()
        .unwrap();
    if !set.status.success() {
        eprintln!(
            "SKIP-LOUD: `fsutil file setCaseSensitiveInfo` failed ({}); the case-sensitive leg \
             did not run",
            String::from_utf8_lossy(&set.stdout).trim()
        );
        return;
    }
    let target = exact.join("w1");
    let outcome = ckpt(
        &project,
        &["ws", "new", "w1", "--path", target.to_str().unwrap()],
    );
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    assert!(
        outcome.stderr.contains("REFUSED [ws/new-case-sensitive]"),
        "{}",
        outcome.text()
    );
    assert!(!target.exists());
    // The default place of a project in that folder is `<project>.ws\slot-NN`
    // beside it, in the same folder.
    let inside = git_project_at(exact.join("proj"));
    let outcome = ckpt(&inside, &["ws", "new", "w1"]);
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    assert!(
        outcome.stderr.contains("REFUSED [ws/new-case-sensitive]"),
        "{}",
        outcome.text()
    );
    assert!(!exact.join("proj.ws").exists());
    // Nothing was registered: the name is free for an ordinary folder.
    must_succeed(ckpt(&project, &["ws", "new", "w1"]));
}

/// W31: a path a workspace holds is claimed in any letter case. Its tree
/// gone, `ws new` once made another workspace at `foo` while `w1` held
/// `Foo`: two records named one tree, and `ws list` read `w1` as a marker
/// mismatch.
#[test]
fn ws_new_refuses_a_case_variant_of_a_registered_path() {
    let scratch = Scratch::new("ws-claimed");
    let project = git_project(&scratch);
    let work = scratch.path("work");
    std::fs::create_dir(&work).unwrap();
    let held = work.join("Foo");
    must_succeed(ckpt(
        &project,
        &["ws", "new", "w1", "--path", held.to_str().unwrap()],
    ));
    std::fs::remove_dir_all(&held).unwrap();
    git(&project, &["worktree", "prune"]);
    for spelled in ["Foo", "foo", "FOO"] {
        let target = work.join(spelled);
        let outcome = ckpt(
            &project,
            &["ws", "new", "w2", "--path", target.to_str().unwrap()],
        );
        assert_eq!(outcome.code, 1, "{spelled}: {}", outcome.text());
        assert!(
            outcome.stderr.contains("REFUSED [ws/new-path-claimed]")
                && outcome.stderr.contains("`w1`"),
            "{spelled}: {}",
            outcome.text()
        );
        assert!(!target.exists(), "{spelled}");
    }
}

/// W32 (D9): a folder whose ancestor carries a cloud file's attribute (the
/// mark of a sync client's folder; here `Offline`, which anyone may set) is
/// refused, naming that ancestor.
#[test]
fn ws_new_refuses_a_parent_inside_a_cloud_marked_folder() {
    let scratch = Scratch::new("ws-cloud");
    let project = git_project(&scratch);
    let synced = scratch.path("synced");
    let parent = synced.join("work");
    std::fs::create_dir_all(&parent).unwrap();
    let set = |attributes: &str| {
        let script = format!(
            "(Get-Item -LiteralPath '{}').Attributes = '{attributes}'",
            synced.display()
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    set("Directory, Offline");
    let target = parent.join("w1");
    let outcome = ckpt(
        &project,
        &["ws", "new", "w1", "--path", target.to_str().unwrap()],
    );
    set("Directory");
    assert_eq!(outcome.code, 1, "{}", outcome.text());
    assert!(
        outcome.stderr.contains("REFUSED [ws/new-cloud-sync]")
            && outcome.stderr.contains("synced")
            && outcome.stderr.contains("OneDrive"),
        "{}",
        outcome.text()
    );
    assert!(!target.exists());
    must_succeed(ckpt(
        &project,
        &["ws", "new", "w1", "--path", target.to_str().unwrap()],
    ));
}

#[test]
fn ws_status_counts_names_win32_would_rename_and_names_a_bind_link_as_a_mount() {
    let scratch = Scratch::new("ws-status");
    let project = git_project(&scratch);
    must_succeed(ckpt(&project, &["ws", "new", "w1"]));
    let ws = PathBuf::from(
        must_succeed(ckpt(&project, &["ws", "path", "w1"]))
            .stdout
            .trim(),
    );
    let build = ws.join("build");
    std::fs::create_dir_all(build.join("sub")).unwrap();
    std::fs::write(build.join("normal.txt"), "n".repeat(10)).unwrap();
    std::fs::write(verbatim(&build.join("CON")), "c".repeat(20)).unwrap();
    std::fs::write(verbatim(&build.join("trail.")), "t".repeat(30)).unwrap();
    std::fs::write(build.join("sub").join("x.txt"), "x".repeat(40)).unwrap();
    std::fs::create_dir(verbatim(&build.join("d."))).unwrap();
    std::fs::write(verbatim(&build.join("d.").join("y.txt")), "y".repeat(2000)).unwrap();

    let status = |label: &str| {
        let out = must_succeed(ckpt(
            &project,
            &["ws", "status", ws.to_str().unwrap(), "--json"],
        ));
        let json = parse_json(&out.stdout).unwrap_or_else(|e| panic!("{label}: {e:?}"));
        let ignored = get(&json, &["classes", "ignored"]);
        (
            get(ignored, &["files"]).as_int().unwrap(),
            get(ignored, &["bytes"]).as_int().unwrap(),
            get(&json, &["classes", "cannot_tell", "count"])
                .as_int()
                .unwrap(),
            get(&json, &["mounts", "paths"])
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p.as_str().unwrap().to_string())
                .collect::<Vec<_>>(),
        )
    };
    // Every name counted, the trailing-dot directory's file included
    // (`std::fs` reported it ENOENT and left it out).
    assert_eq!(status("plain"), (5, 2100, 0, Vec::<String>::new()));

    let outside = scratch.path("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("big.bin"), vec![b'z'; 100_000]).unwrap();
    std::fs::create_dir(build.join("bl")).unwrap();
    let Some(_link) = bind_or_skip(&build.join("bl"), &outside, false) else {
        return;
    };
    // The bind link is a mount: named, and its 100 000 bytes not counted.
    assert_eq!(
        status("bind link"),
        (5, 2100, 0, vec!["build/bl".to_string()])
    );
    assert_eq!(
        std::fs::metadata(outside.join("big.bin")).unwrap().len(),
        100_000
    );
}

/// W28, B5: the staging container and the tree built in it are private from
/// their first instant (owner the user, a protected list for the user and
/// SYSTEM), so the placed workspace has exactly those two entries and nothing
/// from the folder it is placed in, and everything below inherits them. And
/// it stays so when its owner gives one more account access, as CLI.md says
/// to: a tree that had only inherited the container's entries took the
/// parent's (Authenticated Users' Modify on a secondary drive) at the first
/// `icacls /grant`, although `Get-Acl` showed it as protected.
#[test]
fn ws_new_builds_the_tree_in_private_staging() {
    let scratch = Scratch::new("ws-private");
    let project = git_project(&scratch);
    let tree = scratch.path("w1");
    let made = must_succeed(ckpt(
        &project,
        &[
            "ws",
            "new",
            "w1",
            "--path",
            tree.to_str().unwrap(),
            "--json",
        ],
    ));
    assert!(tree.join("a.txt").is_file(), "{}", tree.display());
    let ps = |script: String| {
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        assert!(out.status.success(), "{script}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    // As the system spells it in SDDL: the SID, or its alias where it has one
    // (the built-in Administrator, the hosted runner's user, is `LA`).
    let me = ps(
        "$me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; \
         (New-Object System.Security.AccessControl.RawSecurityDescriptor('O:' + $me))\
         .GetSddlForm('Owner').Substring(2)"
            .into(),
    );
    // (path, the access list's flags, each entry's flags)
    for (path, protected, entry_flags) in [
        (tree.clone(), true, "OICI"),
        (tree.join("a.txt"), false, "ID"),
    ] {
        let sddl = ps(format!("(Get-Acl -LiteralPath '{}').Sddl", path.display()));
        let dacl = sddl.split_once("D:").map(|(_, d)| d.to_string()).unwrap();
        let (flags, rest) = dacl.split_once('(').unwrap();
        assert_eq!(flags.contains('P'), protected, "{}: {sddl}", path.display());
        let mut sids: Vec<&str> = rest
            .split('(')
            .map(|ace| ace.trim_end_matches(')'))
            .map(|ace| {
                let fields: Vec<&str> = ace.split(';').collect();
                assert_eq!(
                    (fields[0], fields[1], fields[2]),
                    ("A", entry_flags, "FA"),
                    "{}: {sddl}",
                    path.display()
                );
                fields[5]
            })
            .collect();
        sids.sort();
        let mut want = vec![me.as_str(), "SY"];
        want.sort();
        assert_eq!(sids, want, "{}: {sddl}", path.display());
    }
    // The command the output gives: Local Service may read it now, below the
    // top too, and nobody else.
    let made = parse_json(&made.stdout).unwrap();
    assert_eq!(get(&made, &["access", "private"]).as_bool(), Some(true));
    let grant = get(&made, &["access", "grant"]).as_str().unwrap();
    assert!(grant.contains("ACCOUNT"), "{grant}");
    ps(format!(
        "{}; exit $LASTEXITCODE",
        grant.replace("ACCOUNT", "*S-1-5-19")
    ));
    let other = scratch.path("w2");
    let args = ["ws", "new", "w2", "--path", other.to_str().unwrap()];
    let said = must_succeed(ckpt(&project, &args)).stdout;
    assert!(
        said.contains("private to you and the system") && said.contains("/grant 'ACCOUNT:"),
        "{said}"
    );
    for path in [tree.clone(), tree.join("a.txt")] {
        let sddl = ps(format!("(Get-Acl -LiteralPath '{}').Sddl", path.display()));
        let dacl = sddl.split_once("D:").map(|(_, d)| d.to_string()).unwrap();
        // Still protected, whatever the parent's own list holds.
        let flags = dacl.split('(').next().unwrap();
        assert_eq!(flags.contains('P'), path == tree, "{sddl}");
        let mut sids: Vec<&str> = dacl
            .split('(')
            .skip(1)
            .filter_map(|ace| ace.trim_end_matches(')').split(';').nth(5))
            .collect();
        sids.sort();
        let mut want = vec![me.as_str(), "SY", "LS"];
        want.sort();
        assert_eq!(sids, want, "{}: {sddl}", path.display());
    }
}

/// `ckpt materialize` makes an ordinary folder, not a workspace: it and what
/// is in it have the permissions its parent gives a new folder (CLI.md), so
/// an account that may read the parent may read it. Making its staging
/// private, as a workspace's is, would shut that account out.
#[test]
fn materialize_keeps_the_permissions_of_the_parent_folder() {
    let scratch = Scratch::new("mat-acl");
    let project = git_project(&scratch);
    must_succeed(ckpt(&project, &["save", "-m", "one"]));
    let shared = scratch.path("shared");
    std::fs::create_dir(&shared).unwrap();
    let granted = Command::new("icacls")
        .arg(&shared)
        .args(["/grant", "*S-1-5-19:(OI)(CI)(RX)"])
        .output()
        .unwrap();
    assert!(granted.status.success(), "{granted:?}");
    let out = shared.join("out");
    let made = must_succeed(ckpt(
        &project,
        &["materialize", "main", out.to_str().unwrap(), "--json"],
    ));
    // NTFS flushes directories, so the new tree is reported durable.
    let report = parse_json(made.stdout.trim()).unwrap();
    assert_eq!(get(&report, &["synced"]), &JsonValue::Bool(true));
    for path in [out.clone(), out.join("a.txt")] {
        let sddl = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg(format!("(Get-Acl -LiteralPath '{}').Sddl", path.display()))
            .output()
            .unwrap();
        assert!(sddl.status.success(), "{sddl:?}");
        let sddl = String::from_utf8_lossy(&sddl.stdout).trim().to_string();
        assert!(
            sddl.contains(";;;LS)"),
            "{}: Local Service may read the parent: {sddl}",
            path.display()
        );
    }
}
