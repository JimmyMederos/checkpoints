//! A program that has a lease (an oplock) on a file or folder is asked to let
//! go when ckpt opens, deletes or renames it, and Windows waits for its
//! answer. One that never answers must get a refusal, with nothing done, and
//! not a command that hangs; one that answers must not be noticed at all,
//! which is what every verb that shipped before the limit did.

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use checkpoint_format::CheckpointError;
use checkpoint_fs::wait_limit::{
    bounded, is_held_up, next_wait, with_reserve, within, Limits, Patience,
};
use checkpoint_fs::{ByteBudget, ChildName, PublishOptions, ReplaceProbe, WinRootedDir};

#[path = "support/holder.rs"]
mod holder;
mod support;
use holder::{Break, Hold, Holder, Lease};
use support::TempDir;

/// The child's side of [`holder`]: nothing in a normal run.
#[test]
fn holder_child() {
    holder::child(|_| unreachable!());
}

const SECOND: Duration = Duration::from_secs(1);
const SHORT: Limits = Limits {
    one: Duration::from_millis(700),
    all: Duration::from_millis(2100),
};
/// A step that has not ended by then hangs. Far more than any of them needs
/// on a busy machine.
const HANGS: Duration = Duration::from_secs(90);

/// Run `work` on a thread of its own, so that a hang is a failure here: then
/// `holders` let go, which ends the wait, and the test says `what`. They come
/// back for the rest of the test. The limits of `work` are its own thread's.
fn ends<T: Send>(
    what: &str,
    holders: Vec<Holder>,
    work: impl FnOnce() -> T + Send,
) -> (T, Vec<Holder>) {
    std::thread::scope(|scope| {
        let (tell, told) = std::sync::mpsc::channel();
        scope.spawn(move || tell.send(work()));
        match told.recv_timeout(HANGS) {
            Ok(answer) => (answer, holders),
            Err(_) => {
                drop(holders);
                panic!("{what}: hangs, or failed");
            }
        }
    })
}

/// `up/tree/sub/file.txt` and `up/tree/empty`.
struct Tree {
    _tmp: TempDir,
    up: PathBuf,
}

impl Tree {
    fn new(tag: &str) -> Tree {
        let tmp = TempDir::new(tag);
        let up = tmp.path().to_path_buf();
        std::fs::create_dir_all(up.join("tree/sub")).unwrap();
        std::fs::create_dir(up.join("tree/empty")).unwrap();
        std::fs::write(up.join("tree/sub/file.txt"), b"content").unwrap();
        Tree { _tmp: tmp, up }
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.up.join(rel)
    }

    fn open(&self, rel: &str) -> WinRootedDir {
        WinRootedDir::open(&self.at(rel)).unwrap()
    }
}

type Step = fn(&Tree) -> Result<(), CheckpointError>;

/// `restore-files` and `load`: look at a file and remove it.
fn guarded_removal(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree")
        .remove_entry_no_xdev_guarded("sub/file.txt", &|_| Ok(()))
}

/// `restore-files`, `load` and `take`: put new content in a file's place.
fn replacement(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree")
        .durable_write_replacing(
            "sub/file.txt",
            b"new",
            None,
            PublishOptions::DURABLE,
            &|_| Ok(()),
        )
        .map(drop)
}

fn read(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree")
        .read_file_bounded("sub/file.txt", ByteBudget::RECORD)
        .map(drop)
}

/// A workspace removal's two ways to unlink a file.
fn workspace_removal(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree/sub")
        .remove_workspace_child(ChildName::Checked("file.txt"))
        .map(drop)
}

fn workspace_removal_guarded(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree/sub")
        .remove_workspace_child_guarded("file.txt", &|_| Ok(()))
        .map(drop)
}

fn workspace_removal_of_a_folder(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("tree")
        .remove_empty_workspace_child_dir(ChildName::Checked("empty"))
        .map(drop)
}

/// A reclaim: the whole tree to the trash.
fn rename_of_the_tree(tree: &Tree) -> Result<(), CheckpointError> {
    tree.open("").rename_noreplace("tree", "moved")
}

/// What waits for what (measured, DESIGN §17): the step, what is leased, and
/// the leases it breaks.
const STEPS: &[(&str, Step, &str, &[Lease])] = &[
    (
        "guarded removal",
        guarded_removal,
        "tree/sub/file.txt",
        EVERY,
    ),
    ("replacement", replacement, "tree/sub/file.txt", EVERY),
    ("read", read, "tree/sub/file.txt", WRITERS),
    (
        "workspace removal",
        workspace_removal,
        "tree/sub/file.txt",
        EVERY,
    ),
    (
        "guarded workspace removal",
        workspace_removal_guarded,
        "tree/sub/file.txt",
        EVERY,
    ),
    (
        "workspace removal of a folder",
        workspace_removal_of_a_folder,
        "tree/empty",
        FOLDER,
    ),
    (
        "rename above a file",
        rename_of_the_tree,
        "tree/sub/file.txt",
        EVERY,
    ),
    (
        "rename above a folder",
        rename_of_the_tree,
        "tree/sub",
        FOLDER,
    ),
    (
        "rename of the folder itself",
        rename_of_the_tree,
        "tree",
        FOLDER,
    ),
];
const EVERY: &[Lease] = &[
    Lease::Batch,
    Lease::Filter,
    Lease::ReadHandle,
    Lease::ReadWriteHandle,
];
const WRITERS: &[Lease] = &[Lease::Batch, Lease::ReadWriteHandle];
const FOLDER: &[Lease] = &[Lease::ReadHandle];

fn listing(up: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut out = Vec::new();
    let mut folders = vec![up.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let content = path.is_file().then(|| std::fs::read(&path).unwrap());
            if content.is_none() {
                folders.push(path.clone());
            }
            out.push((path.strip_prefix(up).unwrap().to_path_buf(), content));
        }
    }
    out.sort();
    out
}

/// Leases that an open meets as a sharing violation, because their program
/// does not let others write or delete: the limit must see through that.
fn holds(lease: Lease, at_break: Break) -> Vec<Hold> {
    let mut holds = vec![Hold::Lease(lease, at_break)];
    if matches!(lease, Lease::Batch | Lease::ReadWriteHandle) {
        holds.push(Hold::ReadersLease(lease, at_break));
    }
    holds
}

#[test]
fn a_program_that_never_answers_gets_a_refusal_and_nothing_is_done() {
    for (name, step, leased, leases) in STEPS {
        for hold in leases
            .iter()
            .flat_map(|lease| holds(*lease, Break::Ignored))
        {
            let what = format!("{name}, {hold:?}");
            let tree = Tree::new("waits-never");
            let before = listing(&tree.up);
            let holder = Holder::new(hold, &tree.at(leased));
            let ((answer, waited), holders) = ends(&what, vec![holder], || {
                let started = Instant::now();
                (within(SHORT, || step(&tree)), started.elapsed())
            });
            drop(holders);
            let error = answer.expect_err(&what);
            assert!(waited >= SHORT.one, "{what}: gave up after {waited:?}");
            assert_eq!(error.code, "fs/held-open", "{what}: {error:?}");
            let detail = |key| error.detail.get(key);
            assert_eq!(
                detail("why").and_then(|why| why.as_str()),
                Some("no-answer"),
                "{what}: {error:?}"
            );
            // It says how long the system took.
            let said = detail("waited_ms").and_then(|ms| ms.as_int()).unwrap();
            assert!(
                said >= 650 && said <= i64::try_from(waited.as_millis()).unwrap(),
                "{what}: {error:?}"
            );
            assert_eq!(listing(&tree.up), before, "{what}");
            // And nothing was left behind that stops the step later.
            step(&tree).unwrap_or_else(|e| panic!("{what}: {e:?}"));
        }
    }
}

/// The message names another program only where Windows said that it had asked
/// one. A delete or a rename that did not end says no more than that.
#[test]
fn the_message_says_what_is_known() {
    let tree = Tree::new("waits-said");
    let message = |step: Step, leased: &str, lease: Lease| {
        let holder = Holder::new(Hold::Lease(lease, Break::Ignored), &tree.at(leased));
        let (answer, _) = ends(leased, vec![holder], || within(SHORT, || step(&tree)));
        answer.unwrap_err().message
    };
    let open = message(read, "tree/sub/file.txt", Lease::Batch);
    assert!(
        open.contains("another program has it open, and had not let go of it 0."),
        "{open}"
    );
    let rename = message(rename_of_the_tree, "tree/sub", Lease::ReadHandle);
    assert!(
        rename.contains("Windows had not finished after 0.") && rename.contains("most often"),
        "{rename}"
    );
}

/// With the limits every command has, as before there was one: the program
/// takes a while to answer, and the step waits for it and goes on.
#[test]
fn a_program_that_answers_is_not_noticed() {
    for (name, step, leased, leases) in STEPS {
        for hold in leases
            .iter()
            .flat_map(|lease| holds(*lease, Break::Closes(900)))
        {
            let what = format!("{name}, {hold:?}");
            let tree = Tree::new("waits-polite");
            let holder = Holder::new(hold, &tree.at(leased));
            let ((answer, limit, waited), holders) = ends(&what, vec![holder], || {
                let (limit, started) = (next_wait(), Instant::now());
                (step(&tree), limit, started.elapsed())
            });
            drop(holders);
            assert_eq!(limit, 40 * SECOND, "{what}: not the limit of a command");
            answer.unwrap_or_else(|e| panic!("{what}: {e:?}"));
            assert!(
                waited > Duration::from_millis(800),
                "{what}: it did not wait for the holder ({waited:?})"
            );
        }
    }
}

/// One wait that ran out does not make a later and ordinary one, longer than
/// what is left of nothing, refuse.
#[test]
fn a_slow_answer_after_one_that_never_came_is_still_waited_for() {
    let tree = Tree::new("waits-after");
    std::fs::write(tree.at("tree/sub/other.txt"), b"other").unwrap();
    let never = Holder::new(
        Hold::Lease(Lease::Batch, Break::Ignored),
        &tree.at("tree/sub/file.txt"),
    );
    // In proportion to the limits of a command: 10 seconds of 40.
    let limits = Limits {
        one: 4 * SECOND,
        all: 12 * SECOND,
    };
    let slow = Holder::new(
        Hold::Lease(Lease::Batch, Break::Closes(1000)),
        &tree.at("tree/sub/other.txt"),
    );
    let root = tree.open("tree");
    let ((stuck, waited, slow_one), _) = ends("after", vec![never, slow], || {
        within(limits, || {
            let stuck = root.read_file_bounded("sub/file.txt", ByteBudget::RECORD);
            let started = Instant::now();
            let slow_one = root.read_file_bounded("sub/other.txt", ByteBudget::RECORD);
            (stuck, started.elapsed(), slow_one)
        })
    });
    assert_eq!(stuck.unwrap_err().code, "fs/held-open");
    assert_eq!(slow_one.unwrap().unwrap(), b"other");
    assert!(waited > Duration::from_millis(900), "{waited:?}");
}

/// A wait that was answered costs the command nothing, however long it was.
#[test]
fn an_answered_wait_is_not_charged() {
    let limits = Limits {
        one: 20 * SECOND,
        all: 20 * SECOND,
    };
    for (name, step, leased, leases) in STEPS {
        let tree = Tree::new("waits-free");
        let hold = Hold::Lease(leases[0], Break::Closes(300));
        let holder = Holder::new(hold, &tree.at(leased));
        let ((answer, left), _) = ends(name, vec![holder], || {
            within(limits, || (step(&tree), next_wait()))
        });
        answer.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(left, limits.one, "{name}");
    }
}

/// Hundreds of files of one stuck program, one after another: all of them
/// together take what [`Limits::all`] says. The last ones are refused without
/// a wait, an open by its answer and a rename by not being made; and a file
/// nobody holds is still read.
#[test]
fn many_files_of_one_stuck_program_cost_a_fixed_time() {
    const FILES: usize = 200;
    let tree = Tree::new("waits-many");
    let names: Vec<String> = (0..FILES).map(|n| format!("sub/f{n}")).collect();
    for name in &names {
        std::fs::write(tree.at("tree").join(name), b"held").unwrap();
    }
    let paths: Vec<PathBuf> = names.iter().map(|n| tree.at("tree").join(n)).collect();
    let paths: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let holder = Holder::of_all(Hold::Lease(Lease::Batch, Break::Ignored), &paths);
    let root = tree.open("tree");
    let ((answers, waited, after), _) = ends("many", vec![holder], || {
        within(SHORT, || {
            let started = Instant::now();
            let answers: Vec<_> = names
                .iter()
                .map(|name| root.read_file_bounded(name, ByteBudget::RECORD))
                .collect();
            let waited = started.elapsed();
            let after = (
                next_wait(),
                root.read_file_bounded("sub/file.txt", ByteBudget::RECORD),
                rename_of_the_tree(&tree),
            );
            (answers, waited, after)
        })
    });
    for (name, answer) in names.iter().zip(&answers) {
        let error = answer.as_ref().expect_err(name);
        assert_eq!(error.code, "fs/held-open", "{name}: {error:?}");
    }
    assert!(waited >= SHORT.all, "{waited:?}");
    // 200 short waits alone would be 140 seconds.
    assert!(waited < SHORT.all + 20 * SECOND, "{waited:?}");
    let last = answers.last().unwrap().as_ref().unwrap_err();
    assert!(
        last.message
            .contains("did not let go at once, and this command has already waited"),
        "{}",
        last.message
    );
    let (left, free, rename) = after;
    assert_eq!(left, Duration::ZERO);
    assert_eq!(free.unwrap().unwrap(), b"content");
    let rename = rename.unwrap_err();
    assert!(rename.message.contains("it was not tried"), "{rename:?}");
    assert!(tree.at("tree").exists());
}

/// Nothing of one scope is seen by the one around it, by the one after it, or
/// by another thread that is in its own at the same time; not after a panic
/// either.
#[test]
fn no_scope_sees_anothers_limits_or_waits() {
    let tree = Tree::new("waits-scopes");
    std::fs::write(tree.at("tree/sub/other.txt"), b"other").unwrap();
    let files = [tree.at("tree/sub/file.txt"), tree.at("tree/sub/other.txt")];
    let holder = Holder::of_all(
        Hold::Lease(Lease::Batch, Break::Ignored),
        &[&files[0], &files[1]],
    );
    let tiny = Limits {
        one: Duration::from_millis(200),
        all: Duration::from_millis(200),
    };
    let root = tree.open("tree");
    let stuck = |rel: &str| {
        let error = root.read_file_bounded(rel, ByteBudget::RECORD).unwrap_err();
        assert_eq!(error.code, "fs/held-open", "{error:?}");
    };
    ends("scopes", vec![holder], || {
        within(SHORT, || {
            within(tiny, || {
                stuck("sub/file.txt");
                assert_eq!(next_wait(), Duration::ZERO, "all of it is used up");
            });
            assert_eq!(next_wait(), SHORT.one, "the outer one lost something");
            let unwound = std::panic::catch_unwind(|| within(tiny, || panic!("on purpose")));
            assert!(unwound.is_err());
            assert_eq!(next_wait(), SHORT.one, "after a panic");
            // Both wait at once, one of them much less.
            std::thread::scope(|scope| {
                let brief = scope.spawn(|| {
                    within(tiny, || stuck("sub/other.txt"));
                    next_wait()
                });
                let started = Instant::now();
                stuck("sub/file.txt");
                let waited = started.elapsed();
                assert!(waited >= SHORT.one, "ended with the other one: {waited:?}");
                assert_eq!(brief.join().unwrap(), 40 * SECOND, "the process's own");
            });
        });
        assert_eq!(next_wait(), 40 * SECOND);
    });
}

/// Many threads in one wait each: every one of them is let go.
#[test]
fn every_thread_that_waits_is_watched() {
    let tree = Tree::new("waits-threads");
    let holder = Holder::new(
        Hold::Lease(Lease::Batch, Break::Ignored),
        &tree.at("tree/sub/file.txt"),
    );
    let root = tree.open("tree");
    ends("threads", vec![holder], || {
        std::thread::scope(|scope| {
            for n in 0..16u64 {
                let root = &root;
                scope.spawn(move || {
                    let mine = Limits {
                        one: Duration::from_millis(100 + 50 * n),
                        ..SHORT
                    };
                    within(mine, || {
                        let started = Instant::now();
                        root.read_file_bounded("sub/file.txt", ByteBudget::RECORD)
                            .unwrap_err();
                        let waited = started.elapsed();
                        assert!(waited >= mine.one, "{waited:?} of {mine:?}");
                    });
                });
            }
        });
    });
}

/// The preflight of a restore asks before anything changes, and does not call
/// a file blocked while its program may still answer.
#[test]
fn the_replace_probe_tells_a_program_that_was_asked_from_a_holder() {
    for lease in [Lease::Batch, Lease::Filter, Lease::ReadWriteHandle] {
        for hold in holds(lease, Break::Ignored) {
            let what = format!("{hold:?}");
            let tree = Tree::new("waits-probe");
            let root = tree.open("tree");
            let holder = Holder::new(hold, &tree.at("tree/sub/file.txt"));
            let ((first, then, took), holders) = ends(&what, vec![holder], || {
                let first = root.ask_replace("sub/file.txt").unwrap();
                let started = Instant::now();
                let then = root.probe_replace("sub/file.txt").unwrap();
                let took = started.elapsed();
                // A command that may wait no more can still tell them apart.
                let spent = Limits {
                    all: Duration::ZERO,
                    ..SHORT
                };
                let late = within(spent, || root.probe_replace("sub/file.txt").unwrap());
                assert_eq!(late, then, "{what}");
                (first, then, took)
            });
            // What shows as a sharing violation is told apart by the second.
            match hold {
                Hold::Lease(..) => assert_eq!(first, Some(ReplaceProbe::Asked), "{what}"),
                _ => assert_eq!(first, Some(ReplaceProbe::HeldOpen), "{what}"),
            }
            assert_eq!(then, Some(ReplaceProbe::Asked), "{what}");
            assert!(took < 20 * SECOND, "{what}: {took:?}");
            drop(holders);
            assert_eq!(
                root.probe_replace("sub/file.txt").unwrap(),
                Some(ReplaceProbe::Free),
                "{what}"
            );
        }
    }
    // One that only has it open stays what it was.
    let tree = Tree::new("waits-probe");
    let root = tree.open("tree");
    let file = tree.at("tree/sub/file.txt");
    let _holder = Holder::new(Hold::Open(holder::GENERIC_READ, 1), &file);
    for look in [
        root.ask_replace("sub/file.txt"),
        root.probe_replace("sub/file.txt"),
    ] {
        assert_eq!(look.unwrap(), Some(ReplaceProbe::HeldOpen));
    }
}

/// A folder is opened without a limit, because no lease on one makes that
/// wait.
#[test]
fn a_leased_folder_is_opened_at_once() {
    let tree = Tree::new("waits-folder");
    for rel in ["tree", "tree/sub"] {
        let holder = Holder::new(
            Hold::Lease(Lease::ReadHandle, Break::Ignored),
            &tree.at(rel),
        );
        let (took, _) = ends(rel, vec![holder], || {
            let started = Instant::now();
            WinRootedDir::open(&tree.at(rel))
                .unwrap()
                .root_entries()
                .unwrap();
            started.elapsed()
        });
        assert!(took < 20 * SECOND, "{rel}: {took:?}");
    }
}

/// For a file the right to list is the right to read, which a lease stops: a
/// root that is no folder is refused before anything asks for that.
#[test]
fn a_leased_file_given_as_a_root_is_refused_at_once() {
    let tree = Tree::new("waits-file-root");
    let file = tree.at("tree/sub/file.txt");
    for lease in [Lease::Batch, Lease::Filter, Lease::ReadWriteHandle] {
        for hold in holds(lease, Break::Ignored) {
            let holder = Holder::new(hold, &file);
            let (took, _) = ends(&format!("{hold:?}"), vec![holder], || {
                let started = Instant::now();
                assert!(WinRootedDir::open(&file).is_err(), "{hold:?}");
                started.elapsed()
            });
            assert!(took < SHORT.one, "{hold:?}: {took:?}");
        }
    }
}

/// The limit ends the wait for a program, not work: a call that runs longer
/// than the limit without waiting keeps its answer, and nothing that comes
/// after it on the thread is cancelled.
#[test]
fn a_call_that_is_merely_slow_is_left_alone() {
    let tree = Tree::new("waits-slow");
    let file = tree.at("tree/sub/file.txt");
    let brief = Limits {
        one: Duration::from_millis(100),
        all: SECOND,
    };
    within(brief, || {
        let read = bounded(|| {
            let until = Instant::now() + Duration::from_millis(400);
            while Instant::now() < until {
                std::hint::spin_loop();
            }
            std::fs::read(&file)
        });
        // A read that comes after the limit may be ended; it then says so.
        match read {
            Ok(content) => {
                assert_eq!(content, b"content");
                assert_eq!(next_wait(), brief.one, "nothing was given up");
            }
            Err(e) => assert!(is_held_up(&e), "{e:?}"),
        }
        for _ in 0..200 {
            assert_eq!(std::fs::read(&file).unwrap(), b"content");
        }
    });
}

/// A command that may wait no more is refused a rename, but not the one that
/// puts things back; and all of those together get a quarter of a wait, once.
#[test]
fn what_is_put_back_has_a_little_kept_for_it() {
    let tree = Tree::new("waits-reserve");
    let spent = Limits {
        one: 2 * SECOND,
        all: Duration::ZERO,
    };
    let leased = Holder::new(
        Hold::Lease(Lease::ReadHandle, Break::Ignored),
        &tree.at("tree/sub/file.txt"),
    );
    let (took, holders) = ends("reserve", vec![leased], || {
        within(spent, || {
            assert!(rename_of_the_tree(&tree).is_err());
            let started = Instant::now();
            with_reserve(|| {
                assert_eq!(next_wait(), Duration::from_millis(500));
                assert_eq!(rename_of_the_tree(&tree).unwrap_err().code, "fs/held-open");
                assert!(next_wait().is_zero());
            });
            started.elapsed()
        })
    });
    assert!(took >= Duration::from_millis(500), "{took:?}");
    drop(holders);
    within(spent, || {
        rename_of_the_tree(&tree).unwrap_err();
        with_reserve(|| rename_of_the_tree(&tree)).unwrap();
    });
}

/// The wait that many files share is one wait, and is charged as one.
#[test]
fn a_shared_wait_is_charged_once_and_only_if_it_ran_out() {
    let limits = Limits {
        one: Duration::from_millis(200),
        all: Duration::from_millis(300),
    };
    within(limits, || {
        let _unused = Patience::begin();
        assert_eq!(next_wait(), limits.one);
        let patience = Patience::begin();
        while !patience.is_over() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(patience.ran_out() >= limits.one);
        assert!(next_wait() <= Duration::from_millis(100));
    });
}
