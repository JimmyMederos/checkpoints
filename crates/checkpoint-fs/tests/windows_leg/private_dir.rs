//! Private directories (DESIGN B5) and the directory flush (B9): real
//! security descriptors, read by the system's own tools (`Get-Acl`,
//! `icacls`), not by the code under test.

use std::path::Path;
use std::process::Command;

use super::{TempDir, WinRootedDir};

fn powershell(script: &str) -> String {
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .unwrap();
    assert!(out.status.success(), "{script}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// This process's user as the system spells it in SDDL: the SID, or its
/// two-letter alias where it has one (the built-in Administrator, which the
/// hosted runner runs as, is `LA`).
fn my_sid() -> String {
    powershell(
        "$me = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; \
         (New-Object System.Security.AccessControl.RawSecurityDescriptor('O:' + $me))\
         .GetSddlForm('Owner').Substring(2)",
    )
}

/// The owner and the access list of `path` in SDDL (`O:` and `D:` parts).
fn owner_and_dacl(path: &Path) -> (String, String) {
    let sddl = powershell(&format!("(Get-Acl -LiteralPath '{}').Sddl", path.display()));
    let owner = sddl
        .split("G:")
        .next()
        .unwrap()
        .trim_start_matches("O:")
        .to_string();
    let dacl = sddl
        .split_once("D:")
        .map(|(_, d)| d.split("S:").next().unwrap().to_string())
        .unwrap_or_default();
    (owner, dacl)
}

/// The access list's flags (`P`, `AI`, ...) and its entries, sorted (the
/// order `Get-Acl` prints them in is its own).
fn dacl_parts(dacl: &str) -> (String, Vec<String>) {
    let (flags, aces) = dacl.split_once('(').unwrap_or((dacl, ""));
    let mut aces: Vec<String> = format!("({aces}")
        .split('(')
        .skip(1)
        .map(|ace| ace.trim_end_matches(')').to_string())
        .collect();
    aces.sort();
    (flags.to_string(), aces)
}

fn icacls(path: &Path, args: &[&str]) {
    let out = Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "icacls {args:?}: {out:?}");
}

/// B5: a private directory is owned by the user (not by Administrators, the
/// elevated default) and its protected access list gives full control to
/// the user and SYSTEM only, inherited by what is made inside. It used to
/// inherit the parent's list (Authenticated Users' Modify on a secondary
/// drive's root included: HAZARDS W28).
#[test]
fn a_private_directory_is_the_users_and_systems_only() {
    let tmp = TempDir::new("private-dir");
    let root = WinRootedDir::open(tmp.path()).unwrap();
    let name = ".stage-1";
    let child = root
        .create_private_child_root(name)
        .unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    let me = my_sid();
    let (owner, dacl) = owner_and_dacl(&tmp.path().join(name));
    assert_eq!(owner, me);
    let mut want = vec![format!("A;OICI;FA;;;{me}"), "A;OICI;FA;;;SY".to_string()];
    want.sort();
    assert_eq!(dacl_parts(&dacl), ("P".to_string(), want), "{dacl}");

    // What is made inside inherits exactly those two.
    child
        .durable_write("inner/f.txt", b"x", checkpoint_fs::PublishOptions::DURABLE)
        .unwrap();
    let (_, inner) = owner_and_dacl(&tmp.path().join(name).join("inner").join("f.txt"));
    let mut want = vec![format!("A;ID;FA;;;{me}"), "A;ID;FA;;;SY".to_string()];
    want.sort();
    let (flags, aces) = dacl_parts(&inner);
    assert_eq!(aces, want, "{inner}");
    assert!(!flags.contains('P'), "{inner}");

    // Reopening checks it and finds it unchanged.
    root.open_private_child_root(name)
        .unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
}

/// B5: a private directory whose access list or owner changed since it was
/// made is refused on reopen (`fs/private-dir-changed`): a widened list, an
/// inheriting one, another owner.
#[test]
fn a_changed_private_directory_is_refused_on_reopen() {
    let changes: [&[&str]; 3] = [
        &["/grant", "*S-1-1-0:(OI)(CI)(RX)"],
        &["/inheritance:e"],
        &["/setowner", "*S-1-5-32-544"],
    ];
    for change in changes {
        let tmp = TempDir::new("private-changed");
        let root = WinRootedDir::open(tmp.path()).unwrap();
        let name = ".stage-1";
        let child = root.create_private_child_root(name).unwrap();
        drop(child);
        icacls(&tmp.path().join(name), change);
        let refused = match root.open_private_child_root(name) {
            Ok(_) => panic!("{change:?}: the changed directory was accepted"),
            Err(e) => e,
        };
        assert_eq!(
            refused.code, "fs/private-dir-changed",
            "{change:?}: {}",
            refused.message
        );
    }
}

/// The trash folder goes only while it is what ckpt made, which the handle
/// that deletes it is asked, and only when it is empty.
#[test]
fn a_private_directory_is_removed_only_while_it_is_private_and_empty() {
    let tmp = TempDir::new("private-remove");
    let root = WinRootedDir::open(tmp.path()).unwrap();
    let name = ".stage-1";
    let path = tmp.path().join(name);
    drop(root.create_private_child_root(name).unwrap());
    std::fs::write(path.join("f"), "x").unwrap();
    let refused = root.remove_empty_private_child_dir(name).unwrap_err();
    assert_eq!(refused.code, "ENOTEMPTY", "{refused:?}");
    std::fs::remove_file(path.join("f")).unwrap();
    icacls(&path, &["/grant", "*S-1-1-0:(OI)(CI)(RX)"]);
    let refused = root.remove_empty_private_child_dir(name).unwrap_err();
    assert_eq!(refused.code, "fs/private-dir-changed", "{refused:?}");
    assert!(path.is_dir());
    icacls(&path, &["/remove:g", "*S-1-1-0"]);
    root.remove_empty_private_child_dir(name).unwrap();
    assert!(!path.exists());
    let gone = root.remove_empty_private_child_dir(name).unwrap_err();
    assert_eq!(gone.code, "ENOENT", "{gone:?}");
}

/// B9: a directory is flushed on NTFS, read-only attribute or not (it used
/// to answer `false` for every directory).
#[test]
fn a_directory_is_flushed_on_ntfs() {
    let tmp = TempDir::new("dir-flush");
    std::fs::create_dir(tmp.path().join("ro")).unwrap();
    let root = WinRootedDir::open(tmp.path()).unwrap();
    assert!(root.sync_held_directory().unwrap());
    assert!(root.sync_directory("ro").unwrap());
    let ro = tmp.path().join("ro");
    let mut permissions = std::fs::metadata(&ro).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&ro, permissions).unwrap();
    let synced = root.sync_directory("ro");
    let mut permissions = std::fs::metadata(&ro).unwrap().permissions();
    permissions.set_readonly(false);
    std::fs::set_permissions(&ro, permissions).unwrap();
    assert!(synced.unwrap());
}
