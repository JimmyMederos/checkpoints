//! Where no workspace may be, none is restored to, and the refusal is made
//! before anything is written. Each is asked of the recorded place and of one
//! named with `--to`.

use super::bindlink::bind_or_skip;
use super::*;

/// `code` is refused for the recorded place, and for a `--to` beside it, until
/// `undo`.
fn refused_until(gone: &Gone, code: &str, undo: impl FnOnce()) -> String {
    let said = gone.refused(code);
    let beside = gone.parent().join("beta");
    gone.refused_with(&[], &["--to", beside.to_str().unwrap()], code);
    undo();
    gone.comes_back();
    said
}

#[test]
fn a_folder_that_others_can_change() {
    let gone = plain("place-parent");
    open_to_all(gone.parent());
    let said = refused_until(&gone, "ws/restore-parent-unsafe", || {
        closed_again(gone.parent())
    });
    assert!(said.contains(gone.parent().to_str().unwrap()), "{said}");
}

#[test]
fn a_folder_that_a_sync_client_keeps() {
    let gone = plain("place-cloud");
    run("attrib", &[&"+O", &gone.parent()]);
    let said = refused_until(&gone, "ws/restore-cloud-sync", || {
        run("attrib", &[&"-O", &gone.parent()]);
    });
    assert!(said.contains("OneDrive"), "{said}");
}

#[test]
fn a_folder_that_tells_letter_case_apart() {
    let gone = plain("place-case");
    let exact = |on: &str| {
        run(
            "fsutil",
            &[&"file", &"setCaseSensitiveInfo", &gone.parent(), &on],
        );
    };
    exact("enable");
    refused_until(&gone, "ws/restore-case-sensitive", || exact("disable"));
}

#[test]
fn a_folder_on_a_share() {
    let gone = plain("place-share");
    let there = gone.parent().join("beta");
    let (drive, rest) = there.to_str().unwrap().split_once(":\\").unwrap();
    let share = format!(r"\\localhost\{drive}$\{rest}");
    if std::fs::metadata(Path::new(&share).parent().unwrap()).is_err() {
        eprintln!("SKIP-LOUD: {share} is not reachable; the network leg did not run");
        return;
    }
    gone.refused_with(&[], &["--to", &share], "ws/restore-volume-unsupported");
    gone.comes_back();
}

#[test]
fn a_folder_behind_a_bind_link() {
    let gone = plain("place-bind");
    let outside = gone.sb().0.join("outside");
    write(&outside, "keep.txt", "somebody's\n");
    let Some(link) = bind_or_skip(gone.parent(), &outside, false) else {
        return;
    };
    let out = gone.restore(&["--yes"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    drop(link);
    let there = everything(&outside);
    assert_eq!(there.keys().collect::<Vec<_>>(), ["keep.txt"]);
    gone.still_gone();
    gone.comes_back();
}

/// The folders that are somebody's, whoever asks. The first is only planned.
#[test]
fn folders_that_are_never_a_workspace() {
    let gone = plain("place-owned");
    let sb = gone.sb();
    let system = std::env::var("SystemRoot").unwrap();
    let system = format!(r"{system}\ckpt-is-never-made");
    let out = gone.restore(&["--to", &system, "--dry-run"]);
    assert_eq!(out.code, 1, "{}", out.stdout);
    blocker(&json(&out), "ws/restore-system-folder");

    write(&sb.project(), "part/a.txt", "a\n");
    let beta = sb.tree("beta");
    sb.adopt(&beta);
    let at = |folder: PathBuf| folder.to_str().unwrap().to_string();
    for (to, code) in [
        (
            at(sb.project().join("part").join("in")),
            "ws/restore-project-folder",
        ),
        (
            at(sb.project().join("new")).to_uppercase(),
            "ws/restore-project-folder",
        ),
        (
            at(sb.store().join("objects").join("in")),
            "ws/restore-inside-store",
        ),
        (
            at(beta.join("src").join("in")).to_uppercase(),
            "ws/restore-inside-workspace",
        ),
        (
            at(sb.ws_dir().join("none").join("in")),
            "ws/restore-no-parent",
        ),
        (at(sb.ws_dir().join("con")), "ws/restore-target-invalid"),
        (at(sb.ws_dir().join("a?b")), "ws/restore-target-invalid"),
    ] {
        gone.refused_with(&[], &["--to", &to], code);
    }
    std::fs::create_dir_all(sb.ws_dir().join(".ckpt-trash")).unwrap();
    let trash = at(sb.ws_dir().join(".ckpt-trash").join("in"));
    let out = gone.restore(&["--to", &trash, "--yes"]);
    assert_eq!(out.code, 1, "{}", out.stdout);

    let home = at(sb.ws_dir().join("me"));
    let env = [("USERPROFILE", home.as_str())];
    let to = home.to_uppercase();
    gone.refused_with(&env, &["--to", &to], "ws/restore-home");
    gone.comes_back();
}

/// The tree of another workspace is away, and its path is still its own.
#[test]
fn a_path_that_another_workspace_has() {
    let gone = plain("place-claimed");
    let beta = gone.sb().tree("beta");
    gone.sb().adopt(&beta);
    let away = gone.sb().0.join("away");
    std::fs::rename(&beta, &away).unwrap();
    let to = beta.to_str().unwrap().to_uppercase();
    let before = everything(&gone.sb().ws_dir());
    let out = gone.restore(&["--to", &to, "--yes"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let (code, message) = refusal(&out);
    assert!(message.contains("beta"), "{code}: {message}");
    same(&everything(&gone.sb().ws_dir()), &before);
    gone.still_gone();
}

#[test]
fn a_record_that_cannot_be_read_may_be_of_any_folder() {
    let gone = plain("place-damaged");
    let beta = gone.sb().tree("beta");
    let id = gone.sb().adopt(&beta);
    let record = gone
        .sb()
        .store()
        .join("workspaces")
        .join(format!("{id}.json"));
    let whole = std::fs::read(&record).unwrap();
    std::fs::write(&record, "{").unwrap();
    let said = gone.refused("ws/cannot-tell");
    assert!(said.contains(record.to_str().unwrap()), "{said}");
    std::fs::write(&record, whole).unwrap();
    gone.comes_back();
}

/// However `--to` is written, the workspace is registered at the folder's own
/// path, and the next reclaim and restore find it.
#[test]
fn every_way_to_write_the_path() {
    let gone = plain("place-spelled");
    let sb = gone.sb();
    let folder = sb.ws_dir().join("Long Folder Name");
    std::fs::create_dir(&folder).unwrap();
    ws_sandbox::link_dir(&folder, &sb.0.join("junction"));
    let at = folder.join("Beta");
    let full = at.to_str().unwrap();
    let mut ways = vec![
        full.to_string(),
        format!(r"\\?\{full}"),
        full.replace('\\', "/"),
        format!(r"{full}\"),
        r"..\ws\Long Folder Name\Beta".to_string(),
        full.replace("Long Folder Name", "LONG FOLDER name"),
        format!(r"{full}\src\.."),
        sb.0.join("junction").join("Beta").to_str().unwrap().into(),
    ];
    // Only an elevated process may, and not on every volume.
    let args: [&dyn AsRef<std::ffi::OsStr>; 4] = [&"file", &"setshortname", &folder, &"LONGFO~1"];
    let mut short = std::process::Command::new("fsutil");
    if short
        .args(args.map(AsRef::as_ref))
        .output()
        .unwrap()
        .status
        .success()
    {
        ways.push(full.replace("Long Folder Name", "LONGFO~1"));
    }
    for way in &ways {
        let out = gone.restore(&["--to", way, "--yes"]);
        assert_eq!(out.code, 0, "{way}: {}{}", out.stdout, out.stderr);
        gone.is_back_at(&at);
        let out = sb.ckpt(&["ws", "reclaim", &gone.w.id, "--yes"]);
        assert_eq!(out.code, 0, "{way}: {}{}", out.stdout, out.stderr);
    }
    ws_sandbox::unlink_dir(&sb.0.join("junction"));
    // Its own place is now that one.
    let out = gone.restore(&["--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    gone.is_back_at(&at);
}
