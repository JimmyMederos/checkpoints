use super::{
    ckpt_as_user, fs, in_private_mounts, mounts_available, root_line, sh_quote, user_name, World,
};

// ---------------------------------------------------------------- the basics

#[test]
fn save_needs_no_flags_and_says_what_it_saved_from_where() {
    let w = World::new("noflags");
    assert_eq!(w.run(&w.proj(), &["init", "--project", "demo"]).code, 0);
    let out = w.run(&w.proj(), &["save"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let first = out.stdout.lines().next().unwrap();
    assert!(first.starts_with("saved "), "{first}");
    assert!(first.contains("onto head main"), "{first}");
    assert!(first.contains(&root_line(&w.proj())), "{first}");
    // The old spelling still works and means the same thing.
    let again = w.run(&w.proj(), &["save", "--files", "--root", "."]);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert!(
        again.stdout.contains("nothing changed since"),
        "{}",
        again.stdout
    );
    // --json carries the root too.
    let json = w.run(&w.proj(), &["save", "--json"]);
    assert!(json
        .stdout
        .contains(&format!("\"root\": \"{}\"", w.proj().display())));
}

#[test]
fn with_no_store_anywhere_save_refuses_in_plain_words_and_creates_nothing() {
    let w = World::new("nostore");
    let out = w.run(&w.proj().join("src"), &["save"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.starts_with("REFUSED [cli/no-project] "),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("ckpt init"), "{}", out.stderr);
    assert!(!out.stderr.contains("checkpoint init"), "{}", out.stderr);
    assert!(!w.store().exists(), "a save must never create a store");
    assert!(!w.proj().join("src/.checkpoints").exists());
}

// -------------------------------------------------- H60: cwd in a subdirectory

#[test]
fn h60_saving_from_a_subdirectory_saves_the_project_root_not_the_subdirectory() {
    let w = World::initialised_and_saved("subdir");
    let deep = w.proj().join("src/deep");
    // Nothing changed, so a save from the subdirectory must say so about the
    // PROJECT: had it captured src/deep it would differ and be refused.
    let out = w.run(&deep, &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let first = out.stdout.lines().next().unwrap();
    assert!(first.starts_with("nothing changed since"), "{first}");
    assert!(first.contains(&root_line(&w.proj())), "{first}");
    // A change anywhere in the project is picked up from the subdirectory.
    fs::write(w.proj().join("README.md"), "changed\n").unwrap();
    let out = w.run(&deep, &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.starts_with("saved "), "{}", out.stdout);
    assert!(out.stdout.contains(&root_line(&w.proj())), "{}", out.stdout);
}

// ------------------------------------------------------ H61: nested projects

#[test]
fn h61_a_nested_project_saves_into_its_own_store_never_the_outer_one() {
    let w = World::initialised_and_saved("nested");
    let inner = w.proj().join("inner");
    fs::create_dir_all(inner.join("sub")).unwrap();
    fs::write(inner.join("a.txt"), "inner file\n").unwrap();
    assert_eq!(w.run(&inner, &["init", "--project", "inner"]).code, 0);
    let outer_before = w.heads(&w.proj());
    let out = w.run(&inner.join("sub"), &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(&root_line(&inner)), "{}", out.stdout);
    assert!(inner.join(".checkpoints/heads").is_dir());
    assert_eq!(
        w.heads(&w.proj()),
        outer_before,
        "the outer project's heads moved when the inner project was saved"
    );
    assert!(w.heads(&inner.join("sub")).contains("\"main\""));
}

// ------------------------------------------------------ H62: symlinked cwd

#[test]
fn h62_a_symlinked_working_directory_saves_the_directory_it_really_is() {
    let w = World::initialised_and_saved("symlink");
    let link = w.base.join("link");
    std::os::unix::fs::symlink(w.proj().join("src"), &link).unwrap();
    // The harness sets PWD to the link, as a shell would: the walk must use
    // the real directory (getcwd), not the logical path in $PWD.
    let out = w.run(&link, &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let first = out.stdout.lines().next().unwrap();
    assert!(first.starts_with("nothing changed since"), "{first}");
    assert!(first.contains(&root_line(&w.proj())), "{first}");
    assert!(!first.contains("/link"), "{first}");
    // Not finding a store through the link is also right, never a wrong one:
    // a link to a directory outside every project has no store above it.
    let outside = w.base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let out_link = w.base.join("out-link");
    std::os::unix::fs::symlink(&outside, &out_link).unwrap();
    let out = w.run(&out_link, &["save"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [cli/no-project]"),
        "{}",
        out.stderr
    );
}

// ----------------------------------------- H63: where the walk is not allowed

#[test]
fn h63_the_walk_stops_above_home_and_does_not_look_in_its_parent() {
    let w = World::new("home");
    // A store beside $HOME, not inside it.
    assert_eq!(w.run(&w.base, &["init", "--project", "outside"]).code, 0);
    let out = w.run(&w.proj().join("src"), &["save"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [cli/no-project]"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("home directory"), "{}", out.stderr);
    // A store in $HOME itself is found only from $HOME (see H68).
    assert_eq!(w.run(&w.home(), &["init", "--project", "athome"]).code, 0);
    let out = w.run(&w.home(), &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(&root_line(&w.home())), "{}", out.stdout);
}

#[test]
fn h63_a_nearest_dot_checkpoints_that_is_not_a_store_is_refused_not_skipped() {
    let w = World::initialised_and_saved("stray");
    fs::create_dir_all(w.proj().join("src/.checkpoints")).unwrap();
    let before = w.heads(&w.proj());
    let out = w.run(&w.proj().join("src/deep"), &["save"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [store/config-unreadable]"),
        "{}",
        out.stderr
    );
    assert_eq!(w.heads(&w.proj()), before, "the outer store was written to");
}

#[test]
fn h63_the_walk_never_climbs_out_of_a_mounted_filesystem() {
    if !mounts_available("h63_the_walk_never_climbs_out_of_a_mounted_filesystem") {
        return;
    }
    let w = World::initialised_and_saved("mount");
    fs::create_dir_all(w.proj().join("mnt")).unwrap();
    fs::create_dir_all(w.proj().join("other/files")).unwrap();
    fs::write(w.proj().join("other/files/o.txt"), "someone else's\n").unwrap();
    fs::create_dir_all(w.proj().join("bound")).unwrap();
    let user = user_name();
    let before = w.heads(&w.proj());
    // A tmpfs (a different device) and a bind mount of a directory of the
    // SAME filesystem (the same st_dev: only the mount table shows it).
    let script = format!(
        "mount -t tmpfs tmpfs {mnt} || exit 99\n\
         mkdir {mnt}/dir && chown {user} {mnt}/dir {mnt}\n\
         mount --bind {other} {bound} || exit 98\n\
         {tmpfs_save}\n\
         {bind_save}\n",
        mnt = sh_quote(w.proj().join("mnt").to_str().unwrap()),
        other = sh_quote(w.proj().join("other").to_str().unwrap()),
        bound = sh_quote(w.proj().join("bound").to_str().unwrap()),
        tmpfs_save = ckpt_as_user(&w, &w.proj().join("mnt/dir"), &["save"]).replace("RC=", "RC1="),
        bind_save = ckpt_as_user(&w, &w.proj().join("bound/files"), &["save"]),
    );
    let (rc, all) = in_private_mounts(&script);
    assert_eq!(
        rc, 1,
        "the bind-mounted directory must not find the project's store:\n{all}"
    );
    assert!(
        all.contains("RC1=1"),
        "the tmpfs directory found a store above its mount:\n{all}"
    );
    assert_eq!(all.matches("REFUSED [cli/no-project]").count(), 2, "{all}");
    assert!(
        all.contains("mount"),
        "the refusal says why the search stopped:\n{all}"
    );
    assert_eq!(
        w.heads(&w.proj()),
        before,
        "the project's store was written to"
    );
    assert!(
        !w.proj().join("other/files/.checkpoints").exists()
            && !w.proj().join("mnt/dir/.checkpoints").exists()
    );
}
