use super::{ByteBudget, PublishOptions, TempDir, WinRootedDir};

/// A name that is unlinked while another handle to the file is open must be
/// GONE (as on POSIX), not "delete pending". With the legacy delete-on-close
/// disposition the name stayed listed but un-openable (ERROR_ACCESS_DENIED)
/// until the last handle closed, so pack merge, GC and restore saw a file
/// that existed and could not be read or recreated. The disposition now asks
/// for POSIX semantics, so the open handle keeps its bytes and the name is
/// free at once.
#[test]
fn unlinking_a_file_that_is_open_frees_the_name_at_once() {
    let tmp = TempDir::new("win-unlink-open");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    rooted
        .durable_write("p.bin", b"old bytes", PublishOptions::DURABLE)
        .unwrap();

    // std opens with FILE_SHARE_DELETE, like every well-behaved reader.
    let mut held = std::fs::File::open(root_path.join("p.bin")).unwrap();
    rooted.remove_entry("p.bin").expect("unlink while open");

    assert!(
        rooted.metadata("p.bin").unwrap().is_none(),
        "the name must be absent, not delete-pending"
    );
    assert!(rooted.open_regular_file("p.bin").unwrap().is_none());
    // The name is free to be recreated immediately.
    rooted
        .durable_write("p.bin", b"new bytes", PublishOptions::DURABLE)
        .expect("recreate over the freed name");
    assert_eq!(
        rooted
            .read_file_bounded("p.bin", ByteBudget::FILES_CONTENT)
            .unwrap()
            .unwrap(),
        b"new bytes"
    );
    // The open handle still reads the unlinked file's bytes.
    let mut seen = String::new();
    std::io::Read::read_to_string(&mut held, &mut seen).unwrap();
    assert_eq!(seen, "old bytes");
}

/// Another process that opened the file WITHOUT share-delete makes the unlink
/// fail, and the file is left whole: never half-removed.
#[test]
fn unlinking_a_file_held_without_share_delete_fails_and_leaves_it_whole() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("win-unlink-held");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    rooted
        .durable_write("p.bin", b"keep me", PublishOptions::DURABLE)
        .unwrap();

    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1 | 2) // FILE_SHARE_READ | FILE_SHARE_WRITE, no delete
        .open(root_path.join("p.bin"))
        .unwrap();
    let error = rooted
        .remove_entry("p.bin")
        .expect_err("a file held without share-delete must not be unlinked");
    assert_eq!(error.code, "EACCES", "{error:?}");
    drop(held);
    assert_eq!(
        rooted
            .read_file_bounded("p.bin", ByteBudget::FILES_CONTENT)
            .unwrap()
            .unwrap(),
        b"keep me"
    );
    // And once the holder lets go, the unlink goes through.
    rooted.remove_entry("p.bin").unwrap();
    assert!(rooted.metadata("p.bin").unwrap().is_none());
}

/// F1c of the PR #3 review: what the OS says about replacing a file, asked
/// without changing anything. Real attributes, real handles with real share
/// modes.
#[test]
fn the_replace_probe_reports_read_only_held_open_and_free_files_without_changing_them() {
    use checkpoint_fs::ReplaceProbe;
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("win-probe");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(root_path.join("sub")).unwrap();
    for name in [
        "free.txt",
        "ro.txt",
        "held.txt",
        "shared.txt",
        "sub/deep.txt",
    ] {
        std::fs::write(root_path.join(name), "bytes").unwrap();
    }
    let rooted = WinRootedDir::open(&root_path).unwrap();

    let mut permissions = std::fs::metadata(root_path.join("ro.txt"))
        .unwrap()
        .permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(root_path.join("ro.txt"), permissions).unwrap();
    // FILE_SHARE_READ only: no FILE_SHARE_DELETE, so a delete or replace fails.
    let _holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(root_path.join("held.txt"))
        .unwrap();
    // Everything shared, FILE_SHARE_DELETE included: a replace is fine.
    let _friendly = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(7)
        .open(root_path.join("shared.txt"))
        .unwrap();

    assert_eq!(
        rooted.probe_replace("free.txt").unwrap(),
        Some(ReplaceProbe::Free)
    );
    assert_eq!(
        rooted.probe_replace("sub/deep.txt").unwrap(),
        Some(ReplaceProbe::Free)
    );
    assert_eq!(
        rooted.probe_replace("ro.txt").unwrap(),
        Some(ReplaceProbe::ReadOnly)
    );
    assert_eq!(
        rooted.probe_replace("held.txt").unwrap(),
        Some(ReplaceProbe::HeldOpen)
    );
    assert_eq!(
        rooted.probe_replace("shared.txt").unwrap(),
        Some(ReplaceProbe::Free)
    );
    assert_eq!(
        rooted.probe_replace("sub").unwrap(),
        Some(ReplaceProbe::Free)
    );
    assert_eq!(rooted.probe_replace("absent.txt").unwrap(), None);
    assert_eq!(rooted.probe_replace("nodir/absent.txt").unwrap(), None);

    // Nothing was changed by asking: every file still holds its bytes, the
    // read-only attribute is still set, and the held file is still held.
    for name in [
        "free.txt",
        "ro.txt",
        "held.txt",
        "shared.txt",
        "sub/deep.txt",
    ] {
        assert_eq!(
            std::fs::read_to_string(root_path.join(name)).unwrap(),
            "bytes"
        );
    }
    assert!(std::fs::metadata(root_path.join("ro.txt"))
        .unwrap()
        .permissions()
        .readonly());
    assert_eq!(
        rooted.probe_replace("held.txt").unwrap(),
        Some(ReplaceProbe::HeldOpen)
    );

    // Clean up the attribute so the scratch tree can be removed.
    let mut permissions = std::fs::metadata(root_path.join("ro.txt"))
        .unwrap()
        .permissions();
    permissions.set_readonly(false);
    std::fs::set_permissions(root_path.join("ro.txt"), permissions).unwrap();
}

/// F1c/F4 of the PR #3 review. Replacing a file takes the name at once, as the
/// unlink does (W3): a program that holds the old file open and shares delete
/// (an editor, a scanner) keeps reading its bytes and does not stop the
/// restore. The legacy replace failed `EACCES` for any open handle.
#[test]
fn replacing_a_file_held_open_with_share_delete_succeeds_and_the_holder_keeps_its_bytes() {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("win-replace-shared");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("target.txt"), "OLD").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    let mut holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(7) // read, write, delete shared
        .open(root_path.join("target.txt"))
        .unwrap();

    rooted
        .durable_write("target.txt", b"NEW", PublishOptions::DURABLE)
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(root_path.join("target.txt")).unwrap(),
        "NEW"
    );
    let mut kept = String::new();
    holder.read_to_string(&mut kept).unwrap();
    assert_eq!(kept, "OLD", "the holder keeps the bytes it opened");
}

/// The other half: a holder that does NOT share delete still stops the
/// replace, with nothing changed (the old file whole, no staging litter).
#[test]
fn replacing_a_file_held_open_without_share_delete_fails_and_leaves_it_whole() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("win-replace-held");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("target.txt"), "OLD").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    let _holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3) // read and write shared, NOT delete
        .open(root_path.join("target.txt"))
        .unwrap();

    let err = rooted
        .durable_write("target.txt", b"NEW", PublishOptions::DURABLE)
        .unwrap_err();
    assert_eq!(err.code, "EACCES", "{err:?}");
    assert_eq!(
        std::fs::read_to_string(root_path.join("target.txt")).unwrap(),
        "OLD"
    );
    let litter: Vec<String> = std::fs::read_dir(&root_path)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        litter,
        vec!["target.txt"],
        "no staging file may be left behind"
    );
}

/// Kills (and reaps) a child process when dropped, so a failing assertion
/// cannot leave a program running out of a scratch directory.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// PR #3 review 2, item 2. A running program's image cannot be deleted or
/// replaced, but the DELETE-access open the probe used to make SUCCEEDS on it
/// (the refusal comes only at the rename), so the dry run and the consent
/// preflight called a running `.exe` free and the restore stopped part way
/// (W2, W4). The probe also asks for write access, which a mapped image
/// refuses, with full sharing so the probe itself disturbs nothing.
#[test]
fn the_replace_probe_reports_a_running_executable_and_a_loaded_dll_as_held() {
    use checkpoint_fs::ReplaceProbe;
    let tmp = TempDir::new("win-probe-image");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    let system = std::path::Path::new(r"C:\Windows\System32");
    std::fs::copy(system.join("ping.exe"), root_path.join("p.exe")).unwrap();
    std::fs::copy(system.join("ping.exe"), root_path.join("idle.exe")).unwrap();
    std::fs::copy(system.join("version.dll"), root_path.join("v.dll")).unwrap();
    std::fs::write(root_path.join("plain.txt"), "bytes").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();

    // Before anything runs, every one of them is free.
    for name in ["p.exe", "idle.exe", "v.dll", "plain.txt"] {
        assert_eq!(
            rooted.probe_replace(name).unwrap(),
            Some(checkpoint_fs::ReplaceProbe::Free),
            "{name} before running"
        );
    }

    let _child = KillOnDrop(
        std::process::Command::new(root_path.join("p.exe"))
            .args(["-n", "300", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let wide: Vec<u16> = {
        use std::os::windows::ffi::OsStrExt;
        root_path
            .join("v.dll")
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect()
    };
    // Safety: a test-only load of a copied system DLL with no initialiser
    // that matters; freed below on every path that reaches it.
    let module = unsafe { windows_sys::Win32::System::LibraryLoader::LoadLibraryW(wide.as_ptr()) };
    assert!(!module.is_null(), "LoadLibraryW failed");

    let exe = rooted.probe_replace("p.exe").unwrap();
    let dll = rooted.probe_replace("v.dll").unwrap();
    let idle = rooted.probe_replace("idle.exe").unwrap();
    let plain = rooted.probe_replace("plain.txt").unwrap();
    // Probing again changes nothing and gives the same answer.
    let exe_again = rooted.probe_replace("p.exe").unwrap();
    // The refusal is real: this is what the restore would hit.
    let delete_exe = rooted.remove_entry("p.exe");
    // Safety: `module` came from the successful LoadLibraryW above.
    unsafe { windows_sys::Win32::Foundation::FreeLibrary(module) };

    assert_eq!(exe, Some(ReplaceProbe::HeldOpen), "running exe");
    assert_eq!(exe_again, exe);
    assert_eq!(dll, Some(ReplaceProbe::HeldOpen), "loaded dll");
    assert_eq!(idle, Some(ReplaceProbe::Free), "a copy that is not running");
    assert_eq!(plain, Some(ReplaceProbe::Free));
    assert!(delete_exe.is_err(), "the running image was deleted");
    assert!(root_path.join("p.exe").exists());
    // Once the DLL is unloaded the probe says so.
    assert_eq!(
        rooted.probe_replace("v.dll").unwrap(),
        Some(ReplaceProbe::Free),
        "unloaded dll"
    );
}

/// The write probe is conservative, and this pins how: a holder that shares
/// read and delete but NOT write could be replaced under on POSIX, but is
/// reported held, because a mapped image answers the same way and the two
/// cannot be told apart from outside. A refusal costs "close that program";
/// a miss costs a restore stopped part way (HAZARDS W2).
#[test]
fn a_holder_that_shares_delete_but_not_write_is_reported_held_by_design() {
    use checkpoint_fs::ReplaceProbe;
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = TempDir::new("win-probe-share-no-write");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("f.txt"), "bytes").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1 | 4) // read and delete, not write
        .open(root_path.join("f.txt"))
        .unwrap();
    assert_eq!(
        rooted.probe_replace("f.txt").unwrap(),
        Some(ReplaceProbe::HeldOpen)
    );
    drop(holder);
    // The other way round (read and write shared, delete not) is held too:
    // the DELETE open is what says so, and the write probe must not hide it.
    let other = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1 | 2)
        .open(root_path.join("f.txt"))
        .unwrap();
    assert_eq!(
        rooted.probe_replace("f.txt").unwrap(),
        Some(ReplaceProbe::HeldOpen)
    );
    drop(other);
    assert_eq!(
        rooted.probe_replace("f.txt").unwrap(),
        Some(ReplaceProbe::Free)
    );
    assert_eq!(
        std::fs::read_to_string(root_path.join("f.txt")).unwrap(),
        "bytes"
    );
}

/// PR #3 review 3, item 5. The probe asks for WRITE access as well as DELETE
/// (that is how it finds a mapped image), so a permission that denies this
/// account write access to the file (`icacls /deny user:(WD,AD)`) is reported
/// `Denied`, although a replace needs only DELETE access and the old probe,
/// which asked for DELETE alone, called such a file free. Refusing up front is
/// the safe side and is documented as such (docs/CLI.md; HAZARDS W2). The
/// replace itself is shown to work under the same ACL, so the test states
/// exactly how much stricter the probe is than the OS.
#[test]
fn a_deny_write_acl_is_reported_denied_though_a_replace_would_succeed() {
    use checkpoint_fs::ReplaceProbe;
    let tmp = TempDir::new("win-probe-deny-write");
    let root_path = tmp.path().join("root");
    std::fs::create_dir_all(&root_path).unwrap();
    std::fs::write(root_path.join("doc.txt"), "old").unwrap();
    std::fs::write(root_path.join("other.txt"), "other").unwrap();
    let rooted = WinRootedDir::open(&root_path).unwrap();
    assert_eq!(
        rooted.probe_replace("doc.txt").unwrap(),
        Some(ReplaceProbe::Free)
    );

    let user = std::env::var("USERNAME").expect("USERNAME");
    let deny = |file: &str, grant: &str| {
        let out = std::process::Command::new("icacls")
            .arg(root_path.join(file))
            .args([grant, &format!("{user}:(WD,AD)")])
            .output()
            .expect("run icacls");
        assert!(
            out.status.success(),
            "icacls: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    deny("doc.txt", "/deny");
    deny("other.txt", "/deny");

    let probe = rooted.probe_replace("doc.txt");
    // The deny ACE is on the file: reading it is still allowed, and a replace
    // (a rename over it, which needs DELETE access) works.
    assert_eq!(
        std::fs::read_to_string(root_path.join("doc.txt")).unwrap(),
        "old"
    );
    let replaced = std::fs::rename(root_path.join("other.txt"), root_path.join("doc.txt"));
    assert_eq!(probe.unwrap(), Some(ReplaceProbe::Denied));
    replaced.expect("the OS replaces a file whose ACL denies write");
    assert_eq!(
        std::fs::read_to_string(root_path.join("doc.txt")).unwrap(),
        "other"
    );
}
