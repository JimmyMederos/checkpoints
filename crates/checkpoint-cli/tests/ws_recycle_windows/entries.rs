//! What a tree on NTFS can hold that a recycle could not keep, or may not
//! touch (W60): it does not begin, and says what is in the way.

use super::holder::ForeignPoint;
use super::*;

/// No checkpoint holds a named stream, so the rescue would not have it.
#[test]
fn a_named_stream_of_a_file_or_a_folder_is_refused() {
    for entry in [".env", "keep/k05.txt", "notes"] {
        let (w, _, c2) = setup("entry-stream");
        let at = w.ws("agent-1").join(entry);
        let stream = format!("{}:mine", at.display());
        std::fs::write(&stream, "only here\n").unwrap();
        let said = refused(&w, &c2, "ws/recycle-streams");
        assert!(said.contains(entry) && said.contains("mine"), "{said}");
        assert_eq!(std::fs::read_to_string(&stream).unwrap(), "only here\n");
    }
}

/// These do not stop it: the mark of a download, which says where a file came
/// from, and what is on build output, which stays where it is.
#[test]
fn a_download_mark_and_streams_of_build_output_do_not_stop_it() {
    let (w, _, c2) = setup("entry-streams-fine");
    let tree = w.ws("agent-1");
    std::fs::write(tree.join(".env:Zone.Identifier"), "[ZoneTransfer]\r\n").unwrap();
    let kept = tree.join("target/debug/app:mine");
    std::fs::write(&kept, "of the build\n").unwrap();
    recycled(&w, &c2);
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "of the build\n");
    assert_rescued(&w, "streams");
}

/// Written after the plan looked, and met before the first removal.
#[test]
fn a_stream_that_appears_meanwhile_stops_it() {
    let (w, _, c2) = setup("entry-stream-late");
    let tree = w.ws("agent-1");
    let args = [
        "ws",
        "new",
        "agent-2",
        "--recycle-from",
        "agent-1",
        "--rev",
        &c2,
    ];
    let stream = tree.join(".env:mine");
    let out = paused(&w, &args, "ws-recycle:staged-before-last-checks", || {
        std::fs::write(&stream, "only here\n").unwrap();
    });
    assert_eq!(out.code_word(), "ws/recycle-streams", "{}", out.stderr);
    assert_eq!(std::fs::read_to_string(&stream).unwrap(), "only here\n");
    assert_eq!(state_of(&w, "agent-1"), "ready");
}

/// What somebody else put there is not ckpt's to remove or to hand on. Build
/// output is not asked: a service that built it owns it, and it stays.
#[test]
fn what_another_account_owns_is_refused_but_for_build_output() {
    let (w, _, c2) = setup("entry-owner");
    let tree = w.ws("agent-1");
    let owner = |entry: &str, who: &str| {
        run("icacls", &[&tree.join(entry), &"/setowner", &who]);
    };
    owner("target/debug/app", "*S-1-5-18");
    for entry in ["notes/HANDOFF.md", "keep"] {
        owner(entry, "*S-1-5-18");
        let out = from_agent(&w, &c2, &[]);
        assert_eq!(
            out.code_word(),
            "ws/recycle-foreign-owner",
            "{}",
            out.stderr
        );
        assert!(out.stderr.contains(entry), "{}", out.stderr);
        assert!(out.stderr.contains("S-1-5-18"), "{}", out.stderr);
        let at: PathBuf = tree.join(entry).components().collect();
        run("takeown", &[&"/F", &at]);
    }
    recycled(&w, &c2);
}

#[test]
fn a_case_sensitive_folder_is_refused() {
    for folder in ["notes", "target/debug"] {
        let (w, _, c2) = setup("entry-case");
        let exact = w.ws("agent-1").join(folder).join("exact");
        std::fs::create_dir(&exact).unwrap();
        run(
            "fsutil",
            &[&"file", &"setCaseSensitiveInfo", &exact, &"enable"],
        );
        std::fs::write(exact.join("a.txt"), "small\n").unwrap();
        std::fs::write(exact.join("A.txt"), "large\n").unwrap();
        let said = refused(&w, &c2, "fs/case-sensitive-directory");
        assert!(said.contains("exact"), "{said}");
    }
}

/// The placeholder of a cloud file, or whatever made this one.
#[test]
fn a_foreign_reparse_point_is_refused() {
    for (entry, code) in [
        ("notes/HANDOFF.md", "fs/link-unsupported"),
        ("target/debug/app", "fs/reparse-point-refused"),
    ] {
        let (w, _, c2) = setup("entry-point");
        let point = ForeignPoint::set(&w.ws("agent-1").join(entry));
        refused(&w, &c2, code);
        drop(point);
    }
}

/// `git mv readme.txt README.TXT`, and of a folder: one name on NTFS, and the
/// new commit's spelling is what must be there.
#[test]
fn a_name_that_changes_only_its_case_is_the_new_commits() {
    let (w, _, _) = setup("entry-respelled");
    let proj = w.proj();
    w.git(&proj, &["mv", "keep", "away"]);
    w.git(&proj, &["mv", "away", "Keep"]);
    w.git(&proj, &["mv", "README.md", "away"]);
    w.git(&proj, &["mv", "away", "Readme.md"]);
    w.git(&proj, &["commit", "-q", "-m", "another case"]);
    let commit = rev(&w, "HEAD");
    recycled(&w, &commit);
    let tree = w.ws("agent-2");
    let names = support::names(&tree);
    assert!(names.contains(&"Keep".to_string()), "{names:?}");
    assert!(names.contains(&"Readme.md".to_string()), "{names:?}");
    assert_exact(&w, &tree, &commit, "respelled");
}

/// Two names of one commit that are one on NTFS: Git writes one of the files.
#[test]
fn a_commit_windows_cannot_hold_is_refused_before_anything_changes() {
    for (one, other, code) in [
        ("odd/Name.txt", "odd/name.txt", "ws/recycle-path-conflict"),
        ("odd/nul.txt", "odd/b.txt", "ws/recycle-git-path"),
    ] {
        let (w, _, _) = setup("entry-names");
        let proj = w.proj();
        std::fs::write(proj.join(".git/one"), "one\n").unwrap();
        let blob = w.git(&proj, &["hash-object", "-w", "--no-filters", ".git/one"]);
        let blob = blob.trim();
        // Neither can be added from the work tree, nor may the index have it.
        let tree = w.git(&proj, &["rev-parse", "HEAD^{tree}"]);
        let names = [one, other].map(|path| path.rsplit_once('/').unwrap().1);
        let rows = names
            .map(|name| format!("100644 blob {blob}\t{name}\n"))
            .concat();
        let odd = git_in(&w, &["mktree"], &rows);
        let all = w.git(&proj, &["ls-tree", tree.trim()]);
        let all = format!("{all}040000 tree {}\todd\n", odd.trim());
        let root = git_in(&w, &["mktree"], &all);
        let commit = w.git(
            &proj,
            &["commit-tree", root.trim(), "-p", "HEAD", "-m", "odd names"],
        );
        let tree = w.ws("agent-1");
        let before = everything(&tree);
        let out = from_agent(&w, commit.trim(), &[]);
        assert_eq!(out.code_word(), code, "{}", out.stderr);
        unchanged(&w, &before);
    }
}

fn git_in(w: &World, args: &[&str], input: &str) -> String {
    use std::io::Write;
    let mut command = std::process::Command::new("git");
    command.arg("-C").arg(w.proj()).args(args);
    w.env(&mut command);
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// Read-only files stop neither the removal nor the placing, and a read-only
/// file that stays is as it was.
#[test]
fn read_only_files_are_recycled_like_others() {
    let (w, _, c2) = setup("entry-read-only");
    let tree = w.ws("agent-1");
    for entry in [
        ".env",
        "two.txt",
        "src/main.rs",
        "keep/k05.txt",
        "target/debug/app",
        ".checkpoint-workspace",
        ".git",
    ] {
        run("attrib", &[&"+R", &tree.join(entry)]);
    }
    let kept = [
        identity(&tree.join("keep/k05.txt")),
        identity(&tree.join("target/debug/app")),
    ];
    recycled(&w, &c2);
    assert!(!tree.join(".env").exists() && !tree.join("two.txt").exists());
    assert_eq!(
        kept,
        [
            identity(&tree.join("keep/k05.txt")),
            identity(&tree.join("target/debug/app"))
        ]
    );
    assert_rescued(&w, "read-only");
    assert_eq!(w.git(&tree, &["status", "--porcelain"]), "");
}

/// A tree that its owner let others into stays so, and that is told.
#[test]
fn who_may_use_the_tree_is_left_as_it_is_and_told() {
    let (w, _, c2) = setup("entry-access");
    let tree = w.ws("agent-1");
    let out = from_agent(&w, &c2, &["--dry-run"]);
    assert!(!out.stdout.contains("not private"), "{}", out.stdout);
    run("icacls", &[&tree, &"/grant", &"*S-1-1-0:(OI)(CI)(RX)"]);
    let before = run("icacls", &[&tree]);
    let out = from_agent(&w, &c2, &[]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("not private to you"), "{}", out.stdout);
    assert_eq!(run("icacls", &[&tree]), before);
}
