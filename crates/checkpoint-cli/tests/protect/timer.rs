//! `ckpt protect --auto`, `off` and what `status` says of the timer (H220), with a
//! stand-in for `systemctl`: no test may reach the systemd of the machine it runs on.

use super::*;

/// What systemd would do with the two units, in files beside it. `mode` makes it fail.
const SYSTEMCTL: &str = r#"#!/bin/sh
here=${0%/*}
echo "$*" >> "$here/calls"
mode=$(cat "$here/mode" 2>/dev/null)
[ "$mode" = hang ] && exec sleep 60
[ "$mode" = no-bus ] && { echo 'Failed to connect to bus: No medium found' >&2; exit 1; }
[ "$1" = --user ] || exit 99
shift
units=$XDG_CONFIG_HOME/systemd/user
case "$*" in
  "show --property=Version --value") echo 259 ;;
  "show --property=ActiveState,ExecMainStartTimestamp "*)
    [ "$TZ" = UTC ] || exit 99
    case $3 in *.service) [ -f "$here/on-show" ] && . "$here/on-show" ;; esac
    echo "ActiveState=$(cat "$here/$3" 2>/dev/null || echo inactive)"
    echo "ExecMainStartTimestamp=$(cat "$here/$3.began" 2>/dev/null)" ;;
  daemon-reload) ;;
  "enable --now "*)
    [ "$mode" = no-enable ] && { echo 'Access denied' >&2; exit 1; }
    [ -f "$units/$3" ] && [ -f "$units/${3%timer}service" ] || exit 1
    echo active > "$here/$3" ;;
  "disable --now "*) [ -e "$units/$3" ] || exit 1; echo inactive > "$here/$3" ;;
  "stop "*) [ -f "$here/$2" ] || exit 5; echo inactive > "$here/$2" ;;
  *) exit 99 ;;
esac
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
        assert_eq!(get(&doc, &["by_itself"]).as_bool(), Some(true));
    }

    fn refused(&self, args: &[&str], code: &str) -> String {
        let out = self.ckpt(args);
        assert_eq!(out.code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(out.stderr.contains(code), "{args:?}: {}", out.stderr);
        out.stderr
    }

    /// `by_itself` of `status`, and the problem it names.
    fn by_itself(&self) -> (Option<bool>, String) {
        let doc = self.status(0);
        let problem = get(&doc, &["by_itself_problem"]).as_str();
        let on = get(&doc, &["by_itself"]).as_bool();
        (on, problem.unwrap_or_default().to_string())
    }

    /// systemd says that it began a run at `at` (ms), and how that is now.
    fn began(&self, service: &Path, state: &str, at: i64) {
        let name = service.file_name().unwrap().to_str().unwrap();
        let text = checkpoint_format::iso_ms_utc(at);
        let (day, time) = text[..19].split_once('T').unwrap();
        fs::write(self.at("systemd-bin").join(name), state).unwrap();
        let began = self.at("systemd-bin").join(format!("{name}.began"));
        fs::write(began, format!("Tue {day} {time} UTC")).unwrap();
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
    assert_eq!(world.by_itself(), (Some(false), String::new()));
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
    assert_eq!(world.by_itself(), (Some(true), String::new()));
    let last = world.ckpt(&["protect"]).stdout;
    let last = last.lines().last().unwrap();
    assert!(last.starts_with("runs by itself every 2 minutes"), "{last}");

    // Again changes nothing, and so does a second `off`.
    world.auto();
    assert_eq!(read(&service), text);
    for _ in 0..2 {
        let doc = world.doc(&["protect", "off"], 0);
        assert_eq!(get(&doc, &["by_itself"]).as_bool(), Some(false));
        assert_eq!(world.units(), Vec::<PathBuf>::new());
        assert_eq!(world.by_itself(), (Some(false), String::new()));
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
        for part in ["protect/no-systemd", "ckpt protect --run --store"] {
            assert!(said.contains(part), "{mode}: {said}");
        }
        assert_eq!(world.units(), Vec::<PathBuf>::new(), "{mode}");
    }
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
    world.refused(&["protect", "off"], "protect/no-systemd");
    world.mode("no-enable");
    world.refused(&["protect", "--auto"], "protect/no-systemd");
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

#[test]
fn status_says_when_the_runs_of_the_timer_do_not_end() {
    let world = World::new("timer-last");
    world.set_up();
    // Found in PATH under a name that an update leads to another file.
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

    let status = world.status(0);
    let last = text(&status, &["last_run_at"]);
    let last = checkpoint_format::parse_iso_ms_utc(last).unwrap();
    world.began(&service, "inactive", last - 1000);
    assert_eq!(world.by_itself(), (Some(true), String::new()));
    // One that is at work is not one that failed.
    world.began(&service, "activating", last + 120_000);
    assert_eq!(world.by_itself(), (Some(true), String::new()));
    world.began(&service, "failed", last + 120_000);
    let (on, problem) = world.by_itself();
    assert_eq!(on, Some(true));
    let name = service.file_name().unwrap().to_str().unwrap();
    for said in ["THE LAST RUN DID NOT FINISH", "journalctl --user", name] {
        assert!(problem.contains(said), "{problem}");
    }
    // Nor is one that ends while systemd is asked.
    let hook = world.at("systemd-bin/on-show");
    let run = format!(
        "date -u '+Tue %F %T UTC' > \"$here/$3.began\"\n(cd '{}' && '{BIN}' protect --run) >&2\n",
        world.app().display()
    );
    world.began(&service, "inactive", last);
    fs::write(&hook, run).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(world.by_itself(), (Some(true), String::new()));
    fs::remove_file(&hook).unwrap();

    fs::remove_file(&real).unwrap();
    let (_, problem) = world.by_itself();
    assert!(problem.starts_with("NO RUN CAN START"), "{problem}");
    world.auto();
    assert!(read(&service).contains(&format!("ExecStart=\"{BIN}\"")));
    assert_eq!(world.by_itself(), (Some(true), String::new()));
}
