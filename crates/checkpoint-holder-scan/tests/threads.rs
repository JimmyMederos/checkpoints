//! A process can hold a tree through a thread other than its leader: the
//! leader may have exited (`pthread_exit`, so `/proc/<pid>` reads as a
//! zombie) or a thread may have a working directory of its own
//! (`unshare(CLONE_FS)`). These build a small C program (std alone cannot
//! make either) and print SKIPPED without a C compiler.

#![cfg(target_os = "linux")]

use checkpoint_holder_scan::{judge_process, judge_processes, Judgement};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const PROGRAM: &str = r#"
#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <unistd.h>
static const char *tree;
static int own_cwd;
static int own_table;
static void *worker(void *unused) {
  (void)unused;
  if (own_cwd) { unshare(CLONE_FS); if (chdir(tree) != 0) _exit(3); }
  else if (own_table) {
    /* A table of its own, holding the tree at the number the shared table
       uses for something else. */
    unshare(CLONE_FILES); close(3);
    if (open(tree, O_RDONLY | O_DIRECTORY) != 3) _exit(3);
  }
  else if (open(tree, O_RDONLY | O_DIRECTORY) < 0) _exit(3);
  sleep(60);
  return 0;
}
int main(int argc, char **argv) {
  tree = argv[1];
  own_cwd = argc > 2 && argv[2][0] == 'c';
  own_table = argc > 2 && argv[2][0] == 't';
  if (open("/dev/null", O_RDONLY) != 3) return 3;
  pthread_t t;
  pthread_create(&t, 0, worker, 0);
  usleep(200000);
  if (own_table) { sleep(60); return 0; }
  pthread_exit(0);
}
"#;

/// A child that is killed and reaped when it drops, also when an assertion
/// fails, so it is gone before the scratch directory (made earlier, so
/// dropped later) is removed.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl std::ops::Deref for Reaped {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Reaped {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

fn scratch(tag: &str) -> checkpoint_testdir::TestDir {
    let dir = std::env::temp_dir().join(format!(
        "ckpt-holder-threads-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = checkpoint_testdir::TestDir::adopt(dir);
    checkpoint_testdir::TestDir::adopt(dir.canonicalize().unwrap())
}

fn build(dir: &Path) -> Option<PathBuf> {
    let src = dir.join("leader_exits.c");
    let bin = dir.join("leader_exits");
    std::fs::write(&src, PROGRAM).unwrap();
    let ok = Command::new("cc")
        .args(["-pthread", "-o"])
        .arg(&bin)
        .arg(&src)
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    ok.then_some(bin)
}

/// Start the program and wait until its leader has exited.
fn start(bin: &Path, tree: &Path, own_cwd: bool) -> Reaped {
    let mut command = Command::new(bin);
    command.arg(tree).current_dir("/");
    if own_cwd {
        command.arg("cwd");
    }
    let child = Reaped(command.spawn().unwrap());
    // The leader's cwd goes unreadable early in its exit, before the kernel
    // reports it as a zombie: wait for both, or a loaded machine can see
    // `State: R` in the gap.
    let leader_gone = (0..300).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        std::fs::read_link(format!("/proc/{}/cwd", child.id())).is_err()
            && std::fs::read_to_string(format!("/proc/{}/status", child.id()))
                .is_ok_and(|status| status.contains("State:\tZ"))
    });
    assert!(leader_gone, "the leader never exited");
    child
}

#[test]
fn a_thread_with_its_own_descriptor_table_is_read_too() {
    let dir = scratch("table");
    let Some(bin) = build(&dir) else {
        eprintln!("SKIPPED: a_thread_with_its_own_descriptor_table_is_read_too needs a C compiler");
        return;
    };
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let tree_bytes = tree.to_str().unwrap().as_bytes();
    let mut child = Reaped(
        Command::new(&bin)
            .arg(&tree)
            .arg("table")
            .current_dir("/")
            .spawn()
            .unwrap(),
    );
    let pid = child.id();
    // Wait until the worker's own fd 3 names the tree.
    let ready = (0..300).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        std::fs::read_dir(format!("/proc/{pid}/task"))
            .map(|tasks| {
                tasks.flatten().any(|task| {
                    std::fs::read_link(task.path().join("fd/3")).is_ok_and(|t| t == tree)
                })
            })
            .unwrap_or(false)
    });
    assert!(ready, "the worker never opened the tree at fd 3");
    // The leader's fd 3 is /dev/null: the same numbers, other files.
    assert_eq!(
        std::fs::read_link(format!("/proc/{pid}/fd/3")).unwrap(),
        Path::new("/dev/null")
    );
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let judged = judge_process(&proc_dir, tree_bytes);
    assert!(judge_processes(&vec![proc_dir; 8], tree_bytes)
        .iter()
        .all(|answer| answer == &judged));
    let _ = child.kill();
    let _ = child.wait();
    match judged {
        Judgement::Holds { how, path } => {
            assert_eq!(how, "fd");
            assert_eq!(path, tree_bytes);
        }
        other => panic!("expected an fd hold through the worker's own table, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_worker_thread_holds_the_tree_after_its_leader_exits() {
    let dir = scratch("work");
    let Some(bin) = build(&dir) else {
        eprintln!(
            "SKIPPED: a_worker_thread_holds_the_tree_after_its_leader_exits needs a C compiler"
        );
        return;
    };
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    let tree_bytes = tree.to_str().unwrap().as_bytes();

    for (own_cwd, want_how) in [(false, "fd"), (true, "cwd")] {
        let mut child = start(&bin, &tree, own_cwd);
        let proc_dir = PathBuf::from(format!("/proc/{}", child.id()));
        // The process looks like a zombie through its leader...
        let status = std::fs::read_to_string(proc_dir.join("status")).unwrap();
        assert!(status.contains("State:\tZ"), "{status}");
        // ...but its worker holds the tree.
        let judged = judge_process(&proc_dir, tree_bytes);
        let _ = child.kill();
        let _ = child.wait();
        match judged {
            Judgement::Holds { how, path } => {
                assert_eq!(how, want_how);
                assert_eq!(path, tree_bytes);
            }
            other => panic!("own_cwd={own_cwd}: expected a {want_how} hold, got {other:?}"),
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_process_that_holds_nothing_is_clear_and_a_vanished_one_is_gone() {
    let dir = scratch("clear");
    let mut child = Reaped(
        Command::new("sleep")
            .arg("30")
            .current_dir("/")
            .spawn()
            .unwrap(),
    );
    std::thread::sleep(Duration::from_millis(50));
    let proc_dir = PathBuf::from(format!("/proc/{}", child.id()));
    assert_eq!(
        judge_process(&proc_dir, dir.to_str().unwrap().as_bytes()),
        Judgement::Clear
    );
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(
        judge_process(&proc_dir, dir.to_str().unwrap().as_bytes()),
        Judgement::Gone
    );
    let _ = std::fs::remove_dir_all(&dir);
}
