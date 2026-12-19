//! Detection against real repositories: what counts as build output, and,
//! above all, what never does.

use super::*;
use std::process::Command;

fn temp(tag: &str) -> checkpoint_testdir::TestDir {
    let dir = std::env::temp_dir().join(format!("ckpt-ws-detect-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    checkpoint_testdir::TestDir::adopt(dir)
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
    # This file is a cache directory tag created by cargo.\n";

/// A repository at `dir` whose `.gitignore` is `ignore`, with one commit.
fn repo(dir: &Path, ignore: &str) {
    git(dir, &["init", "-q", "-b", "main"]);
    write(dir, ".gitignore", ignore);
    write(dir, "src/lib.rs", "pub fn a() {}\n");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "one"]);
}

fn paths(found: &[DetectedRoot]) -> Vec<String> {
    found.iter().map(DetectedRoot::pattern).collect()
}

#[test]
fn each_toolchain_is_recognised_by_its_fingerprint() {
    let dir = temp("each");
    repo(
        &dir,
        "target/\nnode_modules/\nbin/\nobj/\nbuild/\n.venv/\nout/\n",
    );
    write(&dir, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&dir, "target/debug/app", "x");
    write(&dir, "web/package.json", "{}");
    write(&dir, "web/node_modules/left-pad/index.js", "x");
    write(&dir, "src/App/App.csproj", "<Project/>");
    write(&dir, "src/App/obj/project.assets.json", "{}");
    write(&dir, "src/App/bin/Debug/App.dll", "x");
    write(
        &dir,
        "build/CMakeCache.txt",
        "# This is the CMakeCache file.\n# For build in directory: /x\n",
    );
    write(
        &dir,
        ".venv/pyvenv.cfg",
        "home = /usr/bin\nversion = 3.12\n",
    );
    // Visual Studio's CMake layout: the cache is two levels below `out/`.
    write(
        &dir,
        "out/build/x64-Debug/CMakeCache.txt",
        "# This is the CMakeCache file.\n",
    );
    let found = detect(&dir);
    assert_eq!(
        paths(&found),
        [
            "/.venv",
            "/build",
            "/out/build/x64-Debug",
            "/src/App/bin",
            "/src/App/obj",
            "/target",
            "/web/node_modules",
        ]
    );
    let kinds: Vec<&str> = found.iter().map(|r| r.kind.name()).collect();
    assert_eq!(
        kinds,
        [
            "python-venv",
            "cmake",
            "cmake",
            "dotnet-bin",
            "dotnet-obj",
            "cachedir-tag",
            "node"
        ]
    );
    assert_eq!(
        found[3].fingerprint,
        "App.csproj beside it, obj/project.assets.json"
    );
}

/// `.gitignore` is not the policy: secrets, notes, IDE state and a build
/// directory with no fingerprint are ignored by git and never detected.
#[test]
fn what_git_ignores_without_a_fingerprint_is_never_build_output() {
    let dir = temp("never");
    repo(
        &dir,
        ".env\n.claude/\nnotes/\n.idea/\nbuild/\ntarget/\nnode_modules/\nobj/\nbin/\n.venv/\n",
    );
    write(&dir, ".env", "SECRET=1\n");
    write(&dir, ".claude/settings.local.json", "{}");
    write(&dir, "notes/todo.md", "remember\n");
    write(&dir, ".idea/workspace.xml", "<x/>");
    // A git-ignored build/ holding real work and no fingerprint.
    write(&dir, "build/report.md", "hand-written\n");
    // Fingerprint names without the fingerprint's content or context.
    write(&dir, "target/CACHEDIR.TAG", "not the signature\n");
    write(&dir, "node_modules/x/index.js", "x"); // no package.json beside it
    write(&dir, "obj/project.assets.json", "{}"); // no project file beside it
    write(&dir, "bin/tool.sh", "x");
    write(&dir, ".venv/pyvenv.cfg", "nothing = here\n");
    write(&dir, "notes/CMakeCache.txt", "my notes about CMake\n");
    assert_eq!(paths(&detect(&dir)), Vec::<String>::new());
}

#[test]
fn a_fingerprint_git_does_not_ignore_is_not_build_output() {
    let dir = temp("unignored");
    repo(&dir, ".env\n");
    write(&dir, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&dir, "package.json", "{}");
    write(&dir, "node_modules/x/index.js", "x");
    assert!(detect(&dir).is_empty());
    // Ignored, but holding a tracked file: git does not call the directory
    // ignored, so neither does detection.
    let tracked = temp("tracked");
    repo(&tracked, "target/\n");
    write(&tracked, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&tracked, "target/keep.txt", "tracked\n");
    git(&tracked, &["add", "-f", "target/keep.txt"]);
    git(&tracked, &["commit", "-q", "-m", "two"]);
    assert!(detect(&tracked).is_empty());
}

#[test]
fn nested_roots_count_and_nothing_below_a_root_is_listed_again() {
    let dir = temp("nested");
    repo(&dir, "node_modules/\ntarget/\n");
    for pkg in ["a", "b"] {
        write(&dir, &format!("packages/{pkg}/package.json"), "{}");
        write(
            &dir,
            &format!("packages/{pkg}/node_modules/dep/index.js"),
            "x",
        );
        // A package inside node_modules has its own node_modules: covered.
        write(
            &dir,
            &format!("packages/{pkg}/node_modules/dep/package.json"),
            "{}",
        );
        write(
            &dir,
            &format!("packages/{pkg}/node_modules/dep/node_modules/x/i.js"),
            "x",
        );
    }
    write(&dir, "crates/x/target/CACHEDIR.TAG", CACHEDIR_TAG);
    assert_eq!(
        paths(&detect(&dir)),
        [
            "/crates/x/target",
            "/packages/a/node_modules",
            "/packages/b/node_modules"
        ]
    );
}

#[test]
fn a_linked_worktree_reads_the_shared_excludes() {
    let dir = temp("worktree");
    let main = dir.join("main");
    std::fs::create_dir_all(&main).unwrap();
    repo(&main, ".env\n");
    let wt = dir.join("wt");
    git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    write(&wt, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    assert!(detect(&wt).is_empty(), "nothing ignores target/ yet");
    // The repository's info/exclude is shared by every worktree.
    write(&main, ".git/info/exclude", "target/\n");
    assert_eq!(paths(&detect(&wt)), ["/target"]);
}

#[test]
fn outside_a_repository_nothing_is_detected() {
    let dir = temp("norepo");
    write(&dir, "target/CACHEDIR.TAG", CACHEDIR_TAG);
    // Even inside some repository above the temp dir, nothing ignores it.
    assert!(detect(&dir).is_empty());
}

#[cfg(unix)]
#[test]
fn a_link_is_never_a_root_and_never_a_fingerprint() {
    let dir = temp("links");
    repo(&dir, "target/\nreal/\nlinked/\n");
    // A linked directory with a real fingerprint inside.
    write(&dir, "real/CACHEDIR.TAG", CACHEDIR_TAG);
    std::os::unix::fs::symlink(dir.join("real"), dir.join("linked")).unwrap();
    // A real directory whose fingerprint is a link.
    std::fs::create_dir_all(dir.join("target")).unwrap();
    std::os::unix::fs::symlink(
        dir.join("real/CACHEDIR.TAG"),
        dir.join("target/CACHEDIR.TAG"),
    )
    .unwrap();
    assert_eq!(paths(&detect(&dir)), ["/real"]);
}

#[test]
fn only_names_a_pattern_can_spell_exactly_are_roots() {
    assert!(safe_relative("src/Foo/obj"));
    for bad in [
        "", "a//b", "./a", "a/../b", "a*", ".git/x", "x/.GIT/y", " a", "a ", "a\nb", "a\\b",
    ] {
        assert!(!safe_relative(bad), "{bad:?}");
    }
}

/// git lists a directory whose every file it ignores, though no rule names
/// the directory: a new file there would not be ignored. `check-ignore`
/// tells the two apart.
#[test]
fn a_directory_listed_only_because_its_files_are_ignored_is_not_a_root() {
    let dir = temp("allfiles");
    repo(&dir, "*.TAG\n*.o\n");
    write(&dir, "cache/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&dir, "cache/x.o", "x");
    let listed = ignored_directories(&dir).unwrap();
    assert_eq!(listed, ["cache"], "git lists it");
    assert!(detect(&dir).is_empty());
}

/// A link below an ignored directory is not followed: what it leads to is
/// not output of this tree, whatever marks it.
#[cfg(unix)]
#[test]
fn nothing_is_detected_through_a_linked_directory() {
    let dir = temp("via");
    repo(&dir, "via/\n");
    write(&dir, "elsewhere/inner/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&dir, "elsewhere/inner/work.txt", "real work\n");
    std::fs::create_dir_all(dir.join("via")).unwrap();
    std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join("via/hop")).unwrap();
    assert_eq!(paths(&detect(&dir)), Vec::<String>::new());
}

/// A repository keeps its own rules: a fingerprint on it, or on a
/// directory holding one at any depth, does not make its files output.
#[test]
fn a_fingerprint_on_a_repository_or_above_one_is_not_build_output() {
    let dir = temp("repos");
    repo(&dir, "vendor/\nnode_modules/\ncache/\n");
    // A cloned fork marked as a cache at its own root.
    let fork = dir.join("vendor/fork");
    std::fs::create_dir_all(&fork).unwrap();
    git(&fork, &["init", "-q"]);
    write(&fork, "CACHEDIR.TAG", CACHEDIR_TAG);
    write(&fork, "my-uncommitted-work.rs", "fn work() {}\n");
    // Another version control's metadata counts as much as git's.
    write(&dir, "vendor/other/.hg/store", "x");
    write(&dir, "vendor/other/CACHEDIR.TAG", CACHEDIR_TAG);
    // A repository deep inside output that is otherwise fingerprinted.
    write(&dir, "package.json", "{}");
    write(&dir, "node_modules/left-pad/index.js", "x");
    let dep = dir.join("node_modules/forked-dep");
    std::fs::create_dir_all(&dep).unwrap();
    git(&dep, &["init", "-q"]);
    // A workspace marker below is somebody's workspace, not output.
    write(&dir, "cache/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&dir, "cache/deep/.checkpoint-workspace", "{}");
    assert_eq!(paths(&detect(&dir)), Vec::<String>::new());
}

/// H2's other shapes of history count as much as its names: a bare
/// repository or a Checkpoints store, at a fingerprinted directory's root or
/// anywhere below it, means it is not output.
#[test]
fn a_bare_repository_or_a_store_inside_output_is_not_build_output() {
    let dir = temp("bare");
    repo(&dir, "mirror/\ncache/\nstash/\n");
    // A bare repository marked as a cache at its own root.
    let mirror = dir.join("mirror");
    std::fs::create_dir_all(&mirror).unwrap();
    git(&mirror, &["init", "-q", "--bare"]);
    write(&dir, "mirror/CACHEDIR.TAG", CACHEDIR_TAG);
    // One deep inside a cache.
    write(&dir, "cache/CACHEDIR.TAG", CACHEDIR_TAG);
    let deep = dir.join("cache/a/b/fork.git");
    std::fs::create_dir_all(&deep).unwrap();
    git(&deep, &["init", "-q", "--bare"]);
    // A Checkpoints store inside a cache.
    write(&dir, "stash/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&dir, "stash/old/store.json", "{}");
    for part in ["heads", "records", "objects"] {
        std::fs::create_dir_all(dir.join("stash/old").join(part)).unwrap();
    }
    assert_eq!(paths(&detect(&dir)), Vec::<String>::new());
}

/// With the budget spent nothing is detected, an EMPTY output directory
/// included (opening one is work too): what is past the budget is saved.
#[test]
fn a_spent_budget_detects_nothing_not_even_an_empty_directory() {
    let dir = temp("spent");
    repo(&dir, "node_modules/\nbin/\nobj/\n");
    write(&dir, "package.json", "{}");
    std::fs::create_dir_all(dir.join("node_modules")).unwrap();
    write(&dir, "App.csproj", "<Project/>");
    write(&dir, "obj/project.assets.json", "{}");
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    assert_eq!(paths(&detect(&dir)), ["/bin", "/node_modules", "/obj"]);
    assert_eq!(paths(&detect_within(&dir, 0)), Vec::<String>::new());
}

/// The budget counts every entry looked at, not only the directories
/// listed, so a wide ignored directory cannot make detection unbounded.
/// What is past the budget is not detected (saved, never freed).
#[test]
fn the_budget_bounds_every_entry_looked_at() {
    let dir = temp("budget");
    repo(&dir, "data/\n");
    for i in 0..40 {
        std::fs::create_dir_all(dir.join(format!("data/d{i:02}"))).unwrap();
    }
    write(&dir, "data/d39/venv/pyvenv.cfg", "home = /usr/bin\n");
    write(&dir, "data/d39/venv/lib.py", "x");
    assert_eq!(paths(&detect(&dir)), ["/data/d39/venv"]);
    // One listed directory, but 40 entries in it and more below: a budget
    // that one directory would fit, and its entries would not.
    assert_eq!(paths(&detect_within(&dir, 20)), Vec::<String>::new());
    assert_eq!(paths(&detect_within(&dir, 200)), ["/data/d39/venv"]);
}

/// A junction below an ignored directory is not followed either, nor is a
/// junction ever a root.
#[cfg(windows)]
#[test]
fn nothing_is_detected_through_a_junction() {
    let dir = temp("junction");
    repo(&dir, "via/\nlinked/\n");
    write(&dir, "elsewhere/inner/CACHEDIR.TAG", CACHEDIR_TAG);
    write(&dir, "elsewhere/CACHEDIR.TAG", CACHEDIR_TAG);
    std::fs::create_dir_all(dir.join("via")).unwrap();
    let junction = |link: &Path| {
        let out = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(dir.join("elsewhere"))
            .output()
            .unwrap();
        assert!(out.status.success(), "mklink /J: {out:?}");
    };
    let hop = dir.join("via").join("hop");
    junction(&hop);
    junction(&dir.join("linked"));
    assert_eq!(paths(&detect(&dir)), Vec::<String>::new());
    std::fs::remove_dir(&hop).unwrap();
    std::fs::remove_dir(dir.join("linked")).unwrap();
}
