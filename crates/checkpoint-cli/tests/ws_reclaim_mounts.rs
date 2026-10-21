//! Real-mount proofs for `ckpt ws reclaim`, `ckpt save` and `ckpt ws status`.
//!
//! A mount point under a workspace is somebody else's data. The first mount
//! guard compared `st_dev`, and its tests injected the verdict; a bind mount
//! of a directory from the SAME filesystem has the same `st_dev` as the tree
//! around it, so that guard passed it and reclaim deleted the files of the
//! directory mounted there. Everything here uses real mounts, made inside a
//! private mount namespace (see `ws_sandbox::in_private_mounts`), so every
//! mount dies with its namespace and none is ever left on the host.
//!
//! Needs passwordless sudo (GitHub Actions runners have it). Without it each
//! test prints a loud `SKIPPED (needs passwordless sudo)` line and passes.
//!
//! Linux only, like the rest of the reclaim tests.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::path::PathBuf;

use ws_sandbox::{
    in_private_mounts, mounts_available, script_result, sh_quote, snapshot, text, write, Sandbox,
};

/// A workspace `alpha` whose `mnt/` directory is empty (the mount point), and
/// a sibling directory `outside/` on the same filesystem holding data that is
/// not the workspace's.
struct World {
    sb: Sandbox,
    tree: PathBuf,
    id: String,
    outside: PathBuf,
}

fn world(tag: &str) -> World {
    let sb = Sandbox::new(tag);
    let tree = sb.tree("alpha");
    std::fs::create_dir_all(tree.join("mnt")).unwrap();
    std::fs::create_dir_all(tree.join("target/mnt")).unwrap();
    let id = sb.adopt(&tree);
    let outside = sb.0.join("outside");
    write(&outside, "precious.txt", "not the workspace's data\n");
    write(&outside, "deep/er/more.bin", "also not the workspace's\n");
    World {
        sb,
        tree,
        id,
        outside,
    }
}

impl World {
    fn outside_files(&self) -> Vec<(String, String)> {
        snapshot(&self.outside)
    }

    fn bind(&self, onto: &str) -> String {
        format!(
            "mount --bind {} {} || exit 99",
            sh_quote(self.outside.to_str().unwrap()),
            sh_quote(self.tree.join(onto).to_str().unwrap())
        )
    }
}

#[test]
fn a_same_device_bind_mount_in_the_tree_is_refused_and_nothing_outside_is_touched() {
    if !mounts_available("a_same_device_bind_mount_in_the_tree_is_refused") {
        return;
    }
    let w = world("m-bind");
    let before = w.outside_files();
    assert_eq!(before.len(), 2);
    let script = format!(
        "{}\n{}",
        w.bind("mnt"),
        w.sb.ckpt_as_user_sh(&[], &["ws", "reclaim", "alpha", "--yes", "--json"])
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(
        w.outside_files(),
        before,
        "the files of the mounted directory were touched:\n{all}"
    );
    assert_eq!(rc, 1, "reclaim must refuse:\n{all}");
    assert!(all.contains("ws/nested-mount"), "{all}");
    assert!(all.contains("mnt"), "the mount point is named:\n{all}");
    assert!(w.tree.join("src/lib.rs").exists(), "the tree is untouched");
    assert!(!w.sb.ws_dir().join(".ckpt-trash").exists());
    let record = w.sb.record(&w.id);
    assert_eq!(text(&record, &["state"]), "ready");
}

#[test]
fn a_bind_mount_inside_an_ignored_directory_is_refused_too() {
    if !mounts_available("a_bind_mount_inside_an_ignored_directory_is_refused_too") {
        return;
    }
    // `target/` is ignored: its contents are deleted without rescue, which
    // is exactly why a mount there must never be entered.
    let w = world("m-ignored");
    let before = w.outside_files();
    let script = format!(
        "{}\n{}",
        w.bind("target/mnt"),
        w.sb.ckpt_as_user_sh(&[], &["ws", "reclaim", "alpha", "--yes", "--json"])
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(
        w.outside_files(),
        before,
        "outside data was touched:\n{all}"
    );
    assert_eq!(rc, 1, "{all}");
    assert!(all.contains("ws/nested-mount"), "{all}");
    assert!(all.contains("target/mnt"), "{all}");
    assert!(w.tree.join("target/debug/big.bin").exists());
}

#[test]
fn a_dry_run_names_the_mount_and_would_refuse() {
    if !mounts_available("a_dry_run_names_the_mount_and_would_refuse") {
        return;
    }
    let w = world("m-dry");
    let script = format!(
        "{}\n{}",
        w.bind("mnt"),
        w.sb.ckpt_as_user_sh(&[], &["ws", "reclaim", "alpha", "--dry-run", "--json"])
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(rc, 1, "a dry run that would refuse exits 1:\n{all}");
    assert!(all.contains("\"verdict\""), "{all}");
    assert!(all.contains("ws/nested-mount"), "{all}");
    assert!(all.contains("mnt"), "{all}");
}

#[test]
fn a_file_bind_mounted_over_a_file_is_a_mount_point_too() {
    if !mounts_available("a_file_bind_mounted_over_a_file_is_a_mount_point_too") {
        return;
    }
    let w = world("m-file");
    let before = w.outside_files();
    let script = format!(
        "mount --bind {} {} || exit 99\n{}",
        sh_quote(w.outside.join("precious.txt").to_str().unwrap()),
        sh_quote(w.tree.join("docs/notes.md").to_str().unwrap()),
        w.sb.ckpt_as_user_sh(&[], &["ws", "reclaim", "alpha", "--yes", "--json"])
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(w.outside_files(), before, "{all}");
    assert_eq!(rc, 1, "{all}");
    assert!(all.contains("ws/nested-mount"), "{all}");
    assert!(all.contains("docs/notes.md"), "{all}");
}

const PAUSE: &str = "ws-reclaim:deleting-recorded-before-delete";

/// Reclaim `alpha` with the delete paused (tree verified and in the trash,
/// nothing removed), run `during` (shell text, as root, in the namespace)
/// while it waits, then release it. Returns the reclaim's exit code and all
/// output.
fn reclaim_with_script_during_pause(w: &World, during: &str) -> (i32, String) {
    let signal = w.sb.0.join("pause.signal");
    let release = w.sb.0.join("pause.release");
    let log = w.sb.0.join("reclaim.log");
    let reclaim = w.sb.ckpt_as_user_sh(
        &[
            ("CHECKPOINT_ALLOW_PAUSE_POINTS", "1"),
            ("CHECKPOINT_PAUSE_AT", PAUSE),
            ("CHECKPOINT_PAUSE_SIGNAL", signal.to_str().unwrap()),
            ("CHECKPOINT_PAUSE_RELEASE", release.to_str().unwrap()),
        ],
        &["ws", "reclaim", "alpha", "--yes", "--json"],
    );
    let script = format!(
        "( {reclaim} ) > {log} 2>&1 &\n\
         n=0\n\
         while [ ! -e {signal} ] && [ $n -lt 3000 ]; do sleep 0.01; n=$((n+1)); done\n\
         [ -e {signal} ] || {{ echo NO-SIGNAL; cat {log}; echo RC=97; exit 97; }}\n\
         {during}\n\
         touch {release}\n\
         wait\n\
         cat {log}\n",
        log = sh_quote(log.to_str().unwrap()),
        signal = sh_quote(signal.to_str().unwrap()),
        release = sh_quote(release.to_str().unwrap()),
    );
    script_result(&in_private_mounts(&script))
}

#[test]
fn a_mount_that_appears_after_the_plan_is_never_entered_by_the_delete() {
    if !mounts_available("a_mount_that_appears_after_the_plan_is_never_entered_by_the_delete") {
        return;
    }
    // The plan found nothing and the rescue is verified; THEN a bind mount
    // lands in an ignored directory of the tree now sitting in the trash.
    // Only the delete's own guard (the kernel refusing to cross a mount) can
    // stop this one.
    let w = world("m-late");
    let before = w.outside_files();
    let during = format!(
        "TRASH=$(ls -d {}/*/)\nmount --bind {} \"$TRASH\"target/mnt || exit 99",
        sh_quote(w.sb.ws_dir().join(".ckpt-trash").to_str().unwrap()),
        sh_quote(w.outside.to_str().unwrap())
    );
    let (rc, all) = reclaim_with_script_during_pause(&w, &during);
    assert_eq!(
        w.outside_files(),
        before,
        "outside data was touched:\n{all}"
    );
    assert_eq!(rc, 1, "{all}");
    assert!(all.contains("ws/delete-failed"), "{all}");
    assert!(all.contains("mount point"), "{all}");
    let record = w.sb.record(&w.id);
    assert_eq!(text(&record, &["state"]), "reclaiming");
    assert_eq!(text(&record, &["reclaim", "phase"]), "deleting");
    // The namespace is gone, so is the mount: finishing is now ordinary.
    let out = w.sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(w.outside_files(), before);
    assert!(!w.tree.exists());
}

#[test]
fn a_resumed_reclaim_scans_for_mounts_again() {
    if !mounts_available("a_resumed_reclaim_scans_for_mounts_again") {
        return;
    }
    let w = world("m-resume");
    let before = w.outside_files();
    // Stop right after `deleting` is recorded: the tree is in the trash.
    let out = w.sb.ckpt_crash(
        "ws-reclaim:deleting-recorded-nothing-deleted",
        &["ws", "reclaim", "alpha", "--yes", "--json"],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    let trash = std::fs::read_dir(w.sb.ws_dir().join(".ckpt-trash"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let script = format!(
        "mount --bind {} {} || exit 99\n{}",
        sh_quote(w.outside.to_str().unwrap()),
        sh_quote(trash.join("target/mnt").to_str().unwrap()),
        w.sb.ckpt_as_user_sh(&[], &["ws", "reclaim", "alpha", "--yes", "--json"])
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(
        w.outside_files(),
        before,
        "outside data was touched:\n{all}"
    );
    assert_ne!(rc, 0, "{all}");
    assert!(all.contains("ws/nested-mount"), "{all}");
    assert!(
        trash.join("src/lib.rs").exists(),
        "the tree is still in the trash"
    );
}

// ---- the capture walk -------------------------------------------------

#[test]
fn save_does_not_descend_into_a_mount_and_says_so() {
    if !mounts_available("save_does_not_descend_into_a_mount_and_says_so") {
        return;
    }
    let w = world("m-save");
    let project = w.sb.project();
    std::fs::create_dir_all(project.join("mnt")).unwrap();
    let script = format!(
        "mount --bind {} {} || exit 99\n{}\necho ====\n{}",
        sh_quote(w.outside.to_str().unwrap()),
        sh_quote(project.join("mnt").to_str().unwrap()),
        w.sb.ckpt_as_user_sh(
            &[],
            &["save", "--files", "--root", project.to_str().unwrap()]
        ),
        w.sb.ckpt_as_user_sh(
            &[],
            &[
                "save",
                "--files",
                "--root",
                project.to_str().unwrap(),
                "--json"
            ]
        ),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(rc, 0, "{all}");
    let (human, json) = all.split_once("====").expect("two outputs");
    assert!(human.contains("files/mount-point-skipped"), "{human}");
    assert!(
        human.contains("not saved: mnt is a separate filesystem"),
        "{human}"
    );
    // The JSON carries the same notice, with the row.
    assert!(json.contains("files/mount-point-skipped"), "{json}");
    assert!(json.contains("separate-filesystem"), "{json}");
    // What was saved holds the project, not the mounted directory.
    let restored = w.sb.restored("main", &w.sb.0.join("restored-project"));
    let names: Vec<&str> = restored.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"README.md"), "{names:?}");
    assert!(
        !names.iter().any(|n| n.starts_with("mnt/")),
        "the mounted directory's files were saved as project data: {names:?}"
    );
}

#[test]
fn ws_save_and_ws_status_skip_a_mount_and_list_it() {
    if !mounts_available("ws_save_and_ws_status_skip_a_mount_and_list_it") {
        return;
    }
    let w = world("m-wssave");
    let script = format!(
        "mount --bind {} {} || exit 99\n{}\necho ====\n{}\necho ====\n{}",
        sh_quote(w.outside.to_str().unwrap()),
        sh_quote(w.tree.join("mnt").to_str().unwrap()),
        w.sb.ckpt_as_user_sh(&[], &["ws", "save", "alpha"]),
        w.sb.ckpt_as_user_sh(&[], &["ws", "status", w.tree.to_str().unwrap(), "--json"]),
        w.sb.ckpt_as_user_sh(&[], &["ws", "status", w.tree.to_str().unwrap()]),
    );
    let (_, all) = script_result(&in_private_mounts(&script));
    let parts: Vec<&str> = all.split("====").collect();
    let (save, status, human) = (parts[0], parts[1], parts[2]);
    // Human `ws save` names what was not saved.
    assert!(save.contains("files/mount-point-skipped"), "{save}");
    assert!(
        save.contains("not saved: mnt is a separate filesystem"),
        "{save}"
    );
    // `ws status` lists it (JSON and human) and does not count its files.
    assert!(status.contains("\"mounts\""), "{status}");
    assert!(status.contains("\"mnt\""), "{status}");
    assert!(
        human.contains("not saved: mnt is a separate filesystem"),
        "{human}"
    );
    let restored = w.sb.restored(&w.id, &w.sb.0.join("restored-ws"));
    assert!(
        !restored.iter().any(|(n, _)| n.starts_with("mnt/")),
        "{restored:?}"
    );
}

fn tool_exists(name: &str) -> bool {
    std::process::Command::new("sh")
        .args(["-c", &format!("command -v {name}")])
        .output()
        .is_ok_and(|out| out.status.success())
}

#[test]
fn a_btrfs_subvolume_is_refused_as_a_subvolume_not_called_a_mount() {
    if !mounts_available("a_btrfs_subvolume_is_refused_as_a_subvolume_not_called_a_mount") {
        return;
    }
    if !tool_exists("mkfs.btrfs") || !tool_exists("btrfs") {
        println!("SKIPPED (needs mkfs.btrfs and btrfs): btrfs subvolume test");
        eprintln!("SKIPPED (needs mkfs.btrfs and btrfs): btrfs subvolume test");
        return;
    }
    // A subvolume has its own `st_dev` but is not a mount. It keeps
    // refusing, and is named for what it is. The tree lives on a real btrfs
    // filesystem (a loop-mounted image) inside the private namespace.
    let sb = Sandbox::new("m-btrfs");
    let ws = sb.ws_dir();
    let tree = ws.join("alpha");
    let img = sb.0.join("btrfs.img");
    let user = ws_sandbox::user_name();
    let script = format!(
        "truncate -s 256M {img} && mkfs.btrfs -q {img} && mount -o loop {img} {ws} \
         && chown {user} {ws} || exit 99\n\
         sudo -n -u {user} sh -c 'mkdir -p {tree}/src && echo fn > {tree}/src/lib.rs'\n\
         btrfs subvolume create {tree}/vol >/dev/null || exit 98\n\
         echo data > {tree}/vol/inside.txt\n\
         {adopt}\n\
         {reclaim}\n",
        img = sh_quote(img.to_str().unwrap()),
        ws = sh_quote(ws.to_str().unwrap()),
        user = sh_quote(&user),
        tree = tree.to_str().unwrap(),
        adopt = sb.ckpt_as_user_sh(&[], &["ws", "adopt", tree.to_str().unwrap()]),
        reclaim = sb.ckpt_as_user_sh(&[], &["ws", "reclaim", "alpha", "--yes", "--json"]),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(rc, 1, "{all}");
    assert!(all.contains("ws/nested-subvolume"), "{all}");
    assert!(
        !all.contains("ws/nested-mount"),
        "a subvolume is not a mount:\n{all}"
    );
    assert!(all.contains("vol"), "{all}");
}

#[test]
fn ws_status_neither_counts_nor_crawls_a_mount_inside_an_ignored_directory() {
    if !mounts_available("ws_status_neither_counts_nor_crawls_a_mount_inside_an_ignored_directory")
    {
        return;
    }
    // `target/` is ignored, and its size is measured. A mount there is
    // somebody else's data (here, a few files; on a real box it may be a
    // network volume): it is listed, not counted, not read.
    let w = world("m-status-ignored");
    let script = format!(
        "{}\n{}",
        w.bind("target/mnt"),
        w.sb.ckpt_as_user_sh(&[], &["ws", "status", w.tree.to_str().unwrap(), "--json"]),
    );
    let (_, all) = script_result(&in_private_mounts(&script));
    assert!(all.contains("\"target/mnt\""), "{all}");
    // target/ holds big.bin (200000), y.o (50000) and nothing from the mount.
    assert!(all.contains("\"bytes\": 250000"), "{all}");
    assert!(!all.contains("precious"), "{all}");
}

// ---- restore-files ----------------------------------------------------

#[test]
fn a_mount_that_appears_before_restore_unlinks_is_never_followed() {
    if !mounts_available("a_mount_that_appears_before_restore_unlinks_is_never_followed") {
        return;
    }
    // restore-files deletes what the checkpoint does not hold. The plan says
    // `sub/extra.txt` is such a file; THEN a bind mount of an unrelated
    // directory (which also has an `extra.txt`) lands on `sub`. The unlink
    // goes by path, so only the kernel refusing to cross the mount stops it
    // from deleting the outside file.
    let sb = Sandbox::new("m-restore");
    let live = sb.ws_dir().join("live");
    write(&live, "a.txt", "kept\n");
    let id = sb.adopt(&live);
    assert_eq!(sb.ckpt(&["ws", "save", "live"]).code, 0);
    write(&live, "sub/extra.txt", "not in the checkpoint\n");
    let outside = sb.0.join("outside");
    write(&outside, "extra.txt", "somebody else's file\n");
    write(&outside, "other.txt", "and another\n");
    let before = snapshot(&outside);

    let signal = sb.0.join("pause.signal");
    let release = sb.0.join("pause.release");
    let log = sb.0.join("restore.log");
    let restore = sb.ckpt_as_user_sh(
        &[
            ("CHECKPOINT_ALLOW_PAUSE_POINTS", "1"),
            ("CHECKPOINT_PAUSE_AT", "restore:resolved-before-unlink"),
            ("CHECKPOINT_PAUSE_SIGNAL", signal.to_str().unwrap()),
            ("CHECKPOINT_PAUSE_RELEASE", release.to_str().unwrap()),
        ],
        &[
            "restore-files",
            &id,
            "--root",
            live.to_str().unwrap(),
            "--accept-different-root",
            "--confirm-unusual",
            "--yes",
        ],
    );
    let script = format!(
        "( {restore} ) > {log} 2>&1 &\n\
         n=0\n\
         while [ ! -e {signal} ] && [ $n -lt 3000 ]; do sleep 0.01; n=$((n+1)); done\n\
         [ -e {signal} ] || {{ echo NO-SIGNAL; cat {log}; echo RC=97; exit 97; }}\n\
         mount --bind {outside} {sub} || exit 99\n\
         touch {release}\n\
         wait\n\
         cat {log}\n",
        log = sh_quote(log.to_str().unwrap()),
        signal = sh_quote(signal.to_str().unwrap()),
        release = sh_quote(release.to_str().unwrap()),
        outside = sh_quote(outside.to_str().unwrap()),
        sub = sh_quote(live.join("sub").to_str().unwrap()),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(
        snapshot(&outside),
        before,
        "outside data was touched:\n{all}"
    );
    assert_ne!(rc, 0, "{all}");
    assert!(all.contains("restore/unlink-failed"), "{all}");
    assert!(all.contains("mount point"), "{all}");
}

// ---- messages and availability (review round) -------------------------

#[test]
fn a_mount_over_the_tree_root_is_reported_as_a_mount_before_anything_is_written() {
    if !mounts_available("a_mount_over_the_tree_root_is_reported_as_a_mount") {
        return;
    }
    let w = world("m-root");
    // The tree bind-mounted onto itself: its own root is a mount point.
    let script = format!(
        "mount --bind {tree} {tree} || exit 99\n{}",
        w.sb.ckpt_as_user_sh(&[], &["ws", "reclaim", "alpha", "--yes", "--json"]),
        tree = sh_quote(w.tree.to_str().unwrap()),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(rc, 1, "{all}");
    assert!(all.contains("ws/tree-is-mount"), "{all}");
    assert!(
        !all.contains("Windows"),
        "no Windows advice for a mount:\n{all}"
    );
    assert!(!all.contains("ws/trash-rename-failed"), "{all}");
    assert!(w.tree.join("src/lib.rs").exists());
    assert!(
        !w.sb.ws_dir().join(".ckpt-trash").exists(),
        "nothing was written"
    );
    assert_eq!(text(&w.sb.record(&w.id), &["state"]), "ready");
}

#[test]
fn a_late_mount_that_looks_like_a_changed_file_does_not_tell_the_user_to_rerun() {
    if !mounts_available("a_late_mount_that_looks_like_a_changed_file") {
        return;
    }
    // A file bind-mounted over a known file AFTER verification: the delete
    // sees a file that differs from the rescued one. Rerunning is blocked by
    // the mount, so the message must say to unmount first.
    let w = world("m-late-file");
    let before = w.outside_files();
    let during = format!(
        "TRASH=$(ls -d {}/*/)\nmount --bind {} \"$TRASH\"docs/notes.md || exit 99",
        sh_quote(w.sb.ws_dir().join(".ckpt-trash").to_str().unwrap()),
        sh_quote(w.outside.join("precious.txt").to_str().unwrap())
    );
    let (rc, all) = reclaim_with_script_during_pause(&w, &during);
    assert_eq!(w.outside_files(), before, "{all}");
    assert_eq!(rc, 1, "{all}");
    assert!(all.contains("mount"), "{all}");
    assert!(all.to_lowercase().contains("unmount"), "{all}");
    assert!(
        !all.contains("saves what changed"),
        "a mount cannot be saved away; do not promise a rerun fixes it:\n{all}"
    );
}

/// Run `script` with /proc replaced by an empty tmpfs (after the mounts it
/// needs were made), as in a chroot or a minimal container.
fn without_proc(script: &str) -> String {
    format!("{{ mount -n -t tmpfs tmpfs /proc || exit 98; }}\n{script}")
}

#[test]
fn save_falls_back_when_the_mount_table_is_unreadable_and_says_so() {
    if !mounts_available("save_falls_back_when_the_mount_table_is_unreadable") {
        return;
    }
    let w = world("m-noproc-save");
    let project = w.sb.project();
    std::fs::create_dir_all(project.join("mnt")).unwrap();
    let script = format!(
        "mount --bind {} {} || exit 99\n{}",
        sh_quote(w.outside.to_str().unwrap()),
        sh_quote(project.join("mnt").to_str().unwrap()),
        without_proc(&w.sb.ckpt_as_user_sh(
            &[],
            &["save", "--files", "--root", project.to_str().unwrap()]
        )),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    // Save is not destructive: it goes on, with one line saying what it lost.
    assert_eq!(rc, 0, "{all}");
    assert!(all.contains("files/mount-table-unreadable"), "{all}");
    assert!(all.contains("bind mounts"), "{all}");
    // The kernel's own refusal to cross a mount still kept the mount out.
    let restored = w.sb.restored("main", &w.sb.0.join("restored-project"));
    assert!(
        !restored.iter().any(|(n, _)| n.starts_with("mnt/")),
        "the mounted directory was saved as project data: {restored:?}"
    );
}

#[test]
fn reclaim_and_restore_stay_fail_closed_when_the_mount_table_is_unreadable() {
    if !mounts_available("reclaim_and_restore_stay_fail_closed") {
        return;
    }
    let w = world("m-noproc-closed");
    assert_eq!(w.sb.ckpt(&["ws", "save", "alpha"]).code, 0);
    let script = without_proc(&format!(
        "{}\necho ====\n{}",
        w.sb.ckpt_as_user_sh(&[], &["ws", "reclaim", "alpha", "--yes", "--json"]),
        w.sb.ckpt_as_user_sh(
            &[],
            &[
                "restore-files",
                &w.id,
                "--root",
                w.tree.to_str().unwrap(),
                "--accept-different-root",
                "--yes",
            ]
        ),
    ));
    let (_, all) = script_result(&in_private_mounts(&script));
    let (reclaim, restore) = all.split_once("====").expect("two outputs");
    assert!(
        reclaim.contains("RC=3"),
        "reclaim is cannot-tell:\n{reclaim}"
    );
    assert!(reclaim.contains("mount table"), "{reclaim}");
    assert!(w.tree.join("src/lib.rs").exists());
    assert!(!restore.contains("RC=0"), "restore must refuse:\n{restore}");
    assert!(restore.contains("mount table"), "{restore}");
}

#[test]
fn a_mount_that_appears_before_restore_replaces_a_file_is_never_followed() {
    if !mounts_available("a_mount_that_appears_before_restore_replaces_a_file_is_never_followed") {
        return;
    }
    // restore-files replaces a changed file by writing a staging file and
    // renaming it over the old one, by path. A bind mount landing on the
    // directory in between would make that rename replace the OUTSIDE file.
    let sb = Sandbox::new("m-restore-publish");
    let live = sb.ws_dir().join("live");
    write(&live, "a.txt", "kept\n");
    write(&live, "sub/file.txt", "from the checkpoint\n");
    let id = sb.adopt(&live);
    assert_eq!(sb.ckpt(&["ws", "save", "live"]).code, 0);
    write(&live, "sub/file.txt", "edited since\n");
    let outside = sb.0.join("outside");
    write(&outside, "file.txt", "somebody else's file\n");
    let before = snapshot(&outside);

    let signal = sb.0.join("pause.signal");
    let release = sb.0.join("pause.release");
    let log = sb.0.join("restore.log");
    let restore = sb.ckpt_as_user_sh(
        &[
            ("CHECKPOINT_ALLOW_PAUSE_POINTS", "1"),
            ("CHECKPOINT_PAUSE_AT", "materialize:before-file-publish"),
            ("CHECKPOINT_PAUSE_SIGNAL", signal.to_str().unwrap()),
            ("CHECKPOINT_PAUSE_RELEASE", release.to_str().unwrap()),
        ],
        &[
            "restore-files",
            &id,
            "--root",
            live.to_str().unwrap(),
            "--accept-different-root",
            "--confirm-unusual",
            "--yes",
        ],
    );
    let script = format!(
        "( {restore} ) > {log} 2>&1 &\n\
         n=0\n\
         while [ ! -e {signal} ] && [ $n -lt 3000 ]; do sleep 0.01; n=$((n+1)); done\n\
         [ -e {signal} ] || {{ echo NO-SIGNAL; cat {log}; echo RC=97; exit 97; }}\n\
         mount --bind {outside} {sub} || exit 99\n\
         touch {release}\n\
         wait\n\
         cat {log}\n",
        log = sh_quote(log.to_str().unwrap()),
        signal = sh_quote(signal.to_str().unwrap()),
        release = sh_quote(release.to_str().unwrap()),
        outside = sh_quote(outside.to_str().unwrap()),
        sub = sh_quote(live.join("sub").to_str().unwrap()),
    );
    let (rc, all) = script_result(&in_private_mounts(&script));
    assert_eq!(
        snapshot(&outside),
        before,
        "outside data was touched:\n{all}"
    );
    assert_ne!(rc, 0, "{all}");
    assert!(all.contains("mount point"), "{all}");
}
