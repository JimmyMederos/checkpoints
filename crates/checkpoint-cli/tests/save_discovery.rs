//! `ckpt save` with no flags, and the other verbs that look for a store:
//! the project is found the way git finds `.git`, and a wrong answer must be
//! impossible to act on.
//!
//! These are the proofs for docs/HAZARDS.md H60-H66. Each runs the real
//! binary in a scratch "home": `HOME` is set to a directory inside the
//! scratch area, so the walk's stop above `$HOME` is exercised and nothing on
//! the host can be found by accident.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

/// `<base>/home/proj` is the project; `<base>/home` is `$HOME`.
struct World {
    base: PathBuf,
}

impl World {
    fn new(tag: &str) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-find-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home/proj/src/deep")).unwrap();
        let world = World {
            base: fs::canonicalize(&base).unwrap(),
        };
        fs::write(world.proj().join("README.md"), "the project\n").unwrap();
        fs::write(world.proj().join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        fs::write(world.proj().join("src/deep/x.txt"), "deep\n").unwrap();
        world
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    fn store(&self) -> PathBuf {
        self.proj().join(".checkpoints")
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .current_dir(cwd)
            .args(args)
            .env("HOME", self.home())
            // A shell sets PWD to the path as typed, links included.
            .env("PWD", cwd)
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
            .env_remove("CHECKPOINT_CRASH_AT");
        command
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Out {
        let output = self.command(cwd, args).output().expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// `ckpt init` in the project, then the first `ckpt save` with no flags.
    fn initialised_and_saved(tag: &str) -> World {
        let world = World::new(tag);
        let out = world.run(&world.proj(), &["init", "--project", "demo"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let out = world.run(&world.proj(), &["save"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        world
    }

    /// The heads document of the store that `cwd` finds.
    fn heads(&self, cwd: &Path) -> String {
        let out = self.run(cwd, &["heads", "--json"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        out.stdout
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.base)
            .output();
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn root_line(proj: &Path) -> String {
    format!("(root {})", proj.display())
}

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

fn mounts_available(test: &str) -> bool {
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .output()
        .is_ok_and(|out| out.status.success());
    if !ok {
        println!("SKIPPED (needs passwordless sudo): {test}");
        eprintln!("SKIPPED (needs passwordless sudo): {test}");
    }
    ok
}

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Run `script` as root in a private mount namespace; its output and the
/// last `RC=` line come back.
fn in_private_mounts(script: &str) -> (i32, String) {
    let output = Command::new("sudo")
        .args([
            "-n",
            "unshare",
            "--mount",
            "--propagation",
            "private",
            "/bin/sh",
            "-c",
            script,
        ])
        .output()
        .expect("spawn sudo unshare");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let rc = all
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("RC="))
        .unwrap_or_else(|| panic!("no RC= line:\n{all}"))
        .trim()
        .parse()
        .unwrap();
    (rc, all)
}

fn user_name() -> String {
    let out = Command::new("id").arg("-un").output().expect("id -un");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn ckpt_as_user(w: &World, cwd: &Path, args: &[&str]) -> String {
    let args: String = args.iter().map(|a| format!(" {}", sh_quote(a))).collect();
    format!(
        "cd {cwd} && {{ sudo -n -u {user} env HOME={home} {bin}{args} 2>&1; echo \"RC=$?\"; }}",
        cwd = sh_quote(cwd.to_str().unwrap()),
        user = sh_quote(&user_name()),
        home = sh_quote(w.home().to_str().unwrap()),
        bin = sh_quote(BIN),
    )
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

// ----------------------------------------- H64: a workspace tree is not the project

#[test]
fn h64_a_workspace_tree_is_never_saved_onto_the_projects_head() {
    let w = World::initialised_and_saved("workspace");
    let tree = w.proj().join("trees/ws1");
    fs::create_dir_all(tree.join("src")).unwrap();
    fs::write(tree.join("src/lib.rs"), "pub fn ws() {}\n").unwrap();
    let adopt = w.run(
        &w.proj(),
        &["ws", "adopt", tree.to_str().unwrap(), "--name", "ws1"],
    );
    assert_eq!(adopt.code, 0, "{}{}", adopt.stdout, adopt.stderr);
    assert!(tree.join(".checkpoint-workspace").exists());
    let before = w.heads(&w.proj());

    // From inside the tree, with the store found above it.
    let out = w.run(&tree.join("src"), &["save"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [save/workspace-tree]"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("ckpt ws save"), "{}", out.stderr);
    // Naming the tree as the root does not get round it, nor does naming both.
    for args in [
        vec!["save", "--root", tree.to_str().unwrap()],
        vec![
            "save",
            "--root",
            tree.to_str().unwrap(),
            "--store",
            w.store().to_str().unwrap(),
        ],
    ] {
        let out = w.run(&w.proj(), &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.starts_with("REFUSED [save/workspace-tree]"),
            "{}",
            out.stderr
        );
    }
    assert_eq!(w.heads(&w.proj()), before, "the project's head moved");
    // The command it names is the one that works.
    let ws = w.run(&w.proj(), &["ws", "save", "ws1"]);
    assert_eq!(ws.code, 0, "{}{}", ws.stdout, ws.stderr);
}

#[test]
fn h69_ws_adopt_needs_a_path_and_never_adopts_the_project_itself() {
    let w = World::initialised_and_saved("adopt");
    let deep = w.proj().join("src/deep");
    // No path: a usage error, nothing registered, no marker anywhere.
    let out = w.run(&deep, &["ws", "adopt"]);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [cli/usage]"),
        "{}",
        out.stderr
    );
    assert!(!deep.join(".checkpoint-workspace").exists());
    // The project directory is not a workspace of itself, however it is named.
    for target in [".", w.proj().to_str().unwrap()] {
        let out = w.run(&w.proj(), &["ws", "adopt", target]);
        assert_eq!(out.code, 1, "{target}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.starts_with("REFUSED [ws/adopt-project-root]"),
            "{}",
            out.stderr
        );
        assert!(!w.proj().join(".checkpoint-workspace").exists());
    }
    let out = w.run(&deep, &["ws", "adopt", w.proj().to_str().unwrap()]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    // A tree that is not the project is adopted as before.
    let tree = w.base.join("ws1");
    fs::create_dir_all(&tree).unwrap();
    let out = w.run(&deep, &["ws", "adopt", tree.to_str().unwrap()]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn h64_a_registered_workspace_whose_marker_was_deleted_is_still_a_workspace() {
    let w = World::initialised_and_saved("no-marker");
    let tree = w.proj().join("trees/ws2");
    fs::create_dir_all(tree.join("src")).unwrap();
    fs::write(
        tree.join("src/lib.rs"),
        "pub fn ws() {}
",
    )
    .unwrap();
    let adopt = w.run(
        &w.proj(),
        &["ws", "adopt", tree.to_str().unwrap(), "--name", "ws2"],
    );
    assert_eq!(adopt.code, 0, "{}{}", adopt.stdout, adopt.stderr);
    fs::remove_file(tree.join(".checkpoint-workspace")).unwrap();
    let before = w.heads(&w.proj());
    for (cwd, args) in [
        (tree.join("src"), vec!["save"]),
        (w.proj(), vec!["save", "--root", tree.to_str().unwrap()]),
    ] {
        let out = w.run(&cwd, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.starts_with("REFUSED [save/workspace-tree]"),
            "{}",
            out.stderr
        );
    }
    assert_eq!(w.heads(&w.proj()), before);
    // The project itself, and unregistered subdirectories, still save.
    fs::write(
        w.proj().join("README.md"),
        "changed
",
    )
    .unwrap();
    let out = w.run(&w.proj().join("src"), &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn ws_verbs_inside_a_sibling_tree_use_the_store_its_marker_names() {
    // A sibling of the project (a git worktree beside it) has no
    // `.checkpoints` above it: `ws status` there always found the store
    // through the marker, and the other `ws` verbs now do too.
    let w = World::initialised_and_saved("sibling");
    let tree = w.home().join("proj-agent1");
    fs::create_dir_all(tree.join("src")).unwrap();
    fs::write(tree.join("src/lib.rs"), "pub fn agent() {}\n").unwrap();
    let adopt = w.run(
        &w.proj(),
        &["ws", "adopt", tree.to_str().unwrap(), "--name", "agent1"],
    );
    assert_eq!(adopt.code, 0, "{}{}", adopt.stdout, adopt.stderr);
    let store_line = format!("store: {}", w.store().display());
    for (cwd, args) in [
        (tree.clone(), vec!["ws", "save", "agent1"]),
        (tree.clone(), vec!["ws", "save", "."]),
        (tree.join("src"), vec!["ws", "save", ".."]),
        (tree.join("src"), vec!["ws", "release", "agent1"]),
        (tree.join("src"), vec!["ws", "release", "agent1", "--undo"]),
        (tree.clone(), vec!["ws", "list"]),
        (tree.clone(), vec!["ws", "reclaim", "agent1", "--dry-run"]),
    ] {
        let out = w.run(&cwd, &args);
        assert!(
            out.code == 0 && !out.stderr.contains("cli/no-project"),
            "{args:?}: {}{}",
            out.stdout,
            out.stderr
        );
        if args[1] != "list" && args[1] != "reclaim" {
            assert!(out.stdout.contains(&store_line), "{args:?}: {}", out.stdout);
        }
    }
    let json = w.run(&tree, &["ws", "save", "agent1", "--json"]);
    assert!(
        json.stdout
            .contains(&format!("\"store\": \"{}\"", w.store().display())),
        "{}",
        json.stdout
    );
    // `ckpt save` is not redirected by the marker: nothing is found above
    // the tree, and it says so.
    let out = w.run(&tree, &["save"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [cli/no-project]"),
        "{}",
        out.stderr
    );
    // A marker that cannot be parsed refuses; it is never skipped.
    fs::write(tree.join(".checkpoint-workspace"), "not json").unwrap();
    let out = w.run(&tree, &["ws", "save", "agent1"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [ws/status-identity]"),
        "{}",
        out.stderr
    );
}

// ------------------------------- H65: the directory must be the one that was saved

#[test]
fn h65_a_copied_project_does_not_save_into_the_original_store_unless_told_to() {
    let w = World::initialised_and_saved("copied");
    let copy = w.home().join("proj-copy");
    let status = Command::new("cp")
        .arg("-a")
        .arg(w.proj())
        .arg(&copy)
        .status()
        .unwrap();
    assert!(status.success());
    fs::write(copy.join("README.md"), "edited in the copy\n").unwrap();
    let before = w.heads(&copy);
    let out = w.run(&copy.join("src"), &["save"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [save/root-mismatch]"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr
            .contains("--root <dir> together with --store <dir>"),
        "{}",
        out.stderr
    );
    assert_eq!(w.heads(&copy), before, "a refused save moved a head");
    // An explicit root with a found store is still a guess: refused too.
    let out = w.run(
        &copy,
        &["save", "--root", copy.join("src").to_str().unwrap()],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [save/root-mismatch]"),
        "{}",
        out.stderr
    );
    // Stating both is the person taking responsibility for the pairing.
    let out = w.run(
        &copy,
        &[
            "save",
            "--root",
            copy.to_str().unwrap(),
            "--store",
            copy.join(".checkpoints").to_str().unwrap(),
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(&root_line(&copy)), "{}", out.stdout);
    // ...and after that the copy is the project of its store.
    let out = w.run(&copy.join("src"), &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.starts_with("nothing changed since"),
        "{}",
        out.stdout
    );
}

#[test]
fn h65_a_store_named_by_flag_alone_still_has_its_directory_confirmed() {
    let w = World::initialised_and_saved("storeflag");
    let elsewhere = w.home().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    // The store is named, the root is worked out from it (its parent), and
    // that is confirmed against the head: the project itself passes...
    let out = w.run(
        &elsewhere,
        &["save", "--store", w.store().to_str().unwrap()],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains(&root_line(&w.proj())), "{}", out.stdout);
    // ...and a store not named .checkpoints says it cannot work the root out.
    let odd = w.home().join("odd-store");
    let status = Command::new("cp")
        .arg("-a")
        .arg(w.store())
        .arg(&odd)
        .status()
        .unwrap();
    assert!(status.success());
    let out = w.run(&elsewhere, &["save", "--store", odd.to_str().unwrap()]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [save/no-root]"),
        "{}",
        out.stderr
    );
}

// ------------------------------- H66: restore verbs keep their explicit root

#[test]
fn h66_restore_verbs_found_from_a_subdirectory_never_act_on_the_wrong_directory() {
    let w = World::initialised_and_saved("restore");
    fs::write(w.proj().join("README.md"), "changed after the save\n").unwrap();
    fs::write(w.proj().join("src/deep/new.txt"), "not in the checkpoint\n").unwrap();
    let deep = w.proj().join("src/deep");
    let snapshot = |dir: &Path| -> Vec<(String, String)> {
        let mut rows = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(here) = stack.pop() {
            for entry in fs::read_dir(&here).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() == ".checkpoints" {
                    continue;
                }
                if entry.file_type().unwrap().is_dir() {
                    stack.push(entry.path());
                } else {
                    rows.push((
                        entry.path().display().to_string(),
                        fs::read_to_string(entry.path()).unwrap_or_default(),
                    ));
                }
            }
        }
        rows.sort();
        rows
    };
    let before = snapshot(&w.proj());
    for args in [
        vec!["load", "main", "--yes"],
        vec!["restore-files", "main", "--yes"],
        vec!["take", "main", "--yes", "--", "README.md"],
    ] {
        let out = w.run(&deep, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("root-mismatch"),
            "{args:?}: {}",
            out.stderr
        );
        assert_eq!(snapshot(&w.proj()), before, "{args:?} changed files");
    }
    // The project root itself still restores, with the usual consent.
    fs::remove_file(w.proj().join("src/deep/new.txt")).unwrap();
    let out = w.run(&w.proj(), &["restore-files", "main", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(w.proj().join("README.md")).unwrap(),
        "the project\n"
    );
}

// -------------------- read-only comparisons default to the project, too

#[test]
fn diff_and_prove_from_a_subdirectory_compare_the_project_not_the_fragment() {
    let w = World::initialised_and_saved("compare");
    let deep = w.proj().join("src/deep");
    let diff = w.run(&deep, &["diff"]);
    assert_eq!(diff.code, 0, "{}{}", diff.stdout, diff.stderr);
    assert!(
        diff.stdout.contains(&format!(
            "your working tree at {}
",
            w.proj().display()
        )),
        "{}",
        diff.stdout
    );
    assert!(
        diff.stdout.contains("nothing differs between these two."),
        "{}",
        diff.stdout
    );
    assert!(!diff.stdout.contains("DIFFERENT ROOT"), "{}", diff.stdout);
    let prove = w.run(&deep, &["prove"]);
    assert_eq!(prove.code, 0, "{}{}", prove.stdout, prove.stderr);
    assert!(
        prove
            .stdout
            .contains("3 file(s) already identical, 0 different, 0 not there"),
        "{}",
        prove.stdout
    );
    // Stating a root still means that root.
    let diff = w.run(&deep, &["diff", "--root", "."]);
    assert!(diff.stdout.contains("DIFFERENT ROOT"), "{}", diff.stdout);
}

// ------------- H65: a first save has no head to compare with, and is still checked

#[test]
fn h65_a_first_save_of_another_directory_is_unconfirmed_and_stamps_nothing() {
    let w = World::new("first");
    assert_eq!(w.run(&w.proj(), &["init", "--project", "demo"]).code, 0);
    let other = w.home().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(
        other.join("o.txt"),
        "not this project
",
    )
    .unwrap();
    let out = w.run(
        &w.proj().join("src"),
        &["save", "--root", other.to_str().unwrap()],
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.starts_with("REFUSED [save/root-unconfirmed]"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr
            .contains("--root <dir> together with --store <dir>"),
        "{}",
        out.stderr
    );
    assert!(
        w.heads(&w.proj()).contains("\"heads\": []"),
        "a refused first save made a head"
    );
    // The store's own project directory is confirmed by where the store is.
    let ok = w.run(&w.proj().join("src"), &["save"]);
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);
    // Stating both is the person's own responsibility.
    let w2 = World::new("first-stated");
    assert_eq!(w2.run(&w2.proj(), &["init", "--project", "demo"]).code, 0);
    let other2 = w2.home().join("other");
    fs::create_dir_all(&other2).unwrap();
    let out = w2.run(
        &w2.proj(),
        &[
            "save",
            "--root",
            other2.to_str().unwrap(),
            "--store",
            w2.store().to_str().unwrap(),
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

// ------------------- H68: a store in $HOME is not the store of a directory under it

/// A store in `$HOME`, saved from there, and an un-inited `~/code/newproj`.
fn home_store(tag: &str) -> (World, PathBuf) {
    let w = World::new(tag);
    assert_eq!(w.run(&w.home(), &["init", "--project", "home"]).code, 0);
    let out = w.run(&w.home(), &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let newproj = w.home().join("code/newproj");
    fs::create_dir_all(&newproj).unwrap();
    fs::write(
        newproj.join("n.txt"),
        "new
",
    )
    .unwrap();
    (w, newproj)
}

#[test]
fn h68_no_verb_adopts_the_home_directorys_store_for_a_directory_under_it() {
    let (w, newproj) = home_store("home-store");
    let store = w.home().join(".checkpoints");
    let before = w.heads(&w.home());
    let cases: Vec<Vec<&str>> = vec![
        vec!["save"],
        vec!["undo"],
        vec!["delete", "main", "--force"],
        vec!["gc", "--yes"],
        vec!["overwrite", "main", "main", "--yes"],
        vec!["fork", "main", "x", "--yes"],
        vec!["load", "main", "--yes"],
        vec!["heads"],
        vec!["log"],
        vec!["ws", "adopt", "."],
    ];
    for args in cases {
        let out = w.run(&newproj, &args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.starts_with("REFUSED [cli/discovered-home]"),
            "{args:?}: {}",
            out.stderr
        );
        assert!(out.stderr.contains("--store"), "{args:?}: {}", out.stderr);
    }
    assert_eq!(
        w.heads(&w.home()),
        before,
        "something acted on the home store"
    );
    assert!(!newproj.join(".checkpoint-workspace").exists());
    // Stating the store is the person's own decision.
    let stated = w.run(&newproj, &["heads", "--store", store.to_str().unwrap()]);
    assert_eq!(stated.code, 0, "{}{}", stated.stdout, stated.stderr);
    // And from the home directory itself it is simply its store.
    assert_eq!(w.run(&w.home(), &["heads"]).code, 0);
    // A project under home with its own store is untouched by the rule.
    assert_eq!(w.run(&newproj, &["init", "--project", "newproj"]).code, 0);
    assert_eq!(w.run(&newproj, &["save"]).code, 0);
}

// ------------------- H68: a discovered store is named by the verbs that change it

#[test]
fn h68_a_verb_that_changes_a_store_found_above_you_names_it() {
    let w = World::initialised_and_saved("names-store");
    let store = w.store();
    let deep = w.proj().join("src/deep");
    let text = w.run(&deep, &["fork", "main", "side", "--yes"]);
    assert_eq!(text.code, 0, "{}{}", text.stdout, text.stderr);
    assert!(
        text.stdout
            .lines()
            .any(|l| l == format!("store: {}", store.display())),
        "{}",
        text.stdout
    );
    let json = w.run(&deep, &["delete", "side", "--json"]);
    assert_eq!(json.code, 0, "{}{}", json.stdout, json.stderr);
    let doc = checkpoint_format::parse_json(&json.stdout).unwrap();
    assert_eq!(
        doc.as_object()
            .and_then(|d| d.get("store"))
            .and_then(|s| s.as_str()),
        Some(store.to_str().unwrap())
    );
    // Stated, or right here, there is nothing to announce.
    let here = w.run(&w.proj(), &["fork", "main", "again", "--yes"]);
    assert!(!here.stdout.contains("store:"), "{}", here.stdout);
    let stated = w.run(
        &deep,
        &[
            "fork",
            "main",
            "third",
            "--yes",
            "--store",
            store.to_str().unwrap(),
        ],
    );
    assert!(!stated.stdout.contains("store:"), "{}", stated.stdout);
    // Read-only verbs do not add lines.
    assert!(!w.run(&deep, &["heads"]).stdout.contains("store:"));
}

// ------------- H68: the home store is refused however home is (or is not) found

/// Run with `HOME` set, empty or unset, and a stand-in for the account
/// database (`CHECKPOINT_RS_PASSWD_FILE`) naming `account_home` for this user
/// (or nobody, when `None`).
fn run_as(
    w: &World,
    cwd: &Path,
    args: &[&str],
    home_env: Option<&str>,
    account_home: Option<&Path>,
) -> Out {
    let uid = String::from_utf8_lossy(&Command::new("id").arg("-u").output().unwrap().stdout)
        .trim()
        .to_string();
    let passwd = w.base.join("passwd");
    let line = match account_home {
        Some(home) => format!("someone:x:{uid}:{uid}::{}:/bin/sh\n", home.display()),
        None => "nobody:x:65534:65534::/nonexistent:/bin/false\n".to_string(),
    };
    fs::write(&passwd, line).unwrap();
    let mut command = Command::new(BIN);
    command
        .current_dir(cwd)
        .args(args)
        .env("PWD", cwd)
        .env("CHECKPOINT_RS_PASSWD_FILE", &passwd)
        .env("CHECKPOINT_ALLOW_TEST_HOOKS", "1")
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("USERPROFILE");
    match home_env {
        Some(value) => command.env("HOME", value),
        None => command.env_remove("HOME"),
    };
    let output = command.output().expect("spawn ckpt");
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn h68_an_unset_empty_or_nonexistent_home_still_recognises_the_account_home() {
    let (w, newproj) = home_store("home-unresolved");
    let before = w.heads(&w.home());
    for home_env in [None, Some(""), Some("/nonexistent-home-for-ckpt")] {
        for args in [vec!["save"], vec!["undo"], vec!["gc", "--yes"]] {
            let out = run_as(&w, &newproj, &args, home_env, Some(&w.home()));
            assert_eq!(
                out.code, 1,
                "HOME={home_env:?} {args:?}: {}{}",
                out.stdout, out.stderr
            );
            assert!(
                out.stderr.starts_with("REFUSED [cli/discovered-home]"),
                "HOME={home_env:?} {args:?}: {}",
                out.stderr
            );
            // Recognised as home through the account database, not merely
            // refused for being unable to tell.
            assert!(
                out.stderr.contains("in your home directory"),
                "HOME={home_env:?} {args:?}: {}",
                out.stderr
            );
        }
    }
    assert_eq!(
        w.heads(&w.home()),
        before,
        "something acted on the home store"
    );
}

#[test]
fn h68_with_no_home_known_at_all_a_store_found_above_is_refused() {
    let (w, newproj) = home_store("home-unknown");
    let before = w.heads(&w.home());
    for home_env in [None, Some(""), Some("/nonexistent-home-for-ckpt")] {
        for args in [
            vec!["save"],
            vec!["undo"],
            vec!["gc", "--yes"],
            vec!["heads"],
        ] {
            let out = run_as(&w, &newproj, &args, home_env, None);
            assert_eq!(
                out.code, 1,
                "HOME={home_env:?} {args:?}: {}{}",
                out.stdout, out.stderr
            );
            assert!(
                out.stderr.starts_with("REFUSED [cli/discovered-home]"),
                "{}",
                out.stderr
            );
            assert!(
                out.stderr
                    .contains("cannot tell where your home directory is"),
                "{}",
                out.stderr
            );
        }
    }
    assert_eq!(w.heads(&w.home()), before);
    // A store in the working directory is never in question, home known or not.
    let here = run_as(&w, &w.home(), &["heads"], None, None);
    assert_eq!(here.code, 0, "{}{}", here.stdout, here.stderr);
}

#[test]
fn h68_the_account_database_hook_is_ignored_without_its_gate() {
    let (w, newproj) = home_store("home-hook-gate");
    // The real account database names a home for this user, so with the hook
    // ignored a home is known (and is not the scratch home).
    let uid = String::from_utf8_lossy(&Command::new("id").arg("-u").output().unwrap().stdout)
        .trim()
        .to_string();
    let real = fs::read_to_string("/etc/passwd").unwrap_or_default();
    if !real
        .lines()
        .any(|l| l.split(':').nth(2) == Some(uid.as_str()))
    {
        println!("SKIPPED (no passwd entry for this user): the hook gate");
        return;
    }
    // An empty database would, if honoured, leave no home known and refuse
    // ("cannot tell"). Without the gate it must change nothing: the real
    // database is used, a home is known, and this scratch store is not it.
    let empty = w.base.join("empty-passwd");
    fs::write(&empty, "").unwrap();
    for gate in [None, Some("0"), Some("yes")] {
        let mut command = Command::new(BIN);
        command
            .current_dir(&newproj)
            .args(["heads"])
            .env("PWD", &newproj)
            .env_remove("HOME")
            .env("CHECKPOINT_RS_PASSWD_FILE", &empty);
        match gate {
            Some(value) => command.env("CHECKPOINT_ALLOW_TEST_HOOKS", value),
            None => command.env_remove("CHECKPOINT_ALLOW_TEST_HOOKS"),
        };
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("cannot tell where your home directory is"),
            "gate {gate:?}: the hook was honoured: {stderr}"
        );
    }
    // With the gate, the same call is the "no home known" refusal.
    let gated = run_as(&w, &newproj, &["heads"], None, None);
    assert!(
        gated
            .stderr
            .contains("cannot tell where your home directory is"),
        "{}",
        gated.stderr
    );
}

#[test]
fn h68_a_bind_mount_of_home_is_home_but_a_volumes_own_store_is_used_from_below() {
    if !mounts_available("h68_a_bind_mount_of_home_is_home_but_a_volumes_own_store") {
        return;
    }
    let (w, newproj) = home_store("home-bind");
    let bind = w.base.join("bind");
    fs::create_dir_all(&bind).unwrap();
    let vol = w.base.join("vol");
    fs::create_dir_all(&vol).unwrap();
    let user = user_name();
    let before = w.heads(&w.home());
    let _ = newproj;
    // A volume with a store of its own at its root, and a directory below it.
    let script = format!(
        "mount --bind {home} {bind} || exit 99\n\
         mount -t tmpfs tmpfs {vol} || exit 98\n\
         chown {user} {vol}\n\
         mkdir -p {vol}/deep/er && chown -R {user} {vol}\n\
         echo == init-volume\n\
         {init_vol}\n\
         echo == bind-undo\n\
         {bind_undo}\n\
         echo == bind-gc\n\
         {bind_gc}\n\
         echo == volume-below\n\
         {vol_below}\n\
         echo == volume-heads-below\n\
         {vol_heads}\n\
         echo == volume-itself\n\
         {vol_here}\n",
        home = sh_quote(w.home().to_str().unwrap()),
        bind = sh_quote(bind.to_str().unwrap()),
        vol = sh_quote(vol.to_str().unwrap()),
        init_vol = ckpt_as_user(&w, &vol, &["init", "--project", "vol"]),
        bind_undo = ckpt_as_user(&w, &bind.join("code/newproj"), &["undo"]),
        bind_gc = ckpt_as_user(&w, &bind.join("code/newproj"), &["gc", "--yes"]),
        vol_below = ckpt_as_user(&w, &vol.join("deep/er"), &["save"]),
        vol_here = ckpt_as_user(&w, &vol, &["heads"]),
        vol_heads = ckpt_as_user(&w, &vol.join("deep/er"), &["heads"]),
    );
    let (_, all) = in_private_mounts(&script);
    let section = |name: &str| -> String {
        let start = all
            .find(&format!("== {name}"))
            .unwrap_or_else(|| panic!("{name}:\n{all}"));
        let rest = &all[start..];
        let end = rest[3..].find("\n== ").map_or(rest.len(), |e| e + 3);
        rest[..end].to_string()
    };
    assert!(section("init-volume").contains("RC=0"), "{all}");
    for name in ["bind-undo", "bind-gc"] {
        let text = section(name);
        assert!(
            text.contains("REFUSED [cli/discovered-home]"),
            "{name}: {all}"
        );
        assert!(text.contains("your home directory"), "{name}: {all}");
    }
    // A store at the root of a volume that is not home (a project on its own
    // volume, a Docker bind of the working directory) is an ordinary store:
    // used from below, as git uses a .git, and named in the receipt.
    let below = section("volume-below");
    assert!(
        below.contains("RC=0") && !below.contains("REFUSED"),
        "{all}"
    );
    assert!(
        below.contains(&format!("(root {})", vol.display())),
        "{all}"
    );
    assert!(
        below.contains(&format!("store: {}/.checkpoints", vol.display())),
        "{all}"
    );
    let heads_below = section("volume-heads-below");
    assert!(
        heads_below.contains("RC=0") && !heads_below.contains("REFUSED"),
        "{all}"
    );
    // From the volume's own root it is simply its store.
    assert!(section("volume-itself").contains("RC=0"), "{all}");
    assert_eq!(
        w.heads(&w.home()),
        before,
        "something acted on the home store"
    );
}
