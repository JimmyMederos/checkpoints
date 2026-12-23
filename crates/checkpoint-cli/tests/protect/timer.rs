//! `ckpt protect --auto`, `off` and what `status` says of the timer (H220), with a
//! stand-in for `systemctl`: no test may reach the systemd of the machine it runs on.

use super::*;

/// What systemd would do with the two units, in files beside it. `mode` makes it fail,
/// and `on-<verb>` is done before.
const SYSTEMCTL: &str = r#"#!/bin/sh
here=${0%/*}
echo "$*" >> "$here/calls"
mode=$(cat "$here/mode" 2>/dev/null)
[ "$mode" = hang ] && exec sleep 60
[ "$mode" = no-bus ] && { echo 'Failed to connect to bus: No medium found' >&2; exit 1; }
[ "$1" = --user ] || exit 99
shift
units=$XDG_CONFIG_HOME/systemd/user
[ -f "$here/on-$1" ] && . "$here/on-$1"
no() { echo 'Access denied' >&2; exit 1; }
case "$*" in
  "show --property=Version --value") echo 259 ;;
  "show --property=LoadState,ActiveState "*)
    load=not-found
    [ -s "$here/$3" ] && load=loaded
    [ -f "$here/load" ] && load=$(cat "$here/load")
    echo "LoadState=$load"
    echo "ActiveState=$(cat "$here/$3" 2>/dev/null || echo inactive)" ;;
  daemon-reload) ;;
  "enable --now "*)
    [ "$mode" = no-enable ] && no
    [ -f "$units/$3" ] && [ -f "$units/${3%timer}service" ] || exit 1
    echo active > "$here/$3"
    [ "$mode" = half-enable ] && no ;;
  "disable --now "*)
    [ -e "$units/$3" ] || exit 1
    [ "$mode" = no-disable ] && no
    [ "$mode" = deaf ] || echo inactive > "$here/$3" ;;
  "stop "*) [ -f "$here/$2" ] || exit 5; echo inactive > "$here/$2" ;;
  *) exit 99 ;;
esac
exit 0
"#;

/// Give `command` a home of its own, the stand-in, and no way to a real systemd.
pub(super) fn away_from_systemd(world: &World, command: &mut Command) {
    let bin = world.at("systemd-bin");
    let fake = bin.join("systemctl");
    if !fake.exists() {
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(world.at("home")).unwrap();
        fs::write(&fake, SYSTEMCTL).unwrap();
        set_mode(&fake, 0o755);
    }
    let path = path_with(&bin);
    let mut found = std::env::split_paths(&path).map(|dir| dir.join("systemctl"));
    assert_eq!(found.find(|file| file.is_file()), Some(fake));
    command.env("PATH", path).env("HOME", world.at("home"));
    command.env("XDG_CONFIG_HOME", world.at("home/config"));
    command.env("XDG_RUNTIME_DIR", world.at("no-runtime-dir"));
    command.env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent");
}

impl World {
    fn mode(&self, mode: &str) {
        fs::write(self.at("systemd-bin/mode"), mode).unwrap();
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.at("systemd-bin/calls")).unwrap_or_default()
    }

    /// What is in the folder of the user's units, sorted.
    pub(super) fn units(&self) -> Vec<PathBuf> {
        let dir = fs::read_dir(self.at("home/config/systemd/user"));
        let files = dir.into_iter().flatten();
        let mut files: Vec<_> = files.map(|file| file.unwrap().path()).collect();
        files.sort();
        files
    }

    /// The service and the timer, which are there.
    fn both(&self) -> [PathBuf; 2] {
        let files = self.units();
        files.try_into().unwrap_or_else(|files| panic!("{files:?}"))
    }

    fn auto(&self) {
        let doc = self.doc(&["protect", "--auto"], 0);
        assert_eq!(get(&doc, &["timer"]).as_bool(), Some(true));
    }

    fn refused(&self, args: &[&str], code: &str) -> String {
        let out = self.ckpt(args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(out.stderr.contains(code), "{args:?}: {}", out.stderr);
        out.stderr
    }

    /// `by_itself` of `status`, and that in words.
    fn by_itself(&self) -> (Option<bool>, String) {
        let doc = self.status(0);
        let said = text(&doc, &["by_itself_said"]).to_string();
        (get(&doc, &["by_itself"]).as_bool(), said)
    }

    /// What systemd says of `unit`.
    fn is(&self, unit: &Path, state: &str) {
        let file = self.at("systemd-bin").join(unit.file_name().unwrap());
        fs::write(file, state).unwrap();
    }

    fn state_of(&self, unit: &Path) -> String {
        read(&self.at("systemd-bin").join(unit.file_name().unwrap()))
    }

    /// Before systemd does `verb`, `script` is run.
    fn on(&self, verb: &str, script: &str) {
        fs::write(self.at(&format!("systemd-bin/on-{verb}")), script).unwrap();
    }

    /// Let the last whole run have ended `minutes` ago.
    fn last_run(&self, minutes: i64) -> String {
        let file = self.store().join("workspaces/protect.json");
        let status = self.status(0);
        let now = std::time::SystemTime::UNIX_EPOCH.elapsed().unwrap();
        let at = i64::try_from(now.as_millis()).unwrap() - minutes * 60_000;
        let at = checkpoint_format::iso_ms_utc(at);
        let seen = read(&file).replace(text(&status, &["last_run_at"]), &at);
        fs::write(&file, seen).unwrap();
        at
    }

    /// `program`, another ckpt, as [`World::command`] has this one.
    fn as_other(&self, program: &Path, args: &[&str]) -> Command {
        let mut other = Command::new(program);
        for (key, value) in self.command(&[]).get_envs() {
            match value {
                Some(value) => other.env(key, value),
                None => other.env_remove(key),
            };
        }
        other.args(args).current_dir(self.app());
        other
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn a_timer_is_made_only_when_asked_for_and_goes_without_a_trace() {
    let world = World::new("timer");
    world.refused(&["protect", "--auto"], "protect/not-set-up");
    world.set_up();
    world.run(0);
    let out = world.ckpt(&["protect", "status"]);
    let first = out.stdout.lines().next().unwrap();
    assert!(first.starts_with("NOTHING RUNS THIS BY ITSELF"), "{first}");
    assert_eq!(world.by_itself().0, Some(false));
    assert_eq!(world.calls(), "");
    assert!(!world.at("home/config").exists());

    let out = world.ckpt(&["protect", "--auto"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let [service, timer] = world.both();
    let store = world.store().display().to_string();
    let text = read(&service);
    for said in [
        &format!("ExecStart=\"{BIN}\" protect --run --store \"{store}\"\n"),
        &format!("ConditionPathIsDirectory={store}\n"),
        "Type=oneshot\n",
        "SuccessExitStatus=1\n",
        "Nice=19\n",
        "IOSchedulingClass=idle\n",
        "StandardOutput=null\n",
        "StandardError=journal\n",
    ] {
        assert!(text.contains(said), "{said}: {text}");
    }
    assert!(read(&timer).contains("OnCalendar=*:0/2\n"));
    // Both are shown, and how to undo them.
    let file = service.to_str().unwrap();
    for said in [file, "Nice=19", "ckpt protect off", "enable-linger"] {
        assert!(out.stdout.contains(said), "{said}: {}", out.stdout);
    }
    let name = timer.file_name().unwrap().to_str().unwrap();
    let start = format!("--user enable --now {name}\n");
    assert!(world.calls().contains(&start), "{}", world.calls());
    assert_eq!(world.by_itself().0, Some(true));
    let last = world.ckpt(&["protect"]).stdout;
    let last = last.lines().last().unwrap();
    assert!(last.starts_with("runs by itself every 2 minutes"), "{last}");

    // Again changes nothing, and so does a second `off`.
    world.auto();
    assert_eq!(read(&service), text);
    for _ in 0..2 {
        let doc = world.doc(&["protect", "off"], 0);
        assert_eq!(get(&doc, &["timer"]).as_bool(), Some(false));
        assert_eq!(world.units(), Vec::<PathBuf>::new());
        assert_eq!(world.by_itself().0, Some(false));
    }
    assert_eq!(read(&world.at("systemd-bin").join(name)), "inactive\n");
    assert_eq!(world.head_file("main", ".env"), "SECRET=app\n");
}

/// Killed between the two files, or one deleted by hand.
#[test]
fn half_of_a_timer_is_made_whole_or_taken_away() {
    let world = World::new("timer-half");
    world.set_up();
    for missing in [0, 1] {
        world.auto();
        let file = &world.both()[missing];
        fs::remove_file(file).unwrap();
        world.auto();
        assert!(file.exists());
        fs::remove_file(file).unwrap();
        fs::write(format!("{}.1.tmp", file.display()), "[Uni").unwrap();
        // The timer runs on without its file, and is stopped all the same.
        assert_eq!(world.by_itself().0, Some(true));
        world.doc(&["protect", "off"], 0);
        assert_eq!(world.units(), Vec::<PathBuf>::new());
        assert!(world.calls().contains("--user stop ") == (missing == 1));
        let name = world.calls();
        let name = name.lines().rfind(|l| l.ends_with(".timer")).unwrap();
        let name = name.rsplit(' ').next().unwrap();
        assert_eq!(read(&world.at("systemd-bin").join(name)), "inactive\n");
    }
    // Written, and killed before it was started.
    world.auto();
    let [_, timer] = world.both();
    let state = world.at("systemd-bin").join(timer.file_name().unwrap());
    fs::write(state, "inactive").unwrap();
    assert_eq!(world.by_itself().0, Some(false));
    world.auto();
    assert_eq!(world.by_itself().0, Some(true));
}

#[test]
fn a_unit_that_was_changed_by_hand_is_never_written_over_or_deleted() {
    let world = World::new("timer-edited");
    world.set_up();
    for which in [0, 1] {
        world.auto();
        let file = world.both()[which].clone();
        let mine = read(&file).replace("Nice=19", "Nice=5");
        let mine = mine.replace("0/2", "0/9");
        fs::write(&file, &mine).unwrap();
        let said = world.refused(&["protect", "--auto"], "protect/auto-edited");
        assert!(said.contains(file.to_str().unwrap()), "{said}");
        assert_eq!(world.by_itself().0, Some(true));
        // `off` is off, and what is left is named.
        let out = world.ckpt(&["protect", "off"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let name = file.to_str().unwrap();
        assert!(out.stdout.contains(name), "{}", out.stdout);
        assert_eq!(world.units(), std::slice::from_ref(&file));
        assert_eq!(read(&file), mine);
        assert_eq!(world.by_itself().0, Some(false));
        fs::remove_file(&file).unwrap();
    }
    // `systemctl edit` and `systemctl mask`.
    world.auto();
    let [service, timer] = world.both();
    let own = PathBuf::from(format!("{}.d", service.display()));
    fs::create_dir(&own).unwrap();
    world.auto();
    fs::remove_file(&timer).unwrap();
    std::os::unix::fs::symlink("/dev/null", &timer).unwrap();
    world.refused(&["protect", "--auto"], "protect/auto-edited");
    assert_eq!(world.ckpt(&["protect", "off"]).code, 0);
    assert_eq!(world.units(), [own, timer]);
}

#[test]
fn without_a_systemd_that_answers_nothing_is_left_behind() {
    let world = World::new("timer-none");
    world.set_up();
    for mode in ["no-bus", "no-enable", "hang"] {
        world.mode(mode);
        let mut auto = world.command(&["protect", "--auto"]);
        auto.env("CKPT_SUBPROCESS_TIMEOUT_SECS", "1");
        let out = auto.current_dir(world.app()).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{mode}: {said}");
        for part in ["protect/no-timer", "ckpt protect --run --store"] {
            assert!(said.contains(part), "{mode}: {said}");
        }
        assert_eq!(world.units(), Vec::<PathBuf>::new(), "{mode}");
    }
    // Without a file a timer can run all the same.
    world.mode("no-bus");
    world.refused(&["protect", "off"], "protect/no-timer");
    // No such program at all.
    let bin = world.at("only-git");
    fs::create_dir(&bin).unwrap();
    let paths = std::env::var_os("PATH").unwrap();
    let mut real = std::env::split_paths(&paths).map(|dir| dir.join("git"));
    let real = real.find(|file| file.is_file()).unwrap();
    std::os::unix::fs::symlink(real, bin.join("git")).unwrap();
    let mut auto = world.command(&["protect", "--auto"]);
    let auto = auto.current_dir(world.app()).env("PATH", &bin);
    let out = auto.output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("systemctl could not be run"), "{said}");
    assert_eq!(world.units(), Vec::<PathBuf>::new());

    // One that is there stays as it is while it cannot be asked about.
    world.mode("");
    world.auto();
    let before = world.both().map(|file| read(&file));
    world.mode("no-bus");
    assert_eq!(world.by_itself().0, None);
    world.refused(&["protect", "off"], "protect/no-timer");
    world.mode("no-enable");
    world.refused(&["protect", "--auto"], "protect/no-timer");
    assert_eq!(world.both().map(|file| read(&file)), before);
    assert_eq!(world.by_itself().0, Some(true));
}

/// A timer is of the path of a store: one for a project however it is reached, and none
/// for a copy of it.
#[test]
fn each_project_has_its_own_timer() {
    let world = World::new("timer-whose");
    world.set_up();
    world.auto();
    let first = world.both();
    let link = world.at("link");
    std::os::unix::fs::symlink(world.app(), &link).unwrap();
    let store = link.join(".checkpoints");
    let store = store.to_str().unwrap();
    for (dir, args) in [
        (&link, &["protect", "--auto"][..]),
        (&world.at("one"), &["protect", "--auto"]),
        (&world.at("home"), &["protect", "--auto", "--store", store]),
    ] {
        let out = world.ckpt_in(dir, args);
        assert_eq!(out.code, 0, "{args:?}: {}", out.stderr);
        assert_eq!(world.both(), first);
    }

    let copy = world.at("copy");
    let mut cp = Command::new("cp");
    let copied = cp.arg("-a").args([&world.app(), &copy]).status();
    assert!(copied.unwrap().success());
    let none = "NOTHING RUNS THIS";
    let out = world.ckpt_in(&copy, &["protect", "status"]);
    assert!(out.stdout.starts_with(none), "{}", out.stdout);
    let out = world.ckpt_in(&copy, &["protect", "off"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(world.both(), first);

    // Moved: the new place has none, and says that the old one's is there.
    let moved = world.at("moved");
    fs::rename(world.app(), &moved).unwrap();
    let out = world.ckpt_in(&moved, &["protect", "status"]);
    assert!(out.stdout.starts_with(none), "{}", out.stdout);
    let old = world.store().display().to_string();
    let off = format!("ckpt protect off --store '{old}'");
    assert!(out.stdout.contains(&off), "{}", out.stdout);
    let out = world.ckpt_in(&moved, &["protect", "off", "--store", &old]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(world.units(), Vec::<PathBuf>::new());
    let out = world.ckpt_in(&moved, &["protect", "status"]);
    assert!(!out.stdout.contains(&off), "{}", out.stdout);
}

/// What systemd reads in a unit file is what was meant.
#[test]
fn a_path_is_written_as_systemd_reads_it_or_refused() {
    let world = World::new("timer-paths");
    let project = |name: &str| {
        let dir = world.at(name);
        fs::create_dir(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        fs::write(dir.join("a.txt"), "a\n").unwrap();
        dir
    };
    let odd = project("a b%n$HOME'x\"y");
    let out = world.ckpt_in(&odd, &["protect"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let out = world.ckpt_in(&odd, &["protect", "--auto"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let text = read(&world.both()[0]);
    for (setting, end) in [
        ("ExecStart=\"/", r#"/a b%%n$$HOME'x\"y/.checkpoints""#),
        (
            "ConditionPathIsDirectory=/",
            r#"/a b%%n$HOME'x"y/.checkpoints"#,
        ),
        ("WorkingDirectory=/", r#"/a b%%n$HOME'x"y/.checkpoints"#),
    ] {
        let mut lines = text.lines();
        let is_it = |line: &str| line.starts_with(setting) && line.ends_with(end);
        assert!(lines.any(is_it), "{setting}: {text}");
    }
    assert_eq!(world.ckpt_in(&odd, &["protect", "off"]).code, 0);

    let two = project("two\nExecStart=lines");
    let store = two.join(".checkpoints");
    for args in [&["protect"][..], &["protect", "--auto"]] {
        world.ckpt_in(&two, args);
        let named = [args, &["--store", store.to_str().unwrap()]].concat();
        world.ckpt_in(&two, &named);
    }
    assert_eq!(world.units(), Vec::<PathBuf>::new());

    // The program's own path has fewer ways to be written.
    world.set_up();
    let ckpt = world.at("my$ckpt");
    fs::copy(BIN, &ckpt).unwrap();
    let out = world.as_other(&ckpt, &["protect", "--auto"]).output();
    let out = out.unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("protect/auto-path"), "{said}");
    assert_eq!(world.units(), Vec::<PathBuf>::new());
}

/// The one thing that counts is when a run last came to its end, whatever systemd says
/// of the service: masked, failed, at work for an hour, or with a ckpt that is gone.
#[test]
fn status_goes_by_the_last_run_that_ended() {
    let world = World::new("timer-last");
    world.set_up();
    world.auto();
    let [_, timer] = world.both();
    let (on, said) = world.by_itself();
    assert_eq!(on, Some(true));
    let works = "runs by itself every 2 minutes, last ";
    assert!(said.starts_with(works), "{said}");
    world.last_run(9);
    assert_eq!(world.by_itself().1, format!("{works}9m ago"));
    // Too old, and of a clock that was set back since.
    for minutes in [11, -60] {
        let at = world.last_run(minutes);
        let (on, said) = world.by_itself();
        assert_eq!(on, Some(false), "{said}");
        for part in [
            &at,
            "NO FULL RUN SAVED A WORKTREE",
            "journalctl --user",
            ".service",
        ] {
            assert!(said.contains(part), "{part}: {said}");
        }
    }
    fs::remove_file(world.store().join("workspaces/protect.json")).unwrap();
    let said = world.ckpt(&["protect", "status"]).stdout;
    assert!(said.contains("NO FULL RUN SAVED A WORKTREE YET"), "{said}");

    world.run(0);
    assert_eq!(world.by_itself().0, Some(true));
    for state in ["deactivating", "maintenance", ""] {
        world.is(&timer, state);
        let (on, said) = world.by_itself();
        assert_eq!(on, None, "{state}");
        assert!(said.contains("CANNOT BE TOLD"), "{said}");
    }
    world.is(&timer, "active");
    fs::write(world.at("systemd-bin/load"), "bad-setting").unwrap();
    assert_eq!(world.by_itself().0, None);
    world.is(&timer, "failed");
    assert_eq!(world.by_itself().0, Some(false));
}

/// A run that saved none of the worktrees is no evidence that they are saved, and what
/// is in the way is said where the journal has it.
#[test]
fn a_run_that_saved_nothing_is_no_run_that_works() {
    let world = World::new("timer-nothing");
    world.set_up();
    world.auto();
    let at = world.last_run(11);
    let locked = world.at("one/locked");
    fs::write(&locked, "x").unwrap();
    let Some(guard) = unreadable(&locked) else {
        return;
    };
    let run = world.ckpt(&["protect", "--run"]);
    assert_eq!(run.code, 1, "{}", run.stdout);
    for part in ["NOT PROTECTED", "cannot read locked"] {
        assert!(run.stderr.contains(part), "{part}: {}", run.stderr);
    }
    // With `--json` the reason is in the document, and nowhere else.
    let run = world.ckpt(&["protect", "--run", "--json"]);
    assert_eq!((run.code, run.stderr.as_str()), (1, ""), "{}", run.stdout);
    assert!(run.stdout.contains("cannot read locked"), "{}", run.stdout);
    let status = world.status(1);
    assert_eq!(text(&status, &["last_run_at"]), at);
    assert_eq!(get(&status, &["by_itself"]).as_bool(), Some(false));
    let said = text(&status, &["by_itself_said"]);
    assert!(said.contains(&format!("SINCE {at}")), "{said}");
    // One that is saved is enough: the other has a line of its own.
    world.add("two");
    world.run(1);
    let status = world.status(1);
    assert_eq!(get(&status, &["by_itself"]).as_bool(), Some(true));
    drop(guard);
    // None is there to save.
    let run = world.ckpt(&["protect", "--run"]);
    assert_eq!((run.code, run.stderr.as_str()), (0, ""), "{}", run.stdout);
    for name in ["one", "two"] {
        let tree = world.at(name);
        let tree = tree.to_str().unwrap();
        git(&world.app(), &["worktree", "remove", "--force", tree]);
    }
    world.run(0);
    world.last_run(11);
    world.run(0);
    assert_eq!(world.by_itself().0, Some(true));
}

/// Not when it began: a tick of the timer beside a long run would look like one that
/// was missed, and a run of an hour like an old one.
#[test]
fn the_last_run_is_when_it_ended() {
    let world = World::new("timer-ended");
    world.set_up();
    fs::write(world.at("one").join(".env"), "2").unwrap();
    world.run(0);
    let status = world.status(0);
    let saved = text(row(&status, "one"), &["saved_at"]);
    assert!(text(&status, &["last_run_at"]) > saved, "{status:?}");
}

/// An `--auto` and an `off` at the same time would leave a timer without its files.
#[test]
fn one_at_a_time_changes_the_units() {
    let world = World::new("timer-lock");
    world.set_up();
    world.auto();
    let before = world.both().map(|file| read(&file));
    let calls = world.calls();
    let dir = fs::File::open(world.at("home/config/systemd/user")).unwrap();
    dir.try_lock().unwrap();
    for args in [["protect", "--auto"], ["protect", "off"]] {
        world.refused(&args, "cannot be locked");
    }
    assert_eq!(world.both().map(|file| read(&file)), before);
    let new = world.calls().split_off(calls.len());
    assert!(!new.contains("able --now"), "{new}");
    drop(dir);
    assert_eq!(world.ckpt(&["protect", "off"]).code, 0);
}

/// systemd can take its time to answer, and the user edits a unit meanwhile.
#[test]
fn a_unit_that_is_changed_while_systemd_is_asked_is_kept() {
    let world = World::new("timer-meanwhile");
    world.set_up();
    world.auto();
    let [service, timer] = world.both();
    let edit = format!("echo '# mine' >> '{}'\n", service.display());
    let is_mine = || read(&service).ends_with("\n# mine\n");
    world.on("show", &edit);
    world.refused(&["protect", "--auto"], "protect/auto-edited");
    assert!(is_mine());

    // Or while it is started, and that fails.
    world.on("show", "");
    assert_eq!(world.ckpt(&["protect", "off"]).code, 0);
    fs::remove_file(&service).unwrap();
    world.on("enable", &edit);
    world.mode("no-enable");
    let said = world.refused(&["protect", "--auto"], "protect/no-timer");
    assert!(is_mine());
    let left = format!("Of it is left, not as ckpt wrote it: {}", service.display());
    assert!(said.contains(&left), "{said}");
    assert_eq!(world.units(), [service]);
    assert!(!timer.exists());
}

#[test]
fn what_failed_half_way_is_taken_back_or_said() {
    let world = World::new("timer-halfway");
    world.set_up();
    world.auto();
    let [service, timer] = world.both();
    // Both files of an `--auto` that was killed, and a start that is no success.
    world.is(&timer, "inactive");
    world.mode("half-enable");
    let said = world.refused(&["protect", "--auto"], "protect/no-timer");
    assert!(said.contains("Nothing of it is left"), "{said}");
    assert_eq!(world.units(), Vec::<PathBuf>::new());
    assert_eq!(world.state_of(&timer), "inactive\n");

    // One that was on: its files are the new ones, and it can be off.
    world.mode("");
    world.auto();
    for script in ["", "echo inactive > \"$here/$3\""] {
        world.mode("no-enable");
        world.on("enable", script);
        let said = world.refused(&["protect", "--auto"], "protect/no-timer");
        for part in [
            "was on before",
            "files may be the new ones",
            "ckpt protect off",
        ] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert!(!said.contains("left as it is"), "{said}");
    }
    world.on("enable", "");

    // `off` is not done while the timer would come back at the next login, or runs.
    world.mode("");
    world.auto();
    for (mode, state, why) in [
        ("no-disable", "inactive", "Access denied"),
        ("deaf", "active", "the timer still runs"),
    ] {
        world.is(&timer, state);
        world.mode(mode);
        let said = world.refused(&["protect", "off"], "protect/no-timer");
        assert!(said.contains(why), "{said}");
        assert_eq!(world.both(), [service.clone(), timer.clone()]);
    }

    // No folder of units is not a unit that was changed.
    world.mode("");
    assert_eq!(world.ckpt(&["protect", "off"]).code, 0);
    let dir = world.at("home/config/systemd/user");
    fs::remove_dir(&dir).unwrap();
    fs::write(&dir, "").unwrap();
    world.refused(&["protect", "--auto"], "protect/no-timer");
}

/// An `--auto` can make the folder, and its files, while an `off` that found none stops
/// the timer: without the lock no file is its own to delete.
#[test]
fn off_without_a_folder_only_stops_the_timer() {
    let world = World::new("timer-no-folder");
    world.set_up();
    world.auto();
    let [_, timer] = world.both();
    let (dir, away) = (world.at("home/config/systemd/user"), world.at("away"));
    fs::rename(&dir, &away).unwrap();
    let back = format!("mv '{}' '{}'\n", away.display(), dir.display());
    world.on("stop", &back);
    let off = world.ckpt(&["protect", "off"]);
    assert_eq!(off.code, 0, "{}", off.stderr);
    assert_eq!(world.state_of(&timer), "inactive\n");
    assert_eq!(world.both()[1], timer);
}

/// The project is gone, and is named in another way than the timer has it.
#[test]
fn off_finds_the_timer_of_a_project_that_is_gone() {
    let world = World::new("timer-gone");
    let above = world.at("above");
    fs::create_dir(&above).unwrap();
    let link = world.at("link");
    std::os::unix::fs::symlink(&above, &link).unwrap();
    let home = world.at("home");
    for store in [
        "../above/in/app/.checkpoints",
        "../link/in/app/.checkpoints",
    ] {
        let app = above.join("in/app");
        fs::create_dir_all(&app).unwrap();
        git(&app, &["init", "-q"]);
        fs::write(app.join("a.txt"), "a\n").unwrap();
        for args in [&["protect"][..], &["protect", "--auto"]] {
            let out = world.ckpt_in(&app, args);
            assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        }
        let [_, timer] = world.both();
        fs::remove_dir_all(above.join("in")).unwrap();
        let out = world.ckpt_in(&home, &["protect", "off", "--store", store]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(out.stdout.contains("in/app by itself"), "{}", out.stdout);
        assert_eq!(world.units(), Vec::<PathBuf>::new(), "{store}");
        assert_eq!(world.state_of(&timer), "inactive\n");
    }
}

/// A unit has the name that an update leads to another file, not that file.
#[test]
fn the_service_runs_ckpt_by_its_name_in_path() {
    let world = World::new("timer-name");
    world.set_up();
    let (bin, real) = (world.at("ckpt-bin"), world.at("ckpt-1.0"));
    fs::create_dir(&bin).unwrap();
    fs::copy(BIN, &real).unwrap();
    std::os::unix::fs::symlink(&real, bin.join("ckpt")).unwrap();
    let mut auto = world.as_other(&real, &["protect", "--auto"]);
    let path = path_with(&world.at("systemd-bin"));
    let path = std::iter::once(bin.clone()).chain(std::env::split_paths(&path));
    let out = auto
        .env("PATH", std::env::join_paths(path).unwrap())
        .output();
    let out = out.unwrap();
    assert!(out.status.success(), "{out:?}");
    let [service, _] = world.both();
    let named = format!("ExecStart=\"{}\"", bin.join("ckpt").display());
    assert!(read(&service).contains(&named), "{}", read(&service));
    // `--auto` of another one makes it that.
    world.auto();
    assert!(read(&service).contains(&format!("ExecStart=\"{BIN}\"")));
}
