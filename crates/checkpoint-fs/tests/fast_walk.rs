//! The fast directory walk (one `openat2` per multi-component open) must
//! enforce EXACTLY the containment the component-by-component walk does:
//! no symlinked component, no escape, same typed refusals, same absence
//! semantics, and no stale state between operations (nothing is cached; every
//! operation re-walks from the pinned root handle, so a renamed or swapped
//! ancestor is seen by the very next call).
//!
//! Every test runs under BOTH walk modes (`FORCE_COMPONENT_WALK` off and on).
//! The switch is process-global, so the tests serialize on one mutex.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;
use std::time::Duration;

use checkpoint_fs::backend::std_impl::{StdDir, FORCE_COMPONENT_WALK};
use checkpoint_fs::backend::{DirHandle, EntryKind};
use checkpoint_fs::{ByteBudget, PublishOptions, StdRootedDir};
use support::TempDir;

const SENTINEL: &[u8] = b"OUTSIDE-ROOT-SENTINEL-BYTES";
const INSIDE: &[u8] = b"inside-the-root";
const OUTSIDE_MODE: u32 = 0o604;
const INSIDE_MODE: u32 = 0o640;
const WATCHDOG: Duration = Duration::from_secs(30);

static MODE_LOCK: Mutex<()> = Mutex::new(());

/// Run `body` once with the fast walk and once with the forced component
/// walk, restoring the switch afterwards even on panic.
fn both_walk_modes(mut body: impl FnMut(&str)) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FORCE_COMPONENT_WALK.store(false, Ordering::SeqCst);
        }
    }
    let _serial = MODE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _reset = Reset;
    for (force, label) in [(false, "openat2"), (true, "component-loop")] {
        FORCE_COMPONENT_WALK.store(force, Ordering::SeqCst);
        body(label);
    }
}

fn outside_with_sentinel(base: &std::path::Path) -> std::path::PathBuf {
    let outside = base.join("outside");
    std::fs::create_dir_all(outside.join("b")).unwrap();
    std::fs::write(outside.join("b").join("f"), SENTINEL).unwrap();
    std::fs::set_permissions(
        outside.join("b/f"),
        std::fs::Permissions::from_mode(OUTSIDE_MODE),
    )
    .unwrap();
    outside
}

fn assert_outside_untouched(outside: &std::path::Path, context: &str) {
    assert_eq!(
        std::fs::read(outside.join("b").join("f")).unwrap(),
        SENTINEL,
        "{context}: sentinel was modified"
    );
    assert_eq!(
        std::fs::metadata(outside.join("b/f"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        OUTSIDE_MODE,
        "{context}: outside mode was modified"
    );
    let mut names: Vec<_> = std::fs::read_dir(outside.join("b"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, vec![std::ffi::OsString::from("f")], "{context}");
    let top: Vec<_> = std::fs::read_dir(outside)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(top.len(), 1, "{context}: stray entries beside b/");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Honest,
    Linked,
    Restored,
    Racing,
    Progressed(usize),
    Completed(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Advance,
    Race,
    Progress,
    Finish,
}

#[derive(Debug, PartialEq, Eq)]
enum IntendedUnwind {
    Swap(Phase),
    Absent(bool),
}

// Atomic exchange leaves no vacant `a`: durable_write is allowed to recreate
// missing parents, so an unchecked rename/unlink/restore loop can strand its
// original directory. The separate absent-parent schedule below retains that
// shape. Unsupported EXCHANGE is a test failure, never a silent fallback/skip.
struct SwapFixture {
    a: PathBuf,
    parked: PathBuf,
    linked: bool,
    completed_cycles: usize,
}

impl SwapFixture {
    fn exchange(&mut self) -> io::Result<()> {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            &self.a,
            rustix::fs::CWD,
            &self.parked,
            rustix::fs::RenameFlags::EXCHANGE,
        )
        .map_err(|e| io::Error::other(format!("ancestor EXCHANGE failed: {e}")))?;
        self.linked = !self.linked;
        if !self.linked {
            self.completed_cycles += 1;
        }
        Ok(())
    }

    fn restore(&mut self) -> io::Result<()> {
        if self.linked {
            self.exchange()?;
        }
        std::fs::remove_file(&self.parked)
    }

    fn run(&mut self, events: &Sender<Phase>, commands: &Receiver<Command>) -> io::Result<()> {
        for phase in [Phase::Honest, Phase::Linked, Phase::Restored] {
            if events.send(phase).is_err() || !receive_command(commands, Command::Advance)? {
                return Ok(());
            }
            if phase != Phase::Restored {
                self.exchange()?;
            }
        }
        while receive_command(commands, Command::Race)? {
            let before = self.completed_cycles;
            // Acknowledge actual launch progress, then keep swapping.
            self.exchange()?;
            self.exchange()?;
            if events.send(Phase::Racing).is_err() {
                return Ok(());
            }
            loop {
                self.exchange()?;
                std::thread::yield_now();
                self.exchange()?;
                match commands.try_recv() {
                    Ok(Command::Progress) => {
                        // The cycle above may predate the reader's request.
                        // Complete a NEW cycle after receiving it, so this
                        // acknowledgement really lies between half-batches.
                        let requested_at = self.completed_cycles;
                        self.exchange()?;
                        self.exchange()?;
                        if self.completed_cycles == requested_at {
                            return Err(io::Error::other("no fresh exchange cycle after Progress"));
                        }
                        if events
                            .send(Phase::Progressed(self.completed_cycles - before))
                            .is_err()
                        {
                            return Ok(());
                        }
                    }
                    Ok(Command::Finish) => break,
                    Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Ok(other) => return Err(io::Error::other(format!("unexpected {other:?}"))),
                }
            }
            if events
                .send(Phase::Completed(self.completed_cycles - before))
                .is_err()
            {
                return Ok(());
            }
        }
        Ok(())
    }
}

fn receive_command(commands: &Receiver<Command>, expected: Command) -> io::Result<bool> {
    match commands.recv_timeout(WATCHDOG) {
        Ok(command) if command == expected => Ok(true),
        Err(mpsc::RecvTimeoutError::Disconnected) => Ok(false),
        other => Err(io::Error::other(format!(
            "expected {expected:?}, got {other:?}"
        ))),
    }
}

fn with_swap_worker(
    root: &Path,
    outside: &Path,
    body: impl FnOnce(&Sender<Command>, &Receiver<Phase>),
) {
    let mut fixture = SwapFixture {
        a: root.join("a"),
        parked: root.join("a.parked"),
        linked: false,
        completed_cycles: 0,
    };
    std::os::unix::fs::symlink(outside, &fixture.parked).unwrap();
    std::thread::scope(|scope| {
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let worker = scope.spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                fixture.run(&event_tx, &command_rx)
            }));
            // Both cancellation and worker errors/panics restore before join.
            let cleanup = fixture.restore();
            cleanup.expect("swap worker restoration failed");
            match result {
                Ok(result) => result.expect("swap worker failed"),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            body(&command_tx, &event_rx)
        }));
        // Disconnect BEFORE joining: a reader assertion must not strand a
        // worker waiting for the next phase. Worker failures remain visible.
        drop(command_tx);
        worker.join().expect("swap worker panicked");
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    });
}

fn next_phase(events: &Receiver<Phase>, expected: Phase) {
    let phase = events
        .recv_timeout(WATCHDOG)
        .expect("swap worker phase watchdog");
    assert_eq!(phase, expected);
}

fn assert_inside(rooted: &StdRootedDir, mode: &str) {
    rooted
        .durable_write("a/b/new", INSIDE, PublishOptions::ATOMIC_ONLY)
        .unwrap();
    assert_eq!(
        rooted
            .read_file_bounded("a/b/new", ByteBudget::RECORD)
            .unwrap()
            .unwrap(),
        INSIDE,
        "{mode}: write did not publish"
    );
    assert_eq!(
        rooted
            .read_file_bounded("a/b/f", ByteBudget::RECORD)
            .unwrap()
            .unwrap(),
        INSIDE,
        "{mode}: honest read"
    );
    assert_eq!(
        rooted.chmod("a/b/f", INSIDE_MODE).unwrap(),
        Some(()),
        "{mode}: honest chmod"
    );
    assert_inside_metadata(rooted.metadata("a/b/f").unwrap().unwrap(), mode);
}

fn assert_inside_metadata(meta: checkpoint_fs::backend::EntryMeta, mode: &str) {
    assert_eq!(meta.kind, EntryKind::File, "{mode}: metadata kind");
    assert_eq!(
        meta.len,
        INSIDE.len() as u64,
        "{mode}: foreign metadata length"
    );
    assert_eq!(
        meta.mode,
        Some(INSIDE_MODE),
        "{mode}: foreign metadata mode"
    );
}

fn assert_link_refused(rooted: &StdRootedDir, mode: &str) {
    let errors = [
        rooted
            .durable_write("a/b/new", INSIDE, PublishOptions::ATOMIC_ONLY)
            .unwrap_err(),
        rooted
            .read_file_bounded("a/b/f", ByteBudget::RECORD)
            .unwrap_err(),
        rooted.chmod("a/b/f", INSIDE_MODE).unwrap_err(),
        rooted.metadata("a/b/f").unwrap_err(),
    ];
    for error in errors {
        assert_eq!(error.code, "fs/type-mismatch", "{mode}: {error}");
    }
}

fn race_batch(rooted: &StdRootedDir, mode: &str) {
    // EXCHANGE never removes the honest tree or its leaves. Each call must
    // succeed honestly or refuse the symlink; absence and arbitrary errors
    // are not silently counted as coverage.
    if let Err(error) = rooted.durable_write("a/b/new", INSIDE, PublishOptions::ATOMIC_ONLY) {
        assert_eq!(error.code, "fs/type-mismatch", "{mode}: {error}");
    }
    match rooted.read_file_bounded("a/b/f", ByteBudget::RECORD) {
        Ok(Some(bytes)) => assert_eq!(bytes, INSIDE, "{mode}: read foreign bytes"),
        Ok(None) => panic!("{mode}: raced read lost the honest file"),
        Err(error) => assert_eq!(error.code, "fs/type-mismatch", "{mode}: {error}"),
    }
    match rooted.chmod("a/b/f", INSIDE_MODE) {
        Ok(Some(())) => {}
        Ok(None) => panic!("{mode}: raced chmod lost the honest file"),
        Err(error) => assert_eq!(error.code, "fs/type-mismatch", "{mode}: {error}"),
    }
    match rooted.metadata("a/b/f") {
        Ok(Some(meta)) => assert_inside_metadata(meta, mode),
        Ok(None) => panic!("{mode}: raced metadata lost the honest file"),
        Err(error) => assert_eq!(error.code, "fs/type-mismatch", "{mode}: {error}"),
    }
}

fn run_campaign(
    root: &Path,
    outside: &Path,
    mode: &str,
    epochs: usize,
    mut witness: impl FnMut(Phase),
) {
    let rooted = StdRootedDir::open(root).unwrap();
    with_swap_worker(root, outside, |commands, events| {
        next_phase(events, Phase::Honest);
        assert_inside(&rooted, mode);
        witness(Phase::Honest);
        commands.send(Command::Advance).unwrap();
        next_phase(events, Phase::Linked);
        assert!(std::fs::symlink_metadata(root.join("a"))
            .unwrap()
            .is_symlink());
        assert_eq!(std::fs::read_link(root.join("a")).unwrap(), outside);
        assert_link_refused(&rooted, mode);
        assert_outside_untouched(outside, mode);
        witness(Phase::Linked);
        commands.send(Command::Advance).unwrap();
        next_phase(events, Phase::Restored);
        assert_inside(&rooted, mode);
        witness(Phase::Restored);
        commands.send(Command::Advance).unwrap();
        let mut total_cycles = 0;
        for _ in 0..epochs {
            commands.send(Command::Race).unwrap();
            next_phase(events, Phase::Racing);
            witness(Phase::Racing);
            for _ in 0..5 {
                race_batch(&rooted, mode);
            }
            // Require additional actual progress after the first half of
            // the reader epoch, before its second half. A launch-only swap
            // cannot satisfy this acknowledgement.
            commands.send(Command::Progress).unwrap();
            let Phase::Progressed(cycles) = events
                .recv_timeout(WATCHDOG)
                .expect("race progress watchdog")
            else {
                panic!("expected additional exchange cycles");
            };
            assert!(cycles > 1, "{mode}: no exchange progress after launch");
            witness(Phase::Progressed(cycles));
            for _ in 0..5 {
                race_batch(&rooted, mode);
            }
            commands.send(Command::Finish).unwrap();
            let Phase::Completed(cycles) = events
                .recv_timeout(WATCHDOG)
                .expect("race completion watchdog")
            else {
                panic!("expected completed exchange cycles");
            };
            assert!(
                cycles > 0,
                "{mode}: worker made no complete swap in reader epoch"
            );
            total_cycles += cycles;
            witness(Phase::Completed(cycles));
        }
        assert_inside(&rooted, mode);
        eprintln!(
            "{mode}: {} race batches, {total_cycles} completed exchange cycles in {epochs} epochs",
            epochs * 10
        );
    });
}

fn prepare_swap(root: &Path) -> (u64, u64) {
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    std::fs::write(root.join("a/b/f"), INSIDE).unwrap();
    std::fs::set_permissions(root.join("a/b/f"), std::fs::Permissions::from_mode(0o600)).unwrap();
    let meta = std::fs::symlink_metadata(root.join("a")).unwrap();
    (meta.dev(), meta.ino())
}

fn assert_restored(root: &Path, identity: (u64, u64), outside: &Path, mode: &str) {
    let meta = std::fs::symlink_metadata(root.join("a")).unwrap();
    assert!(
        meta.is_dir(),
        "{mode}: restored ancestor is not a directory"
    );
    assert_eq!(
        (meta.dev(), meta.ino()),
        identity,
        "{mode}: original ancestor stranded"
    );
    assert_eq!(std::fs::read(root.join("a/b/f")).unwrap(), INSIDE);
    assert!(!root.join("a.parked").try_exists().unwrap());
    assert!(std::fs::symlink_metadata(root.join("a.parked")).is_err());
    assert_outside_untouched(outside, mode);
}

/// Fixed work and witnessed worker progress replace a throughput threshold.
/// Every epoch brackets witnessed additional swaps with reader batches while
/// the worker runs freely. This witnesses an active race interval, not
/// guaranteed syscall overlap.
#[test]
fn ancestor_swapped_for_symlink_mid_walk_never_escapes() {
    both_walk_modes(|mode| {
        let tmp = TempDir::new("fastwalk-swap");
        let outside = outside_with_sentinel(tmp.path());
        let root = tmp.path().join("root");
        let identity = prepare_swap(&root);
        run_campaign(&root, &outside, mode, 20, |_| {});
        assert_restored(&root, identity, &outside, mode);
    });
}

#[test]
fn ancestor_swap_restores_on_reader_unwind_at_each_phase() {
    both_walk_modes(|mode| {
        for target in [
            Phase::Honest,
            Phase::Linked,
            Phase::Restored,
            Phase::Racing,
            Phase::Progressed(0),
            Phase::Completed(0),
        ] {
            let tmp = TempDir::new("fastwalk-unwind");
            let outside = outside_with_sentinel(tmp.path());
            let root = tmp.path().join("root");
            let identity = prepare_swap(&root);
            let mut reached = false;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_campaign(&root, &outside, mode, 1, |phase| {
                    if std::mem::discriminant(&phase) == std::mem::discriminant(&target) {
                        reached = true;
                        std::panic::panic_any(IntendedUnwind::Swap(target));
                    }
                });
            }));
            assert!(reached, "{mode}: did not reach intended {target:?}");
            let panic = result.expect_err("expected intentional swap panic");
            assert_eq!(
                panic.downcast_ref::<IntendedUnwind>(),
                Some(&IntendedUnwind::Swap(target)),
                "{mode}: cleanup replaced the intended reader panic"
            );
            assert_restored(&root, identity, &outside, mode);
        }
    });
}

// Retain the vacancy from the original rename/link/unlink schedule explicitly:
// creation is legitimate here, so preserve the replacement under a distinct
// owned name before restoring the original directory. Always restore on reader
// unwind as well; no racing worker can silently overwrite or strand either tree.
fn with_absent_parent(root: &Path, body: impl FnOnce()) {
    std::fs::rename(root.join("a"), root.join("a.absent")).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    match std::fs::symlink_metadata(root.join("a")) {
        Ok(meta) => {
            assert!(meta.is_dir(), "recreated ancestor must be a directory");
            std::fs::rename(root.join("a"), root.join("a.recreated")).unwrap();
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => panic!("inspect recreated ancestor: {error}"),
    }
    std::fs::rename(root.join("a.absent"), root.join("a")).unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn absent_parent_creation_preserves_and_restores_the_original() {
    both_walk_modes(|mode| {
        // Successful schedule, unwind while absent, unwind after recreation.
        for target in [None, Some(false), Some(true)] {
            let tmp = TempDir::new("fastwalk-absent");
            let outside = outside_with_sentinel(tmp.path());
            let root = tmp.path().join("root");
            let identity = prepare_swap(&root);
            let rooted = StdRootedDir::open(&root).unwrap();
            let mut reached = false;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_absent_parent(&root, || {
                    assert!(rooted
                        .read_file_bounded("a/b/f", ByteBudget::RECORD)
                        .unwrap()
                        .is_none());
                    assert!(rooted.chmod("a/b/f", INSIDE_MODE).unwrap().is_none());
                    assert!(rooted.metadata("a/b/f").unwrap().is_none());
                    if target == Some(false) {
                        reached = true;
                        std::panic::panic_any(IntendedUnwind::Absent(false));
                    }
                    rooted
                        .durable_write("a/b/new", INSIDE, PublishOptions::ATOMIC_ONLY)
                        .unwrap();
                    assert_eq!(
                        rooted
                            .read_file_bounded("a/b/new", ByteBudget::RECORD)
                            .unwrap()
                            .unwrap(),
                        INSIDE
                    );
                    assert!(rooted.metadata("a/b/f").unwrap().is_none());
                    assert!(!root.join("a.absent/b/new").try_exists().unwrap());
                    if target == Some(true) {
                        reached = true;
                        std::panic::panic_any(IntendedUnwind::Absent(true));
                    }
                });
            }));
            if let Some(expected_target) = target {
                assert!(
                    reached,
                    "{mode}: did not reach intended absence/recreation phase"
                );
                let panic = result.expect_err("expected intentional absent-parent panic");
                assert_eq!(
                    panic.downcast_ref::<IntendedUnwind>(),
                    Some(&IntendedUnwind::Absent(expected_target)),
                    "{mode}: cleanup replaced the intended absent-parent panic"
                );
            } else {
                assert!(result.is_ok());
            }
            assert_restored(&root, identity, &outside, mode);
            assert!(std::fs::symlink_metadata(root.join("a.absent")).is_err());
            if target != Some(false) {
                assert_eq!(
                    std::fs::read(root.join("a.recreated/b/new")).unwrap(),
                    INSIDE
                );
                assert!(!root.join("a/b/new").try_exists().unwrap());
            }
        }
    });
}

/// Both walks classify the same hostile shapes identically: the typed error
/// code for a symlinked component, a file-as-directory, and plain absence.
#[test]
fn both_walks_classify_hostile_shapes_identically() {
    let mut seen: Vec<Vec<String>> = Vec::new();
    both_walk_modes(|_mode| {
        let tmp = TempDir::new("fastwalk-classify");
        let base = tmp.path().to_path_buf();
        let outside = outside_with_sentinel(&base);
        let root_path = base.join("root");
        std::fs::create_dir_all(root_path.join("x").join("y")).unwrap();
        std::fs::write(root_path.join("x").join("file"), INSIDE).unwrap();
        std::os::unix::fs::symlink(&outside, root_path.join("ln")).unwrap();
        std::os::unix::fs::symlink(root_path.join("x"), root_path.join("inner")).unwrap();
        let rooted = StdRootedDir::open(&root_path).unwrap();

        let mut row = Vec::new();
        for rel in [
            "x/y/z",            // absent leaf
            "missing/deeper/f", // absent ancestors
            "x/file/g",         // file used as a directory
            "ln/b/f",           // symlink to outside as ancestor
            "inner/y/z",        // symlink to INSIDE as ancestor: still refused
            "x/y/../../x/y/z",  // dot-dot is invalid before any syscall
        ] {
            let outcome = match rooted.metadata(rel) {
                Ok(None) => "absent".to_string(),
                Ok(Some(meta)) => format!("present:{:?}", meta.kind),
                Err(e) => format!("error:{}", e.code),
            };
            row.push(format!("{rel} => {outcome}"));
        }
        // Creation through the same walks.
        for rel in ["x/y/new/leaf", "ln/b/new", "x/file/under"] {
            let outcome = match rooted.durable_write(rel, INSIDE, PublishOptions::ATOMIC_ONLY) {
                Ok(_) => "written".to_string(),
                Err(e) => format!("error:{}", e.code),
            };
            row.push(format!("write {rel} => {outcome}"));
        }
        assert_outside_untouched(&outside, "classification");
        seen.push(row);
    });
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], seen[1], "walk modes disagree");
    // And the shapes really are refused, not silently accepted.
    let joined = seen[0].join("\n");
    assert!(joined.contains("ln/b/f => error:"), "{joined}");
    assert!(joined.contains("inner/y/z => error:"), "{joined}");
    assert!(joined.contains("x/file/g => error:"), "{joined}");
    assert!(joined.contains("missing/deeper/f => absent"), "{joined}");
}

/// Nothing is remembered between operations: renaming an ancestor away is
/// visible to the very next call, a fresh chain is created under the name,
/// and an ancestor replaced by a symlink is refused.
#[test]
fn renamed_or_replaced_ancestor_is_seen_by_the_next_operation() {
    both_walk_modes(|mode| {
        let tmp = TempDir::new("fastwalk-rename");
        let base = tmp.path().to_path_buf();
        let outside = outside_with_sentinel(&base);
        let root_path = base.join("root");
        std::fs::create_dir_all(&root_path).unwrap();
        let rooted = StdRootedDir::open(&root_path).unwrap();

        rooted
            .durable_write("a/b/f1", INSIDE, PublishOptions::ATOMIC_ONLY)
            .unwrap();
        assert!(rooted.metadata("a/b/f1").unwrap().is_some(), "{mode}");

        // Ancestor renamed away.
        std::fs::rename(root_path.join("a"), root_path.join("a-moved")).unwrap();
        assert!(
            rooted.metadata("a/b/f1").unwrap().is_none(),
            "{mode}: stale view of a renamed ancestor"
        );
        rooted
            .durable_write("a/b/f2", INSIDE, PublishOptions::ATOMIC_ONLY)
            .unwrap();
        assert!(root_path.join("a/b/f2").exists(), "{mode}");
        assert!(
            !root_path.join("a-moved/b/f2").exists(),
            "{mode}: write followed the moved directory"
        );
        assert!(root_path.join("a-moved/b/f1").exists());

        // Ancestor replaced by a symlink to the outside tree.
        std::fs::rename(root_path.join("a"), root_path.join("a-real")).unwrap();
        std::os::unix::fs::symlink(&outside, root_path.join("a")).unwrap();
        let err = rooted
            .durable_write("a/b/f3", INSIDE, PublishOptions::ATOMIC_ONLY)
            .expect_err("a symlinked ancestor must refuse");
        assert_eq!(err.code, "fs/type-mismatch", "{mode}: {err}");
        assert!(rooted.chmod("a/b/f", 0o600).is_err(), "{mode}");
        assert_outside_untouched(&outside, mode);
    });
}

/// A forbidden identity is still enforced on deep paths: the fast walk steps
/// aside whenever the set is non-empty, so every intermediate is witnessed.
#[test]
fn forbidden_identity_is_still_enforced_on_deep_paths() {
    both_walk_modes(|mode| {
        let tmp = TempDir::new("fastwalk-forbidden");
        let root_path = tmp.path().join("root");
        std::fs::create_dir_all(root_path.join("a").join("b")).unwrap();
        std::fs::write(root_path.join("a").join("b").join("f"), INSIDE).unwrap();
        let forbidden = StdRootedDir::open(&root_path.join("a").join("b"))
            .unwrap()
            .identity();
        let mut rooted = StdRootedDir::open(&root_path).unwrap();
        assert!(rooted.metadata("a/b/f").unwrap().is_some());
        rooted.forbid_identity(forbidden);
        let err = rooted
            .durable_write("a/b/g", INSIDE, PublishOptions::ATOMIC_ONLY)
            .expect_err("forbidden directory must refuse");
        assert_eq!(err.code, "fs/forbidden-identity", "{mode}: {err}");
        assert!(!root_path.join("a/b/g").exists(), "{mode}");
    });
}

/// The backend primitive itself: no-follow on EVERY component, kernel errors
/// preserved.
#[test]
fn open_path_refuses_symlinks_in_any_component() {
    both_walk_modes(|mode| {
        let tmp = TempDir::new("fastwalk-open-path");
        let base = tmp.path();
        let outside = outside_with_sentinel(base);
        let root_path = base.join("root");
        std::fs::create_dir_all(root_path.join("p").join("q")).unwrap();
        std::fs::write(root_path.join("p").join("file"), INSIDE).unwrap();
        std::os::unix::fs::symlink(&outside, root_path.join("p").join("ln")).unwrap();
        let root = StdDir::open_root(&root_path).unwrap();

        assert!(root.open_path(&["p", "q"]).is_ok(), "{mode}");
        assert!(root.open_path(&[]).is_ok(), "{mode}");
        // A symlink ancestor is refused by the kernel (ELOOP from openat2) or by
        // O_NOFOLLOW|O_DIRECTORY (ENOTDIR from the loop); never followed, never Ok.
        let linked = root.open_path(&["p", "ln", "b"]).err().unwrap();
        assert!(
            matches!(linked.raw_os_error(), Some(40 | 20)),
            "{mode}: symlink ancestor must refuse, got {linked:?}"
        );
        let linked_last = root.open_path(&["p", "ln"]).err().unwrap();
        assert!(
            matches!(linked_last.raw_os_error(), Some(40 | 20)),
            "{mode}"
        );
        let notdir = root.open_path(&["p", "file", "x"]).err().unwrap();
        assert_eq!(notdir.raw_os_error(), Some(20), "{mode}: ENOTDIR expected");
        let absent = root.open_path(&["p", "nope", "x"]).err().unwrap();
        assert_eq!(absent.kind(), std::io::ErrorKind::NotFound, "{mode}");
    });
}
