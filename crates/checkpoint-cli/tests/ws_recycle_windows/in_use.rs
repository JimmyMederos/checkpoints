//! Every way a program can use the tree (W58): those that could write in it, or
//! that work in it, keep a recycle away, at the plan, right before the first
//! change and when a stopped one goes on.

use super::holder::{Break, Hold, Holder, Lease, GENERIC_READ, READ_WRITE};
use super::*;

const ALL: u32 = 7;
const LAST: &str = "ws-recycle:staged-before-last-checks";

fn library(path: &Path) {
    let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    std::fs::copy(system.join("version.dll"), path).unwrap();
}

/// What keeps a recycle away, and on what.
fn uses() -> Vec<(Hold, &'static str)> {
    vec![
        (Hold::Cwd, ""),
        (Hold::Cwd, "src"),
        (Hold::Watch, ""),
        (Hold::Watch, "notes"),
        (Hold::Open(GENERIC_READ, ALL), ""),
        (Hold::Open(GENERIC_READ, ALL), "keep/k05.txt"),
        (Hold::Open(GENERIC_READ, ALL), "target/debug/app"),
        (Hold::Open(READ_WRITE, 3), "notes/HANDOFF.md"),
        (Hold::View { writable: true }, "keep/k05.txt"),
        (Hold::Load, "target/debug/lib.dll"),
        (Hold::Run, "target/debug/app.exe"),
    ]
}

fn start(w: &World, hold: Hold, on: &str) -> Holder {
    let tree = w.ws("agent-1");
    let at = match on {
        "" => tree,
        on => tree.join(on),
    };
    match hold {
        Hold::Run => Holder::from_program(&at, Hold::Run, Path::new(".")),
        hold => Holder::new(hold, &at),
    }
}

fn ready_to_hold(tag: &str) -> (World, String) {
    let (w, _, c2) = setup(tag);
    let tree = w.ws("agent-1");
    library(&tree.join("target/debug/lib.dll"));
    let me = std::env::current_exe().unwrap();
    std::fs::copy(me, tree.join("target/debug/app.exe")).unwrap();
    (w, c2)
}

/// Named, the refusal says which program it is. Nothing is changed.
#[test]
fn a_tree_that_a_program_uses_is_not_recycled() {
    let (w, c2) = ready_to_hold("use-plan");
    let before = everything(&w.ws("agent-1"));
    for (hold, on) in uses() {
        let program = start(&w, hold, on);
        let out = from_agent(&w, &c2, &[]);
        let said = format!("{}{}", out.stdout, out.stderr);
        assert_eq!(out.code, 1, "{hold:?} {on:?}: {said}");
        assert_eq!(
            out.code_word(),
            "ws/recycle-in-use",
            "{hold:?} {on:?}: {said}"
        );
        let pid = format!("pid {}", program.pid);
        assert!(said.contains(&pid), "{hold:?} {on:?}: {said}");
        let auto = ["ws", "new", "x", "--recycle", "--no-fallback", "--rev", &c2];
        let out = ck(&w, &auto);
        assert_eq!(
            out.code_word(),
            "ws/recycle-none",
            "{hold:?}: {}",
            out.stderr
        );
        assert!(out.stderr.contains("ws/recycle-in-use"), "{}", out.stderr);
        program.release();
        unchanged(&w, &before);
    }
    recycled(&w, &c2);
}

/// Left to choose, it makes a fresh one, and says why.
#[test]
fn in_use_means_a_fresh_workspace() {
    let (w, c2) = ready_to_hold("use-fresh");
    let program = start(&w, Hold::Cwd, "src");
    refused(&w, &c2, "ws/recycle-in-use");
    program.release();
}

/// A program that comes between the plan and the first change: the run stops,
/// and puts everything back.
#[test]
fn a_program_that_comes_after_the_plan_stops_it_before_anything_changes() {
    for (hold, on) in uses() {
        let (w, c2) = ready_to_hold("use-late");
        let before = everything(&w.ws("agent-1"));
        let args = [
            "ws",
            "new",
            "agent-2",
            "--recycle-from",
            "agent-1",
            "--rev",
            &c2,
        ];
        let mut program = None;
        let out = paused(&w, &args, LAST, || program = Some(start(&w, hold, on)));
        let program = program.unwrap();
        let said = format!("{}{}", out.stdout, out.stderr);
        assert_eq!(
            out.code_word(),
            "ws/recycle-in-use",
            "{hold:?} {on:?}: {said}"
        );
        assert!(said.contains("the tree was not changed"), "{said}");
        assert!(said.contains(&format!("pid {}", program.pid)), "{said}");
        program.release();
        unchanged(&w, &before);
        assert_eq!(state_of(&w, "agent-2"), "absent");
    }
}

/// And one that comes while a stopped recycle waits to go on.
#[test]
fn a_stopped_recycle_does_not_go_on_while_a_program_uses_the_tree() {
    for seam in ["ws-recycle:mid-clear", "ws-recycle:mid-place"] {
        for (hold, on) in [
            (Hold::Cwd, ""),
            (Hold::Watch, "keep"),
            (Hold::View { writable: true }, "keep/k05.txt"),
        ] {
            let (w, c2) = ready_to_hold("use-resume");
            let tree = w.ws("agent-1");
            kill(&w, seam, &c2);
            let program = start(&w, hold, on);
            let before = everything(&tree);
            let out = ck(&w, &["ws", "new", "agent-2", "--continue"]);
            let said = format!("{}{}", out.stdout, out.stderr);
            assert_eq!(
                out.code_word(),
                "ws/recycle-in-use",
                "{seam} {hold:?}: {said}"
            );
            assert!(said.contains("--continue"), "{said}");
            same(&everything(&tree), &before);
            program.release();
            let out = ck(&w, &["ws", "new", "agent-2", "--continue"]);
            assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
            assert_exact(&w, &tree, &c2, seam);
        }
    }
}

/// A program that has a lease and never answers: not waited for, and not known
/// to be away.
#[test]
fn a_program_that_never_answers_keeps_a_recycle_away() {
    let (w, c2) = ready_to_hold("use-lease");
    let before = everything(&w.ws("agent-1"));
    let lease = Hold::Lease(Lease::ReadHandle, Break::Ignored);
    let program = start(&w, lease, "keep/k05.txt");
    let started = std::time::Instant::now();
    let out = from_agent(&w, &c2, &[]);
    let said = format!("{}{}", out.stdout, out.stderr);
    assert!(
        ["ws/recycle-in-use", "ws/cannot-tell"].contains(&out.code_word().as_str()),
        "{said}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "{said}"
    );
    program.release();
    unchanged(&w, &before);
    recycled(&w, &c2);
}

/// The two that are not seen, on purpose (W58): a program that only reads a
/// file it has no handle on, or that it opened by a name outside the tree. It
/// goes on reading what it read; nothing is lost and nothing outside changes.
#[test]
fn a_program_that_can_only_read_does_not_stop_it_and_loses_nothing() {
    // Of a file that goes, and of one that stays.
    for on in ["two.txt", "keep/k05.txt"] {
        let (w, c2) = ready_to_hold("use-reads");
        let tree = w.ws("agent-1");
        let outside = w.base.join("outside.txt");
        std::fs::hard_link(tree.join(on), &outside).unwrap();
        let was = (std::fs::read(&outside).unwrap(), facts(&outside).file_id);
        let reads = Holder::new(Hold::Open(GENERIC_READ, ALL), &outside);
        recycled(&w, &c2);
        assert_exact(&w, &tree, &c2, on);
        reads.release();
        assert_eq!(
            (std::fs::read(&outside).unwrap(), facts(&outside).file_id),
            was
        );
        assert_rescued(&w, on);
    }
    let (w, c2) = ready_to_hold("use-views");
    let view = start(&w, Hold::View { writable: false }, "keep/k05.txt");
    recycled(&w, &c2);
    assert_exact(&w, &w.ws("agent-2"), &c2, "a read-only view");
    view.release();
    assert_rescued(&w, "a read-only view");
}

/// A read-only view of a file that must go: Windows refuses its removal, or
/// lets it go and the program keeps what it sees. Either way the run ends whole
/// or can go on, and the rescue has the file.
#[test]
fn a_read_only_view_of_a_file_that_goes_loses_nothing() {
    let (w, c2) = ready_to_hold("use-view-goes");
    let tree = w.ws("agent-1");
    let view = start(&w, Hold::View { writable: false }, "two.txt");
    let out = from_agent(&w, &c2, &[]);
    eprintln!("with the view: {} {}{}", out.code, out.stdout, out.stderr);
    view.release();
    if out.code != 0 {
        let out = ck(&w, &["ws", "new", "agent-2", "--continue"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    }
    assert_exact(&w, &tree, &c2, "view");
    assert_rescued(&w, "view");
}
