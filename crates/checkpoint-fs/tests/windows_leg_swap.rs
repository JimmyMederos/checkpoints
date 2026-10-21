//! F4 of the PR #3 review: the two Windows backend operations that used to
//! derive a PATH from a directory handle now act on the handle.
//!
//! - rename: the destination was `GetFinalPathNameByHandle(parent) + "\" + name`
//!   handed to `SetFileInformationByHandle`; a parent replaced by a junction
//!   between the query and the call received the file. It is now
//!   `NtSetInformationFile` with `RootDirectory` = the held parent handle.
//! - enumeration: `FindFirstFileW(path\*)` is now `NtQueryDirectoryFile` on a
//!   fresh handle opened relative to the held one.
//!
//! Each proof runs two real processes. The child (this test binary re-executed
//! on its `child_*` test) opens a directory, holds the handle, and PAUSES at a
//! seam inside the backend, after the request was prepared and before it was
//! issued. The parent swaps that directory's path for a junction to a sibling
//! directory during the pause and releases it. The held handle names the
//! original directory, so the operation must land there and never in the
//! junction's target.
//!
//! The seams: `fs:rename-prepared-before-call`, `fs:enumerate-opened-before-read`
//! (checkpoint_format::seam::FS_BACKEND_PAUSE_POINTS).

#![cfg(windows)]

use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use checkpoint_fs::backend::windows_impl::WinDir;
use checkpoint_fs::backend::DirHandle;

mod support;
use support::TempDir;

const ROOT_VAR: &str = "CKPT_LEG_CHILD_ROOT";
const ROLE_VAR: &str = "CKPT_LEG_CHILD_ROLE";
const RESULT_VAR: &str = "CKPT_LEG_CHILD_RESULT";

/// Child body (rename). Does nothing unless the parent test armed it.
#[test]
fn child_rename_through_a_held_directory_handle() {
    let Some(root) = std::env::var_os(ROOT_VAR) else {
        return;
    };
    if std::env::var(ROLE_VAR).as_deref() != Ok("rename") {
        return;
    }
    let root = WinDir::open_root(Path::new(&root)).unwrap();
    // The source file lives in `s`; the destination directory is `d`. They
    // differ on purpose: Windows refuses to rename a directory that has a file
    // open beneath it, and the source file is open for the length of the
    // rename, so only a DESTINATION directory (no file open in it) can be
    // swapped while the call is pending.
    let source = root.open_subdir(OsStr::new("s")).unwrap();
    let dest = root.open_subdir(OsStr::new("d")).unwrap();
    let mut staged = source.create_staging(OsStr::new("stage")).unwrap();
    staged.write_all(b"payload").unwrap();
    drop(staged);
    // Pauses inside, after the request is built, before it is issued.
    source
        .rename(OsStr::new("stage"), &dest, OsStr::new("final"))
        .unwrap();
}

/// Child body (enumeration).
#[test]
fn child_list_through_a_held_directory_handle() {
    let Some(root) = std::env::var_os(ROOT_VAR) else {
        return;
    };
    if std::env::var(ROLE_VAR).as_deref() != Ok("list") {
        return;
    }
    let root = WinDir::open_root(Path::new(&root)).unwrap();
    let dir = root.open_subdir(OsStr::new("d")).unwrap();
    let mut names: Vec<String> = dir
        .entries()
        .unwrap()
        .into_iter()
        .map(|entry| entry.name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    std::fs::write(std::env::var_os(RESULT_VAR).unwrap(), names.join("\n")).unwrap();
}

fn junction(link: &Path, target: &Path) {
    let out = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("run mklink");
    assert!(
        out.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Run `child` (one of the `child_*` tests above) with the pause armed at
/// `seam`; while it is paused replace `root\d` with a junction to
/// `root\outside` (the original directory is renamed to `root\d_moved`).
fn run_child_with_the_directory_swapped(
    tmp: &TempDir,
    child: &str,
    role: &str,
    seam: &str,
    result: &Path,
) {
    let root = tmp.path().join("root");
    let signal = tmp.path().join("signal");
    let release = tmp.path().join("release");
    let process = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", child, "--test-threads=1", "--nocapture"])
        .env(ROOT_VAR, &root)
        .env(ROLE_VAR, role)
        .env(RESULT_VAR, result)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", seam)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the child process");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !signal.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the child never reached {seam}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // The swap: the held directory moves aside, a junction takes its path.
    std::fs::rename(root.join("d"), root.join("d_moved")).unwrap();
    junction(&root.join("d"), &root.join("outside"));
    std::fs::write(&release, b"go\n").unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "the child failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("1 passed"),
        "the child test did not run (it matched nothing):\n{text}"
    );
    // Remove the junction itself (never what it points at).
    std::fs::remove_dir(root.join("d")).unwrap();
}

#[test]
fn a_rename_lands_in_the_held_directory_after_its_path_was_swapped_for_a_junction() {
    let tmp = TempDir::new("win-swap-rename");
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join("s")).unwrap();
    std::fs::create_dir_all(root.join("d")).unwrap();
    std::fs::create_dir_all(root.join("outside")).unwrap();
    std::fs::write(root.join("outside").join("sentinel.txt"), "OUTSIDE").unwrap();

    run_child_with_the_directory_swapped(
        &tmp,
        "child_rename_through_a_held_directory_handle",
        "rename",
        "fs:rename-prepared-before-call",
        &tmp.path().join("unused"),
    );

    // The file landed in the directory the handle named (now `d_moved`) ...
    assert_eq!(
        std::fs::read_to_string(root.join("d_moved").join("final")).unwrap(),
        "payload"
    );
    assert!(!root.join("s").join("stage").exists());
    // ... and nothing reached the junction's target.
    assert!(
        !root.join("outside").join("final").exists(),
        "the rename followed the swapped path into the junction target"
    );
    let outside: Vec<String> = std::fs::read_dir(root.join("outside"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(outside, vec!["sentinel.txt"]);
}

#[test]
fn a_listing_reads_the_held_directory_after_its_path_was_swapped_for_a_junction() {
    let tmp = TempDir::new("win-swap-list");
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join("d")).unwrap();
    std::fs::create_dir_all(root.join("outside")).unwrap();
    std::fs::write(root.join("d").join("inside.txt"), "in").unwrap();
    std::fs::write(root.join("outside").join("outside.txt"), "out").unwrap();
    let result = tmp.path().join("listing.txt");

    run_child_with_the_directory_swapped(
        &tmp,
        "child_list_through_a_held_directory_handle",
        "list",
        "fs:enumerate-opened-before-read",
        &result,
    );

    assert_eq!(
        std::fs::read_to_string(&result).unwrap(),
        "inside.txt",
        "the listing must be the held directory's, not the junction target's"
    );
}
