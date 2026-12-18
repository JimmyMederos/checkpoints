//! `find_program` (D6) and the path lengths `CreateProcess` takes.

use super::*;

fn touch(path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"x").unwrap();
}

struct Folders {
    _base: checkpoint_testdir::TestDir,
    tree: PathBuf,
    first: PathBuf,
    second: PathBuf,
}

impl Folders {
    fn new(tag: &str) -> Folders {
        let base = checkpoint_testdir::TestDir::new(&format!("ckpt-find-program-{tag}"));
        let folders = Folders {
            tree: base.join("tree"),
            first: base.join("one"),
            second: base.join("two"),
            _base: base,
        };
        touch(&folders.first.join("tool.cmd"));
        touch(&folders.second.join("tool.exe"));
        touch(&folders.first.join("other.exe"));
        touch(&folders.first.join("other.bat"));
        touch(&folders.first.join("script.ps1"));
        touch(&folders.tree.join("planted.exe"));
        touch(&folders.tree.join("script.bat"));
        touch(&folders.tree.join("bin").join("mine.exe"));
        folders
    }

    fn path(&self) -> OsString {
        std::env::join_paths([&self.first, &self.second]).unwrap()
    }

    fn find(&self, name: &str) -> Found {
        find_program(name, &self.tree, Some(self.path()), None)
    }
}

#[test]
fn a_program_is_found_as_cmd_finds_it_and_batch_files_are_named() {
    let f = Folders::new("order");
    // The first folder of PATH decides: tool.cmd before tool.exe.
    assert_eq!(f.find("tool"), Found::Batch(f.first.join("tool.cmd")));
    // In one folder PATHEXT's order: .EXE before .BAT.
    assert_eq!(f.find("other"), Found::Program(f.first.join("other.exe")));
    assert_eq!(f.find("OTHER.BAT"), Found::Batch(f.first.join("OTHER.BAT")));
    assert_eq!(
        f.find("tool.exe"),
        Found::Program(f.second.join("tool.exe"))
    );
    // A .ps1 is not in PATHEXT: tried as script.ps1.exe and so on.
    assert_eq!(f.find("script.ps1"), Found::Nothing);
    let with_ps1 = Some(OsString::from(".EXE;.PS1"));
    assert_eq!(
        find_program("script", &f.tree, Some(f.path()), with_ps1),
        Found::NotRunnable(f.first.join("script.ps1"))
    );
    // Never the tree for a bare name; a name with a folder is the tree's.
    assert_eq!(f.find("planted"), Found::Nothing);
    assert_eq!(
        f.find(r".\planted"),
        Found::Program(f.tree.join(r".\planted.exe"))
    );
    assert_eq!(
        f.find("bin/mine"),
        Found::Program(f.tree.join("bin/mine.exe"))
    );
    let absolute = f.first.join("other.exe");
    assert_eq!(
        f.find(absolute.to_str().unwrap()),
        Found::Program(absolute.clone())
    );
    assert_eq!(f.find(""), Found::Nothing);
    assert_eq!(f.find("missing"), Found::Nothing);
}

/// Review A2: a relative folder of PATH (`.`, `bin`, `\bin`, `C:bin`) is
/// never searched; it would be the tree's (the command runs there) or
/// ckpt's own folder's.
#[test]
fn a_bare_name_is_looked_for_only_in_absolute_folders_of_path() {
    let f = Folders::new("relative");
    let drive_relative = format!("{}bin", &f.tree.to_str().unwrap()[..2]);
    let path = std::env::join_paths([
        OsString::from("."),
        OsString::from("bin"),
        OsString::from(r"\bin"),
        OsString::from(drive_relative),
        f.second.clone().into_os_string(),
    ])
    .unwrap();
    let find = |name: &str| find_program(name, &f.tree, Some(path.clone()), None);
    assert_eq!(find("planted"), Found::Nothing);
    assert_eq!(find("mine"), Found::Nothing);
    assert_eq!(find("tool"), Found::Program(f.second.join("tool.exe")));
    // ckpt's own folder is not a folder of PATH either.
    let here = std::env::current_dir().unwrap();
    assert!(!here.join("planted.exe").exists());
}

/// Review A2: a drive is an ASCII letter and a colon; with no root after it
/// the name is relative to that drive's current folder, which is refused. A
/// colon anywhere else names a stream, not a program.
#[test]
fn drive_relative_names_are_refused_and_streams_are_not_programs() {
    let f = Folders::new("drives");
    for name in [r"E:tool.exe", "e:tool", "Z:bin\\tool.exe"] {
        assert_eq!(f.find(name), Found::DriveRelative, "{name}");
    }
    for name in [
        "1:tool.exe",
        r"1:\tool.exe",
        "tool.exe:stream",
        r"bin\mine.exe:x",
    ] {
        assert_eq!(f.find(name), Found::Nothing, "{name}");
    }
    // A drive with its root is an absolute path, found as it is.
    let absolute = f.second.join("tool.exe");
    assert!(absolute.to_str().unwrap().as_bytes()[1] == b':');
    assert_eq!(
        f.find(absolute.to_str().unwrap()),
        Found::Program(absolute.clone())
    );
}

/// Review A6: a PATHEXT that lists nothing usable is its default; an
/// explicit `.exe`, `.com`, `.bat` or `.cmd` is known whatever PATHEXT says
/// (a `.bat` is named and refused, not "not found").
#[test]
fn pathext_without_extensions_is_its_default_and_explicit_kinds_are_known() {
    let f = Folders::new("pathext");
    for empty in [";", " ; ", "EXE", ""] {
        let found = find_program("other", &f.tree, Some(f.path()), Some(empty.into()));
        assert_eq!(
            found,
            Found::Program(f.first.join("other.exe")),
            "{empty:?}"
        );
    }
    let only_exe = Some(OsString::from(".EXE"));
    assert_eq!(
        find_program(r".\script.bat", &f.tree, Some(f.path()), only_exe),
        Found::Batch(f.tree.join(r".\script.bat"))
    );
    let only_cmd = Some(OsString::from(".CMD"));
    let absolute = f.first.join("other.exe");
    assert_eq!(
        find_program(
            absolute.to_str().unwrap(),
            &f.tree,
            Some(f.path()),
            only_cmd
        ),
        Found::Program(absolute.clone())
    );
}

/// Suspicion A4: `CreateProcess` takes a program of at most 259 characters
/// and a folder of at most 258 (without its last `\`); longer is refused up
/// front.
#[test]
fn paths_longer_than_create_process_takes_are_refused() {
    let long = |n: usize| PathBuf::from(format!(r"C:\{}", "a".repeat(n - 3)));
    let short = Path::new(r"C:\w");
    assert_eq!(too_long(&long(259), short), None);
    assert!(too_long(&long(260), short).is_some_and(|why| why.contains("260 characters")));
    let program = Path::new(r"C:\tool.exe");
    assert_eq!(too_long(program, &long(258)), None);
    let mut with_separator = long(258).into_os_string();
    with_separator.push(r"\");
    assert_eq!(too_long(program, Path::new(&with_separator)), None);
    // Only one last separator is Windows' own (re-check suspicion 3).
    with_separator.push(r"\");
    assert!(too_long(program, Path::new(&with_separator)).is_some());
    assert!(too_long(program, &long(259)).is_some_and(|why| why.contains("259 characters")));
}

fn run_at(phase: Phase) -> Arc<Run> {
    Arc::new(Run {
        phase: Mutex::new(phase),
        changed: Condvar::new(),
        store: PathBuf::from(r"C:\no-such-store"),
        workspace_id: "ws-0000000000000000".into(),
        unit: "job:000000000000".into(),
        released_before: None,
    })
}

/// Re-check of 99e087ee, finding 2: before the main thread starts to record
/// the session, a console event ends ckpt and nothing is written, then or
/// later (the main thread sees `Done` and records nothing).
#[test]
fn a_console_event_before_the_session_is_recorded_writes_nothing() {
    for event in [ConsoleEvent::Interrupt, ConsoleEvent::Close] {
        let run = run_at(Phase::Before);
        assert!(!run.on_console_event(event));
        assert!(matches!(*run.phase(), Phase::Done));
    }
}

/// While the session is being recorded, a Ctrl-C is kept for the main
/// thread, which takes the beginning back once it is written.
#[test]
fn ctrl_c_while_the_session_is_recorded_is_left_to_the_main_thread() {
    let run = run_at(Phase::Recording { interrupted: false });
    assert!(run.on_console_event(ConsoleEvent::Interrupt));
    assert!(matches!(
        *run.phase(),
        Phase::Recording { interrupted: true }
    ));
}

/// A closed console while the session is being recorded: the handler waits
/// for the main thread to take the beginning back before it lets Windows end
/// ckpt, so the record is never written after it was taken back.
#[test]
fn a_close_while_the_session_is_recorded_waits_for_the_main_thread() {
    let run = run_at(Phase::Recording { interrupted: false });
    let handler = {
        let run = Arc::clone(&run);
        std::thread::spawn(move || run.on_console_event(ConsoleEvent::Close))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !matches!(*run.phase(), Phase::Closing) {
        assert!(
            Instant::now() < deadline,
            "the handler never took the close"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(!handler.is_finished(), "the handler did not wait");
    // What the main thread does once its record is written and taken back.
    run.set(run.phase(), Phase::Done);
    assert!(!handler.join().unwrap(), "a close never lets ckpt go on");
}

/// Once all is recorded, Ctrl-C changes nothing and a close ends ckpt at once.
#[test]
fn after_the_end_is_recorded_a_console_event_waits_for_nothing() {
    let run = run_at(Phase::Done);
    assert!(run.on_console_event(ConsoleEvent::Interrupt));
    let started = Instant::now();
    assert!(!run.on_console_event(ConsoleEvent::Close));
    assert!(started.elapsed() < Duration::from_secs(1));
}
