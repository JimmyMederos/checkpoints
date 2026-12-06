//! The hostile-repository marker test.
//!
//! The repository built by `tests/scripts/mkhostile.sh` names a marker-writing
//! program at every place git can be told to run one: clean, smudge and
//! process filters, `core.fsmonitor`, an `include.path` file with its own
//! filter and fsmonitor, a submodule whose config names a filter, nine hook
//! scripts (in `.git/hooks` and again under `core.hooksPath`),
//! `diff.external`, `diff.<driver>.command`/`textconv`, `core.askPass`,
//! `core.sshCommand`, `core.pager`, `core.editor`, `credential.helper`,
//! `gpg.program` and an alias. Each program touches a file in `<repo>.marks`.
//!
//! The reader is run over every question. No marker may exist afterwards.
//! A control run of `git status` proves the traps are live.
#![cfg(target_os = "linux")]

mod common;

use std::path::Path;
use std::process::Command;

use checkpoint_gitread::{ReachOpts, Reason, ReflogScope, StatusOptions};
use common::*;

fn markers(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn build(scratch: &Scratch, name: &str, mode: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let repo = scratch.path().join(name);
    let out = Command::new("bash")
        .arg(scripts_dir().join("mkhostile.sh"))
        .arg(&repo)
        .arg(mode)
        .output()
        .expect("run mkhostile.sh");
    assert!(
        out.status.success(),
        "mkhostile.sh failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let marks = scratch.path().join(format!("{name}.marks"));
    assert_eq!(
        markers(&marks),
        Vec::<String>::new(),
        "building the repository must not fire a trap"
    );
    (repo, marks)
}

/// Every public question, once.
fn ask_everything(repo: &checkpoint_gitread::GitRepo, stat_is_stale: bool) {
    for (sec, r) in ours(repo) {
        if let Err(e) = r {
            panic!("section {sec} refused over the hostile repository: {e}");
        }
    }
    let st = repo
        .status(StatusOptions { untracked: true })
        .expect("status");
    // Raw comparison: crlf.txt is stored normalised, the work tree has CRLF,
    // and the clean filter that would reconcile them never runs.
    if stat_is_stale {
        assert!(
            st.worktree.iter().any(|c| c.path == b"crlf.txt"),
            "{:?}",
            st.worktree
        );
    }
    assert!(st.gitlinks.iter().any(|p| p == b"sub"));
    repo.staged_divergent().expect("staged_divergent");
    repo.head_vs_index().expect("head_vs_index");
    repo.index().expect("index");
    repo.refs().expect("refs");
    repo.worktrees().expect("worktrees");
    repo.stashes().expect("stashes");
    repo.reflog_names().expect("reflog names");
    repo.reflog_only(ReflogScope::AllWorktrees, ReachOpts::default())
        .expect("reflog_only");
    repo.upstream("main").expect("upstream");
    let _ = repo.remotes();
    let _ = repo.config().entries().len();
    let head = repo.head().expect("head").oid.expect("born");
    assert!(repo.commit_exists(&head).expect("commit_exists"));
    repo.branch_tip("main").expect("branch_tip");
    repo.reach(
        &[checkpoint_gitread::RefSet::Head],
        &[],
        ReachOpts::default(),
    )
    .expect("reach");
    repo.untracked().expect("untracked");
}

#[test]
fn the_reader_never_fires_a_trap() {
    if !have_git() {
        println!(
            "SKIPPED (git is not installed): the hostile test needs git to build the repository"
        );
        return;
    }
    let scratch = Scratch::new("hostile");

    // 1. The config includes another file: the whole repository is refused,
    //    and nothing ran.
    let (full, full_marks) = build(&scratch, "hostile", "full");
    let tree = open_tree(&full).unwrap();
    let e = checkpoint_gitread::GitRepo::open(&tree, Default::default())
        .err()
        .expect("refused");
    assert_eq!(e.reason, Reason::ConfigInclude);
    assert_eq!(markers(&full_marks), Vec::<String>::new());

    // 2. Without the include, every other trap is in place and every
    //    question is answered.
    let (repo_path, marks) = build(&scratch, "hostile-noinc", "noinclude");
    let repo = open_repo(&repo_path).expect("open");
    ask_everything(&repo, true);
    ask_everything(&repo, true); // a second pass, with every cache warm
    assert_eq!(
        markers(&marks),
        Vec::<String>::new(),
        "the reader fired a trap"
    );

    // 3. The control: git itself, on the same repository, fires them. If it
    //    did not, this test would prove nothing.
    // Plain git: only the user and system config are switched off. (`git_cmd`
    // also blanks core.fsmonitor, which would disarm that trap.)
    let out = Command::new("git")
        .current_dir(&repo_path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "1")
        .args(["status", "--porcelain=v2"])
        .output()
        .expect("run git status");
    let fired = markers(&marks);
    println!(
        "control `git status` fired: {fired:?} (exit {:?})",
        out.status.code()
    );
    assert!(
        !fired.is_empty(),
        "the traps are not live: `git status` fired nothing, so the test above proved nothing"
    );

    // 4. And after git has rewritten the index, the reader still fires none.
    for m in &fired {
        let _ = std::fs::remove_file(marks.join(m));
    }
    let repo = open_repo(&repo_path).expect("open again");
    ask_everything(&repo, false);
    assert_eq!(
        markers(&marks),
        Vec::<String>::new(),
        "the reader fired a trap after git touched the repository"
    );
}
