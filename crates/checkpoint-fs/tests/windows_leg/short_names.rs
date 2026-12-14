//! HAZARDS W26: the no-crossing check decides by identity and compares the
//! name only as NTFS resolves it. NTFS opens an entry by its 8.3 alias
//! (`RUNNER~1` for `runneradmin`, the CI runner's TEMP) and in any letter
//! case, while the entry's own link lists only its long name; a check that
//! compared the raw name refused all of them as bind links. Every spelling below must open the same entry, through every
//! open the backend makes: a component of a rooted path, a child root, a
//! root path, and a walk from the drive root one component at a time (what
//! the store's bootstrap does with its parent path).
//!
//! A volume that made no 8.3 name gets one from `fsutil file setshortname`
//! (elevated; the CI runner is). Where neither is possible the test prints
//! SKIP-LOUD, which the CI log check refuses.

use std::path::{Component, Path, PathBuf};
use std::process::Command;

use super::{ByteBudget, EntryKind, PublishOptions, TempDir, WinRootedDir};

/// `cmd`'s `for` expands `%~s` through `GetShortPathNameW`.
fn short_form(path: &Path, modifier: &str) -> String {
    use std::os::windows::process::CommandExt;
    let out = Command::new("cmd")
        .raw_arg(format!(
            "/d /c for %I in (\"{}\") do @echo %~{modifier}I",
            path.display()
        ))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// The 8.3 alias of `path`'s last component, given one (`wanted`) when the
/// volume made none. `None`, said LOUDLY, if it cannot have one.
pub(super) fn short_name(path: &Path, wanted: &str) -> Option<String> {
    let long = path.file_name().unwrap().to_string_lossy().into_owned();
    let current = short_form(path, "snx");
    if !current.eq_ignore_ascii_case(&long) {
        return Some(current);
    }
    let set = Command::new("fsutil")
        .args(["file", "setshortname"])
        .arg(path)
        .arg(wanted)
        .output()
        .unwrap();
    let current = short_form(path, "snx");
    if set.status.success() && !current.eq_ignore_ascii_case(&long) {
        return Some(current);
    }
    eprintln!(
        "SKIP-LOUD: {} has no 8.3 name and `fsutil file setshortname` failed ({}); the \
         short-name legs did not run",
        path.display(),
        String::from_utf8_lossy(&set.stdout).trim()
    );
    None
}

fn read(rooted: &WinRootedDir, rel: &str) -> Vec<u8> {
    rooted
        .read_file_bounded(rel, ByteBudget::FILES_CONTENT)
        .unwrap_or_else(|e| panic!("{rel}: {} {}", e.code, e.message))
        .unwrap()
}

#[test]
fn an_entry_opened_by_its_short_name_or_another_case_is_the_directorys_own() {
    let tmp = TempDir::new("short-names");
    let long_dir = tmp.path().join("a long directory name");
    let long_file = long_dir.join("a long file name.txt");
    std::fs::create_dir(&long_dir).unwrap();
    std::fs::write(&long_file, b"long").unwrap();
    let Some(dir) = short_name(&long_dir, "ALONGD~1") else {
        return;
    };
    let Some(file) = short_name(&long_file, "ALONGF~1.TXT") else {
        return;
    };
    assert_ne!(dir, "a long directory name");

    // Components spelled by alias and in another case.
    let rooted = WinRootedDir::open(tmp.path()).unwrap();
    for rel in [
        format!("{dir}/{file}"),
        format!("{dir}/a long file name.txt"),
        "A LONG DIRECTORY NAME/A Long File Name.TXT".to_string(),
    ] {
        assert_eq!(read(&rooted, &rel), b"long", "{rel}");
    }
    let meta = rooted.metadata(&dir).unwrap().unwrap();
    assert_eq!(meta.kind, EntryKind::Dir);
    assert_eq!(rooted.read_dir(&dir).unwrap().unwrap().len(), 1);
    let child = rooted.open_child_root(&dir).unwrap();
    assert_eq!(read(&child, &file), b"long");

    // Writes and removals through the alias land on the long name.
    rooted
        .durable_write(&format!("{dir}/new.txt"), b"new", PublishOptions::DURABLE)
        .unwrap();
    assert_eq!(std::fs::read(long_dir.join("new.txt")).unwrap(), b"new");
    rooted.remove_entry(&format!("{dir}/new.txt")).unwrap();
    assert!(!long_dir.join("new.txt").exists());

    // The root itself, by alias, in another case, and verbatim.
    let upper =
        PathBuf::from(tmp.path().to_string_lossy().to_uppercase()).join("A LONG DIRECTORY NAME");
    let verbatim = PathBuf::from(format!(
        r"\\?\{}",
        std::fs::canonicalize(&long_dir)
            .unwrap()
            .to_string_lossy()
            .trim_start_matches(r"\\?\")
    ));
    for root in [tmp.path().join(&dir), upper, verbatim, long_dir.clone()] {
        let opened = WinRootedDir::open(&root)
            .unwrap_or_else(|e| panic!("{}: {} {}", root.display(), e.code, e.message));
        assert_eq!(
            read(&opened, "a long file name.txt"),
            b"long",
            "{}",
            root.display()
        );
    }

    // From the drive root down, one component at a time, every component
    // spelled as `GetShortPathNameW` gives it (on the CI runner that includes
    // `RUNNER~1` above TEMP).
    let short_path = PathBuf::from(short_form(&long_dir, "s"));
    let mut components = short_path.components();
    let prefix = match components.next() {
        Some(Component::Prefix(prefix)) => prefix.as_os_str().to_string_lossy().into_owned(),
        other => panic!("no drive in {}: {other:?}", short_path.display()),
    };
    let mut walked = WinRootedDir::open(Path::new(&format!("{prefix}\\"))).unwrap();
    for component in components {
        let Component::Normal(name) = component else {
            continue;
        };
        let name = name.to_string_lossy();
        walked = walked.open_child_root(&name).unwrap_or_else(|e| {
            panic!(
                "{name} of {}: {} {}",
                short_path.display(),
                e.code,
                e.message
            )
        });
    }
    assert_eq!(read(&walked, &file), b"long");
}
