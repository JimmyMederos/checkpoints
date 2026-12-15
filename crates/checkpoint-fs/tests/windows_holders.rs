//! Which processes hold a tree on Windows (DESIGN B7 and B13), against real
//! holders: one test per row of the measured holder matrix, each a real child
//! process. `RootedDir::holders` must find every one; `removal_blockers` every
//! one that stops a delete.
//!
//! A virus scanner or an indexer may open a new file for a moment. Such a
//! holder is another account's, so it never hides a child (which is reported
//! at once) and "free" only has to wait it out: `PATIENT`.

#![cfg(windows)]

use std::ffi::OsStr;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_fs::{HeldAs, HolderAnswer, HolderOptions, RemovalCheck, Unanswered, WinRootedDir};

#[path = "support/holder.rs"]
mod holder;
mod support;
use holder::{Break, ForeignPoint, Hold, Holder, Lease, GENERIC_READ, READ_WRITE};
use support::bindlink::bind_or_skip;
use support::TempDir;

/// The child's side of [`holder`]: nothing in a normal run.
#[test]
fn holder_child() {
    holder::child(|tree| match look(tree) {
        HolderAnswer::Held { by, unanswered } => {
            assert!(unanswered.is_none(), "{unanswered:?}");
            let pids = by.iter().map(|holder| holder.pid.to_string());
            format!("held {}", pids.collect::<Vec<_>>().join(" "))
        }
        HolderAnswer::Free => "free".to_string(),
        HolderAnswer::CannotTell(why) => format!("cannot tell {why:?}").replace('\n', " "),
    });
}

const ALL: u32 = 7;
const READ_ONLY_SHARE: u32 = 1;

fn patient() -> HolderOptions {
    HolderOptions {
        retry: Duration::from_secs(60),
        ..HolderOptions::default()
    }
}

fn look(tree: &Path) -> HolderAnswer {
    WinRootedDir::open(tree).unwrap().holders(patient())
}

fn check(tree: &Path) -> RemovalCheck {
    WinRootedDir::open(tree)
        .unwrap()
        .removal_blockers(patient())
}

/// A tree with a little of everything, outside which the children run.
struct Tree {
    tmp: TempDir,
    root: PathBuf,
}

impl Tree {
    fn new(tag: &str) -> Tree {
        let tmp = TempDir::new(tag);
        let root = tmp.path().join("tree");
        std::fs::create_dir_all(root.join("sub").join("deep")).unwrap();
        for file in ["a.txt", "sub/b.txt", "sub/deep/file.txt"] {
            std::fs::write(root.join(file), vec![b'x'; 5000]).unwrap();
        }
        for of in ["sub/deep/file.txt", "sub"] {
            std::fs::write(root.join(format!("{of}:side")), b"stream").unwrap();
        }
        Tree { tmp, root }
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.root.join(rel.replace('/', "\\"))
    }

    fn assert_free(&self) {
        match look(&self.root) {
            HolderAnswer::Free => {}
            other => panic!("not free: {other:?}"),
        }
        match check(&self.root) {
            RemovalCheck::NoBlockerSeen => {}
            other => panic!("a blocker: {other:?}"),
        }
    }

    /// Is the child `pid` reported, as this user's, using `path`?
    fn assert_seen(&self, held: &[checkpoint_fs::Holder], pid: u32, how: HeldAs, path: &str) {
        let row = held
            .iter()
            .find(|row| row.pid == pid)
            .unwrap_or_else(|| panic!("{pid} is missing: {held:?}"));
        assert_eq!((row.how, row.path.as_str()), (how, path), "{held:?}");
        assert_eq!(row.mine, Some(true), "{row:?}");
        assert!(row.session.is_some(), "{row:?}");
        let command = row.command.as_deref().unwrap().to_lowercase();
        assert!(command.ends_with(".exe"), "{row:?}");
        // This process is never in the answer, though it holds the tree.
        let me = std::process::id();
        assert!(held.iter().all(|row| row.pid != me), "{held:?}");
    }

    fn assert_held(&self, pid: u32, how: HeldAs, path: &str) {
        match look(&self.root) {
            HolderAnswer::Held { by, .. } => self.assert_seen(&by, pid, how, path),
            other => panic!("{path} is held, not {other:?}"),
        }
    }

    /// One row: free, held by `holder`, and free again once it is gone.
    /// `blocks`: does the removal check see it?
    fn row(&self, holder: Holder, how: HeldAs, path: &str, blocks: bool) {
        self.assert_held(holder.pid, how, path);
        match check(&self.root) {
            RemovalCheck::Blocked { by, .. } if blocks => {
                self.assert_seen(&by, holder.pid, how, path)
            }
            RemovalCheck::NoBlockerSeen if !blocks => {}
            other => panic!("{path}, blocks={blocks}: {other:?}"),
        }
        holder.release();
        self.assert_free();
    }
}

#[test]
fn a_working_directory_at_the_top_holds_the_tree() {
    let tree = Tree::new("holders-cwd");
    tree.assert_free();
    let holder = Holder::new(Hold::Cwd, &tree.root);
    tree.row(holder, HeldAs::Directory, ".", true);
}

#[test]
fn a_working_directory_deep_in_the_tree_holds_it() {
    let tree = Tree::new("holders-cwd-deep");
    let holder = Holder::new(Hold::Cwd, &tree.at("sub/deep"));
    tree.row(holder, HeldAs::Directory, "sub/deep", true);
}

#[test]
fn a_file_open_for_writing_that_denies_deletes_holds_the_tree() {
    let tree = Tree::new("holders-rw");
    let holder = Holder::new(Hold::Open(READ_WRITE, 3), &tree.at("sub/b.txt"));
    tree.row(holder, HeldAs::File, "sub/b.txt", true);
}

#[test]
fn a_file_open_for_writing_that_shares_everything_holds_the_tree() {
    let tree = Tree::new("holders-rw-all");
    let holder = Holder::new(Hold::Open(READ_WRITE, ALL), &tree.at("sub/b.txt"));
    tree.row(holder, HeldAs::File, "sub/b.txt", true);
}

/// Does not stop a delete: only the full scan sees it. The two answers must
/// not be taken for each other.
#[test]
fn a_file_open_for_reading_that_shares_everything_holds_the_tree() {
    let tree = Tree::new("holders-read-all");
    let holder = Holder::new(Hold::Open(GENERIC_READ, ALL), &tree.at("sub/b.txt"));
    tree.row(holder, HeldAs::File, "sub/b.txt", false);
}

#[test]
fn a_file_open_for_reading_that_denies_writes_and_deletes_holds_the_tree() {
    let tree = Tree::new("holders-read");
    let open = Hold::Open(GENERIC_READ, READ_ONLY_SHARE);
    let holder = Holder::new(open, &tree.at("sub/b.txt"));
    tree.row(holder, HeldAs::File, "sub/b.txt", true);
}

/// The least access there is still keeps NTFS from renaming the tree.
#[test]
fn a_file_open_only_for_its_attributes_holds_the_tree() {
    let tree = Tree::new("holders-attributes");
    let holder = Holder::new(Hold::Open(0x80, ALL), &tree.at("sub/b.txt"));
    std::fs::rename(&tree.root, tree.tmp.path().join("moved")).unwrap_err();
    tree.row(holder, HeldAs::File, "sub/b.txt", false);
}

#[test]
fn a_directory_watch_holds_the_tree() {
    let tree = Tree::new("holders-watch");
    let holder = Holder::new(Hold::Watch, &tree.at("sub"));
    tree.row(holder, HeldAs::Directory, "sub", true);
}

#[test]
fn a_read_only_view_with_its_handles_closed_holds_the_tree() {
    let tree = Tree::new("holders-view");
    let view = Hold::View { writable: false };
    let holder = Holder::new(view, &tree.at("sub/deep/file.txt"));
    tree.row(holder, HeldAs::File, "sub/deep/file.txt", false);
}

#[test]
fn a_writable_view_with_its_handles_closed_holds_the_tree() {
    let tree = Tree::new("holders-view-write");
    let view = Hold::View { writable: true };
    let holder = Holder::new(view, &tree.at("sub/deep/file.txt"));
    tree.row(holder, HeldAs::File, "sub/deep/file.txt", true);
}

#[test]
fn a_stream_of_a_file_open_for_writing_holds_the_tree() {
    let tree = Tree::new("holders-stream");
    let stream = "sub/deep/file.txt:side";
    let holder = Holder::new(Hold::Open(READ_WRITE, READ_ONLY_SHARE), &tree.at(stream));
    tree.row(holder, HeldAs::Stream, stream, true);
    // Opened with no sharing at all, it answers just the same.
    let holder = Holder::new(Hold::Open(READ_WRITE, 0), &tree.at(stream));
    tree.row(holder, HeldAs::Stream, stream, true);
    // Sharing everything, not even a writer keeps the file from being deleted:
    // only the full scan sees it.
    for access in [GENERIC_READ, READ_WRITE] {
        let holder = Holder::new(Hold::Open(access, ALL), &tree.at(stream));
        tree.row(holder, HeldAs::Stream, stream, false);
    }
}

/// Directories have named streams too, and an answer for the directory itself
/// does not cover them.
#[test]
fn a_stream_of_a_directory_holds_the_tree() {
    let tree = Tree::new("holders-dir-stream");
    let holder = Holder::new(Hold::Open(GENERIC_READ, ALL), &tree.at("sub:side"));
    tree.row(holder, HeldAs::Stream, "sub:side", true);
}

#[test]
fn a_loaded_library_holds_the_tree() {
    let tree = Tree::new("holders-dll");
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    std::fs::copy(system.join("version.dll"), tree.at("sub/lib.dll")).unwrap();
    tree.assert_free();
    let holder = Holder::new(Hold::Load, &tree.at("sub/lib.dll"));
    tree.row(holder, HeldAs::File, "sub/lib.dll", true);
}

#[test]
fn a_running_program_holds_the_tree() {
    let tree = Tree::new("holders-exe");
    let program = tree.at("sub/deep/app.exe");
    std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let holder = Holder::from_program(&program, Hold::Run, Path::new("."));
    let HolderAnswer::Held {
        by: held,
        unanswered,
    } = look(&tree.root)
    else {
        panic!("a running program is a holder");
    };
    assert!(unanswered.is_none(), "{unanswered:?}");
    let row = held.iter().find(|row| row.pid == holder.pid);
    assert_eq!(row.unwrap().command.as_deref(), Some("app.exe"));
    tree.row(holder, HeldAs::File, "sub/deep/app.exe", true);
}

/// Every Git object is read-only. A write open of one is ACCESS_DENIED whoever
/// uses it, so the file itself has to be asked; with no user it is clear.
#[test]
fn a_read_only_file_is_clear_until_a_program_uses_it() {
    let tree = Tree::new("holders-read-only");
    let file = tree.at("sub/b.txt");
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file, permissions.clone()).unwrap();
    tree.assert_free();
    let open = Hold::Open(GENERIC_READ, READ_ONLY_SHARE);
    tree.row(Holder::new(open, &file), HeldAs::File, "sub/b.txt", true);
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&file, permissions).unwrap();
}

/// One row per process, its first entry named, and every process there.
#[test]
fn each_process_is_one_row_with_its_first_entry_and_how_many() {
    let tree = Tree::new("holders-rows");
    let cwd = Holder::new(Hold::Cwd, &tree.at("sub"));
    let first = Holder::new(Hold::Open(GENERIC_READ, ALL), &tree.at("a.txt"));
    let second = Holder::new(Hold::Open(GENERIC_READ, ALL), &tree.at("a.txt"));
    let HolderAnswer::Held {
        by: held,
        unanswered,
    } = look(&tree.root)
    else {
        panic!("three processes hold the tree");
    };
    tree.assert_seen(&held, cwd.pid, HeldAs::Directory, "sub");
    tree.assert_seen(&held, first.pid, HeldAs::File, "a.txt");
    tree.assert_seen(&held, second.pid, HeldAs::File, "a.txt");
    let pids: Vec<u32> = held.iter().map(|row| row.pid).collect();
    assert!(pids.is_sorted_by(|a, b| a < b), "{pids:?}");
    let mut mine = held.iter().filter(|row| row.mine == Some(true));
    assert!(mine.all(|row| row.entries == 1), "{held:?}");
    assert!(unanswered.is_none(), "{unanswered:?}");
    drop((cwd, first, second));

    // One that holds several is still one row: the first by path, and how
    // many, a stream counted by itself.
    let entries =
        ["sub/deep/file.txt:side", "sub/b.txt", "a.txt", "sub/deep"].map(|rel| tree.at(rel));
    let paths = entries.each_ref().map(PathBuf::as_path);
    let busy = Holder::of_all(Hold::Open(GENERIC_READ, ALL), &paths);
    let HolderAnswer::Held { by: held, .. } = look(&tree.root) else {
        panic!("a process holds the tree");
    };
    tree.assert_seen(&held, busy.pid, HeldAs::File, "a.txt");
    let rows: Vec<_> = held.iter().filter(|row| row.pid == busy.pid).collect();
    assert_eq!((rows.len(), rows[0].entries), (1, 4), "{held:?}");
}

/// Both directions across elevation. (The tests run elevated in CI; without
/// that both sides are a standard user's, and the answer is the same.)
#[test]
fn elevation_hides_no_holder_in_either_direction() {
    let tree = Tree::new("holders-standard");
    let file = tree.at("sub/b.txt");
    for hold in [Hold::Open(GENERIC_READ, ALL), Hold::View { writable: true }] {
        let standard = Holder::as_standard_user(hold, &file);
        tree.assert_held(standard.pid, HeldAs::File, "sub/b.txt");
    }
    let standard = Holder::as_standard_user(Hold::Cwd, &tree.at("sub/deep"));
    tree.assert_held(standard.pid, HeldAs::Directory, "sub/deep");
    drop(standard);

    let ask = || {
        let scanner = Holder::as_standard_user(Hold::Scan, &tree.root);
        scanner.said.clone()
    };
    assert_eq!(ask(), "free");
    for (hold, path) in [
        (Hold::Open(READ_WRITE, 3), file.clone()),
        (Hold::Cwd, tree.at("sub")),
        (Hold::Open(READ_WRITE, 0), tree.at("sub:side")),
    ] {
        let holder = Holder::new(hold, &path);
        let said = ask();
        let mut words = said.split(' ');
        assert_eq!(words.next(), Some("held"), "{said}");
        let pid = holder.pid.to_string();
        assert!(words.any(|word| word == pid), "{pid} in {said}");
    }
}

/// D4: a process of another account is waited for, and then holds the tree
/// like any other: no list lets one through. Windows itself is one here: it
/// holds what a program opens through a network share of this machine.
#[test]
fn another_accounts_holder_blocks_after_the_retry() {
    let tree = Tree::new("holders-foreign");
    let Some(share) = through_share(&tree.at("sub/b.txt")) else {
        return;
    };
    let opened = std::fs::File::open(&share).unwrap();
    let retry = Duration::from_millis(300);
    let started = Instant::now();
    let root = WinRootedDir::open(&tree.root).unwrap();
    let answer = root.holders(HolderOptions {
        retry,
        ..HolderOptions::default()
    });
    assert!(started.elapsed() >= retry, "{:?}", started.elapsed());
    let HolderAnswer::Held { by: held, .. } = answer else {
        panic!("{answer:?}");
    };
    let row = held.iter().find(|row| row.pid == 4).unwrap();
    assert_eq!(row.command.as_deref(), Some("System"), "{row:?}");
    // Windows gives System's account to nobody: not known to be mine.
    assert_eq!((row.mine, row.session), (None, Some(0)), "{row:?}");
    assert_eq!(row.path, "sub/b.txt");
    // A process of this user's is not waited for.
    let mine = Holder::new(Hold::Cwd, &tree.root);
    let started = Instant::now();
    let answer = root.holders(patient());
    assert!(started.elapsed() < Duration::from_secs(30));
    let HolderAnswer::Held { by: held, .. } = answer else {
        panic!("{answer:?}");
    };
    tree.assert_seen(&held, mine.pid, HeldAs::Directory, ".");
    drop(mine);
    drop(opened);
    // The share lets go some seconds later.
    tree.assert_free();
}

/// `path` on this machine's administrative share of its drive.
fn through_share(path: &Path) -> Option<PathBuf> {
    let local = path.display().to_string();
    let (drive, rest) = local.split_once(":\\").unwrap();
    let share = PathBuf::from(format!(r"\\localhost\{drive}$\{rest}"));
    if std::fs::metadata(&share).is_err() {
        eprintln!("SKIP-LOUD: {share:?} is not reachable; the network leg did not run");
        return None;
    }
    Some(share)
}

/// Both looks at `tree` cannot tell, about the same entries, without looking
/// twice. A virus scanner passing through is looked past, and only that.
fn cannot_tell(tree: &Path) -> Unanswered {
    let options = HolderOptions {
        retry: Duration::ZERO,
        ..HolderOptions::default()
    };
    let root = WinRootedDir::open(tree).unwrap();
    let started = Instant::now();
    let passing = |held: &[checkpoint_fs::Holder]| {
        assert!(started.elapsed() < Duration::from_secs(60), "{held:?}");
        held.iter().all(|row| row.mine != Some(true))
    };
    let full = loop {
        match root.holders(options) {
            HolderAnswer::CannotTell(why) => break why,
            HolderAnswer::Held { by, .. } if passing(&by) => {}
            other => panic!("{other:?}"),
        }
    };
    let removal = loop {
        match root.removal_blockers(options) {
            RemovalCheck::CannotTell(why) => break why,
            RemovalCheck::Blocked { by, .. } if passing(&by) => {}
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(removal.entries, full.entries, "{removal:?}");
    assert_eq!(full.sample.len() as u64, full.entries.min(5));
    full
}

/// Through a share the query succeeds and leaves local holders out (measured),
/// so such a tree must never get as far as an empty answer.
#[test]
fn a_tree_reached_through_a_share_cannot_be_asked() {
    let tree = Tree::new("holders-share");
    let Some(share) = through_share(&tree.root) else {
        return;
    };
    let refused = WinRootedDir::open(&share).map(drop).unwrap_err();
    assert_eq!(refused.code, "fs/mount-guard-unavailable", "{refused:?}");
}

/// The tree's place is checked before anything in it is asked, and each folder
/// before it is entered.
#[test]
fn a_tree_where_no_workspace_may_be_cannot_be_told() {
    let tree = Tree::new("holders-place");
    let _holder = Holder::new(Hold::Open(GENERIC_READ, ALL), &tree.at("a.txt"));
    let mark = |attributes: &str| {
        let folder = tree.tmp.path().display();
        let script = format!("(Get-Item -LiteralPath '{folder}').Attributes = '{attributes}'");
        run(
            "powershell",
            &["-NoProfile", "-Command", &script].map(OsStr::new),
        );
    };
    mark("Directory, Offline");
    let why = cannot_tell(&tree.root);
    mark("Directory");
    assert_eq!((why.entries, why.sample[0].0.as_str()), (1, "."));
    assert_eq!(why.sample[0].1.code, "fs/cloud-sync-root", "{why:?}");
    drop(_holder);

    let exact = tree.at("exact");
    std::fs::create_dir(&exact).unwrap();
    let path = exact.display().to_string();
    let set = ["file", "setCaseSensitiveInfo", &path, "enable"];
    run("fsutil", &set.map(OsStr::new));
    let why = cannot_tell(&tree.root);
    assert_eq!((why.entries, why.sample[0].0.as_str()), (1, "exact"));
    let code = why.sample[0].1.code;
    assert_eq!(code, "fs/case-sensitive-directory", "{why:?}");
}

fn run(program: &str, arguments: &[&OsStr]) {
    let out = std::process::Command::new(program)
        .args(arguments)
        .output()
        .unwrap();
    assert!(out.status.success(), "{program}: {out:?}");
}

/// A folder that may not be listed may hide a holder: cannot tell, not free,
/// and a holder elsewhere is still reported.
#[test]
fn a_folder_that_cannot_be_listed_cannot_be_told() {
    let tree = Tree::new("holders-denied");
    let denied = tree.at("sub/deep");
    /// Takes the denial away, also when the test fails: the scratch folder
    /// could not be removed with it.
    struct AllowedAgain(PathBuf);
    impl Drop for AllowedAgain {
        fn drop(&mut self) {
            let everyone = [OsStr::new("/remove:d"), OsStr::new("*S-1-1-0")];
            let mut icacls = std::process::Command::new("icacls");
            let _ = icacls.arg(&self.0).args(everyone).output();
        }
    }
    let allowed_again = AllowedAgain(denied.clone());
    let everyone = OsStr::new("*S-1-1-0:(RD)");
    run(
        "icacls",
        &[denied.as_os_str(), OsStr::new("/deny"), everyone],
    );
    let hidden = Holder::new(Hold::Open(GENERIC_READ, ALL), &tree.at("sub/deep/file.txt"));
    let why = cannot_tell(&tree.root);
    assert_eq!(why.entries, 1, "{why:?}");
    assert_eq!(why.sample[0].0, "sub/deep");
    assert_eq!(why.sample[0].1.code, "EACCES", "{why:?}");

    let seen = Holder::new(Hold::Open(GENERIC_READ, ALL), &tree.at("a.txt"));
    let HolderAnswer::Held {
        by: held,
        unanswered,
    } = look(&tree.root)
    else {
        panic!("a holder was there to be seen");
    };
    tree.assert_seen(&held, seen.pid, HeldAs::File, "a.txt");
    assert_eq!(unanswered.map(|why| why.entries), Some(1), "{held:?}");
    drop(allowed_again);
    drop(seen);
    let path = "sub/deep/file.txt";
    tree.row(hidden, HeldAs::File, path, false);
}

/// No link is followed and no bind link crossed: what is used behind one is
/// not the tree's. Behind a bind link nothing can be told.
#[test]
fn nothing_behind_a_link_is_the_trees() {
    let tree = Tree::new("holders-links");
    let outside = tree.tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("theirs.txt"), b"theirs").unwrap();
    let _holder = Holder::new(
        Hold::Open(READ_WRITE, READ_ONLY_SHARE),
        &outside.join("theirs.txt"),
    );
    let _cwd = Holder::new(Hold::Cwd, &outside);
    let junction = tree.at("junction");
    run(
        "cmd",
        &[
            OsStr::new("/C"),
            OsStr::new("mklink"),
            OsStr::new("/J"),
            junction.as_os_str(),
            outside.as_os_str(),
        ],
    );
    tree.assert_free();
    // The link itself, never its target.
    std::fs::remove_dir(&junction).unwrap();

    let bound = tree.at("bound");
    std::fs::create_dir(&bound).unwrap();
    let Some(_link) = bind_or_skip(&bound, &outside, false) else {
        return;
    };
    let why = cannot_tell(&tree.root);
    assert_eq!(why.entries, 1, "{why:?}");
    assert_eq!(why.sample[0].0, "bound");
    assert_eq!(why.sample[0].1.code, "fs/mount-boundary", "{why:?}");
}

/// A folder under a reparse point that is not a link (a cloud files folder is
/// one) holds entries that the scan does not open, so neither look may pass
/// it: what is in use below it is not seen.
#[test]
fn a_folder_that_is_a_foreign_reparse_point_cannot_be_told() {
    let tree = Tree::new("holders-placeholder");
    let folder = tree.at("sub/deep");
    let hidden = Holder::new(Hold::Open(READ_WRITE, 3), &folder.join("file.txt"));
    let point = ForeignPoint::set(&folder);
    let why = cannot_tell(&tree.root);
    drop(point);
    assert_eq!((why.entries, why.sample[0].0.as_str()), (1, "sub/deep"));
    assert_eq!(why.sample[0].1.code, "fs/reparse-point-refused", "{why:?}");
    tree.row(hidden, HeldAs::File, "sub/deep/file.txt", true);

    // A file that is one hides nothing: it is asked as itself.
    let file = tree.at("sub/placeholder.bin");
    std::fs::write(&file, b"").unwrap();
    let point = ForeignPoint::set(&file);
    tree.assert_free();
    drop(point);
}

/// A program that holds a link to a folder holds a directory.
#[test]
fn a_held_folder_link_is_reported_as_a_directory() {
    let tree = Tree::new("holders-held-link");
    let outside = tree.tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let junction = tree.at("junction");
    run(
        "cmd",
        &[
            OsStr::new("/C"),
            OsStr::new("mklink"),
            OsStr::new("/J"),
            junction.as_os_str(),
            outside.as_os_str(),
        ],
    );
    let holder = Holder::new(Hold::OpenLink, &junction);
    tree.assert_held(holder.pid, HeldAs::Directory, "junction");
    holder.release();
    std::fs::remove_dir(&junction).unwrap();
}

/// One file under two names is one entry, whichever name it was opened by,
/// also when that is outside the tree. The removal check's own threads do not
/// refuse each other on it.
#[test]
fn a_file_with_two_names_is_asked_once_and_held_through_either() {
    let tree = Tree::new("holders-links-hard");
    let outside = tree.tmp.path().join("outside.txt");
    for link in [tree.at("sub/again.txt"), outside.clone()] {
        std::fs::hard_link(tree.at("a.txt"), link).unwrap();
    }
    for _ in 0..20 {
        tree.assert_free();
    }
    for opened in [outside, tree.at("sub/again.txt")] {
        let holder = Holder::new(Hold::Open(READ_WRITE, 3), &opened);
        let HolderAnswer::Held { by, .. } = look(&tree.root) else {
            panic!("the file is held");
        };
        let row = by.iter().find(|row| row.pid == holder.pid).unwrap();
        assert_eq!(row.entries, 1, "{row:?}");
        assert!(["a.txt", "sub/again.txt"].contains(&row.path.as_str()));
        let RemovalCheck::Blocked { by, .. } = check(&tree.root) else {
            panic!("the file cannot be deleted");
        };
        assert!(by.iter().any(|row| row.pid == holder.pid), "{by:?}");
    }
}

/// Names that Win32 paths cannot spell are entries like any other.
#[test]
fn a_file_with_a_name_only_the_kernel_takes_is_asked() {
    let tree = Tree::new("holders-names");
    for name in ["CON", "dot.", "space "] {
        let path = PathBuf::from(format!(r"\\?\{}\{name}", tree.root.display()));
        std::fs::write(&path, b"x").unwrap();
        tree.assert_free();
        let holder = Holder::new(Hold::Open(READ_WRITE, 3), &path);
        tree.row(holder, HeldAs::File, name, true);
        std::fs::remove_file(&path).unwrap();
    }
}

/// A file deleted the old way keeps its name until its last user lets go, and
/// opens for nobody: there is a user, and it cannot be asked who.
#[test]
fn a_file_whose_delete_is_pending_cannot_be_told() {
    let tree = Tree::new("holders-pending");
    let file = tree.at("sub/b.txt");
    let holder = Holder::new(Hold::Open(GENERIC_READ, ALL), &file);
    // FILE_FLAG_DELETE_ON_CLOSE, opened and closed.
    let deleted = std::fs::OpenOptions::new()
        .access_mode(0x0001_0000)
        .share_mode(ALL)
        .custom_flags(0x0400_0000)
        .open(&file);
    drop(deleted.unwrap());
    let why = cannot_tell(&tree.root);
    assert_eq!((why.entries, why.sample[0].0.as_str()), (1, "sub/b.txt"));
    holder.release();
    tree.assert_free();
    assert!(!file.exists());
}

/// An open the removal needs is refused as in use and no process is found:
/// not clear. Here the user is this process, which is left out of answers.
#[test]
fn a_refused_open_that_no_process_explains_is_not_clear() {
    let tree = Tree::new("holders-unexplained");
    let own = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(READ_ONLY_SHARE)
        .open(tree.at("sub/b.txt"))
        .unwrap();
    let options = HolderOptions {
        retry: Duration::ZERO,
        ..HolderOptions::default()
    };
    let root = WinRootedDir::open(&tree.root).unwrap();
    let started = Instant::now();
    let why = loop {
        match root.removal_blockers(options) {
            RemovalCheck::CannotTell(why) => break why,
            // A virus scanner passing through.
            RemovalCheck::Blocked { .. } if started.elapsed() < patient().retry => {}
            other => panic!("{other:?}"),
        }
    };
    assert_eq!((why.entries, why.sample[0].0.as_str()), (1, "sub/b.txt"));
    assert!(matches!(look(&tree.root), HolderAnswer::Free));
    drop(own);
    tree.assert_free();
}

/// A program may ask to be told before anyone else opens its file, and the
/// open then waits for its answer. One that never answers must not stop the
/// scan: the removal's opens give up at once and name it, also the reader that
/// shares everything, for which the delete itself would wait.
#[test]
fn a_program_that_never_answers_an_oplock_break_does_not_hang_the_scan() {
    let tree = Tree::new("holders-oplock");
    let path = "sub/b.txt";
    for lease in [Lease::Batch, Lease::Filter] {
        let holder = Holder::new(Hold::Lease(lease, Break::Ignored), &tree.at(path));
        let pid = holder.pid;
        let (tell, told) = std::sync::mpsc::channel();
        let root = tree.root.clone();
        let scan = std::thread::spawn(move || tell.send((look(&root), check(&root))));
        let answer = told.recv_timeout(Duration::from_secs(30));
        // Ends the oplock, and with it a scan that waits for it.
        holder.release();
        let (full, removal) = answer.expect("the scan waited for the oplock's holder");
        scan.join().unwrap().unwrap();
        match (full, removal) {
            (HolderAnswer::Held { by: full, .. }, RemovalCheck::Blocked { by: removal, .. }) => {
                tree.assert_seen(&full, pid, HeldAs::File, path);
                tree.assert_seen(&removal, pid, HeldAs::File, path);
            }
            other => panic!("{lease:?}: the holder was not seen: {other:?}"),
        }
        tree.assert_free();
    }
}

/// The removal check opens files for writing and for deletion. Nothing about
/// them may change: not the data, the attributes, a time or the USN, whether
/// the opens are granted or refused.
#[test]
fn neither_look_changes_the_tree() {
    let tree = Tree::new("holders-unchanged");
    let set = |rel: &str, flags: &[&str]| {
        let path = tree.at(rel);
        let mut arguments: Vec<&OsStr> = flags.iter().map(OsStr::new).collect();
        arguments.push(path.as_os_str());
        run("attrib", &arguments);
    };
    std::fs::write(tree.at("empty.txt"), b"").unwrap();
    set("a.txt", &["+R"]);
    set("sub/b.txt", &["+H", "+S"]);
    std::fs::write(tree.at("sub/held.txt"), b"held").unwrap();
    let holder = Holder::new(Hold::Open(READ_WRITE, ALL), &tree.at("sub/held.txt"));
    let entries = [
        "",
        "sub",
        "sub/deep",
        "a.txt",
        "empty.txt",
        "sub/b.txt",
        "sub/held.txt",
        "sub/deep/file.txt",
    ];
    let root = WinRootedDir::open(&tree.root).unwrap();
    let facts = || entries.map(|rel| root.ntfs_facts(rel).unwrap().unwrap());
    let before = facts();
    assert!(before
        .iter()
        .all(|facts| facts.usn.is_some_and(|usn| usn > 0)));
    for _ in 0..3 {
        let _ = root.holders(patient());
        let _ = root.removal_blockers(patient());
    }
    let without_journal_position = |mut facts: checkpoint_fs::NtfsFacts| {
        // Where the next change on the volume goes; other programs move it.
        facts.journal.as_mut().unwrap().next_usn = 0;
        facts
    };
    assert_eq!(
        before.map(without_journal_position),
        facts().map(without_journal_position)
    );
    drop(holder);
    assert_eq!(std::fs::read(tree.at("a.txt")).unwrap(), vec![b'x'; 5000]);
    assert_eq!(
        std::fs::read(tree.at("sub/b.txt")).unwrap(),
        vec![b'x'; 5000]
    );
    let side = std::fs::read(tree.at("sub/deep/file.txt:side")).unwrap();
    assert_eq!(side, b"stream");
    set("a.txt", &["-R"]);
    set("sub/b.txt", &["-H", "-S"]);
}

/// A scan leaves no handle behind: NTFS refuses to rename a directory with
/// anything open beneath it, this process's own handles included.
#[test]
fn the_tree_can_be_renamed_right_after_a_scan() {
    let tree = Tree::new("holders-rename");
    tree.assert_free();
    let moved = tree.tmp.path().join("moved");
    std::fs::rename(&tree.root, &moved).unwrap();
    assert!(moved.join("sub").join("deep").join("file.txt").exists());
}
