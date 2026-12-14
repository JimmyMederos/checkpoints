//! The Windows parity groundwork (DESIGN B2, B3, B4, B10, B12): what one
//! handle says about an entry, who owns it, when this boot began, and where
//! a workspace may live. Real files, real ACLs (`icacls`), real
//! case-sensitive directories (`fsutil`), real attributes.

use std::path::Path;
use std::process::Command;

use checkpoint_fs::{Unadmitted, WinRootedDir};

use super::TempDir;

fn rooted(path: &Path) -> WinRootedDir {
    WinRootedDir::open(path)
        .unwrap_or_else(|e| panic!("{}: {} {}", path.display(), e.code, e.message))
}

fn facts(root: &WinRootedDir, rel: &str) -> checkpoint_fs::NtfsFacts {
    root.ntfs_facts(rel)
        .unwrap_or_else(|e| panic!("{rel}: {} {}", e.code, e.message))
        .unwrap_or_else(|| panic!("{rel}: absent"))
}

fn run(program: &str, args: &[&str]) -> std::process::Output {
    Command::new(program).args(args).output().unwrap()
}

/// B2/B3: the facts name the entry as the handle identity does, and every
/// change, a write or a time set back, moves its USN.
#[test]
fn facts_name_the_entry_and_every_change_moves_its_usn() {
    let tmp = TempDir::new("ntfs-facts");
    std::fs::create_dir(tmp.path().join("sub")).unwrap();
    std::fs::write(tmp.path().join("a.txt"), b"one").unwrap();
    let root = rooted(tmp.path());

    let first = facts(&root, "a.txt");
    eprintln!("a.txt: {first:?}");
    assert!(!first.directory);
    assert_eq!((first.size, first.links), (3, 1));
    let journal = first
        .journal
        .expect("the test volume is NTFS with its change journal active");
    assert!(
        first
            .usn
            .is_some_and(|usn| usn > 0 && usn < journal.next_usn),
        "{first:?}"
    );
    assert_eq!(first.unchanged_since(&first), Some(true));

    // The handle identity (B2) is the same 128-bit id, with the low half of
    // the 64-bit volume serial.
    let sub = facts(&root, "sub");
    let held = rooted(&tmp.path().join("sub")).identity();
    assert!(sub.directory);
    assert_eq!(held.inode, sub.file_id);
    assert_eq!(held.device, sub.volume & 0xFFFF_FFFF);
    assert!(facts(&root, "").directory);
    assert!(root.ntfs_facts("missing").unwrap().is_none());

    // A write moves the USN.
    std::fs::OpenOptions::new()
        .append(true)
        .open(tmp.path().join("a.txt"))
        .unwrap()
        .write_all_and_close(b"two");
    let written = facts(&root, "a.txt");
    assert!(written.usn > first.usn, "{first:?} -> {written:?}");
    assert_eq!(written.unchanged_since(&first), Some(false));

    // Setting the write time back moves the USN forward (it cannot be set
    // back), and so does it on a directory.
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    std::fs::OpenOptions::new()
        .write(true)
        .open(tmp.path().join("a.txt"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let backdated = facts(&root, "a.txt");
    assert!(backdated.last_write_time < written.last_write_time);
    assert!(backdated.usn > written.usn, "{written:?} -> {backdated:?}");
    let dir_before = facts(&root, "sub");
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS.
        std::fs::OpenOptions::new()
            .access_mode(0x100)
            .custom_flags(0x0200_0000)
            .open(tmp.path().join("sub"))
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let dir_after = facts(&root, "sub");
    eprintln!("sub: {dir_before:?} -> {dir_after:?}");
    assert!(dir_after.last_write_time < dir_before.last_write_time);
    assert!(
        dir_after.usn > dir_before.usn,
        "{dir_before:?} -> {dir_after:?}"
    );
}

trait WriteAllAndClose {
    fn write_all_and_close(self, bytes: &[u8]);
}

impl WriteAllAndClose for std::fs::File {
    fn write_all_and_close(mut self, bytes: &[u8]) {
        use std::io::Write;
        self.write_all(bytes).unwrap();
    }
}

/// B3: a junction is read as itself, never as what it points at.
#[test]
fn facts_of_a_junction_are_the_junctions_own() {
    let tmp = TempDir::new("ntfs-facts-junction");
    std::fs::create_dir(tmp.path().join("target")).unwrap();
    let made = run(
        "cmd",
        &[
            "/d",
            "/c",
            "mklink",
            "/J",
            &tmp.path().join("j").display().to_string(),
            &tmp.path().join("target").display().to_string(),
        ],
    );
    assert!(made.status.success(), "{made:?}");
    let root = rooted(tmp.path());
    let link = facts(&root, "j");
    let target = facts(&root, "target");
    assert_ne!(link.file_id, target.file_id);
    assert_ne!(link.attributes & 0x400, 0, "{link:?}");
}

/// B4: what this user makes is theirs (owned by the user, or by
/// Administrators when the run is elevated); an entry handed to SYSTEM is
/// not.
#[test]
fn what_i_make_is_mine_and_what_system_owns_is_not() {
    let tmp = TempDir::new("owner");
    let file = tmp.path().join("a.txt");
    std::fs::write(&file, b"x").unwrap();
    let root = rooted(tmp.path());
    let owner = root.owner_sid("a.txt").unwrap().unwrap();
    eprintln!("a new file is owned by {owner}");
    assert!(
        checkpoint_fs::windows_owner_is_mine(&owner).unwrap(),
        "{owner}"
    );
    let dir_owner = root.owner_sid("").unwrap().unwrap();
    assert!(
        checkpoint_fs::windows_owner_is_mine(&dir_owner).unwrap(),
        "{dir_owner}"
    );
    assert!(root.owner_sid("missing").unwrap().is_none());

    let given = run(
        "icacls",
        &[&file.display().to_string(), "/setowner", "*S-1-5-18"],
    );
    assert!(given.status.success(), "{given:?}");
    let owner = root.owner_sid("a.txt").unwrap().unwrap();
    assert_eq!(owner, "S-1-5-18");
    assert!(!checkpoint_fs::windows_owner_is_mine(&owner).unwrap());
}

/// B10: the boot time is read from the kernel, the same on every read, and
/// agrees with `now - uptime` up to that estimate's own wobble.
#[test]
fn the_boot_time_is_read_and_steady() {
    let first = checkpoint_fs::windows_boot_time_ms().expect("the boot time");
    let ticks = checkpoint_fs::windows_boot_time().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(checkpoint_fs::windows_boot_time_ms(), Some(first));
    assert_eq!(checkpoint_fs::windows_boot_time(), Some(ticks));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let estimate = now - checkpoint_fs::windows_uptime_ms() as i64;
    eprintln!(
        "boot {first} ms; now - uptime {estimate} ms; {} ms apart",
        estimate - first
    );
    assert!((estimate - first).abs() < 2_000, "{first} vs {estimate}");
}

fn admission(path: &Path) -> Option<Unadmitted> {
    checkpoint_fs::windows_workspace_admission(path).unwrap()
}

/// B12: an ordinary folder of the test volume is a place for a workspace.
#[test]
fn an_ordinary_ntfs_folder_admits_a_workspace() {
    let tmp = TempDir::new("admission");
    assert_eq!(admission(tmp.path()), None);
    // FILE_FLAG_BACKUP_SEMANTICS: a directory opens only with it.
    let dir = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(0x0200_0000)
            .open(tmp.path())
            .unwrap()
    };
    let volume = checkpoint_fs::windows_volume_facts(&dir).unwrap();
    eprintln!("{volume:?}");
    assert_eq!(volume.filesystem, "NTFS");
    assert!(!volume.remote && !volume.removable);
}

/// D7: a case-sensitive directory, and a folder made in it (which inherits
/// the flag), refuse.
#[test]
fn a_case_sensitive_directory_refuses_a_workspace() {
    let tmp = TempDir::new("admission-case");
    let dir = tmp.path().join("exact");
    std::fs::create_dir(&dir).unwrap();
    let set = run(
        "fsutil",
        &[
            "file",
            "setCaseSensitiveInfo",
            &dir.display().to_string(),
            "enable",
        ],
    );
    if !set.status.success() {
        eprintln!(
            "SKIP-LOUD: `fsutil file setCaseSensitiveInfo` failed ({}); the case-sensitive leg \
             did not run",
            String::from_utf8_lossy(&set.stdout).trim()
        );
        return;
    }
    std::fs::create_dir(dir.join("child")).unwrap();
    assert_eq!(admission(&dir), Some(Unadmitted::CaseSensitive));
    assert_eq!(
        admission(&dir.join("child")),
        Some(Unadmitted::CaseSensitive)
    );
    assert_eq!(admission(tmp.path()), None);
}

/// D9, the ancestor walk: a folder whose ancestor carries a cloud file's
/// attribute (here offline, which a person may set) is refused, naming the
/// ancestor. A real sync root cannot be made without registering a sync
/// provider with the system, which these tests do not do.
#[test]
fn a_folder_under_a_cloud_marked_ancestor_refuses_a_workspace() {
    let tmp = TempDir::new("admission-cloud");
    let marked = tmp.path().join("marked");
    let inner = marked.join("a").join("b");
    std::fs::create_dir_all(&inner).unwrap();
    let set = |attributes: &str| {
        let script = format!(
            "(Get-Item -LiteralPath '{}').Attributes = '{attributes}'",
            marked.display()
        );
        let out = run("powershell", &["-NoProfile", "-Command", &script]);
        assert!(out.status.success(), "{out:?}");
    };
    set("Directory, Offline");
    let refused = admission(&inner);
    set("Directory");
    match refused {
        Some(Unadmitted::CloudSync(how)) => {
            assert!(how.contains("marked"), "{how}");
            assert!(how.contains("0x1000"), "{how}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(admission(&inner), None);
}

/// B12: the same folder reached through a network share (the administrative
/// share of its own drive) is a network filesystem, refused.
#[test]
fn a_folder_reached_through_a_share_refuses_a_workspace() {
    let tmp = TempDir::new("admission-share");
    let local = tmp.path().display().to_string();
    let Some((drive, rest)) = local.split_once(":\\") else {
        panic!("{local}");
    };
    let share = format!(r"\\localhost\{drive}$\{rest}");
    if std::fs::metadata(&share).is_err() {
        eprintln!("SKIP-LOUD: {share} is not reachable; the network leg did not run");
        return;
    }
    match admission(Path::new(&share)) {
        Some(Unadmitted::Volume(why)) => assert!(why.contains("network"), "{why}"),
        other => panic!("{share}: {other:?}"),
    }
}
