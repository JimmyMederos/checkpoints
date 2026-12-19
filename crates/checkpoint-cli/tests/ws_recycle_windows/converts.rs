//! Git for Windows writes CRLF when nothing says otherwise. A recycle writes a
//! commit's files only where Git writes them byte for byte; where Git converts
//! them it is Git's to do, so a fresh workspace is made.

use super::*;

/// A name, the repository's configuration, `.gitattributes`, and whether a
/// recycle writes the files.
type Says = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static str,
    bool,
);

/// What a project says of line endings.
const SAYS: &[Says] = &[
    // Nothing in the repository converts: what `git init` leaves, with the
    // installer's `core.autocrlf` overridden.
    ("plain", &[("core.autocrlf", "false")], "", true),
    (
        "input",
        &[("core.autocrlf", "input")],
        "* text=auto\n",
        true,
    ),
    (
        "lf",
        &[("core.autocrlf", "false"), ("core.eol", "lf")],
        "* text=auto\n",
        true,
    ),
    // The project says it for everybody, so no setting is needed.
    (
        "pinned",
        &[("core.autocrlf", "false")],
        "* text=auto eol=lf\n*.bin binary\n",
        true,
    ),
    (
        "auto",
        &[("core.autocrlf", "false")],
        "* text=auto\n",
        false,
    ),
    ("text", &[("core.autocrlf", "false")], "*.txt text\n", false),
    (
        "crlf",
        &[("core.autocrlf", "input")],
        "*.txt eol=crlf\n",
        false,
    ),
    // `core.autocrlf=true` converts a path only where its attributes leave
    // the line endings undecided: no attributes at all, or a path left out.
    ("autocrlf", &[("core.autocrlf", "true")], "", false),
    (
        "autocrlf-partly",
        &[("core.autocrlf", "true")],
        "*.rs text=auto eol=lf\n",
        false,
    ),
    (
        "autocrlf-text",
        &[("core.autocrlf", "true")],
        "* text=auto\n",
        false,
    ),
    // Every path pinned, by `eol=lf` or as binary: Git writes the blobs.
    (
        "autocrlf-pinned",
        &[("core.autocrlf", "true")],
        "* text=auto eol=lf\n*.bin binary\n",
        true,
    ),
    (
        "autocrlf-binary",
        &[("core.autocrlf", "true")],
        "* -text\n",
        true,
    ),
];

#[test]
fn only_a_checkout_that_git_does_not_convert_is_written() {
    for (tag, config, attributes, written) in SAYS {
        eprintln!("== {tag}");
        let (w, _, _) = setup(&format!("eol-{tag}"));
        let proj = w.proj();
        w.git(&proj, &["config", "--unset-all", "core.eol"]);
        for (key, value) in *config {
            w.git(&proj, &["config", key, value]);
        }
        write(&proj, ".gitattributes", attributes);
        write(&proj, "lines.txt", "one\ntwo\n");
        w.git(&proj, &["add", "-A"]);
        w.git(&proj, &["commit", "-q", "-m", tag]);
        let commit = rev(&w, "HEAD");
        if *written {
            recycled(&w, &commit);
            let tree = w.ws("agent-2");
            assert_exact(&w, &tree, &commit, tag);
            let lines = std::fs::read(tree.join("lines.txt")).unwrap();
            assert_eq!(lines, b"one\ntwo\n", "{tag}");
        } else {
            let said = refused(&w, &commit, "ws/recycle-git-path");
            assert!(said.contains("crlf") || said.contains("CRLF"), "{said}");
            // What it made instead is what Git makes.
            let fresh = w.ws("agent-2");
            assert_eq!(
                support::snapshot(&fresh),
                w.git_checkout_snapshot(&commit),
                "{tag}"
            );
        }
    }
}

/// Git for Windows has `core.autocrlf=true` from its installer in the system's
/// configuration, which the commands of these tests do not read. A user's own
/// stands for it here.
#[test]
fn what_the_machine_says_counts_unless_the_project_says_otherwise() {
    let (w, _, c2) = setup("eol-machine");
    write(
        &w.base.join("home"),
        ".gitconfig",
        "[core]\n\tautocrlf = true\n",
    );
    // The project of these tests says `false`.
    recycled(&w, &c2);
    let (w, _, c2) = setup("eol-machine-alone");
    write(
        &w.base.join("home"),
        ".gitconfig",
        "[core]\n\tautocrlf = true\n",
    );
    w.git(&w.proj(), &["config", "--unset-all", "core.autocrlf"]);
    refused(&w, &c2, "ws/recycle-git-path");
}

/// With `core.symlinks` or without, a commit with a symbolic link is Git's.
#[test]
fn a_commit_with_a_symbolic_link_is_gits() {
    let (w, _, _) = setup("eol-symlink");
    let proj = w.proj();
    std::fs::write(proj.join(".git/link"), "src/main.rs").unwrap();
    let blob = w.git(&proj, &["hash-object", "-w", "--no-filters", ".git/link"]);
    let row = format!("120000,{},a-link", blob.trim());
    w.git(&proj, &["update-index", "--add", "--cacheinfo", &row]);
    w.git(&proj, &["commit", "-q", "-m", "a link"]);
    let commit = rev(&w, "HEAD");
    let said = refused(&w, &commit, "ws/recycle-git-path");
    assert!(said.contains("a-link"), "{said}");
}

/// Git takes a file for unchanged by what its index says of it. The index that
/// a recycle writes must say what Git for Windows itself would, or every
/// `git status` reads all the files, or takes a changed one for the same.
#[test]
fn the_index_is_as_git_would_write_it() {
    let (w, _, c2) = setup("index-rows");
    let tree = w.ws("agent-1");
    // Git compares seconds only: one file is written long before it was made.
    let early = tree.join("keep/k05.txt");
    let early = std::fs::OpenOptions::new().write(true).open(early).unwrap();
    let hour = std::time::Duration::from_secs(3600);
    early
        .set_modified(std::time::SystemTime::now() - hour)
        .unwrap();
    drop(early);
    recycled(&w, &c2);
    let rows = |dir: &Path| w.git(dir, &["ls-files", "--debug"]);
    let ours = rows(&tree);
    assert!(ours.contains("mtime:") && ours.contains("size:"), "{ours}");
    // Git's own: the same rows read from the commit, and every file looked at.
    w.git(&tree, &["read-tree", "--reset", "HEAD"]);
    w.git(&tree, &["update-index", "-q", "--really-refresh"]);
    assert_eq!(rows(&tree), ours);
}

/// A change of the same length right after the recycle is seen.
#[test]
fn a_change_right_after_is_seen_by_git() {
    let (w, _, c2) = setup("index-racy");
    recycled(&w, &c2);
    let tree = w.ws("agent-2");
    for path in ["gen/g05.txt", "keep/k05.txt"] {
        let was = std::fs::read_to_string(tree.join(path)).unwrap();
        std::fs::write(tree.join(path), was.to_uppercase()).unwrap();
    }
    let status = w.git(&tree, &["status", "--porcelain"]);
    assert_eq!(status, " M gen/g05.txt\n M keep/k05.txt\n");
}
