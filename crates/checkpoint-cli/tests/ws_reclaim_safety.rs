//! What `ckpt ws reclaim` must not delete, proven through the compiled binary
//! on the paths a plain walk of the tree does not see: version-control
//! metadata and tracked files beneath `.ckptignore`d directories, and writes
//! that land after the rescue was verified. (Mount points are in
//! `ws_reclaim_mounts.rs`; crash windows in `ws_reclaim_crash.rs`.)
//!
//! Each test names a way data was lost, or could have been, and states what
//! is expected instead.
//!
//! Linux only, like the rest of the reclaim tests.
#![cfg(target_os = "linux")]
#![allow(dead_code)]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use std::fs;
use std::path::{Path, PathBuf};

use checkpoint_format::JsonValue;
use ws_sandbox::{
    get, git, git_available, int, json, repo, snapshot, text, with_origin, write, Sandbox,
};

fn blocker_codes(doc: &JsonValue) -> Vec<String> {
    get(doc, &["blockers"])
        .as_array()
        .unwrap()
        .iter()
        .map(|b| text(b, &["code"]).to_string())
        .collect()
}

fn blocker_messages(doc: &JsonValue) -> String {
    get(doc, &["blockers"])
        .as_array()
        .unwrap()
        .iter()
        .map(|b| text(b, &["message"]).to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A workspace `alpha` whose `.ckptignore` also ignores `third_party/`.
fn world(tag: &str) -> (Sandbox, PathBuf, String) {
    let sb = Sandbox::new(tag);
    let tree = sb.tree("alpha");
    write(&tree, ".ckptignore", "target/\nthird_party/\n");
    let id = sb.adopt(&tree);
    (sb, tree, id)
}

fn commit_in(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    write(dir, "lib.rs", "pub fn only_here() {}\n");
    git(dir, &["add", "-A"]);
    git(
        dir,
        &["commit", "-q", "-m", "a commit that exists nowhere else"],
    );
}

// ---------------------------------------------------------------------
// H2: a repository inside an ignored directory
// ---------------------------------------------------------------------

#[test]
fn a_repository_inside_an_ignored_directory_is_refused_not_deleted() {
    if !git_available() {
        return;
    }
    let (sb, tree, id) = world("ig-repo");
    // `third_party/` is ignored, so the walk never lists it: the repository
    // with a local-only commit is invisible to a status of the tree.
    commit_in(&tree.join("third_party/lib"));

    let dry = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
    let doc = json(&dry);
    assert_eq!(dry.code, 1, "{}{}", dry.stdout, dry.stderr);
    assert!(
        blocker_codes(&doc).contains(&"ws/nested-vcs-ignored".to_string()),
        "{}",
        dry.stdout
    );
    assert!(
        blocker_messages(&doc).contains("third_party/lib/.git"),
        "the path is named: {}",
        dry.stdout
    );

    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/nested-vcs-ignored"),
        "{}",
        out.stderr
    );
    // Nothing was touched: the repository and its only commit are intact.
    assert!(tree.join("third_party/lib/.git").exists());
    let log = git(&tree.join("third_party/lib"), &["log", "--format=%s"]);
    assert!(log.contains("exists nowhere else"), "{log}");
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
    assert!(!sb.ws_dir().join(".ckpt-trash").exists());
}

#[test]
fn every_kind_of_protected_metadata_inside_an_ignored_directory_is_refused() {
    // (what to create inside the ignored directory, how, the path that must
    // be named in the refusal)
    let cases: [(&str, &str, &str); 6] = [
        ("third_party/a/.git", "file", "third_party/a/.git"),
        ("third_party/b/.jj/repo/store", "file", "third_party/b/.jj"),
        ("third_party/c/.sl/store", "file", "third_party/c/.sl"),
        (
            "third_party/d/.checkpoint-workspace",
            "file",
            "third_party/d/.checkpoint-workspace",
        ),
        ("third_party/e/.git/HEAD", "file", "third_party/e/.git"),
        // A Checkpoints store: store.json beside heads/, records/, objects/.
        ("third_party/f/store.json", "store", "third_party/f"),
    ];
    for (path, how, named) in cases {
        let (sb, tree, id) = world("ig-kinds");
        match how {
            "store" => {
                let dir = tree.join(path).parent().unwrap().to_path_buf();
                write(&dir, "store.json", "{}");
                for sub in ["heads", "records", "objects"] {
                    fs::create_dir_all(dir.join(sub)).unwrap();
                }
            }
            _ => write(&tree, path, "x"),
        }
        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
        assert_eq!(out.code, 1, "{path}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/nested-vcs-ignored"),
            "{path}: {}",
            out.stderr
        );
        assert!(
            out.stderr.contains(named),
            "{path}: the offending path is named: {}",
            out.stderr
        );
        assert!(tree.join(path).exists(), "{path} was deleted");
        assert_eq!(text(&sb.record(&id), &["state"]), "ready");
    }
}

#[test]
fn ws_status_lists_metadata_hidden_under_an_ignored_directory() {
    let (sb, tree, _id) = world("ig-status");
    write(&tree, "third_party/lib/.git/HEAD", "ref: refs/heads/main\n");
    let out = sb.ckpt(&[
        "ws",
        "status",
        tree.to_str().unwrap(),
        "--store",
        sb.store().to_str().unwrap(),
        "--json",
    ]);
    let doc = json(&out);
    let paths: Vec<&str> = get(&doc, &["protected", "paths"])
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert!(
        paths.contains(&"third_party/lib/.git"),
        "status hides a repository: {paths:?}"
    );
    assert!(int(&doc, &["protected", "count"]) >= 1);
}

// ---------------------------------------------------------------------
// H3: tracked files beneath an ignored path
// ---------------------------------------------------------------------

/// A standalone clone, everything pushed (so only the files matter), whose
/// `.ckptignore` ignores `vendor/` and which TRACKS `vendor/dep.c`.
fn tracked_vendor(tag: &str) -> (Sandbox, PathBuf, String) {
    let sb = Sandbox::new(tag);
    let dir = repo(&sb, "main");
    write(&dir, ".ckptignore", "target/\nvendor/\n");
    write(&dir, "vendor/dep.c", "int dep(void) { return 1; }\n");
    write(
        &dir,
        "vendor/more/other.c",
        "int other(void) { return 2; }\n",
    );
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "vendor the dependency"]);
    with_origin(&sb, &dir, "main");
    let id = sb.adopt(&dir);
    (sb, dir, id)
}

#[test]
fn an_uncommitted_edit_to_a_tracked_file_under_an_ignored_path_is_refused() {
    if !git_available() {
        return;
    }
    for how in ["unstaged", "staged", "new-and-added"] {
        let (sb, dir, id) = tracked_vendor("ig-tracked");
        let edited = "int dep(void) { return 42; /* my local fix */ }\n";
        let (path, body) = match how {
            "new-and-added" => ("vendor/added.c", "int added(void);\n"),
            _ => ("vendor/dep.c", edited),
        };
        write(&dir, path, body);
        if how != "unstaged" {
            git(&dir, &["add", path]);
        }

        let dry = sb.ckpt(&["ws", "reclaim", "main", "--dry-run", "--json"]);
        let doc = json(&dry);
        assert_eq!(dry.code, 1, "{how}: {}{}", dry.stdout, dry.stderr);
        assert!(
            blocker_codes(&doc).contains(&"ws/modified-tracked-ignored".to_string()),
            "{how}: {}",
            dry.stdout
        );
        assert!(
            blocker_messages(&doc).contains(path),
            "{how}: {}",
            dry.stdout
        );

        let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
        assert_eq!(out.code, 1, "{how}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/modified-tracked-ignored"),
            "{how}: {}",
            out.stderr
        );
        // The edit is still on disk.
        assert_eq!(fs::read_to_string(dir.join(path)).unwrap(), body, "{how}");
        assert_eq!(text(&sb.record(&id), &["state"]), "ready", "{how}");
    }
}

#[test]
fn a_committed_unmodified_tracked_file_under_an_ignored_path_is_safe_to_reclaim() {
    if !git_available() {
        return;
    }
    // Git has these files, pushed: deleting them loses nothing.
    let (sb, dir, id) = tracked_vendor("ig-tracked-clean");
    let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!dir.exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

// ---------------------------------------------------------------------
// H123: untracked files beneath an ignored path
// ---------------------------------------------------------------------

/// `.ckptignore` matches an unanchored name in any directory, so `build/`
/// ignores a source package called `build` as well as the build output. A
/// new file there that git does not ignore is in no commit and, being
/// ignored, in no rescue: it is refused, in a standalone clone and in a
/// linked worktree alike.
#[test]
fn an_untracked_file_under_an_ignored_path_is_refused_not_deleted() {
    if !git_available() {
        return;
    }
    let new_work = "src/main/java/com/acme/build/NewWork.java";
    let body = "class NewWork { /* written today, committed nowhere */ }\n";
    for shape in ["clone", "linked"] {
        let sb = Sandbox::new("ig-untracked");
        let main = repo(&sb, "r1");
        write(&main, ".ckptignore", "target/\nbuild/\n");
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-q", "-m", "ignore build output"]);
        with_origin(&sb, &main, "r1");
        let (dir, name) = if shape == "linked" {
            let wt = sb.ws_dir().join("wt1");
            git(
                &main,
                &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
            );
            git(&main, &["push", "-q", "origin", "feat"]);
            (wt, "wt1")
        } else {
            (main, "r1")
        };
        write(&dir, new_work, body);
        // Build output git ignores too: deleting it is the point of reclaim.
        write(&dir, ".gitignore", "target/\n/build/\n");
        write(&dir, "build/out.class", "compiled\n");
        let status = git(&dir, &["status", "--porcelain", "--untracked-files=all"]);
        assert!(status.contains("NewWork.java"), "{shape}: {status}");
        assert!(!status.contains("out.class"), "{shape}: {status}");
        let id = sb.adopt(&dir);

        let dry = sb.ckpt(&["ws", "reclaim", name, "--dry-run", "--json"]);
        let doc = json(&dry);
        assert_eq!(dry.code, 1, "{shape}: {}{}", dry.stdout, dry.stderr);
        assert!(
            blocker_codes(&doc).contains(&"ws/untracked-ignored".to_string()),
            "{shape}: {}",
            dry.stdout
        );
        assert!(
            blocker_messages(&doc).contains(new_work),
            "{shape}: the path is named: {}",
            dry.stdout
        );
        // Git's own ignored output under the same root is not untracked
        // work and is not named.
        assert!(!blocker_messages(&doc).contains("out.class"), "{shape}");

        let out = sb.ckpt(&["ws", "reclaim", name, "--yes", "--json"]);
        assert_eq!(out.code, 1, "{shape}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/untracked-ignored"),
            "{shape}: {}",
            out.stderr
        );
        assert_eq!(
            fs::read_to_string(dir.join(new_work)).unwrap(),
            body,
            "{shape}"
        );
        assert_eq!(text(&sb.record(&id), &["state"]), "ready", "{shape}");
    }
}

// ---------------------------------------------------------------------
// H4: the plan says everything it will free
// ---------------------------------------------------------------------

#[test]
fn the_plan_lists_every_ignored_root_sorted_and_names_the_policy_file() {
    let sb = Sandbox::new("plan-roots");
    let tree = sb.tree("alpha");
    write(&tree, ".ckptignore", "target/\n*.cache/\n");
    // 25 ignored roots besides `target/`, each a different size.
    for n in 0..25 {
        write(
            &tree,
            &format!("a{n:02}.cache/blob"),
            &"x".repeat(100 + n * 10),
        );
    }
    sb.adopt(&tree);

    // Human: the first 20 by path, then how many more there are.
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    for n in 0..20 {
        assert!(
            out.stdout.contains(&format!("a{n:02}.cache")),
            "root a{n:02}.cache is not listed:\n{}",
            out.stdout
        );
    }
    assert!(!out.stdout.contains("a20.cache"), "{}", out.stdout);
    assert!(
        out.stdout.contains("and 6 more (see --json)"),
        "26 roots, 20 shown:\n{}",
        out.stdout
    );
    // The roots are in path order, not size order.
    let at = |needle: &str| out.stdout.find(needle).unwrap();
    assert!(at("a00.cache") < at("a01.cache") && at("a18.cache") < at("a19.cache"));
    // Which file the policy came from.
    let policy = tree.join(".ckptignore");
    assert!(
        out.stdout.contains(policy.to_str().unwrap()),
        "the plan does not name {}:\n{}",
        policy.display(),
        out.stdout
    );

    // JSON: all of them, sorted by path, each with its counts.
    let doc = json(&sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]));
    let rows = get(&doc, &["ignored", "paths"]).as_array().unwrap();
    assert_eq!(rows.len(), 26);
    let paths: Vec<&str> = rows.iter().map(|r| text(r, &["path"])).collect();
    let mut sorted = paths.clone();
    sorted.sort_unstable();
    assert_eq!(paths, sorted, "sorted by path");
    assert_eq!(paths[0], "a00.cache");
    assert_eq!(paths[25], "target");
    assert_eq!(int(&rows[3], &["files"]), 1);
    assert_eq!(int(&rows[3], &["bytes"]), 130);
    assert_eq!(int(&doc, &["ignored", "roots"]), 26);
    assert_eq!(
        text(&doc, &["ignored", "policy_file"]),
        policy.to_str().unwrap()
    );
}

#[test]
fn a_plan_with_nothing_ignored_says_there_is_no_policy_to_name() {
    let sb = Sandbox::new("plan-nopolicy");
    let tree = sb.ws_dir().join("bare");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    sb.adopt(&tree);
    let doc = json(&sb.ckpt(&["ws", "reclaim", "bare", "--dry-run", "--json"]));
    assert!(get(&doc, &["ignored", "policy_file"]).as_str().is_none());
    assert!(get(&doc, &["ignored", "paths"])
        .as_array()
        .unwrap()
        .is_empty());
    let out = sb.ckpt(&["ws", "reclaim", "bare", "--dry-run"]);
    assert!(out.stdout.contains("no .ckptignore"), "{}", out.stdout);
}

// ---------------------------------------------------------------------
// H5: writes after the last verification
// ---------------------------------------------------------------------

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PAUSE: &str = "ws-reclaim:deleting-recorded-before-delete";

/// A process that holds the tree as its working directory and does what it
/// is told when it is told, so a test can play "a writer that kept running"
/// at an exact point instead of sleeping and hoping. `script` runs in `sh`
/// after one line arrives on its stdin; it prints `done` when finished.
struct Writer {
    child: Child,
    lines: BufReader<std::process::ChildStdout>,
}

impl Writer {
    fn start(tree: &Path, script: &str) -> Writer {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(format!("read go; {script}; echo done"))
            .current_dir(tree)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn the writer");
        let lines = BufReader::new(child.stdout.take().unwrap());
        Writer { child, lines }
    }

    /// Release the writer and wait until it has finished writing.
    fn go(&mut self) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "go").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        self.lines.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "done", "the writer did not finish");
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Run `ws reclaim alpha --yes` paused at the point after the last
/// verification and before the first removal; `during` runs there.
fn reclaim_paused(sb: &Sandbox, during: impl FnOnce()) -> ws_sandbox::Out {
    let signal = sb.0.join("pause.signal");
    let release = sb.0.join("pause.release");
    let child = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(["ws", "reclaim", "alpha", "--yes", "--json"])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", PAUSE)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ckpt");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "the pause seam never engaged");
        std::thread::sleep(Duration::from_millis(5));
    }
    during();
    fs::write(&release, b"go\n").unwrap();
    let output = child.wait_with_output().unwrap();
    ws_sandbox::Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The pause register law (as for the other pause slices): the seam these
/// suites arm is exactly the declared `ws reclaim` pause point, so a
/// misspelt or retired name cannot leave the interleaving silently untested.
#[test]
fn the_declared_ws_pause_points_are_exactly_the_one_these_suites_arm() {
    assert_eq!(
        checkpoint_format::seam::WS_PAUSE_POINTS,
        &[PAUSE, PAUSE_GIT_STANDING, PAUSE_BEFORE_RENAME, PAUSE_LOCKED]
    );
    assert!(checkpoint_format::seam::PAUSE_POINTS.contains(&PAUSE));
    assert!(checkpoint_format::seam::PAUSE_POINTS.contains(&PAUSE_GIT_STANDING));
    assert!(checkpoint_format::seam::PAUSE_POINTS.contains(&PAUSE_BEFORE_RENAME));
    assert!(checkpoint_format::seam::PAUSE_POINTS.contains(&PAUSE_LOCKED));
}

fn trash_tree(sb: &Sandbox) -> PathBuf {
    fs::read_dir(sb.ws_dir().join(".ckpt-trash"))
        .expect("the tree is in the trash area")
        .next()
        .unwrap()
        .unwrap()
        .path()
}

#[test]
fn a_file_written_after_the_last_verification_stops_the_delete_and_is_rescued_on_finish() {
    let sb = Sandbox::new("late-write");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    // The writer holds the tree as its cwd, so after the rename into the
    // trash it is still writing in the SAME directory: a brand-new file and
    // an append to a file the rescue already holds.
    let mut writer = Writer::start(&tree, "echo late > late.txt; echo more >> src/lib.rs");

    let out = reclaim_paused(&sb, || writer.go());
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/changed-after-verify"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("ckpt ws reclaim alpha --store=") && out.stderr.contains("--yes"),
        "the message gives the command that finishes it: {}",
        out.stderr
    );

    // Nothing that mismatched was deleted: both files are still in the
    // trash, with the writer's bytes.
    let trash = trash_tree(&sb);
    assert_eq!(
        fs::read_to_string(trash.join("late.txt")).unwrap(),
        "late\n"
    );
    assert_eq!(
        fs::read_to_string(trash.join("src/lib.rs")).unwrap(),
        "pub fn a() {}\nmore\n"
    );
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "reclaiming");
    assert_eq!(text(&record, &["reclaim", "phase"]), "deleting");
    assert!(
        text(&record, &["reclaim", "note"]).contains("after the tree was verified"),
        "the record says why it stopped"
    );

    // Finishing re-rescues what changed, then deletes.
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!sb.ws_dir().join(".ckpt-trash").exists());
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "reclaimed");
    // The rescue is two checkpoints and the record says so.
    assert!(
        text(&record, &["reclaim", "note"]).contains("second checkpoint"),
        "{}",
        text(&record, &["reclaim", "note"])
    );
    let restored = sb.restored(&id, &sb.0.join("restored"));
    let get_file = |name: &str| {
        restored
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, body)| body.as_str())
    };
    assert_eq!(get_file("late.txt"), Some("late\n"), "{restored:?}");
    assert_eq!(get_file("src/lib.rs"), Some("pub fn a() {}\nmore\n"));
}

#[test]
fn files_written_late_inside_an_ignored_root_are_freed_without_stopping() {
    let sb = Sandbox::new("late-ignored");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    // `target/` is ignored: build output arriving late is exactly what the
    // plan said would be freed unsaved. A new empty directory carries no
    // data either.
    let mut writer = Writer::start(
        &tree,
        "echo obj > target/late.o; mkdir target/newdir; echo x > target/newdir/y; mkdir fresh-empty",
    );
    let out = reclaim_paused(&sb, || writer.go());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!sb.ws_dir().join(".ckpt-trash").exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

#[test]
fn a_nested_repository_that_appears_late_in_an_ignored_root_stops_the_delete() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("late-repo");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let mut writer = Writer::start(
        &tree,
        "mkdir -p target/late/lib && git init -q target/late/lib",
    );
    let out = reclaim_paused(&sb, || writer.go());
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    // The last look before the first unlink now sees it (it used to be the
    // delete's own walk that stopped on it, as ws/changed-after-verify):
    // either way nothing is deleted and the repository stays.
    assert!(
        out.stderr.contains("ws/nested-vcs-ignored"),
        "{}",
        out.stderr
    );
    assert!(trash_tree(&sb).join("target/late/lib/.git").exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");
}

// ---------------------------------------------------------------------
// H5, the same class as restore S2-1 (PR #4 review 2, item 3): a write that
// moves no stamp
// ---------------------------------------------------------------------

/// A shared, writable memory mapping of a file, held by the test process
/// ("a program that keeps a database open"). A store into a page that is
/// already dirty makes no system call and moves neither time.
mod mapped {
    use std::os::fd::AsRawFd;

    extern "C" {
        fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut u8;
        fn munmap(addr: *mut u8, len: usize) -> i32;
    }

    pub struct Mapped {
        ptr: *mut u8,
        len: usize,
        _file: std::fs::File,
    }

    impl Mapped {
        pub fn open(path: &std::path::Path) -> Mapped {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            let len = file.metadata().unwrap().len() as usize;
            // Safety: a fresh shared mapping of an open file of `len` bytes;
            // used only through `write` (bounds-checked), unmapped on drop.
            let ptr = unsafe { mmap(std::ptr::null_mut(), len, 0x3, 0x1, file.as_raw_fd(), 0) };
            assert_ne!(ptr as isize, -1, "mmap failed");
            Mapped {
                ptr,
                len,
                _file: file,
            }
        }

        pub fn write(&self, at: usize, bytes: &[u8]) {
            assert!(at + bytes.len() <= self.len);
            // Safety: the range is inside the live mapping.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(at), bytes.len()) };
        }
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            // Safety: unmapping exactly what `open` mapped.
            unsafe { munmap(self.ptr, self.len) };
        }
    }
}

/// H75 (docs/HAZARDS.md). A program with the file mapped stores into a page
/// that is already dirty AFTER the last verification: no time moves and the
/// stat identity (size, times, inode) matches. `ws reclaim` used to accept
/// that identity as proof and deleted bytes that were in no rescue (exit 0,
/// `db.bin` gone with `SECOND` in it). The delete now compares every saved
/// file's content, on the handle it removes, with the digest the rescue
/// manifest holds (the restore executor's last look, H74), and stops.
#[test]
fn a_write_through_a_memory_mapping_after_the_last_verification_stops_the_delete() {
    let sb = Sandbox::new("late-mmap");
    let tree = sb.tree("alpha");
    write(&tree, "db.bin", &"A".repeat(8192));
    let id = sb.adopt(&tree);
    let map = mapped::Mapped::open(&tree.join("db.bin"));
    map.write(0, b"FIRST");
    // Older than the 2 s racy margin: the file is compared by stamp only.
    std::thread::sleep(Duration::from_millis(2600));

    let out = reclaim_paused(&sb, || map.write(100, b"SECOND"));
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/changed-after-verify"),
        "the reclaim deleted a file that changed after it was verified: {}{}",
        out.stdout,
        out.stderr
    );
    let trash = trash_tree(&sb);
    let kept = fs::read_to_string(trash.join("db.bin")).unwrap();
    assert!(kept.contains("SECOND"), "{kept:?}");
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");
}

// ---------------------------------------------------------------------
// R13 residual (PR #4 review 2, item 4): the reclaim holds the restore guard
// ---------------------------------------------------------------------

/// A restore is running (it holds the restore guard exclusively): a reclaim
/// is refused as running, a dry run of it too, and both go through once the
/// restore is done. A reclaim that is working holds the guard shared, so a
/// restore cannot start under it either.
#[test]
fn ws_reclaim_is_refused_while_a_restore_is_running_and_excludes_one_while_it_works() {
    let sb = Sandbox::new("reclaim-guard");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    // The project has a saved README; edit it so a restore has work.
    fs::write(sb.project().join("README.md"), "edited\n").unwrap();

    let signal = sb.0.join("restore.signal");
    let release = sb.0.join("restore.release");
    let child = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(["restore-files", "main", "--yes", "--confirm-unusual"])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", "restore:rescued-before-intent")
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ckpt");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "the pause seam never engaged");
        std::thread::sleep(Duration::from_millis(5));
    }
    for args in [
        vec!["ws", "reclaim", "alpha", "--yes", "--json"],
        vec!["ws", "reclaim", "alpha", "--dry-run", "--json"],
    ] {
        let out = sb.ckpt(&args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("restore/another-restore-running"),
            "{args:?}: {}{}",
            out.stdout,
            out.stderr
        );
    }
    assert!(tree.join("src/lib.rs").exists(), "nothing was reclaimed");
    fs::write(&release, b"go\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));

    // And the reclaim, holding the guard, is not overtaken by a restore: the
    // restore paused-free attempt below runs while a reclaim is paused.
    let during = || {
        let out = sb.ckpt(&["restore-files", "main", "--yes", "--confirm-unusual"]);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("restore/another-restore-running"),
            "{}{}",
            out.stdout,
            out.stderr
        );
    };
    let out = reclaim_paused(&sb, during);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

// ---------------------------------------------------------------------
// H7: resume edge cases
// ---------------------------------------------------------------------

/// Stop a reclaim right after `phase: deleting` is recorded: the tree is in
/// the trash, verified, with nothing deleted yet.
fn crash_in_deleting(sb: &Sandbox) {
    let out = sb.ckpt_crash(
        "ws-reclaim:deleting-recorded-nothing-deleted",
        &["ws", "reclaim", "alpha", "--yes", "--json"],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "the child did not die at the seam: {}{}",
        out.stdout,
        out.stderr
    );
}

/// Replace `"<key>": "<text>"` in a record's JSON with `"<key>": null`.
fn null_out(sb: &Sandbox, id: &str, key: &str) {
    let path = sb.store().join("workspaces").join(format!("{id}.json"));
    let body = fs::read_to_string(&path).unwrap();
    let at = body.find(&format!("\"{key}\"")).expect("the key is there");
    let colon = at + body[at..].find(':').unwrap() + 1;
    let open = colon + body[colon..].find('"').unwrap();
    let close = open + 1 + body[open + 1..].find('"').unwrap();
    let edited = format!("{} null{}", &body[..colon], &body[close + 1..]);
    fs::write(&path, edited).unwrap();
}

#[test]
fn a_resume_in_the_trash_with_no_recorded_identity_is_cannot_tell_not_skipped() {
    let sb = Sandbox::new("resume-noident");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    crash_in_deleting(&sb);
    null_out(&sb, &id, "dir_identity");
    let trash = trash_tree(&sb);
    // An impostor would have been deleted: the identity check was skipped.
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    // One envelope on stdout, like every other refusal; not REFUSED text.
    let envelope = json(&out);
    assert_eq!(get(&envelope, &["ok"]), &JsonValue::Bool(false));
    assert_eq!(text(&envelope, &["code"]), "ws/cannot-tell");
    assert_eq!(int(&envelope, &["exit"]), 3);
    assert!(
        text(&envelope, &["message"]).contains("identity"),
        "{}",
        out.stdout
    );
    assert!(trash.join("src/lib.rs").exists(), "nothing was touched");
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");
}

/// The path of the head file of `id`.
fn head_file(sb: &Sandbox, id: &str) -> PathBuf {
    sb.store()
        .join("heads")
        .join(checkpoint_format::heads::head_filename(id).unwrap())
}

#[test]
fn a_gone_tree_with_a_broken_rescue_is_damaged_never_reclaimed() {
    for how in ["head-missing", "object-missing"] {
        let sb = Sandbox::new("resume-damaged");
        let tree = sb.tree("alpha");
        let id = sb.adopt(&tree);
        crash_in_deleting(&sb);
        // The tree in the trash is removed by hand, and something else now
        // stands at the original path.
        // The replacement is created BEFORE the trash copy is removed, so the
        // two never share an inode: on ext4 a freed directory inode is reused
        // at once, and a replacement that inherited the recorded identity
        // would be (correctly) judged to be the workspace's own tree.
        write(&tree, "someone-elses.txt", "not the workspace's tree\n");
        fs::remove_dir_all(trash_tree(&sb)).unwrap();
        match how {
            "head-missing" => fs::remove_file(head_file(&sb, &id)).unwrap(),
            _ => {
                // Every object the rescue names is gone from the store.
                let objects = ws_sandbox::files_under(&sb.store().join("objects"));
                assert!(!objects.is_empty(), "the store holds objects");
                for (name, _) in objects {
                    fs::remove_file(sb.store().join("objects").join(name)).unwrap();
                }
            }
        }

        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
        assert_ne!(out.code, 0, "{how}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/reclaim-damaged"),
            "{how}: {}",
            out.stderr
        );
        let record = sb.record(&id);
        assert_eq!(text(&record, &["state"]), "damaged", "{how}");
        assert!(
            !text(&record, &["reclaim", "note"]).is_empty(),
            "{how}: the record says what is wrong"
        );
        // It is reported by `ws list`, and the other directory is untouched.
        let list = sb.ckpt(&["ws", "list"]);
        assert!(list.stdout.contains("DAMAGED"), "{how}: {}", list.stdout);
        assert_eq!(
            fs::read_to_string(tree.join("someone-elses.txt")).unwrap(),
            "not the workspace's tree\n"
        );
        // A damaged reclaim is not retried as if it were fresh.
        let again = sb.ckpt(&["ws", "reclaim", "alpha", "--yes"]);
        assert_eq!(again.code, 1, "{how}: {}{}", again.stdout, again.stderr);
        assert!(
            again.stderr.contains("ws/reclaim-damaged"),
            "{how}: {}",
            again.stderr
        );
    }
}

#[test]
fn a_gone_tree_with_an_intact_rescue_is_reclaimed_and_the_other_directory_is_left_alone() {
    let sb = Sandbox::new("resume-gone-ok");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    crash_in_deleting(&sb);
    // Create the replacement before removing the trash copy, so the two never
    // share an inode (ext4 reuses a freed directory inode at once).
    write(&tree, "someone-elses.txt", "not the workspace's tree\n");
    fs::remove_dir_all(trash_tree(&sb)).unwrap();

    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
    assert_eq!(
        fs::read_to_string(tree.join("someone-elses.txt")).unwrap(),
        "not the workspace's tree\n"
    );
    // The rescue it relied on is whole.
    let restored = sb.restored(&id, &sb.0.join("restored"));
    assert!(
        restored.iter().any(|(n, _)| n == "src/lib.rs"),
        "{restored:?}"
    );
}

// ---------------------------------------------------------------------
// Review round: git facts that cannot be obtained
// ---------------------------------------------------------------------

#[test]
fn a_repository_whose_git_status_fails_is_cannot_tell_never_ok() {
    if !git_available() {
        return;
    }
    for with_ignored_edit in [true, false] {
        let (sb, dir, id) = tracked_vendor("git-broken");
        if with_ignored_edit {
            write(
                &dir,
                "vendor/dep.c",
                "int dep(void) { return 42; /* local fix */ }\n",
            );
        }
        // A corrupt index: `git status` and `git ls-files` fail.
        fs::write(dir.join(".git/index"), b"this is not an index file").unwrap();

        let dry = sb.ckpt(&["ws", "reclaim", "main", "--dry-run", "--json"]);
        assert_eq!(
            dry.code, 3,
            "{with_ignored_edit}: {}{}",
            dry.stdout, dry.stderr
        );
        let doc = json(&dry);
        assert_eq!(text(&doc, &["verdict"]), "cannot_tell", "{}", dry.stdout);
        let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
        assert_eq!(
            out.code, 3,
            "{with_ignored_edit}: {}{}",
            out.stdout, out.stderr
        );
        assert!(dir.join("vendor/dep.c").exists());
        assert_eq!(text(&sb.record(&id), &["state"]), "ready");
    }
}

#[test]
fn hard_linked_files_do_not_stop_the_delete() {
    let sb = Sandbox::new("hardlinks");
    let tree = sb.tree("alpha");
    // A pnpm-style store: several names for one inode. Unlinking one name
    // changes the others' ctime, which says nothing about their content.
    for n in 0..5 {
        fs::hard_link(
            tree.join("docs/notes.md"),
            tree.join(format!("docs/link{n}.md")),
        )
        .unwrap();
    }
    let id = sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
    let restored = sb.restored(&id, &sb.0.join("restored"));
    assert_eq!(
        restored
            .iter()
            .filter(|(n, _)| n.starts_with("docs/"))
            .count(),
        6,
        "{restored:?}"
    );
}

#[test]
fn a_resumed_delete_refuses_when_the_store_can_no_longer_serve_the_rescue() {
    let sb = Sandbox::new("resume-objects");
    let tree = sb.tree("alpha");
    // Big enough to be stored as its own loose object, not inside a pack.
    let big = "0123456789abcdef".repeat(100_000);
    write(&tree, "docs/big.txt", &big);
    let id = sb.adopt(&tree);
    crash_in_deleting(&sb);
    // The tree is still whole in the trash, but the rescue's objects are gone
    // from the store: deleting now would destroy the only copy.
    // Only the CONTENT of docs/big.txt is removed, so the manifests still
    // read and the tree still compares equal: nothing but an object check
    // notices.
    let digest = checkpoint_format::sha256_hex(big.as_bytes());
    let mut removed = 0;
    for (name, _) in ws_sandbox::files_under(&sb.store().join("objects")) {
        if name.replace('/', "").ends_with(&digest) {
            fs::remove_file(sb.store().join("objects").join(name)).unwrap();
            removed += 1;
        }
    }
    assert_eq!(removed, 1, "the blob for docs/big.txt is a loose object");
    let trash = trash_tree(&sb);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("ws/rescue-unverified"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(trash.join("src/lib.rs").exists(), "nothing was deleted");
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");
}

#[test]
fn other_version_control_shapes_under_an_ignored_directory_are_refused_too() {
    let cases: [(&str, &str, &str); 7] = [
        ("third_party/a/.hg/store/data", "file", "third_party/a/.hg"),
        ("third_party/b/.svn/wc.db", "file", "third_party/b/.svn"),
        ("third_party/c/.bzr/branch", "file", "third_party/c/.bzr"),
        // Case variants (a case-insensitive volume would treat them as the
        // real names).
        ("third_party/d/.GIT/HEAD", "file", "third_party/d/.GIT"),
        ("third_party/e/.Hg/store", "file", "third_party/e/.Hg"),
        // A bare repository: HEAD beside objects/ and refs/, no .git at all.
        ("third_party/f/HEAD", "bare", "third_party/f"),
        (
            "third_party/g/.Checkpoint-Workspace",
            "file",
            "third_party/g/.Checkpoint-Workspace",
        ),
    ];
    for (path, how, named) in cases {
        let (sb, tree, id) = world("ig-wide");
        write(&tree, path, "x");
        if how == "bare" {
            let dir = tree.join(path).parent().unwrap().to_path_buf();
            for sub in ["objects", "refs"] {
                fs::create_dir_all(dir.join(sub)).unwrap();
            }
        }
        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
        assert_eq!(out.code, 1, "{path}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/nested-vcs-ignored"),
            "{path}: {}",
            out.stderr
        );
        assert!(out.stderr.contains(named), "{path}: {}", out.stderr);
        assert!(tree.join(path).exists(), "{path} was deleted");
        assert_eq!(text(&sb.record(&id), &["state"]), "ready");
    }
}

#[test]
fn tracked_files_git_was_told_not_to_watch_under_an_ignored_path_are_refused() {
    if !git_available() {
        return;
    }
    for flag in ["--skip-worktree", "--assume-unchanged"] {
        let (sb, dir, id) = tracked_vendor("ig-hidden");
        git(&dir, &["update-index", flag, "vendor/dep.c"]);
        // The edit is invisible to git status: that is the point.
        write(
            &dir,
            "vendor/dep.c",
            "int dep(void) { return 42; /* local fix */ }\n",
        );
        let status = git(&dir, &["status", "--porcelain"]);
        assert!(!status.contains("vendor"), "{flag}: git sees it: {status}");

        let dry = sb.ckpt(&["ws", "reclaim", "main", "--dry-run", "--json"]);
        assert_eq!(dry.code, 1, "{flag}: {}{}", dry.stdout, dry.stderr);
        assert!(
            blocker_codes(&json(&dry)).contains(&"ws/hidden-changes-ignored".to_string()),
            "{flag}: {}",
            dry.stdout
        );
        assert!(blocker_messages(&json(&dry)).contains("vendor/dep.c"));
        let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
        assert_eq!(out.code, 1, "{flag}: {}{}", out.stdout, out.stderr);
        assert!(dir.join("vendor/dep.c").exists());
        assert_eq!(text(&sb.record(&id), &["state"]), "ready");
    }
}

// ---------------------------------------------------------------------
// H29: git facts are checked again after the tree has moved
// ---------------------------------------------------------------------

/// Where the tree of a stopped reclaim sits in the trash area.
fn trash_of(parent: &Path) -> PathBuf {
    fs::read_dir(parent.join(".ckpt-trash"))
        .expect("the tree is in the trash area")
        .next()
        .unwrap()
        .unwrap()
        .path()
}

// ---------------------------------------------------------------------
// H136: a file left at a private name by a stopped guarded removal
// ---------------------------------------------------------------------

/// The guarded removal moves each file aside to `ckpt-aside-<pid>-<rand>.tmp`
/// before it unlinks it. A reclaim killed in between (or a file that could
/// not be put back) leaves that name in the trashed tree, holding bytes no
/// rescue may hold. The resume refuses, names it, and deletes nothing more:
/// under a policy that ignores `*.tmp` it would have been deleted as build
/// output, and under one that does not it would have been saved under its
/// private name, where a restore would not bring the file back as itself.
#[test]
fn a_file_left_at_a_private_name_stops_the_resumed_delete() {
    for (policy, name) in [
        ("target/\n*.tmp\n", "src/ckpt-aside-999-deadbeef.tmp"),
        ("target/\n", "src/ckpt-aside-999-deadbeef.tmp"),
        ("target/\n*-*\n", "src/ckpt-recovered-999-deadbeef-notes.md"),
        // Beneath an ignored directory, where only the delete itself looks.
        ("target/\n", "target/deep/ckpt-aside-999-deadbeef.tmp"),
    ] {
        let sb = Sandbox::new("aside-left");
        let tree = sb.tree("alpha");
        write(&tree, ".ckptignore", policy);
        let id = sb.adopt(&tree);
        let out = sb.ckpt_crash(
            "ws-reclaim:mid-delete",
            &["ws", "reclaim", "alpha", "--yes", "--json"],
        );
        assert!(
            out.stdout.contains("CRASH-POINT"),
            "{policy:?}: {}{}",
            out.stdout,
            out.stderr
        );
        let trash = trash_of(tree.parent().unwrap());
        write(&trash, name, "NEW WORK\n");

        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
        assert_ne!(out.code, 0, "{policy:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/aside-entry"),
            "{policy:?}: {}",
            out.stderr
        );
        assert!(
            out.stderr.contains(name),
            "{policy:?}: the path is named: {}",
            out.stderr
        );
        assert_eq!(
            fs::read_to_string(trash.join(name)).unwrap(),
            "NEW WORK\n",
            "{policy:?}"
        );
        assert_eq!(
            text(&sb.record(&id), &["state"]),
            "reclaiming",
            "{policy:?}"
        );
        // Nothing was saved under the private name either.
        let back = sb.restored(&id, &sb.0.join("restored"));
        assert!(
            back.iter().all(|(p, _)| !p.contains("ckpt-")),
            "{policy:?}: {back:?}"
        );
    }
}

/// A fresh reclaim: a private name that appears inside an ignored directory
/// after the move into the trash, when the rescue is final and just before
/// the first unlink, is seen by the last look, which measures the ignored
/// paths. Refused, the delete never begins, nothing is deleted.
#[test]
fn a_private_name_written_into_an_ignored_directory_before_the_first_unlink_is_refused() {
    for planted in [
        "target/deep/er/ckpt-aside-999-deadbeef.tmp",
        "target/ckpt-recovered-999-deadbeef-out/obj.o",
    ] {
        let sb = Sandbox::new("aside-fresh");
        let tree = sb.tree("alpha");
        let id = sb.adopt(&tree);
        let parent = tree.parent().unwrap().to_path_buf();
        let mut before = Vec::new();
        let out = reclaim_paused(&sb, || {
            let trash = trash_of(&parent);
            write(&trash, planted, "NEW WORK\n");
            before = snapshot(&trash);
        });
        assert_ne!(out.code, 0, "{planted}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/aside-entry"),
            "{planted}: {}",
            out.stderr
        );
        assert!(
            out.stderr.contains("so nothing saves or deletes it"),
            "{planted}: refused by the look, not by the delete: {}",
            out.stderr
        );
        assert_eq!(snapshot(&trash_of(&parent)), before, "{planted}");
        let record = sb.record(&id);
        assert_eq!(
            get(&record, &["reclaim", "delete_started"]),
            &JsonValue::Bool(false),
            "{planted}: the delete never began"
        );
    }
}

/// The places only a walk of every name sees: a private name deep inside an
/// ignored directory, and a directory with such a name (in the project and
/// in an ignored directory). Each is refused before anything is unlinked:
/// by the plan, and, for one that appears in the trash after the rescue was
/// final, by the resume before its delete begins. The tree is whole.
#[test]
fn a_private_name_anywhere_is_refused_before_anything_is_deleted() {
    let cases = [
        "target/deep/er/ckpt-aside-999-deadbeef.tmp",
        "src/ckpt-aside-999-deadbeef.tmp/lib.rs",
        "target/ckpt-recovered-999-deadbeef-out/obj.o",
    ];
    for planted in cases {
        // At plan time: the dry run names it, and `--yes` touches nothing.
        let sb = Sandbox::new("aside-plan");
        let tree = sb.tree("alpha");
        let id = sb.adopt(&tree);
        write(&tree, planted, "NEW WORK\n");
        let before = snapshot(&tree);
        let dry = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
        assert_eq!(dry.code, 1, "{planted}: {}{}", dry.stdout, dry.stderr);
        assert!(
            blocker_codes(&json(&dry)).contains(&"ws/aside-entry".to_string()),
            "{planted}: {}",
            dry.stdout
        );
        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
        assert_ne!(out.code, 0, "{planted}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("ws/aside-entry"),
            "{planted}: {}",
            out.stderr
        );
        assert_eq!(snapshot(&tree), before, "{planted}: the tree is whole");
        assert_eq!(text(&sb.record(&id), &["state"]), "ready", "{planted}");

        // On resume: it appears after the rescue was final, before the
        // delete began (the last look refuses it) or after it began (the
        // resume looks inside the ignored paths before its next unlink).
        for (seam, began) in [
            ("ws-reclaim:deleting-recorded-nothing-deleted", false),
            ("ws-reclaim:mid-delete", true),
        ] {
            let sb = Sandbox::new("aside-resume");
            let tree = sb.tree("alpha");
            let id = sb.adopt(&tree);
            let out = sb.ckpt_crash(seam, &["ws", "reclaim", "alpha", "--yes", "--json"]);
            assert!(
                out.stdout.contains("CRASH-POINT"),
                "{planted} {seam}: {}",
                out.stdout
            );
            let trash = trash_of(tree.parent().unwrap());
            write(&trash, planted, "NEW WORK\n");
            let before = snapshot(&trash);
            let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
            assert_ne!(
                out.code, 0,
                "{planted} {seam}: {}{}",
                out.stdout, out.stderr
            );
            assert!(
                out.stderr.contains("ws/aside-entry"),
                "{planted} {seam}: {}",
                out.stderr
            );
            assert!(
                out.stderr.contains(planted.rsplit_once('/').unwrap().0),
                "{planted} {seam}: the path is named: {}",
                out.stderr
            );
            // Refused by the look before the delete, not by the delete
            // meeting it part way (which says "so it was not deleted").
            assert!(
                out.stderr.contains("so nothing saves or deletes it"),
                "{planted} {seam}: {}",
                out.stderr
            );
            assert_eq!(
                snapshot(&trash),
                before,
                "{planted} {seam}: nothing more was deleted"
            );
            let record = sb.record(&id);
            assert_eq!(text(&record, &["state"]), "reclaiming", "{planted} {seam}");
            assert_eq!(
                get(&record, &["reclaim", "delete_started"]),
                &JsonValue::Bool(began),
                "{planted} {seam}"
            );
        }
    }
}

#[test]
fn history_that_appears_between_the_plan_and_the_delete_moves_the_tree_back() {
    if !git_available() {
        return;
    }
    // (what lands in the tree after the plan, the code that must refuse it)
    for (what, code) in [
        ("commit", "ws/clone-unpushed-commits"),
        ("edit-ignored", "ws/modified-tracked-ignored"),
        ("nested-repo", "ws/nested-vcs-ignored"),
        ("untracked-ignored", "ws/untracked-ignored"),
    ] {
        let (sb, dir, id) = tracked_vendor("h29");
        // The plan said ok; the tree moved into the trash; then it stops.
        let out = sb.ckpt_crash(
            "ws-reclaim:renamed-to-trash-unverified",
            &["ws", "reclaim", "main", "--yes", "--json"],
        );
        assert!(
            out.stdout.contains("CRASH-POINT"),
            "{what}: {}{}",
            out.stdout,
            out.stderr
        );
        let parent = dir.parent().unwrap().to_path_buf();
        let trash = trash_of(&parent);
        match what {
            "commit" => {
                write(
                    &trash,
                    "src/main.rs",
                    "fn main() { /* a new local commit */ }\n",
                );
                git(&trash, &["commit", "-q", "-am", "local only"]);
            }
            "edit-ignored" => write(&trash, "vendor/dep.c", "int dep(void) { return 42; }\n"),
            "untracked-ignored" => write(&trash, "vendor/new.c", "int new_work(void);\n"),
            _ => {
                fs::create_dir_all(trash.join("vendor/inner")).unwrap();
                git(&trash.join("vendor/inner"), &["init", "-q", "-b", "main"]);
            }
        }
        let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
        assert_eq!(out.code, 1, "{what}: {}{}", out.stdout, out.stderr);
        assert!(out.stderr.contains(code), "{what}: {}", out.stderr);
        // The tree is back where it was, with everything; nothing deleted.
        assert!(
            dir.join("src/main.rs").exists(),
            "{what}: the tree was not moved back"
        );
        assert!(dir.join("vendor/dep.c").exists());
        assert!(!parent.join(".ckpt-trash").join("x").exists());
        assert_eq!(text(&sb.record(&id), &["state"]), "ready", "{what}");
        if what == "commit" {
            let log = git(&dir, &["log", "--format=%s", "-1"]);
            assert!(log.contains("local only"), "{log}");
        }
    }
}

// ---------------------------------------------------------------------
// The RESOLVED policy drives every ignored-root decision
// ---------------------------------------------------------------------

/// A project whose `.ckptignore` is the only policy anywhere (the trees
/// adopted under it have none of their own).
fn project_policy_world(tag: &str, policy: &str) -> Sandbox {
    let sb = Sandbox::new(tag);
    write(&sb.project(), ".ckptignore", policy);
    let root = sb.project();
    let out = sb.ckpt(&["save", "--files", "--root", root.to_str().unwrap()]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    sb
}

#[test]
fn an_inherited_policy_drives_the_ignored_root_checks_and_the_delete_witness() {
    // 1. Nested-VCS detection under an ignored root, where "ignored" comes
    //    only from the PROJECT's file. Judged by the tree's own (absent)
    //    file, `third_party/` is project data and the repository inside it
    //    would be the generic nested-vcs refusal, not this one.
    let sb = project_policy_world("inherit-vcs", "target/\nthird_party/\n");
    let tree = sb.ws_dir().join("alpha");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    write(&tree, "third_party/lib/.git/HEAD", "ref: refs/heads/main\n");
    sb.adopt(&tree);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let envelope = json(&out);
    assert_eq!(
        text(&envelope, &["code"]),
        "ws/nested-vcs-ignored",
        "{}",
        out.stdout
    );
    assert!(text(&envelope, &["message"]).contains("third_party/lib/.git"));
    assert!(tree.join("third_party/lib/.git/HEAD").exists());

    // 2. The delete witness and the H29 recheck, under the inherited policy:
    //    build output arriving late under the project-ignored `target/` is
    //    freed without stopping; a new file in project data stops it.
    let sb = project_policy_world("inherit-witness", "target/\n");
    let tree = sb.ws_dir().join("alpha");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    write(&tree, "target/debug/app", "binary");
    let id = sb.adopt(&tree);
    let mut writer = Writer::start(&tree, "echo obj > target/late.o");
    let out = reclaim_paused(&sb, || writer.go());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
    // Nothing from the ignored directory was saved (the rescue was made
    // under the inherited policy), and the source was.
    let restored = sb.restored(&id, &sb.0.join("restored"));
    let names: Vec<&str> = restored.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"src/lib.rs"), "{names:?}");
    assert!(!names.iter().any(|n| n.starts_with("target/")), "{names:?}");

    let sb = project_policy_world("inherit-witness-stop", "target/\n");
    let tree = sb.ws_dir().join("alpha");
    write(&tree, "src/lib.rs", "pub fn a() {}\n");
    sb.adopt(&tree);
    let mut writer = Writer::start(&tree, "echo late > src/new.rs");
    let out = reclaim_paused(&sb, || writer.go());
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        text(&json(&out), &["code"]),
        "ws/changed-after-verify",
        "{}",
        out.stdout
    );
}

/// The new refusals leave as envelopes with the exit codes the map gives.
#[test]
fn the_new_refusals_are_envelopes_and_cannot_tell_ones_exit_3() {
    if !git_available() {
        return;
    }
    // ws/hidden-changes-ignored (refused, 1) as an envelope.
    let (sb, dir, _) = tracked_vendor("env-hidden");
    git(&dir, &["update-index", "--skip-worktree", "vendor/dep.c"]);
    let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let envelope = json(&out);
    assert_eq!(get(&envelope, &["ok"]), &JsonValue::Bool(false));
    assert_eq!(text(&envelope, &["code"]), "ws/hidden-changes-ignored");
    assert_eq!(int(&envelope, &["exit"]), 1);

    // ws/vcs-unknown (cannot tell): exit 3. The corrupt index is the
    // reproduction of the review's S2.
    let (sb, dir, _) = tracked_vendor("env-unknown");
    fs::write(dir.join(".git/index"), b"not an index").unwrap();
    let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        checkpoint_cli::refusal::exit_code_for("ws/vcs-unknown"),
        3,
        "the map agrees"
    );
}

// ---------------------------------------------------------------------
// Second review: a damaged repository is not "no repository"
// ---------------------------------------------------------------------

#[test]
fn a_git_entry_that_git_cannot_describe_is_cannot_tell_never_no_repository() {
    if !git_available() {
        return;
    }
    let (sb, dir, id) = tracked_vendor("git-damaged");
    // An unpushed commit, then the repository is damaged: git answers
    // "not a git repository" for it.
    write(&dir, "src/main.rs", "fn main() { /* local only */ }\n");
    git(&dir, &["commit", "-q", "-am", "local only"]);
    fs::rename(dir.join(".git/HEAD"), dir.join(".git/HEAD.bak")).unwrap();

    let dry = sb.ckpt(&["ws", "reclaim", "main", "--dry-run", "--json"]);
    assert_eq!(dry.code, 3, "{}{}", dry.stdout, dry.stderr);
    assert_eq!(
        text(&json(&dry), &["verdict"]),
        "cannot_tell",
        "{}",
        dry.stdout
    );
    let human = sb.ckpt(&["ws", "reclaim", "main", "--dry-run"]);
    assert!(
        !human.stdout.contains("no git repository here"),
        "{}",
        human.stdout
    );
    let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(
        dir.join(".git").exists(),
        "the damaged repository was deleted"
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
}

#[test]
fn another_vcs_directory_at_the_root_is_cannot_tell_not_ignored() {
    for name in [
        ".hg",
        ".svn",
        ".bzr",
        "_darcs",
        "CVS",
        ".fslckout",
        "_FOSSIL_",
        ".pijul",
    ] {
        let sb = Sandbox::new("other-vcs");
        let tree = sb.tree("alpha");
        fs::create_dir_all(tree.join(name)).unwrap();
        write(&tree, &format!("{name}/data"), "history\n");
        sb.adopt(&tree);
        let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
        assert_eq!(out.code, 3, "{name}: {}{}", out.stdout, out.stderr);
        assert!(tree.join(name).exists(), "{name} was deleted");
    }
}

#[test]
fn a_marker_that_cannot_be_read_is_cannot_tell_exit_3() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new("marker-unreadable");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    let marker = tree.join(".checkpoint-workspace");
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&marker).is_ok() {
        return; // running as root: permissions do not apply
    }
    let dry = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(dry.code, 3, "{}{}", dry.stdout, dry.stderr);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(tree.join("src/lib.rs").exists());
}

#[test]
fn a_cannot_tell_blocker_after_the_move_wins_the_exit_code_and_all_codes_are_reported() {
    if !git_available() {
        return;
    }
    let (sb, dir, id) = tracked_vendor("recheck-multi");
    let out = sb.ckpt_crash(
        "ws-reclaim:renamed-to-trash-unverified",
        &["ws", "reclaim", "main", "--yes", "--json"],
    );
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    let trash = trash_of(dir.parent().unwrap());
    // One verdict (a repository under an ignored path) and one "could not
    // find out" (git cannot read the index).
    fs::create_dir_all(trash.join("vendor/inner")).unwrap();
    git(&trash.join("vendor/inner"), &["init", "-q", "-b", "main"]);
    fs::write(trash.join(".git/index"), b"not an index").unwrap();
    let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let envelope = json(&out);
    assert_eq!(
        text(&envelope, &["code"]),
        "ws/vcs-unknown",
        "{}",
        out.stdout
    );
    let message = text(&envelope, &["message"]);
    assert!(
        message.contains("ws/nested-vcs-ignored"),
        "every code is reported: {message}"
    );
    assert!(dir.join("src/main.rs").exists(), "the tree was moved back");
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
}

// ---- git as a subprocess ------------------------------------------------

/// `ckpt` with an environment tweak, from the project directory.
fn ckpt_env(
    sb: &Sandbox,
    env: &[(&str, &str)],
    path_prefix: Option<&Path>,
    args: &[&str],
) -> ws_sandbox::Out {
    let mut command = Command::new(ws_sandbox::BIN);
    command.current_dir(sb.project()).args(args);
    for (k, v) in env {
        command.env(k, v);
    }
    if let Some(prefix) = path_prefix {
        let path = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{}:{path}", prefix.display()));
    }
    let output = command.output().expect("spawn ckpt");
    ws_sandbox::Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn a_git_that_never_answers_is_killed_and_the_facts_are_cannot_tell() {
    if !git_available() {
        return;
    }
    let (sb, _dir, _) = tracked_vendor("git-hang");
    // A `git` that hangs, ahead of the real one on PATH.
    let fake = sb.0.join("fakebin");
    fs::create_dir_all(&fake).unwrap();
    fs::write(fake.join("git"), "#!/bin/sh\nexec sleep 300\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(fake.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let started = Instant::now();
    let out = ckpt_env(
        &sb,
        &[("CKPT_GIT_TIMEOUT_SECS", "2")],
        Some(&fake),
        &["ws", "reclaim", "main", "--dry-run", "--json"],
    );
    assert!(started.elapsed() < Duration::from_secs(60), "it hung");
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("did not answer"), "{}", out.stdout);
}

#[test]
fn a_repositorys_fsmonitor_hook_is_never_run() {
    if !git_available() {
        return;
    }
    let (sb, dir, id) = tracked_vendor("git-fsmonitor");
    let marker = sb.0.join("fsmonitor-ran");
    let hook = sb.0.join("hook.sh");
    fs::write(
        &hook,
        format!("#!/bin/sh\ntouch {}\nsleep 40\n", marker.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(&dir, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
    let started = Instant::now();
    let out = sb.ckpt(&["ws", "reclaim", "main", "--dry-run", "--json"]);
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "git ran the repository's fsmonitor hook"
    );
    assert!(!marker.exists(), "the hook ran");
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
}

#[test]
fn ambient_git_variables_do_not_redirect_the_questions() {
    if !git_available() {
        return;
    }
    let (sb, _dir, _) = tracked_vendor("git-env");
    let elsewhere = sb.0.join("not-a-repo");
    fs::create_dir_all(&elsewhere).unwrap();
    let e = elsewhere.to_str().unwrap();
    let out = ckpt_env(
        &sb,
        &[
            ("GIT_COMMON_DIR", e),
            ("GIT_NAMESPACE", "other"),
            ("GIT_OBJECT_DIRECTORY", e),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "core.bare"),
            ("GIT_CONFIG_VALUE_0", "true"),
        ],
        None,
        &["ws", "reclaim", "main", "--dry-run", "--json"],
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}

#[test]
fn a_rescue_whose_recorded_policy_digest_disagrees_is_cannot_tell() {
    let sb = Sandbox::new("resume-digest");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    crash_in_deleting(&sb);
    // The record carries a digest of the ignore patterns the rescue was made
    // under; a rescue whose payload says otherwise is not the rescue the
    // record describes.
    let record = sb.record(&id);
    assert_eq!(
        get(&record, &["reclaim", "ignore_digest"])
            .as_str()
            .map(str::len),
        Some(64),
        "the intent records a sha256 of the policy"
    );
    null_out(&sb, &id, "ignore_digest");
    let path = sb.store().join("workspaces").join(format!("{id}.json"));
    let body = fs::read_to_string(&path).unwrap();
    let edited = body.replace(
        "\"ignore_digest\": null",
        &format!("\"ignore_digest\": \"{}\"", "0".repeat(64)),
    );
    assert_ne!(body, edited);
    fs::write(&path, edited).unwrap();

    let trash = trash_tree(&sb);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        text(&json(&out), &["code"]),
        "ws/cannot-tell",
        "{}",
        out.stdout
    );
    assert!(trash.join("src/lib.rs").exists(), "nothing was deleted");
}

// ---------------------------------------------------------------------
// Second review: the history is looked at last, and .git goes last
// ---------------------------------------------------------------------

const PAUSE_GIT_STANDING: &str = "ws-reclaim:contents-deleted-git-standing";

/// `ws reclaim <workspace> --yes` paused at `pause`; `during` runs while it
/// waits there.
fn reclaim_paused_at(
    sb: &Sandbox,
    workspace: &str,
    pause: &str,
    during: impl FnOnce(),
) -> ws_sandbox::Out {
    ckpt_paused_at(
        sb,
        &["ws", "reclaim", workspace, "--yes", "--json"],
        pause,
        during,
    )
}

/// Any `ckpt` command paused at `pause`; `during` runs while it waits there.
fn ckpt_paused_at(
    sb: &Sandbox,
    args: &[&str],
    pause: &str,
    during: impl FnOnce(),
) -> ws_sandbox::Out {
    let signal =
        sb.0.join(format!("pause-{}.signal", pause.replace([':', '/'], "_")));
    let release =
        sb.0.join(format!("pause-{}.release", pause.replace([':', '/'], "_")));
    let child = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(args)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", pause)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ckpt");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        assert!(
            Instant::now() < deadline,
            "the pause seam {pause} never engaged"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    during();
    fs::write(&release, b"go\n").unwrap();
    let output = child.wait_with_output().unwrap();
    ws_sandbox::Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn history_made_at_the_last_moment_before_the_first_unlink_stops_the_delete() {
    if !git_available() {
        return;
    }
    for what in ["commit", "stash"] {
        let (sb, dir, id) = tracked_vendor("last-look");
        let parent = dir.parent().unwrap().to_path_buf();
        // The pause is AFTER the rescue is verified and stamped and the
        // record says deleting: everything the earlier re-check could have
        // seen is already behind us.
        let out = reclaim_paused_at(&sb, "main", PAUSE, || {
            let trash = trash_of(&parent);
            // No file changes: the tree still matches the rescue exactly, so
            // only a look at the HISTORY can notice.
            match what {
                "commit" => {
                    git(
                        &trash,
                        &["commit", "-q", "--allow-empty", "-m", "last moment"],
                    );
                }
                _ => {
                    // A stash commit has two parents: HEAD and the index.
                    let index = git(
                        &trash,
                        &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "index"],
                    );
                    let wip = git(
                        &trash,
                        &[
                            "commit-tree",
                            "HEAD^{tree}",
                            "-p",
                            "HEAD",
                            "-p",
                            index.trim(),
                            "-m",
                            "wip",
                        ],
                    );
                    git(&trash, &["stash", "store", "-m", "last moment", wip.trim()]);
                }
            }
        });
        assert_eq!(out.code, 1, "{what}: {}{}", out.stdout, out.stderr);
        let want = if what == "commit" {
            "ws/clone-unpushed-commits"
        } else {
            "ws/clone-stashes"
        };
        assert!(out.stdout.contains(want), "{what}: {}", out.stdout);
        // Nothing was deleted: the whole tree, its .git and the history stand.
        let trash = trash_of(&parent);
        assert!(trash.join(".git").exists(), "{what}");
        assert!(trash.join("vendor/dep.c").exists(), "{what}");
        assert!(trash.join("src").exists(), "{what}");
        let log = git(&trash, &["log", "--format=%s", "-1"]);
        let stashes = git(&trash, &["stash", "list"]);
        assert!(
            log.contains("last moment") || stashes.contains("stash@{0}"),
            "{what}: {log} {stashes}"
        );
        assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming", "{what}");
        // Asking again is refused for the same reason, not "finished".
        let again = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
        assert_eq!(again.code, 1, "{what}: {}{}", again.stdout, again.stderr);
        assert!(trash.join(".git").exists());
    }
}

#[test]
fn history_made_while_the_rest_was_deleted_stops_before_the_dot_git_goes() {
    if !git_available() {
        return;
    }
    let (sb, dir, id) = tracked_vendor("git-last");
    let parent = dir.parent().unwrap().to_path_buf();
    // Paused with everything but `.git` already deleted.
    let out = reclaim_paused_at(&sb, "main", PAUSE_GIT_STANDING, || {
        let trash = trash_of(&parent);
        let left: Vec<String> = fs::read_dir(&trash)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, [".git"], "only the repository is left at this point");
        git(
            &trash,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "made during the delete",
            ],
        );
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("ws/history-changed"), "{}", out.stdout);
    let trash = trash_of(&parent);
    let log = git(&trash, &["log", "--format=%s", "-1"]);
    assert!(log.contains("made during the delete"), "{log}");
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");
    assert!(text(&sb.record(&id), &["reclaim", "note"]).contains("changed"));
    // With the commit safe elsewhere (pushed), finishing completes.
    git(&trash, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    let done = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(!parent.join(".ckpt-trash").exists());
}

// ---------------------------------------------------------------------
// Third review
// ---------------------------------------------------------------------

#[test]
fn a_deadline_holds_when_git_runs_a_filter_that_never_returns() {
    if !git_available() {
        return;
    }
    let (sb, dir, _) = tracked_vendor("git-filter");
    // A clean filter that sleeps, applied to everything; touching a file
    // makes git re-hash it through the filter (a grandchild of git).
    git(
        &dir,
        &["config", "filter.slow.clean", "sh -c 'sleep 100; cat'"],
    );
    write(&dir, ".gitattributes", "* filter=slow\n");
    let touched = dir.join("vendor/dep.c");
    let body = fs::read(&touched).unwrap();
    fs::write(&touched, body).unwrap();
    let started = Instant::now();
    let out = ckpt_env(
        &sb,
        &[("CKPT_GIT_TIMEOUT_SECS", "2")],
        None,
        &["ws", "reclaim", "main", "--dry-run", "--json"],
    );
    assert!(
        started.elapsed() < Duration::from_secs(40),
        "the deadline was defeated by git's child: took {:?}",
        started.elapsed()
    );
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("did not answer"), "{}", out.stdout);
}

#[test]
fn a_git_file_pointing_into_the_tree_is_cannot_tell_not_a_repository_to_delete_halfway() {
    if !git_available() {
        return;
    }
    let sb = Sandbox::new("gitfile-inside");
    let dir = repo(&sb, "main");
    with_origin(&sb, &dir, "main");
    // A repository whose git directory lives INSIDE the tree: `.git` is a
    // file saying `gitdir: gd`.
    git(&dir, &["init", "-q", "--separate-git-dir", "gd"]);
    assert!(dir.join(".git").is_file() && dir.join("gd").is_dir());
    let id = sb.adopt(&dir);
    let dry = sb.ckpt(&["ws", "reclaim", "main", "--dry-run", "--json"]);
    assert_eq!(dry.code, 3, "{}{}", dry.stdout, dry.stderr);
    assert!(dry.stdout.contains("gitdir"), "{}", dry.stdout);
    let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    assert!(dir.join("gd").is_dir() && dir.join(".git").exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "ready");
}

/// Flip `"<key>": false` to `true` in a workspace record.
fn set_true(sb: &Sandbox, id: &str, key: &str) {
    let path = sb.store().join("workspaces").join(format!("{id}.json"));
    let body = fs::read_to_string(&path).unwrap();
    // The record is written compact or pretty depending on the writer.
    let edited = ["\"{key}\":false", "\"{key}\": false"]
        .iter()
        .map(|pattern| pattern.replace("{key}", key))
        .find(|from| body.contains(from.as_str()))
        .map(|from| body.replace(&from, &format!("\"{key}\":true")))
        .unwrap_or_else(|| panic!("{key} is in the record: {body}"));
    fs::write(&path, edited).unwrap();
}

#[test]
fn a_resume_compares_the_history_with_the_snapshot_the_record_holds() {
    if !git_available() {
        return;
    }
    let (sb, dir, id) = tracked_vendor("snapshot-resume");
    let parent = dir.parent().unwrap().to_path_buf();
    // Stop at the gate: a commit lands while the rest is deleted. The commit
    // is pushed at once, so the plan's own questions have nothing to say; only
    // the snapshot can notice what happens next.
    let out = reclaim_paused_at(&sb, "main", PAUSE_GIT_STANDING, || {
        let trash = trash_of(&parent);
        git(
            &trash,
            &["commit", "-q", "--allow-empty", "-m", "during the delete"],
        );
        git(&trash, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("ws/history-changed"), "{}", out.stdout);
    let trash = trash_of(&parent);
    assert!(text(&sb.record(&id), &["reclaim", "history_snapshot"]).len() >= 64);

    // While the delete is stopped, a branch appears (nothing unpushed, no
    // stash): a resume with no snapshot would sail through.
    git(&trash, &["branch", "made-while-stopped"]);
    let again = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(again.code, 1, "{}{}", again.stdout, again.stderr);
    assert!(
        again.stdout.contains("ws/history-changed"),
        "{}",
        again.stdout
    );
    assert!(trash.join(".git").exists());

    // The stop renewed the baseline, so with nothing further it finishes.
    let done = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
}

/// A reclaim killed at the gate in front of `.git` (everything else deleted,
/// the snapshot recorded, `delete_started` set), with `gate_passed` set by
/// hand as an earlier run that got further would have left it. Returns the
/// sandbox, the trashed tree and the workspace id.
fn killed_at_the_gate(tag: &str) -> (Sandbox, PathBuf, PathBuf, String) {
    let (sb, dir, id) = tracked_vendor(tag);
    let parent = dir.parent().unwrap().to_path_buf();
    let signal = sb.0.join("gate.signal");
    let release = sb.0.join("gate.release");
    let mut child = Command::new(ws_sandbox::BIN)
        .current_dir(sb.project())
        .args(["ws", "reclaim", "main", "--yes", "--json"])
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", PAUSE_GIT_STANDING)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ckpt");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !signal.exists() {
        assert!(Instant::now() < deadline, "the gate pause never engaged");
        std::thread::sleep(Duration::from_millis(5));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    set_true(&sb, &id, "gate_passed");
    let trash = trash_of(&parent);
    let left: Vec<String> = fs::read_dir(&trash)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, [".git"], "only the repository is left");
    let record = sb.record(&id);
    assert_eq!(text(&record, &["reclaim", "history_snapshot"]).len(), 64);
    (sb, trash, parent, id)
}

/// A `git` ahead of the real one that does `body`.
fn fake_git(sb: &Sandbox, body: &str) -> PathBuf {
    let bin = sb.0.join("fakegit");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("git"), format!("#!/bin/sh\n{body}\n")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

#[test]
fn a_repository_that_cannot_be_read_and_compared_is_never_deleted_whatever_the_record_says() {
    if !git_available() {
        return;
    }
    let args = ["ws", "reclaim", "main", "--yes", "--json"];
    // Each case: a resume after the kill, with gate_passed SET, in a world
    // where the repository cannot be read. All of them: exit 3, .git stands.
    for case in [
        "no-git",
        "git-times-out",
        "dubious-ownership",
        "half-removed",
    ] {
        let (sb, trash, _parent, id) = killed_at_the_gate("gate-unreadable");
        let out = match case {
            "no-git" => ckpt_env(&sb, &[("PATH", "")], None, &args),
            "git-times-out" => {
                let bin = fake_git(&sb, "exec sleep 300");
                ckpt_env(&sb, &[("CKPT_GIT_TIMEOUT_SECS", "1")], Some(&bin), &args)
            }
            "dubious-ownership" => {
                let bin = fake_git(
                    &sb,
                    "echo 'fatal: detected dubious ownership in repository at /x' >&2; exit 128",
                );
                ckpt_env(&sb, &[], Some(&bin), &args)
            }
            _ => {
                fs::remove_file(trash.join(".git/HEAD")).unwrap();
                sb.ckpt(&args)
            }
        };
        assert_eq!(out.code, 3, "{case}: {}{}", out.stdout, out.stderr);
        assert!(
            trash.join(".git").exists(),
            "{case}: the repository was deleted"
        );
        assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming", "{case}");
        let message = text(&json(&out), &["message"]).to_string();
        // The way forward is spelled out, with what is at risk.
        let git_dir = trash.join(".git");
        assert!(
            message.contains(&format!("rm -rf -- '{}'", git_dir.display())),
            "{case}: {message}"
        );
        assert!(
            message.contains(&format!(
                "git --git-dir '{}' log --all --oneline",
                git_dir.display()
            )),
            "{case}: {message}"
        );
        assert!(message.contains("exists nowhere else"), "{case}: {message}");
    }
}

#[test]
fn a_commit_made_while_the_delete_was_stopped_is_not_deleted_on_resume() {
    if !git_available() {
        return;
    }
    let (sb, trash, _parent, _id) = killed_at_the_gate("gate-downtime");
    git(
        &trash,
        &["commit", "-q", "--allow-empty", "-m", "SECRET_UNPUSHED"],
    );
    let out = sb.ckpt(&["ws", "reclaim", "main", "--yes", "--json"]);
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(trash.join(".git").exists());
    let log = git(&trash, &["log", "--format=%s", "-1"]);
    assert!(log.contains("SECRET_UNPUSHED"), "{log}");
}

#[test]
fn removing_the_repository_by_hand_lets_the_record_finish() {
    if !git_available() {
        return;
    }
    let (sb, trash, parent, id) = killed_at_the_gate("gate-by-hand");
    fs::remove_file(trash.join(".git/HEAD")).unwrap();
    let args = ["ws", "reclaim", "main", "--yes", "--json"];
    let refused = sb.ckpt(&args);
    assert_eq!(refused.code, 3, "{}{}", refused.stdout, refused.stderr);
    // The user looks, decides, and does exactly what the message said.
    fs::remove_dir_all(trash.join(".git")).unwrap();
    let done = sb.ckpt(&args);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(!trash.exists());
    assert!(!parent.join(".ckpt-trash").exists());
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

#[test]
fn a_history_change_stop_warns_about_commits_only_reflogs_hold() {
    if !git_available() {
        return;
    }
    let (sb, dir, _) = tracked_vendor("gate-reflog");
    let parent = dir.parent().unwrap().to_path_buf();
    let out = reclaim_paused_at(&sb, "main", PAUSE_GIT_STANDING, || {
        let trash = trash_of(&parent);
        git(&trash, &["commit", "-q", "--allow-empty", "-m", "late"]);
        git(&trash, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let message = text(&json(&out), &["message"]).to_string();
    assert!(message.contains("reflog"), "{message}");
    assert!(message.contains("deleted with `.git`"), "{message}");
}

#[test]
fn the_history_stop_message_only_says_nothing_was_deleted_when_that_is_true() {
    if !git_available() {
        return;
    }
    let (sb, dir, _) = tracked_vendor("honest-message");
    let parent = dir.parent().unwrap().to_path_buf();
    let out = reclaim_paused_at(&sb, "main", PAUSE_GIT_STANDING, || {
        let trash = trash_of(&parent);
        git(&trash, &["commit", "-q", "--allow-empty", "-m", "late"]);
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        text(&json(&out), &["message"]).contains("Nothing in the repository was deleted"),
        "{}",
        out.stdout
    );
}

#[test]
fn a_record_without_a_policy_digest_is_cannot_tell_on_resume() {
    let sb = Sandbox::new("resume-no-digest");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    crash_in_deleting(&sb);
    null_out(&sb, &id, "ignore_digest");
    let trash = trash_tree(&sb);
    let out = sb.ckpt(&["ws", "reclaim", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
    let envelope = json(&out);
    assert_eq!(text(&envelope, &["code"]), "ws/cannot-tell");
    assert!(
        text(&envelope, &["message"]).contains("restore-files"),
        "{}",
        out.stdout
    );
    assert!(trash.join("src/lib.rs").exists(), "nothing was deleted");
}

// ---------------------------------------------------------------------
// PR #4 review 1, item 2 (HAZARDS R13): a restore interrupted in the
// workspace AFTER the plan and before the rename
// ---------------------------------------------------------------------

const PAUSE_BEFORE_RENAME: &str = "ws-reclaim:intent-recorded-before-rename";

/// The reclaim looks at the restore record a second time, right before it
/// renames the tree into the trash. Since PR #4 review 2 the reclaim holds the
/// restore guard for its whole run, so a real restore cannot begin in that
/// window (`ws_reclaim_is_refused_while_a_restore_is_running_and_excludes_one_while_it_works`
/// proves it is refused); the second look is for a record that appears anyway:
/// one written by a binary that does not know the guard (HAZARDS R9), which is
/// simulated here by a record that was made earlier and put in place at the
/// seam. The reclaim must stop, with the tree where it was and the registry
/// record put back to ready.
#[test]
fn a_restore_interrupted_in_the_workspace_after_the_plan_stops_the_reclaim_before_the_rename() {
    let sb = Sandbox::new("restore-after-plan");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    write(&tree, "precious.txt", "written before\n");
    // Leave a genuine interrupted-restore record, then put it away so that the
    // plan does not see it.
    let crashed = sb.ckpt_crash(
        "restore:mid-write",
        &[
            "restore-files",
            "main",
            "--root",
            tree.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_ne!(crashed.code, 0, "{}{}", crashed.stdout, crashed.stderr);
    let record = sb.store().join("restore/restore-intent.json");
    let put_away = sb.0.join("record-put-away.json");
    fs::rename(&record, &put_away).unwrap();

    let out = reclaim_paused_at(&sb, "alpha", PAUSE_BEFORE_RENAME, || {
        // The record appears after the plan was made.
        fs::rename(&put_away, &record).unwrap();
    });
    assert_ne!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("ws/restore-interrupted-here")
            || out.stderr.contains("ws/restore-interrupted-here"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    // The tree was not moved into the trash area.
    let trash = sb.ws_dir().join(".ckpt-trash");
    let moved = fs::read_dir(&trash).map_or(0, |entries| entries.count());
    assert_eq!(moved, 0, "nothing was moved into the trash area");
    assert!(tree.join("README.md").exists(), "the restore's first write");
    // The workspace is ready again (not "reclaiming"): the plan can be made.
    let doc = json(&sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]));
    assert!(
        blocker_codes(&doc).contains(&"ws/restore-interrupted-here".to_string()),
        "{:?}",
        blocker_codes(&doc)
    );
}

/// R8 for `ws save`: a restore that starts while a workspace is being saved is
/// refused (the save holds the restore guard for its whole run).
#[test]
fn a_restore_cannot_begin_while_a_workspace_is_being_saved() {
    let sb = Sandbox::new("ws-save-guard");
    let tree = sb.tree("alpha");
    sb.adopt(&tree);
    let mut refused = None;
    let out = ckpt_paused_at(
        &sb,
        &["ws", "save", "alpha", "--json"],
        "store:lock-held-before-work",
        || {
            let attempt = sb.ckpt(&[
                "restore-files",
                "main",
                "--root",
                tree.to_str().unwrap(),
                "--accept-different-root",
                "--yes",
                "--confirm-unusual",
            ]);
            refused = Some((
                attempt.code,
                attempt.stderr.contains("restore/another-restore-running"),
            ));
        },
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(refused, Some((1, true)));
}

// ---------------------------------------------------------------------
// Issue #61 (HAZARDS H170): one reclaim of a workspace at a time
// ---------------------------------------------------------------------

const PAUSE_LOCKED: &str = "ws-reclaim:locked-before-plan";

fn sudo_ok(test: &str) -> bool {
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("SKIPPED {test}: needs passwordless sudo for --sudo-scan");
    }
    ok
}

/// The entries in the sandbox's trash area (none when it does not exist).
fn trashed(sb: &Sandbox) -> usize {
    fs::read_dir(sb.ws_dir().join(".ckpt-trash")).map_or(0, |entries| entries.count())
}

/// Run `args` while another run holds the workspace, and assert it refused
/// `ws/busy` with the record, the tree and the trash area as they were.
fn refused_busy_changing_nothing(sb: &Sandbox, id: &str, tree: &Path, args: &[&str]) {
    let record = sb.record(id);
    let files = snapshot(tree);
    let trash = trashed(sb);
    let out = sb.ckpt(args);
    assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
    assert_eq!(
        text(&json(&out), &["code"]),
        "ws/busy",
        "{args:?}: {}",
        out.stdout
    );
    assert_eq!(sb.record(id), record, "{args:?} changed the record");
    assert_eq!(snapshot(tree), files, "{args:?} changed the tree");
    assert_eq!(trashed(sb), trash, "{args:?} changed the trash area");
}

/// The issue #61 reproduction. A second `ws reclaim alpha --yes` started
/// while the first waits between its intent and its rename used to plan
/// `Resume` with the first run's own operation, pass its compare-and-swap as
/// "mine", and finish the reclaim; the first run then failed its rename and
/// rolled the record back to `ready` with the tree gone (no documented way
/// out). Now the second refuses `ws/busy` before it looks, and the first
/// completes as if it had been alone.
#[test]
fn a_second_reclaim_while_the_first_runs_is_busy_and_the_first_completes() {
    let sb = Sandbox::new("reclaim-twice");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = reclaim_paused_at(&sb, "alpha", PAUSE_BEFORE_RENAME, || {
        assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");
        refused_busy_changing_nothing(
            &sb,
            &id,
            &tree,
            &["ws", "reclaim", "alpha", "--yes", "--json"],
        );
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let record = sb.record(&id);
    assert_eq!(text(&record, &["state"]), "reclaimed");
    assert_eq!(text(&record, &["reclaim", "phase"]), "done");
    assert!(!tree.exists(), "the first run deleted the tree");
    // And it comes back: the record names its rescue.
    let out = sb.ckpt(&["ws", "restore", "alpha", "--yes", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(
        fs::read_to_string(tree.join("docs/notes.md")).unwrap(),
        "uncommitted thoughts\n"
    );
}

/// The lock is taken before the plan: a second reclaim that starts while the
/// first holds it with the record still `ready` refuses too, rather than
/// planning a fresh reclaim of its own beside it.
#[test]
fn a_reclaim_started_before_the_first_plans_is_busy() {
    let sb = Sandbox::new("reclaim-locked");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = reclaim_paused_at(&sb, "alpha", PAUSE_LOCKED, || {
        assert_eq!(text(&sb.record(&id), &["state"]), "ready");
        refused_busy_changing_nothing(
            &sb,
            &id,
            &tree,
            &["ws", "reclaim", "alpha", "--yes", "--json"],
        );
        // A look takes no lock and changes nothing.
        let look = sb.ckpt(&["ws", "reclaim", "alpha", "--dry-run", "--json"]);
        assert_eq!(look.code, 0, "{}{}", look.stdout, look.stderr);
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

/// `--move-back` while an ordinary reclaim runs: refused `ws/busy` (it took
/// only the stale-run lock, which an ordinary reclaim does not hold), and the
/// reclaim completes.
#[test]
fn a_move_back_while_a_reclaim_runs_is_busy() {
    let sb = Sandbox::new("reclaim-move-back");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = reclaim_paused_at(&sb, "alpha", PAUSE_BEFORE_RENAME, || {
        refused_busy_changing_nothing(
            &sb,
            &id,
            &tree,
            &["ws", "reclaim", "alpha", "--move-back", "--json"],
        );
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

/// `ws reclaim --stale --yes` meets a candidate an ordinary reclaim holds:
/// its row is refused `ws/busy`, nothing of the workspace changes (its
/// session is not ended, its tree not quarantined), and the reclaim
/// completes.
#[test]
fn a_stale_run_refuses_a_candidate_a_reclaim_holds() {
    if !sudo_ok("a_stale_run_refuses_a_candidate_a_reclaim_holds") {
        return;
    }
    let sb = Sandbox::new("reclaim-stale-busy");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = reclaim_paused_at(&sb, "alpha", PAUSE_LOCKED, || {
        let record = sb.record(&id);
        let files = snapshot(&tree);
        let stale = sb.ckpt(&[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
            "--json",
        ]);
        assert_eq!(stale.code, 0, "{}{}", stale.stdout, stale.stderr);
        let doc = json(&stale);
        let row = get(&doc, &["actions"])
            .as_array()
            .unwrap()
            .iter()
            .find(|a| text(a, &["workspace"]) == "alpha")
            .unwrap_or_else(|| panic!("alpha was judged a candidate: {}", stale.stdout));
        assert_eq!(text(row, &["action"]), "quarantine");
        assert_eq!(text(row, &["result"]), "refused");
        assert_eq!(text(row, &["code"]), "ws/busy");
        assert_eq!(sb.record(&id), record, "the stale run changed the record");
        assert_eq!(snapshot(&tree), files, "the stale run changed the tree");
        assert_eq!(trashed(&sb), 0);
    });
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "reclaimed");
}

/// The other way round: an ordinary reclaim, and a `--move-back`, of a
/// workspace a stale run is quarantining. The reclaim refuses `ws/busy`
/// (before, it resumed the stale run's own operation); the move-back meets
/// the stale-run lock first. The quarantine completes.
#[test]
fn a_reclaim_of_a_workspace_a_stale_run_is_quarantining_is_busy() {
    if !sudo_ok("a_reclaim_of_a_workspace_a_stale_run_is_quarantining_is_busy") {
        return;
    }
    let sb = Sandbox::new("stale-then-reclaim");
    let tree = sb.tree("alpha");
    let id = sb.adopt(&tree);
    let out = ckpt_paused_at(
        &sb,
        &[
            "ws",
            "reclaim",
            "--stale",
            "--yes",
            "--sudo-scan",
            "--idle",
            "0s",
            "--json",
        ],
        PAUSE_BEFORE_RENAME,
        || {
            assert_eq!(text(&sb.record(&id), &["state"]), "reclaiming");
            refused_busy_changing_nothing(
                &sb,
                &id,
                &tree,
                &["ws", "reclaim", "alpha", "--yes", "--json"],
            );
            let record = sb.record(&id);
            let back = sb.ckpt(&["ws", "reclaim", "alpha", "--move-back", "--json"]);
            assert_eq!(back.code, 1, "{}{}", back.stdout, back.stderr);
            assert_eq!(text(&json(&back), &["code"]), "ws/stale-busy");
            assert_eq!(sb.record(&id), record);
        },
    );
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(text(&sb.record(&id), &["state"]), "quarantined");
}
