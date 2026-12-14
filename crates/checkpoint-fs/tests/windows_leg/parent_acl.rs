//! HAZARDS W28: `ws new` refuses a parent directory in which someone other
//! than this user, the administrators or the system may delete or rename
//! entries (`checkpoint_fs::windows_directory_shared_with`), the Windows form
//! of "world-writable without the sticky bit". Real ACLs, set with `icacls`.

use super::TempDir;

fn grant(dir: &std::path::Path, ace: &str) {
    let out = std::process::Command::new("icacls")
        .arg(dir)
        .args(["/grant", ace])
        .output()
        .unwrap();
    assert!(out.status.success(), "icacls {ace}: {out:?}");
}

fn shared(dir: &std::path::Path) -> Option<String> {
    checkpoint_fs::windows_directory_shared_with(dir).unwrap()
}

#[test]
fn a_private_directory_is_not_shared_and_a_grant_of_delete_child_or_acl_rights_is() {
    let tmp = TempDir::new("parent-acl");
    let make = |name: &str| {
        let dir = tmp.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        dir
    };
    // The user's own temp directory (where every test project lives).
    assert_eq!(shared(tmp.path()), None);

    // Rights over the directory itself that let another principal rename
    // or delete its entries, or give itself that right.
    for (name, ace, who) in [
        ("delete-child", "*S-1-1-0:(DC)", "Everyone"),
        // Inherit-only: not the directory's own, but the new tree's.
        ("inherit-only", "*S-1-1-0:(OI)(CI)(IO)(F)", "Everyone"),
        ("full", "*S-1-5-32-545:(F)", "Users"),
        ("write-dac", "*S-1-5-11:(WDAC)", "Authenticated Users"),
        ("write-owner", "*S-1-5-11:(WO)", "Authenticated Users"),
    ] {
        let dir = make(name);
        grant(&dir, ace);
        let how = shared(&dir).unwrap_or_else(|| panic!("{ace} must be shared"));
        assert!(how.contains(who), "{ace}: {how}");
    }

    // Not shared: full control inherited by CREATOR OWNER (on every
    // profile; it becomes the creator), and Modify, which gives DELETE on
    // the new entries but not FILE_DELETE_CHILD on the directory: the
    // default for folders at the root of a drive (documented in W28).
    for (name, ace) in [
        ("creator-owner", "*S-1-3-0:(OI)(CI)(IO)(F)"),
        ("modify", "*S-1-5-11:(OI)(CI)(M)"),
        ("read", "*S-1-1-0:(RX)"),
    ] {
        let dir = make(name);
        grant(&dir, ace);
        assert_eq!(shared(&dir), None, "{ace}");
    }
}
