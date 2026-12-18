#![cfg(all(test, target_os = "linux"))]

//! Tests at the shared-abstraction level:
//! forbidden-identity enforcement in the effect own walk, and
//! genuinely incremental bounded enumeration.

use super::*;
use crate::StdRootedDir;
use std::path::PathBuf;
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(std::env::temp_dir()).unwrap();
        let path = std::env::temp_dir().join(format!(
            "ckpt-fs-rooted-test-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// A directory standing in for "the source store": real bytes that must
/// never be touched through the output authority.
fn victim_dir(parent: &Path, name: &str) -> PathBuf {
    let dir = parent.join(name);
    std::fs::create_dir_all(dir.join("objects")).unwrap();
    std::fs::write(dir.join("objects/blob"), b"source bytes").unwrap();
    dir
}

#[test]
fn forbidden_identity_refuses_every_effect_by_inode_after_a_rename() {
    let base = TempDir::new("forbidden");
    let out_path = base.path().join("out");
    std::fs::create_dir(&out_path).unwrap();
    // The "store" starts OUTSIDE the output root.
    let store_path = victim_dir(base.path(), "store");
    let store_id = StdRootedDir::open(&store_path).unwrap().identity();

    let mut out = StdRootedDir::open(&out_path).unwrap();
    out.forbid_identity(store_id);

    // Mid-operation, the store is RENAMED beneath the output root at a
    // name a pending effect is about to use. No name-derived state can
    // know this; the walk must catch the INODE.
    let moved = out_path.join("victim");
    std::fs::rename(&store_path, &moved).unwrap();

    // File effect: durable_write funnels through ensure_dir_all + walk.
    let err = out
        .durable_write("victim/pwned.txt", b"x", PublishOptions::ATOMIC_ONLY)
        .unwrap_err();
    assert_eq!(err.code, "fs/forbidden-identity", "{err}");
    // Link effect: create_symlink funnels through walk_parent.
    let err = out.create_symlink("victim/link", "target").unwrap_err();
    assert_eq!(err.code, "fs/forbidden-identity", "{err}");
    // Directory creation: ensure_dir_all checks each opened component.
    let err = out.ensure_dir_all("victim/sub").unwrap_err();
    assert_eq!(err.code, "fs/forbidden-identity", "{err}");
    // Mode effect: chmod funnels through walk_parent.
    let err = out.chmod("victim/objects/blob", 0o644).unwrap_err();
    assert_eq!(err.code, "fs/forbidden-identity", "{err}");
    // Metadata/read walks refuse too.
    let err = out.metadata("victim/objects/blob").unwrap_err();
    assert_eq!(err.code, "fs/forbidden-identity", "{err}");

    // The store's bytes are untouched, and ordinary paths still work.
    assert_eq!(
        std::fs::read(moved.join("objects/blob")).unwrap(),
        b"source bytes"
    );
    out.durable_write("good/file.txt", b"ok", PublishOptions::ATOMIC_ONLY)
        .unwrap();
    assert_eq!(
        std::fs::read(out_path.join("good/file.txt")).unwrap(),
        b"ok"
    );
}

#[test]
fn forbidden_identity_catches_a_deeper_component_not_just_the_first() {
    // The forbidden inode sits two components deep: the walk must check
    // EVERY opened directory handle, not only the first.
    let base = TempDir::new("forbidden-deep");
    let out_path = base.path().join("out");
    std::fs::create_dir_all(out_path.join("a")).unwrap();
    let store_path = victim_dir(base.path(), "store");
    let store_id = StdRootedDir::open(&store_path).unwrap().identity();
    std::fs::rename(&store_path, out_path.join("a/b")).unwrap();

    let mut out = StdRootedDir::open(&out_path).unwrap();
    out.forbid_identity(store_id);
    let err = out
        .durable_write("a/b/pwned.txt", b"x", PublishOptions::ATOMIC_ONLY)
        .unwrap_err();
    assert_eq!(err.code, "fs/forbidden-identity", "{err}");
}

#[test]
fn bounded_enumeration_stops_reading_at_the_limit() {
    let base = TempDir::new("incremental");
    let dir = base.path().join("wide");
    std::fs::create_dir(&dir).unwrap();
    const TOTAL: u64 = 100;
    const LIMIT: u64 = 10;
    for index in 0..TOTAL {
        std::fs::write(dir.join(format!("f{index:03}")), b"x").unwrap();
    }
    let root = StdRootedDir::open(base.path()).unwrap();
    let budget = ByteBudget::custom("dir-entries", LIMIT);
    let before =
        crate::backend::std_impl::ENTRIES_LIMITED_READ.load(std::sync::atomic::Ordering::Relaxed);
    let err = root.read_dir_bounded("wide", budget).unwrap_err();
    let after =
        crate::backend::std_impl::ENTRIES_LIMITED_READ.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(err.code, "fs/budget-exceeded", "{err}");
    // The incremental walk consumed AT MOST limit + 1 dirents — not the
    // directory's true 100. This is the memory-bound proof: the full
    // listing was never materialized.
    assert!(
        after - before <= LIMIT + 1,
        "read {} dirents for a limit of {LIMIT}",
        after - before
    );
    // At and below the limit, enumeration succeeds.
    let budget = ByteBudget::custom("dir-entries", TOTAL);
    let entries = root.read_dir_bounded("wide", budget).unwrap().unwrap();
    assert_eq!(entries.len() as u64, TOTAL);
}

#[test]
fn write_with_mode_publishes_the_masked_mode_on_the_fresh_inode() {
    use std::os::unix::fs::PermissionsExt;
    let base = TempDir::new("write-with-mode");
    let root = StdRootedDir::open(base.path()).unwrap();
    // Bits outside MODE_MASK (here the 0o120000 file-type vocabulary) are
    // masked inside the fs layer; the published file carries 0o4755.
    root.durable_write_with_mode("a/b.txt", b"moded\n", 0o124755, PublishOptions::ATOMIC_ONLY)
        .unwrap();
    let published = base.path().join("a/b.txt");
    assert_eq!(std::fs::read(&published).unwrap(), b"moded\n");
    assert_eq!(
        std::fs::metadata(&published).unwrap().permissions().mode() & 0o7777,
        0o4755
    );
    // No mode: the file keeps the umask's mode.
    root.durable_write("plain.txt", b"p", PublishOptions::ATOMIC_ONLY)
        .unwrap();
    let plain = std::fs::metadata(base.path().join("plain.txt"))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_ne!(plain, 0o4755, "a modeless write picked up the mode");
}

/// The full publication lifecycle at the primitive level: stage into a
/// nested tmp/, promote across directories into objects/<hh>, dir-synced,
/// nothing left behind.
#[test]
fn staged_publication_round_trips_across_directories() {
    let base = TempDir::new("stage-roundtrip");
    let root = StdRootedDir::open(base.path()).unwrap();
    let staged = root
        .stage_publication("tmp", "blob", b"published bytes", PublishOptions::DURABLE)
        .unwrap();
    assert!(staged.staging_name().ends_with(".tmp"));
    let outcome = staged
        .promote("objects/2c", "deadbeef", PublishOptions::DURABLE)
        .unwrap();
    assert!(outcome.dir_synced);
    assert_eq!(
        std::fs::read(base.path().join("objects/2c/deadbeef")).unwrap(),
        b"published bytes"
    );
    let tmp_leftovers: Vec<_> = std::fs::read_dir(base.path().join("tmp"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(tmp_leftovers.is_empty(), "{tmp_leftovers:?}");
}

/// Root swapped BETWEEN staging and promotion: the promotion refuses
/// typed and the already-staged file is still swept THROUGH AUTHORITY
/// (the pinned tmp handle of the ORIGINAL tree), leaving tmp/ empty.
#[test]
fn root_swapped_after_staging_refuses_promotion_and_sweeps() {
    let base = TempDir::new("stage-root-swap");
    let root_path = base.path().join("store");
    std::fs::create_dir(&root_path).unwrap();
    let root = StdRootedDir::open(&root_path).unwrap();

    let staged = root
        .stage_publication("tmp", "blob", b"in flight", PublishOptions::DURABLE)
        .unwrap();

    // Swap the root name for a fresh directory after staging.
    let moved = base.path().join("store-old");
    std::fs::rename(&root_path, &moved).unwrap();
    std::fs::create_dir(&root_path).unwrap();

    let err = staged
        .promote("objects/2c", "deadbeef", PublishOptions::DURABLE)
        .unwrap_err();
    assert_eq!(err.code, "fs/root-identity-changed", "{err}");

    // Swept THROUGH AUTHORITY: the DETACHED original tree's tmp/ is
    // empty even though its name no longer resolves there.
    let leftovers: Vec<_> = std::fs::read_dir(moved.join("tmp"))
        .expect("original tree's tmp exists")
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    // The replacement tree never saw anything either.
    assert!(!root_path.join("tmp").exists());
    assert!(!root_path.join("objects").exists());
}

/// An explicit [`StagedPublication::discard`] unlinks through authority.
#[test]
fn discard_sweeps_the_staged_file_through_authority() {
    let base = TempDir::new("stage-discard");
    let root = StdRootedDir::open(base.path()).unwrap();
    let staged = root
        .stage_publication("tmp", "blob", b"doomed", PublishOptions::DURABLE)
        .unwrap();
    staged.discard();
    let leftovers: Vec<_> = std::fs::read_dir(base.path().join("tmp"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// Dropping an unconsumed holder on an error path sweeps too (the
/// panic/`?`-safety guarantee), including when tmp/ was renamed mid-flight:
/// the sweep follows the PINNED inode, not the name.
#[test]
fn drop_on_error_path_sweeps_even_when_tmp_was_renamed() {
    let base = TempDir::new("stage-drop-rename");
    let root_path = base.path().join("store");
    std::fs::create_dir(&root_path).unwrap();
    let root = StdRootedDir::open(&root_path).unwrap();
    {
        let _staged = root
            .stage_publication("tmp", "blob", b"abandoned", PublishOptions::DURABLE)
            .unwrap();
        // Adversary renames tmp/ aside mid-flight; the holder keeps the
        // pinned handle.
        std::fs::rename(root_path.join("tmp"), root_path.join("tmp-moved")).unwrap();
    }
    let leftovers: Vec<_> = std::fs::read_dir(root_path.join("tmp-moved"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(
        leftovers.is_empty(),
        "sweep followed the pinned inode: {leftovers:?}"
    );
}

/// A destination parent swapped for a symlink before promotion refuses
/// typed at the child-root walk — the promotion never follows it.
#[cfg(target_os = "linux")]
#[test]
fn promotion_refuses_a_symlinked_destination_parent() {
    use std::os::unix::fs::symlink;

    let base = TempDir::new("stage-shard-link");
    let root = StdRootedDir::open(base.path()).unwrap();
    std::fs::create_dir(base.path().join("objects")).unwrap();
    let decoy = base.path().join("decoy");
    std::fs::create_dir(&decoy).unwrap();
    symlink(&decoy, base.path().join("objects/2c")).unwrap();

    let staged = root
        .stage_publication("tmp", "blob", b"never lands", PublishOptions::DURABLE)
        .unwrap();
    let err = staged
        .promote("objects/2c", "deadbeef", PublishOptions::DURABLE)
        .unwrap_err();
    assert_eq!(err.code, "fs/type-mismatch", "{err}");
    assert!(std::fs::read_dir(&decoy).unwrap().next().is_none());
    // And the refused staging file was swept.
    let leftovers: Vec<_> = std::fs::read_dir(base.path().join("tmp"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn rename_noreplace_moves_a_directory_and_never_replaces() {
    let base = TempDir::new("rename-noreplace");
    std::fs::create_dir_all(base.path().join("tree/inner")).unwrap();
    std::fs::write(base.path().join("tree/inner/file"), b"payload").unwrap();
    std::fs::create_dir(base.path().join("trash")).unwrap();
    std::fs::create_dir(base.path().join("occupied")).unwrap();
    let root = StdRootedDir::open(base.path()).unwrap();

    // Into a sibling directory, as one handle-relative rename.
    root.rename_noreplace("tree", "trash/op-1").unwrap();
    assert!(!base.path().join("tree").exists());
    assert_eq!(
        std::fs::read(base.path().join("trash/op-1/inner/file")).unwrap(),
        b"payload"
    );

    // An occupied destination is refused, and nothing moves.
    let err = root.rename_noreplace("trash/op-1", "occupied").unwrap_err();
    assert!(err.message.contains("rename"), "{err:?}");
    assert!(base.path().join("trash/op-1/inner/file").exists());

    // A missing source is an error, not silent success.
    assert!(root.rename_noreplace("nothing", "trash/op-2").is_err());
}

#[test]
fn rename_noreplace_moves_a_symlink_as_a_link() {
    let base = TempDir::new("rename-link");
    std::fs::create_dir(base.path().join("real")).unwrap();
    std::fs::write(base.path().join("real/keep"), b"x").unwrap();
    std::os::unix::fs::symlink("real", base.path().join("link")).unwrap();
    let root = StdRootedDir::open(base.path()).unwrap();
    root.rename_noreplace("link", "moved").unwrap();
    assert!(std::fs::symlink_metadata(base.path().join("moved"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(base.path().join("real/keep").exists(), "target untouched");
}

// ---- refusing to cross a mount ---------------------------------------

#[test]
fn no_xdev_open_enters_an_ordinary_directory_and_refuses_a_symlink() {
    let base = TempDir::new("noxdev-plain");
    std::fs::create_dir_all(base.path().join("real/inner")).unwrap();
    std::os::unix::fs::symlink("real", base.path().join("link")).unwrap();
    let root = StdRootedDir::open(base.path()).unwrap();
    let child = root.open_child_root_no_xdev("real").unwrap();
    assert!(child.read_dir("inner").unwrap().is_some());
    // A symlink is refused as a symlink, never followed (no-follow holds).
    let err = root.open_child_root_no_xdev("link").err().unwrap();
    assert_eq!(err.code, "fs/type-mismatch", "{}", err.message);
    // Absence is the ENOENT-coded error, as `open_child_root` reports it.
    assert!(root.open_child_root_no_xdev("nothing").is_err());
}

#[test]
fn an_ordinary_directory_is_not_a_mount_root() {
    let base = TempDir::new("noxdev-attr");
    std::fs::create_dir(base.path().join("plain")).unwrap();
    let root = StdRootedDir::open(base.path()).unwrap();
    // `None` is "this kernel does not say"; it must never be `Some(true)`.
    assert_ne!(root.child_is_mount_root("plain").unwrap(), Some(true));
}

/// The inner half of the real-mount proof below: it runs in a child process
/// as the invoking user, inside a private mount namespace in which
/// `$CKPT_FS_MNT_OUT` has been bind-mounted onto `$CKPT_FS_MNT_AT`.
#[test]
fn inner_bind_mount_is_refused_by_the_kernel() {
    let (Ok(at), Ok(out)) = (
        std::env::var("CKPT_FS_MNT_AT"),
        std::env::var("CKPT_FS_MNT_OUT"),
    ) else {
        return; // not the child: nothing to do
    };
    let at = PathBuf::from(at);
    let parent = StdRootedDir::open(at.parent().unwrap()).unwrap();
    let name = at.file_name().unwrap().to_str().unwrap();
    // The bind mount is of a directory on the SAME filesystem: the device
    // comparison cannot see it, which is the whole point.
    let plain = parent.open_child_root(name).unwrap();
    let outside = StdRootedDir::open(Path::new(&out)).unwrap();
    assert_eq!(
        plain.identity().device,
        parent.identity().device,
        "the test needs a same-device bind mount"
    );
    assert_eq!(
        plain.identity(),
        outside.identity(),
        "it is the mounted dir"
    );
    // The kernel's own attribute says so where it reports one (Linux 5.8);
    // an older kernel says nothing, which is never "not a mount".
    let attr = parent.child_is_mount_root(name).unwrap();
    assert!(matches!(attr, Some(true) | None), "{attr:?}");
    let path_attr = crate::mounts::path_is_mount_root(&at).unwrap();
    assert!(matches!(path_attr, Some(true) | None), "{path_attr:?}");
    assert_eq!(attr, path_attr, "the handle and path forms agree");
    // ...and the no-cross open refuses with a typed code.
    let err = parent.open_child_root_no_xdev(name).err().unwrap();
    assert_eq!(err.code, "fs/mount-boundary", "{}", err.message);
    // The walk's variant too.
    let handle = parent.walk_root().unwrap();
    let err = parent
        .walk_open_dir_no_xdev(&handle, name, name)
        .err()
        .unwrap();
    assert_eq!(err.code, "fs/mount-boundary", "{}", err.message);
    // Removal by path never runs through the mount: the file behind it is
    // reachable by the ordinary unlink (that is the hazard) and refused by
    // the no-cross-mount one, which leaves it where it is.
    let inside = format!("{name}/precious");
    let err = parent.remove_entry_no_xdev(&inside).err().unwrap();
    assert_eq!(err.code, "fs/mount-boundary", "{}", err.message);
    let err = parent.remove_empty_dir_no_xdev(&inside).err().unwrap();
    assert_eq!(err.code, "fs/mount-boundary", "{}", err.message);
    assert!(Path::new(&out).join("precious").exists());
    // An authority told to refuse mount crossing carries EVERY effect to the
    // same refusal: write (rename-over), link replace, chmod, directory
    // creation. The plain authority would act on the outside directory.
    let mut guarded = parent.try_clone().unwrap();
    guarded.refuse_mount_crossing();
    for refused in [
        guarded
            .durable_write(
                &format!("{name}/new.txt"),
                b"x",
                PublishOptions::ATOMIC_ONLY,
            )
            .err(),
        guarded
            .create_symlink(&format!("{name}/precious"), "elsewhere")
            .err(),
        guarded.chmod(&format!("{name}/precious"), 0o600).err(),
        guarded.ensure_dir_all(&format!("{name}/deeper/er")).err(),
    ] {
        let err = refused.expect("the guarded authority refuses");
        assert_eq!(err.code, "fs/mount-boundary", "{}", err.message);
    }
    // Observation too: opening the directory for a walk is refused, where the
    // plain authority (which does not guard) opens it.
    let handle = guarded.walk_root().unwrap();
    let err = guarded.walk_open_dir(&handle, name, name).err().unwrap();
    assert_eq!(err.code, "fs/mount-boundary", "{}", err.message);
    assert!(parent
        .walk_open_dir(&parent.walk_root().unwrap(), name, name)
        .unwrap()
        .is_some());
    assert!(!Path::new(&out).join("new.txt").exists());
    assert!(!Path::new(&out).join("deeper").exists());
    assert_eq!(
        std::fs::read(Path::new(&out).join("precious")).unwrap(),
        b"not ours"
    );
    // The mount table lists it, with the exact relative path.
    let listed = crate::mounts::nested_mounts(at.parent().unwrap()).unwrap();
    assert_eq!(listed, [name.to_string()]);
    // `$CKPT_FS_MNT_OUT` is also bind-mounted onto its own child `alias`, so
    // `..` of `alias` answers the very same directory. The ancestry walk
    // steps over that fixed point instead of taking it for `/`, and still
    // names everything above.
    let alias = StdRootedDir::open(&Path::new(&out).join("alias")).unwrap();
    assert_eq!(
        alias.identity(),
        outside.identity(),
        "the alias mount is there"
    );
    let ancestors = alias.ancestor_identities().unwrap().unwrap();
    let above = StdRootedDir::open(Path::new(&out).parent().unwrap())
        .unwrap()
        .identity();
    assert!(ancestors.contains(&above), "{ancestors:?}");
    assert_eq!(
        ancestors.last(),
        Some(&StdRootedDir::open(Path::new("/")).unwrap().identity())
    );
    assert_eq!(alias.has_ancestor(above).unwrap(), Some(true));
    // `/` itself is bound at `rootalias` and again at `rootalias/tmp`: from
    // the inner one, `/`'s identity comes up twice before the real root, in
    // other mounts. The walk tells them apart by mount and goes on.
    let twice = StdRootedDir::open(&Path::new(&out).join("rootalias/tmp")).unwrap();
    assert_eq!(
        twice.identity(),
        StdRootedDir::open(Path::new("/")).unwrap().identity(),
        "the double root alias is there"
    );
    assert_eq!(twice.has_ancestor(outside.identity()).unwrap(), Some(true));
}

#[test]
fn a_real_same_device_bind_mount_is_found_by_every_layer_but_the_device() {
    use std::process::Command;
    let sudo = Command::new("sudo")
        .args(["-n", "true"])
        .output()
        .is_ok_and(|out| out.status.success());
    if !sudo {
        println!("SKIPPED (needs passwordless sudo): a_real_same_device_bind_mount");
        eprintln!("SKIPPED (needs passwordless sudo): a_real_same_device_bind_mount");
        return;
    }
    let base = TempDir::new("noxdev-real");
    let out = base.path().join("outside");
    let at = base.path().join("tree/mnt");
    std::fs::create_dir_all(out.join("alias")).unwrap();
    std::fs::create_dir_all(out.join("rootalias")).unwrap();
    std::fs::create_dir_all(&at).unwrap();
    std::fs::write(out.join("precious"), b"not ours").unwrap();
    let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap();
    let exe = std::env::current_exe().unwrap();
    let script = format!(
        "mount --bind '{}' '{}' && mount --bind '{}' '{}/alias' && \
         mount --bind / '{}/rootalias' && mount --bind / '{}/rootalias/tmp' && \
         exec sudo -n -u '{}' env CKPT_FS_MNT_AT='{}' CKPT_FS_MNT_OUT='{}' '{}' --exact \
         rooted::tests::inner_bind_mount_is_refused_by_the_kernel --nocapture",
        out.display(),
        at.display(),
        out.display(),
        out.display(),
        out.display(),
        out.display(),
        user.trim(),
        at.display(),
        out.display(),
        exe.display()
    );
    // A PRIVATE mount namespace: the mount dies with the child, never
    // reaching the host.
    let run = Command::new("sudo")
        .args([
            "-n",
            "unshare",
            "--mount",
            "--propagation",
            "private",
            "/bin/sh",
            "-c",
            &script,
        ])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(run.status.success(), "{text}");
    assert!(
        text.contains("1 passed"),
        "the inner test did not run:\n{text}"
    );
    assert_eq!(std::fs::read(out.join("precious")).unwrap(), b"not ours");
}

#[test]
fn exclusive_child_root_refuses_every_occupied_name() {
    let dir = TempDir::new("exclusive-child");
    let root = StdRootedDir::open(dir.path()).unwrap();
    let child = root.create_child_root_exclusive("new").unwrap();
    assert_eq!(child.root_entries().unwrap().len(), 0);
    assert_eq!(
        root.create_child_root_exclusive("new").err().unwrap().code,
        "EEXIST"
    );
    std::fs::write(dir.path().join("file"), b"sentinel").unwrap();
    std::os::unix::fs::symlink("new", dir.path().join("link")).unwrap();
    for name in ["file", "link"] {
        assert_eq!(
            root.create_child_root_exclusive(name).err().unwrap().code,
            "EEXIST"
        );
    }
    assert_eq!(std::fs::read(dir.path().join("file")).unwrap(), b"sentinel");
    assert!(root.create_child_root_exclusive("a/b").is_err());
    assert!(!dir.path().join("a").exists());
}

#[test]
fn no_replace_publication_preserves_existing_files_links_and_directories() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("write-no-replace");
    let root = StdRootedDir::open(dir.path()).unwrap();
    root.durable_write_noreplace(
        "nested/new",
        b"first",
        Some(0o4755),
        PublishOptions::ATOMIC_ONLY,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("nested/new")).unwrap(),
        b"first"
    );
    assert_eq!(
        std::fs::metadata(dir.path().join("nested/new"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o4755
    );
    std::fs::write(dir.path().join("sentinel"), b"keep").unwrap();
    std::fs::hard_link(dir.path().join("sentinel"), dir.path().join("hardlink")).unwrap();
    std::os::unix::fs::symlink("sentinel", dir.path().join("link")).unwrap();
    std::fs::create_dir(dir.path().join("directory")).unwrap();
    for name in ["nested/new", "sentinel", "hardlink", "link", "directory"] {
        let err = root
            .durable_write_noreplace(name, b"replace", Some(0o600), PublishOptions::ATOMIC_ONLY)
            .unwrap_err();
        assert_eq!(err.code, "EEXIST", "{name}: {err}");
    }
    assert_eq!(
        std::fs::read(dir.path().join("nested/new")).unwrap(),
        b"first"
    );
    assert_eq!(std::fs::read(dir.path().join("sentinel")).unwrap(), b"keep");
    assert_eq!(
        std::fs::read_link(dir.path().join("link")).unwrap(),
        Path::new("sentinel")
    );
    assert!(dir.path().join("directory").is_dir());
    assert_eq!(
        root.root_entries().unwrap().len(),
        5,
        "failed staging must be swept"
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("nested"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn no_replace_symlink_preserves_every_occupied_destination() {
    let dir = TempDir::new("symlink-no-replace");
    let root = StdRootedDir::open(dir.path()).unwrap();
    std::fs::write(dir.path().join("file"), b"sentinel").unwrap();
    std::fs::create_dir(dir.path().join("directory")).unwrap();
    std::os::unix::fs::symlink("file", dir.path().join("link")).unwrap();
    for name in ["file", "directory", "link"] {
        let err = root
            .create_symlink_noreplace(name, "new-target")
            .unwrap_err();
        assert_eq!(err.code, "EEXIST", "{name}: {err}");
    }
    assert_eq!(std::fs::read(dir.path().join("file")).unwrap(), b"sentinel");
    assert_eq!(
        std::fs::read_link(dir.path().join("link")).unwrap(),
        Path::new("file")
    );
    assert!(dir.path().join("directory").is_dir());
    root.create_symlink_noreplace("new", "../opaque-target")
        .unwrap();
    assert_eq!(
        std::fs::read_link(dir.path().join("new")).unwrap(),
        Path::new("../opaque-target")
    );
}

/// `read_dir_whole` takes the listing in one `getdents` call, growing the
/// buffer when the first does not reach the end, and lists what `read_dir`
/// lists: a small directory, one past the first 32 KiB buffer, and one past
/// the largest buffer (no snapshot, `read_dir`'s listing).
#[test]
fn a_whole_listing_is_one_call_and_lists_what_read_dir_lists() {
    let base = TempDir::new("whole");
    let root = StdRootedDir::open(base.path()).unwrap();
    let sorted = |entries: Vec<crate::DirEntryInfo>| {
        let mut names: Vec<_> = entries.into_iter().map(|e| e.name).collect();
        names.sort();
        names
    };
    // 200-byte names: 224 bytes a dirent, so 300 pass 32 KiB and 5000
    // pass 1 MiB.
    for (dir, count, whole) in [
        ("small", 3, true),
        ("wide", 300, true),
        ("huge", 5000, false),
    ] {
        std::fs::create_dir(base.path().join(dir)).unwrap();
        for index in 0..count {
            let name = format!("{index:0>200}");
            std::fs::write(base.path().join(dir).join(name), b"x").unwrap();
        }
        let (entries, got_whole) = root.read_dir_whole(dir).unwrap().unwrap();
        assert_eq!(got_whole, whole, "{dir}");
        assert_eq!(entries.len(), count, "{dir}");
        assert_eq!(
            sorted(entries),
            sorted(root.read_dir(dir).unwrap().unwrap()),
            "{dir}"
        );
    }
    assert!(root.read_dir_whole("absent").unwrap().is_none());
}

#[test]
fn durable_write_and_promote_sync_only_newly_created_parents() {
    use crate::backend::{self, DirEntryInfo, DirHandle, EntryMeta};
    use std::cell::{Cell, RefCell};
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::path::PathBuf;

    thread_local! {
        static SYNCED: RefCell<Vec<HandleIdentity>> = const { RefCell::new(Vec::new()) };
        static FAIL_NEXT_RENAME: Cell<bool> = const { Cell::new(false) };
        static FAIL_SYNC_ID: Cell<Option<HandleIdentity>> = const { Cell::new(None) };
    }

    struct RecordingSyncDir(backend::std_impl::StdDir);

    impl DirHandle for RecordingSyncDir {
        fn open_root(path: &Path) -> io::Result<Self> {
            backend::std_impl::StdDir::open_root(path).map(RecordingSyncDir)
        }
        fn open_subdir(&self, name: &OsStr) -> io::Result<Self> {
            self.0.open_subdir(name).map(RecordingSyncDir)
        }
        fn open_subdir_no_xdev(&self, name: &OsStr) -> io::Result<Self> {
            self.0.open_subdir_no_xdev(name).map(RecordingSyncDir)
        }
        fn open_file(&self, name: &OsStr) -> io::Result<File> {
            self.0.open_file(name)
        }
        fn symlink_metadata(&self, name: &OsStr) -> io::Result<EntryMeta> {
            self.0.symlink_metadata(name)
        }
        fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
            self.0.read_link(name)
        }
        fn entries(&self) -> io::Result<Vec<DirEntryInfo>> {
            self.0.entries()
        }
        fn create_dir(&self, name: &OsStr) -> io::Result<()> {
            self.0.create_dir(name)
        }
        fn create_staging(&self, name: &OsStr) -> io::Result<File> {
            self.0.create_staging(name)
        }
        fn rename(&self, from: &OsStr, dest_dir: &Self, to: &OsStr) -> io::Result<()> {
            if FAIL_NEXT_RENAME.with(|flag| flag.replace(false)) {
                return Err(io::Error::from_raw_os_error(28)); // ENOSPC
            }
            self.0.rename(from, &dest_dir.0, to)
        }
        fn remove_file(&self, name: &OsStr) -> io::Result<()> {
            self.0.remove_file(name)
        }
        fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
            self.0.remove_dir(name)
        }
        fn create_symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
            self.0.create_symlink(target, name)
        }
        fn chmod(&self, name: &OsStr, mode: u32) -> io::Result<()> {
            self.0.chmod(name, mode)
        }
        fn sync_dir(&self) -> io::Result<bool> {
            let id = self.0.identity()?;
            SYNCED.with(|log| log.borrow_mut().push(id));
            if FAIL_SYNC_ID.with(|target| target.get() == Some(id)) {
                return Err(io::Error::from_raw_os_error(5)); // EIO
            }
            self.0.sync_dir()
        }
        fn identity(&self) -> io::Result<HandleIdentity> {
            self.0.identity()
        }
    }

    let take_synced = || SYNCED.with(|log| std::mem::take(&mut *log.borrow_mut()));
    let id_of = |path: &Path| StdRootedDir::open(path).unwrap().identity();

    let base = TempDir::new("created-parents-sync");
    let root = RootedDir::<RecordingSyncDir>::open(base.path()).unwrap();
    let root_id = root.identity();

    // 1. durable_write creating two nested directories syncs each parent at mkdir, then dest.
    let _ = take_synced();
    assert!(
        root.durable_write("a/b/first.txt", b"one", PublishOptions::DURABLE)
            .unwrap()
            .dir_synced
    );
    let a_id = id_of(&base.path().join("a"));
    let ab_id = id_of(&base.path().join("a/b"));
    assert_eq!(take_synced(), vec![root_id, a_id, ab_id]);

    // 2. Writing again into the existing directory syncs only that directory.
    assert!(
        root.durable_write("a/b/second.txt", b"two", PublishOptions::DURABLE)
            .unwrap()
            .dir_synced
    );
    assert_eq!(take_synced(), vec![ab_id]);

    // 3. Creating one new child under existing `a/` syncs `a/` at mkdir, then `a/c` (not root).
    assert!(
        root.durable_write("a/c/third.txt", b"three", PublishOptions::DURABLE)
            .unwrap()
            .dir_synced
    );
    let ac_id = id_of(&base.path().join("a/c"));
    assert_eq!(take_synced(), vec![a_id, ac_id]);

    // 4. ATOMIC_ONLY skips all directory fsyncs even when creating directories.
    assert!(
        !root
            .durable_write("a/d/atomic.txt", b"four", PublishOptions::ATOMIC_ONLY)
            .unwrap()
            .dir_synced
    );
    assert!(take_synced().is_empty());

    // 5. promote into a new shard under existing `objects/` syncs `objects/` at mkdir, then shard and `tmp/`.
    std::fs::create_dir_all(base.path().join("objects")).unwrap();
    std::fs::create_dir_all(base.path().join("tmp")).unwrap();
    let objects_id = id_of(&base.path().join("objects"));
    let tmp_id = id_of(&base.path().join("tmp"));

    let staged = root
        .stage_publication("tmp", "blob", b"first-obj", PublishOptions::DURABLE)
        .unwrap();
    assert!(
        staged
            .promote("objects/ab", "obj1", PublishOptions::DURABLE)
            .unwrap()
            .dir_synced
    );
    let shard_id = id_of(&base.path().join("objects/ab"));
    assert_eq!(take_synced(), vec![objects_id, shard_id, tmp_id]);

    // 6. promote into the now-existing shard skips `objects/`.
    let staged = root
        .stage_publication("tmp", "blob", b"second-obj", PublishOptions::DURABLE)
        .unwrap();
    assert!(
        staged
            .promote("objects/ab", "obj2", PublishOptions::DURABLE)
            .unwrap()
            .dir_synced
    );
    assert_eq!(take_synced(), vec![shard_id, tmp_id]);

    // 7. A rename failure (ENOSPC) after mkdir still leaves created parents synced.
    FAIL_NEXT_RENAME.with(|flag| flag.set(true));
    assert_eq!(
        root.durable_write("r/s/fail.txt", b"five", PublishOptions::DURABLE)
            .unwrap_err()
            .code,
        "ENOSPC"
    );
    let r_id = id_of(&base.path().join("r"));
    assert_eq!(take_synced(), vec![root_id, r_id]);

    FAIL_NEXT_RENAME.with(|flag| flag.set(true));
    let staged = root
        .stage_publication("tmp", "blob", b"enospc", PublishOptions::DURABLE)
        .unwrap();
    assert_eq!(
        staged
            .promote("objects/cd", "obj3", PublishOptions::DURABLE)
            .unwrap_err()
            .code,
        "ENOSPC"
    );
    assert!(base.path().join("objects/cd").is_dir());
    assert_eq!(take_synced(), vec![objects_id]);

    // 8. EIO on the parent sync at mkdir time fails before rename and removes the empty dir.
    FAIL_SYNC_ID.with(|target| target.set(Some(objects_id)));
    let staged = root
        .stage_publication("tmp", "blob", b"parent-eio", PublishOptions::DURABLE)
        .unwrap();
    assert_eq!(
        staged
            .promote("objects/ef", "obj4", PublishOptions::DURABLE)
            .unwrap_err()
            .code,
        "EIO"
    );
    FAIL_SYNC_ID.with(|target| target.set(None));
    assert!(!base.path().join("objects/ef").exists());
    assert_eq!(
        std::fs::read_dir(base.path().join("tmp")).unwrap().count(),
        0
    );
    assert_eq!(take_synced(), vec![objects_id]);
}

#[test]
fn create_append_file_opens_exclusively_in_append_mode_and_refuses_links() {
    use std::io::{Seek, SeekFrom, Write};

    let base = TempDir::new("create-append");
    let root = crate::PlatformRootedDir::open(base.path()).unwrap();
    root.ensure_dir_all("sub").unwrap();

    let mut file = root.create_append_file("sub/log.jsonl").unwrap();
    let id_before = crate::backend::file_id(&file).unwrap();
    file.write_all(b"line1\n").unwrap();
    // Even after seeking to 0, kernel-enforced O_APPEND / FILE_APPEND_DATA
    // writes at EOF rather than overwriting earlier rows.
    let _ = file.seek(SeekFrom::Start(0));
    file.write_all(b"line2\n").unwrap();
    file.sync_all().unwrap();
    let id_after = crate::backend::file_id(&file).unwrap();
    assert_eq!(id_before, id_after);
    drop(file);
    assert_eq!(
        std::fs::read(base.path().join("sub/log.jsonl")).unwrap(),
        b"line1\nline2\n"
    );

    // Exclusive: refuses EEXIST when the file already exists.
    assert_eq!(
        root.create_append_file("sub/log.jsonl").unwrap_err().code,
        "EEXIST"
    );

    #[cfg(unix)]
    {
        let outside = TempDir::new("create-append-outside");
        let outside_file = outside.path().join("target.txt");
        std::fs::write(&outside_file, b"keep").unwrap();
        std::os::unix::fs::symlink(outside.path(), base.path().join("linked-dir")).unwrap();
        std::os::unix::fs::symlink(&outside_file, base.path().join("sub/linked-file")).unwrap();

        assert_eq!(
            root.create_append_file("linked-dir/new.jsonl")
                .unwrap_err()
                .code,
            "fs/type-mismatch"
        );
        assert_eq!(
            root.create_append_file("sub/linked-file").unwrap_err().code,
            "EEXIST"
        );
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"keep");
    }
}

#[test]
fn the_dir_chain_probe_visits_each_directory_once_in_one_walk() {
    use crate::backend::DirSemanticsProbe;
    let base = TempDir::new("chain");
    std::fs::create_dir_all(base.path().join("a/b/c")).unwrap();
    std::fs::write(base.path().join("a/file"), b"x").unwrap();
    let root = StdRootedDir::open(base.path()).unwrap();
    let chain = |rel: &str| {
        let mut seen: Vec<(String, bool)> = Vec::new();
        root.probe_dir_chain(rel, &mut |dir, probe| {
            seen.push((dir.to_string(), matches!(probe, DirSemanticsProbe::Dir(_))));
            false
        });
        seen
    };
    let dirs = |seen: &[(String, bool)]| seen.iter().map(|(d, _)| d.clone()).collect::<Vec<_>>();
    let full = chain("a/b/c");
    assert_eq!(dirs(&full), ["", "a", "a/b", "a/b/c"]);
    assert!(full.iter().all(|(_, is_dir)| *is_dir));
    // A missing or non-directory component ends the chain there.
    let missing = chain("a/x/y");
    assert_eq!(dirs(&missing), ["", "a", "a/x"]);
    assert!(!missing[2].1);
    assert_eq!(dirs(&chain("a/file/z")), ["", "a", "a/file"]);
    assert_eq!(dirs(&chain("")), [""]);
}
