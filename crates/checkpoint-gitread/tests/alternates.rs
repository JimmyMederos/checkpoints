//! Repositories that borrow objects through `objects/info/alternates`
//! (`git clone --shared`, `--reference`): `GitRepo::open` refuses them,
//! `GitRepo::open_following_alternates` reads every object git reads,
//! nested borrowing included, and refuses what it does not follow.
#![cfg(target_os = "linux")]

mod common;

use std::path::{Path, PathBuf};

use checkpoint_gitread::{GitRepo, Limits, Oid, Reason, TreeRow};
use common::*;

fn source(scratch: &Scratch) -> PathBuf {
    let dir = scratch.path().join("source");
    std::fs::create_dir_all(dir.join("src/deep")).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]).unwrap();
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    std::fs::write(dir.join("src/deep/x.rs"), "fn x() {}\n").unwrap();
    std::os::unix::fs::symlink("a.txt", dir.join("link")).unwrap();
    git(&dir, &["add", "-A"]).unwrap();
    git(&dir, &["commit", "-q", "-m", "one"]).unwrap();
    // Packed and loose objects both live in the source.
    git(&dir, &["gc", "-q"]).unwrap();
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    git(&dir, &["commit", "-q", "-am", "two"]).unwrap();
    dir
}

/// `git clone --shared` of `from` at `name`, with a commit of its own (so
/// the borrower holds some objects itself).
fn borrower(scratch: &Scratch, from: &Path, name: &str) -> PathBuf {
    let dir = scratch.path().join(name);
    git(
        scratch.path(),
        &[
            "clone",
            "-q",
            "--shared",
            from.to_str().unwrap(),
            dir.to_str().unwrap(),
        ],
    )
    .unwrap();
    std::fs::write(dir.join(format!("{name}.txt")), name).unwrap();
    git(&dir, &["add", "-A"]).unwrap();
    git(&dir, &["commit", "-q", "-m", name]).unwrap();
    dir
}

fn open_following(path: &Path) -> Result<GitRepo, checkpoint_gitread::CannotTell> {
    let tree = open_tree(path).unwrap();
    GitRepo::open_following_alternates(&tree, Limits::default())
}

/// Every row of HEAD's tree and every blob's bytes, as git has them.
fn same_as_git(dir: &Path) {
    let repo = open_following(dir).expect("the borrower opens");
    let head = git_text(dir, &["rev-parse", "HEAD"]).unwrap();
    let commit = Oid::from_hex(head.trim().as_bytes()).unwrap();
    let tree = repo.commit_tree(&commit).unwrap();
    let mut rows = Vec::new();
    repo.visit_tree(&tree, &mut |row: TreeRow| {
        rows.push(row);
        Ok(())
    })
    .unwrap();
    let listed = git_text(dir, &["ls-tree", "-r", "--full-tree", "HEAD"]).unwrap();
    assert_eq!(rows.len(), listed.lines().count(), "{listed}");
    for row in rows {
        let bytes = repo.read_blob(&row.oid).unwrap();
        let theirs = git(dir, &["cat-file", "blob", &row.oid.to_hex()]).unwrap();
        assert_eq!(bytes, theirs, "{}", String::from_utf8_lossy(&row.path));
    }
}

#[test]
fn a_shared_clone_is_refused_by_open_and_read_by_the_following_open() {
    assert!(have_git());
    let scratch = Scratch::new("alt-shared");
    let src = source(&scratch);
    let b = borrower(&scratch, &src, "b");
    let plain = open_repo(&b).err().expect("open refuses alternates");
    assert_eq!(plain.reason, Reason::Alternates);
    same_as_git(&b);
}

#[test]
fn nested_alternates_are_followed() {
    let scratch = Scratch::new("alt-nested");
    let src = source(&scratch);
    let b = borrower(&scratch, &src, "b");
    let c = borrower(&scratch, &b, "c");
    // c borrows from b, which borrows from the source.
    same_as_git(&c);
    // A store named twice (and the repository's own) is read once.
    let alternates = c.join(".git/objects/info/alternates");
    let mut text = std::fs::read_to_string(&alternates).unwrap();
    text.push_str(&format!("{}\n", src.join(".git/objects").display()));
    text.push_str(&format!("{}\n", c.join(".git/objects").display()));
    text.push_str("# a comment\n\n");
    std::fs::write(&alternates, text).unwrap();
    same_as_git(&c);
}

#[test]
fn what_is_not_followed_is_refused() {
    let scratch = Scratch::new("alt-refused");
    let src = source(&scratch);
    let b = borrower(&scratch, &src, "b");
    let alternates = b.join(".git/objects/info/alternates");
    let refused = |text: &str| {
        std::fs::write(&alternates, text).unwrap();
        open_following(&b).err().expect("refused").reason
    };
    // Relative and quoted entries are left to git.
    assert_eq!(refused("../../source/.git/objects\n"), Reason::Alternates);
    assert_eq!(
        refused(&format!("\"{}\"\n", src.join(".git/objects").display())),
        Reason::Alternates
    );
    // Git splits on \n only and trims nothing: a \r is part of the path
    // (a store git does not find), and a line of spaces is a relative
    // path. Neither is read as anything else here.
    let objects = src.join(".git/objects").display().to_string();
    let git_reads = |text: &str| {
        std::fs::write(&alternates, text).unwrap();
        git(&b, &["cat-file", "-e", "HEAD~1:a.txt"]).is_some()
    };
    assert!(!git_reads(&format!("{objects}\r\n")));
    assert_eq!(refused(&format!("{objects}\r\n")), Reason::Alternates);
    assert!(git_reads(&format!("   \n{objects}\n")));
    assert_eq!(refused(&format!("   \n{objects}\n")), Reason::Alternates);
    assert_eq!(refused(&format!(" {objects}\n")), Reason::Alternates);
    assert_eq!(refused(&format!("{objects}\0x\n")), Reason::Alternates);
    // Empty entries and comments are all git skips.
    assert!(git_reads(&format!("\n# c\n#{objects}\n{objects}")));
    std::fs::write(&alternates, format!("\n# c\n#{objects}\n{objects}")).unwrap();
    same_as_git(&b);
    // A store that is not there.
    assert!(refused(&format!("{}\n", scratch.path().join("gone").display())) != Reason::Alternates);
    // http-alternates is never followed.
    std::fs::write(
        &alternates,
        format!("{}\n", src.join(".git/objects").display()),
    )
    .unwrap();
    let http = b.join(".git/objects/info/http-alternates");
    std::fs::write(&http, "https://example.invalid/objects\n").unwrap();
    assert_eq!(open_following(&b).err().unwrap().reason, Reason::Alternates);
    std::fs::remove_file(&http).unwrap();
    // A promisor pack in a borrowed store is a partial clone.
    let promisor = src.join(".git/objects/pack/x.promisor");
    std::fs::write(&promisor, "").unwrap();
    assert_eq!(
        open_following(&b).err().unwrap().reason,
        Reason::PartialClone
    );
    std::fs::remove_file(&promisor).unwrap();
    same_as_git(&b);
}

#[test]
fn borrowing_deeper_than_git_follows_is_refused() {
    let scratch = Scratch::new("alt-deep");
    let src = source(&scratch);
    let b = borrower(&scratch, &src, "b");
    // b borrows through `hops` object stores that hold nothing but their
    // own alternates file, the last naming the source's.
    let through = |hops: usize| {
        let mut next = src.join(".git/objects");
        for i in (0..hops).rev() {
            let store = scratch.path().join(format!("hop{hops}-{i}/objects"));
            std::fs::create_dir_all(store.join("info")).unwrap();
            std::fs::write(
                store.join("info/alternates"),
                format!("{}\n", next.display()),
            )
            .unwrap();
            next = store;
        }
        std::fs::write(
            b.join(".git/objects/info/alternates"),
            format!("{}\n", next.display()),
        )
        .unwrap();
    };
    // Five hops: the last alternates file read is at depth 5, as deep as
    // git goes.
    through(5);
    assert!(git(&b, &["cat-file", "-e", "HEAD~1:a.txt"]).is_some());
    same_as_git(&b);
    // Six: git gives up too.
    through(6);
    assert!(git(&b, &["cat-file", "-e", "HEAD~1:a.txt"]).is_none());
    assert_eq!(open_following(&b).err().unwrap().reason, Reason::Alternates);
}

#[test]
fn stores_that_borrow_from_each_other_are_read_once() {
    let scratch = Scratch::new("alt-cycle");
    let src = source(&scratch);
    let b = borrower(&scratch, &src, "b");
    // The source now borrows from b too: b -> source -> b.
    std::fs::create_dir_all(src.join(".git/objects/info")).unwrap();
    std::fs::write(
        src.join(".git/objects/info/alternates"),
        format!("{}\n", b.join(".git/objects").display()),
    )
    .unwrap();
    same_as_git(&b);
}

#[test]
fn a_damaged_object_in_a_borrowed_store_is_refused() {
    let scratch = Scratch::new("alt-damaged");
    let src = source(&scratch);
    let b = borrower(&scratch, &src, "b");
    // "two\n" (the source's last a.txt) is loose in the source. Put another
    // blob's bytes under its name.
    let two = git_text(&src, &["rev-parse", "HEAD:a.txt"]).unwrap();
    let two = two.trim();
    let mut hash = git_cmd(&src)
        .args(["hash-object", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    hash.stdin.take().unwrap().write_all(b"evil\n").unwrap();
    let out = hash.wait_with_output().unwrap();
    let evil = String::from_utf8(out.stdout).unwrap();
    let loose = |id: &str| src.join(format!(".git/objects/{}/{}", &id[..2], &id[2..]));
    let target = loose(two);
    assert!(target.exists(), "the blob is loose");
    std::fs::remove_file(&target).unwrap();
    std::fs::copy(loose(evil.trim()), &target).unwrap();
    let repo = open_following(&b).unwrap();
    let err = repo
        .read_blob(&Oid::from_hex(two.as_bytes()).unwrap())
        .unwrap_err();
    assert_eq!(err.reason, Reason::CorruptObject);
}
