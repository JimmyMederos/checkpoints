//! Exercise both timer directions with a private catalog and mock user manager.
//! PATH contains only git and our mock. No real manager is reachable.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::JsonValue;
use checkpoint_testdir::TestDir;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;
use std::process::Command;
use ws_sandbox::{get, git, snapshot, text, BIN};

const SYSTEMCTL: &str = r#"#!/bin/sh
[ "$1" = --user ] || exit 99
shift
echo "$*" >> "$HOME/calls"
units="$XDG_CONFIG_HOME/systemd/user"
[ "$FAIL" = bus ] && exit 1
case "$*" in
  "show --property=Version --value") echo 259 ;;
  "show --property=ActiveState --value ckpt-cleanup.timer")
    if [ -s "$HOME/status" ]; then read state < "$HOME/status"; echo "$state"
    else echo inactive; fi ;;
  "show --property=FragmentPath --value "*)
    if [ "$FAIL" = elsewhere ]; then echo "/other/$4"; else echo "$units/$4"; fi ;;
  daemon-reload) ;;
  "enable --now ckpt-cleanup.timer")
    [ -f "$units/$3" ] && [ -f "$units/ckpt-cleanup.service" ] || exit 1
    echo active > "$HOME/status"
    [ "$FAIL" = enable ] && exit 1 ;;
  "disable --now ckpt-cleanup.timer")
    [ "$FAIL" = disable ] && exit 1
    [ "$FAIL" = edit ] && echo '# edited' >> "$units/ckpt-cleanup.service"
    echo inactive > "$HOME/status" ;;
  "stop ckpt-cleanup.timer") echo inactive > "$HOME/status" ;;
  *) exit 99 ;;
esac
exit 0
"#;

struct Rig {
    home: TestDir,
    service: PathBuf,
    timer: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let home = TestDir::new("cleanup-timer");
        let bin = home.join("bin");
        fs::create_dir(&bin).unwrap();
        let git_exe = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("git"))
            .find(|path| path.is_absolute() && path.is_file())
            .unwrap();
        symlink(git_exe, bin.join("git")).unwrap();
        let mock = bin.join("systemctl");
        fs::write(&mock, SYSTEMCTL).unwrap();
        fs::set_permissions(&mock, fs::Permissions::from_mode(0o700)).unwrap();
        let units = home.join("config/systemd/user");
        let rig = Self {
            home,
            service: units.join("ckpt-cleanup.service"),
            timer: units.join("ckpt-cleanup.timer"),
        };
        let project = rig.home.join("app");
        fs::create_dir(&project).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["commit", "-qm", "start", "--allow-empty"]);
        rig.run(&["projects", "add", "app"], "", 0);
        rig
    }

    fn run(&self, args: &[&str], fail: &str, code: i32) -> JsonValue {
        let out = Command::new(BIN)
            .current_dir(&*self.home)
            .env("HOME", &*self.home)
            .env("PATH", self.home.join("bin"))
            .env("XDG_STATE_HOME", self.home.join("state %n $X"))
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_RUNTIME_DIR", self.home.join("no-runtime"))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("CKPT_SUDO_SCAN", if fail == "env" { "1" } else { "0" })
            .env("FAIL", fail)
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(code),
            "{args:?} {fail} {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        checkpoint_format::parse_json_bytes(&out.stdout).unwrap()
    }
}

const ON: &[&str] = &["cleanup", "--auto"];
const OFF: &[&str] = &["cleanup", "off"];

#[test]
fn timer_runs_only_the_read_only_scan_with_explicit_resource_limits() {
    let rig = Rig::new();
    let before = snapshot(&rig.home.join("app"));
    assert_eq!(get(&rig.run(ON, "", 0), &["timer"]).as_bool(), Some(true));
    let service = fs::read_to_string(&rig.service).unwrap();
    for needle in [
        " cleanup scan --json\n",
        "SuccessExitStatus=3",
        "CKPT_SUDO_SCAN=0",
        "state %%n $X\"",
        "CPUQuota=50%",
        "Nice=19",
        "IOSchedulingClass=idle",
        "TimeoutStartSec=1h",
        "StandardOutput=null",
    ] {
        assert!(service.contains(needle), "{service}");
    }
    assert_eq!(service.matches("ExecStart=").count(), 1);
    assert!(!service.contains("apply"));
    let timer = fs::read_to_string(&rig.timer).unwrap();
    assert!(timer.contains("OnActiveSec=1min\nOnUnitInactiveSec=30min"));
    for file in [&rig.timer, &rig.service] {
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    rig.run(ON, "env", 0);
    assert!(fs::read_to_string(&rig.service)
        .unwrap()
        .contains("CKPT_SUDO_SCAN=1"));
    rig.run(&["cleanup", "--auto", "--sudo-scan"], "", 0);
    assert!(fs::read_to_string(&rig.service)
        .unwrap()
        .contains("CKPT_SUDO_SCAN=1"));
    assert_eq!(get(&rig.run(OFF, "", 0), &["timer"]).as_bool(), Some(false));
    rig.run(OFF, "", 0);
    assert!(!rig.timer.exists() && !rig.service.exists());
    assert_eq!(before, snapshot(&rig.home.join("app")));
}

#[test]
fn failed_enable_rolls_back_but_preserves_a_working_timer() {
    let rig = Rig::new();
    for fail in ["bus", "elsewhere", "enable"] {
        let doc = rig.run(ON, fail, 1);
        assert_eq!(text(&doc, &["code"]), "cleanup/no-timer", "{doc:?}");
        assert!(!rig.timer.exists() && !rig.service.exists());
    }
    let state = rig.home.join("status");
    assert_eq!(fs::read_to_string(&state).unwrap(), "inactive\n");
    rig.run(ON, "", 0);
    let original = fs::read(&rig.service).unwrap();
    rig.run(&["cleanup", "--auto", "--sudo-scan"], "enable", 1);
    rig.run(OFF, "disable", 1);
    assert_eq!(fs::read(&rig.service).unwrap(), original);
    assert_eq!(fs::read_to_string(&state).unwrap(), "active\n");
    assert!(rig.timer.exists());
}

#[test]
fn a_lock_an_edited_unit_and_a_symlink_are_respected() {
    let rig = Rig::new();
    rig.run(ON, "", 0);
    let lock = fs::File::open(rig.service.parent().unwrap()).unwrap();
    lock.try_lock().unwrap();
    rig.run(OFF, "", 1);
    rig.run(ON, "", 1);
    drop(lock);
    rig.run(OFF, "edit", 1);
    let mine = fs::read_to_string(&rig.service).unwrap();
    assert!(mine.ends_with("# edited\n"));
    assert_eq!(text(&rig.run(ON, "", 1), &["code"]), "cleanup/timer-edited");
    let saved = rig.home.join("mine");
    fs::rename(&rig.service, &saved).unwrap();
    symlink(&saved, &rig.service).unwrap();
    rig.run(ON, "", 1);
    assert!(rig.service.is_symlink());
    assert_eq!(fs::read_to_string(saved).unwrap(), mine);
}

#[test]
fn enabling_never_accepts_cleanup_permission_or_falls_back_to_the_current_project() {
    let rig = Rig::new();
    for bad in ["--yes", "--handoff", "app", "apply"] {
        let doc = rig.run(&["cleanup", "--auto", bad], "", 2);
        assert_eq!(text(&doc, &["code"]), "cli/usage");
    }
    rig.run(&["projects", "remove", "app"], "", 0);
    let doc = rig.run(ON, "", 1);
    assert_eq!(text(&doc, &["code"]), "cleanup/no-projects");
    assert!(!rig.home.join("calls").exists());
}

#[test]
fn status_reads_unit_files_without_contacting_systemd() {
    let rig = Rig::new();
    rig.run(&["cleanup", "scan"], "", 0);
    rig.run(ON, "", 0);
    let calls = rig.home.join("calls");
    let before = fs::read(&calls).unwrap();
    for installed in [true, false] {
        if !installed {
            fs::write(&rig.service, "edited").unwrap();
        }
        let status = rig.run(&["cleanup", "status"], "bus", 0);
        assert_eq!(
            get(&status, &["timer_installed"]).as_bool(),
            Some(installed)
        );
        assert_eq!(fs::read(&calls).unwrap(), before);
    }
}
