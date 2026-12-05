use std::process::Command;

use super::*;

struct Mount(PathBuf);

impl Drop for Mount {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(&self.0)
            .output();
    }
}

fn image(args: &[&str]) {
    let output = Command::new("hdiutil").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "hdiutil {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn exfat_fallback_reuses_the_sibling_cache_during_writes() {
    let scratch = scratch();
    let disk = scratch.0.join("exfat.dmg");
    let mount = scratch.0.join("volume");
    fs::create_dir(&mount).unwrap();
    image(&[
        "create",
        "-size",
        "64m",
        "-layout",
        "NONE",
        "-fs",
        "ExFAT",
        "-volname",
        "CKPTCACHE",
        disk.to_str().unwrap(),
    ]);
    image(&[
        "attach",
        "-nobrowse",
        "-mountpoint",
        mount.to_str().unwrap(),
        disk.to_str().unwrap(),
    ]);
    let mount = Mount(mount);
    let tree = mount.0.join("target");
    let wide = tree.join("wide");
    fs::create_dir_all(&wide).unwrap();
    assert!(PlatformRootedDir::open(&tree)
        .unwrap()
        .apfs_name_policy()
        .is_none());
    let authority = authority(&tree);
    assert_eq!(authority.apfs_names(), Some(ApfsNamePolicy::CONSERVATIVE));
    assert!(authority.name_semantics().ntfs_names);

    let count = 200;
    let scans = restore_counting_scans(
        &scratch,
        &tree,
        (0..count).map(|index| format!("wide/new-{index:04}")),
        Vec::new(),
        Vec::new(),
        false,
    );
    assert_eq!(fs::read_dir(&wide).unwrap().count(), count);
    assert!(
        (2..=4).contains(&scans),
        "expected at most four full scans, got {scans}"
    );
}
