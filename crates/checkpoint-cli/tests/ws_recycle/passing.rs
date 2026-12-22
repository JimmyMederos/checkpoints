//! A process that cannot be inspected and is over soon (`sudo`, `apport`,
//! `sshd-session`) does not stop a recycle or a stale reclaim: the holder scan
//! looks again. (That one which stays refuses is in `sudo_scan.rs`.)
//!
//! The runs are in a PID namespace of their own, made with sudo: there the
//! user has no other process, so nothing but the test's can be in the way and
//! no `--sudo-scan` is needed.

use super::*;

/// Becomes uninspectable, says so, and is over after a second.
const PASSING: &str = "import ctypes,sys,time\n\
    assert ctypes.CDLL(None).prctl(4,0,0,0,0)==0\n\
    open(sys.argv[1],'w').close()\n\
    time.sleep(1)\n";

/// `script` for `sh`, as this user in a PID namespace of its own, with `$1`
/// the program [`PASSING`], `$2` the file it makes, and `ckpt <args>` as the
/// rest.
fn alone(w: &World, script: &str, env: &[(&str, &str)], args: &[&str]) -> Option<Out> {
    use std::os::unix::fs::MetadataExt;
    let python = std::process::Command::new("python3")
        .args(["-c", "pass"])
        .status();
    if !python.is_ok_and(|s| s.success()) {
        eprintln!("SKIPPED: python3 is not available to drop dumpability");
        return None;
    }
    let me = fs::metadata(&w.base).unwrap();
    let ckpt = w.ckpt_command(args);
    let mut command = std::process::Command::new("sudo");
    command.args(["-n", "unshare", "--pid", "--fork", "--mount-proc"]);
    command.args(["setpriv", "--clear-groups", "--reuid"]);
    command.arg(me.uid().to_string());
    command.args(["--regid", &me.gid().to_string(), "env"]);
    for (name, _) in ckpt.get_envs().filter(|(_, value)| value.is_none()) {
        command.arg("-u").arg(name);
    }
    for (name, value) in ckpt.get_envs() {
        let Some(value) = value else { continue };
        let mut set = name.to_os_string();
        set.push("=");
        set.push(value);
        command.arg(set);
    }
    command.args(env.iter().map(|(name, value)| format!("{name}={value}")));
    // sudo has a umask of its own.
    let umask = std::process::Command::new("sh")
        .args(["-c", "umask"])
        .output()
        .unwrap();
    let umask = String::from_utf8(umask.stdout).unwrap();
    let script = format!("umask {}; {script}", umask.trim());
    command.args(["sh", "-c", &script, "sh", PASSING]);
    command.arg(w.base.join("passing.ready"));
    command.arg(ckpt.get_program()).args(ckpt.get_args());
    let output = command.current_dir(w.proj()).output().unwrap();
    Some(Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Starts [`PASSING`] and waits until it cannot be inspected.
const START: &str = "python3 -I -c \"$1\" \"$2\" & \
    while [ ! -e \"$2\" ]; do sleep 0.01; done; ";

#[test]
fn an_uninspectable_process_that_ends_does_not_stop_a_recycle() {
    if !sudo_ok("an_uninspectable_process_that_ends_does_not_stop_a_recycle") {
        return;
    }
    let (w, c1, c2) = world("passing-plan");
    let ws = agent_day(&w, "agent-1", &c1);
    let script = format!("{START} shift 2; \"$@\"");
    let args = ["ws", "new", "agent-2", "--recycle-from", "agent-1"];
    let args = [&args[..], &["--rev", &c2]].concat();
    let Some(out) = alone(&w, &script, &[], &args) else {
        return;
    };
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_exact(&w, &ws, &c2);
}

/// It begins after the rescue was written, right before the last look.
#[test]
fn one_that_ends_during_the_last_look_does_not_stop_it() {
    if !sudo_ok("one_that_ends_during_the_last_look_does_not_stop_it") {
        return;
    }
    let (w, c1, c2) = world("passing-last");
    let ws = agent_day(&w, "agent-1", &c1);
    let (signal, release) = (w.base.join("signal"), w.base.join("release"));
    let env = [
        ("CHECKPOINT_ALLOW_PAUSE_POINTS", "1"),
        (
            "CHECKPOINT_PAUSE_AT",
            "ws-recycle:staged-before-last-checks",
        ),
        ("CHECKPOINT_PAUSE_SIGNAL", signal.to_str().unwrap()),
        ("CHECKPOINT_PAUSE_RELEASE", release.to_str().unwrap()),
    ];
    let script = format!(
        "p=$1; r=$2; shift 2; \"$@\" & run=$!; \
         while [ ! -e \"$CHECKPOINT_PAUSE_SIGNAL\" ]; do \
         kill -0 $run || exit 9; sleep 0.01; done; \
         set -- \"$p\" \"$r\"; {START} : > \"$CHECKPOINT_PAUSE_RELEASE\"; wait $run"
    );
    let args = ["ws", "new", "agent-2", "--recycle-from", "agent-1"];
    let args = [&args[..], &["--rev", &c2]].concat();
    let Some(out) = alone(&w, &script, &env, &args) else {
        return;
    };
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_exact(&w, &ws, &c2);
}

#[test]
fn one_that_ends_does_not_stop_a_stale_reclaim() {
    if !sudo_ok("one_that_ends_does_not_stop_a_stale_reclaim") {
        return;
    }
    let (w, c1, _c2) = world("passing-stale");
    ok(&w, &["ws", "new", "agent-1", "--rev", &c1, "--no-sync"]);
    let ws = w.ws("agent-1");
    ok(&w, &["ws", "release", "agent-1"]);
    // Everything it has is on a remote: only the process is in the way.
    let pushed = ["update-ref", "refs/remotes/origin/main", "HEAD"];
    w.git(&w.proj(), &pushed);
    let script = format!("{START} shift 2; \"$@\"");
    let args = ["ws", "reclaim", "--stale", "--yes", "--idle", "0s"];
    let Some(out) = alone(&w, &script, &[], &args) else {
        return;
    };
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(!ws.exists(), "{}{}", out.stdout, out.stderr);
}

/// A tree with a real holder is settled at once, so nothing was learnt of the
/// process beside it: for the next tree it is waited for.
#[test]
fn one_seen_beside_a_holder_is_waited_for_at_the_next_tree() {
    if !sudo_ok("one_seen_beside_a_holder_is_waited_for_at_the_next_tree") {
        return;
    }
    let (w, c1, _c2) = world("passing-two");
    for name in ["agent-1", "agent-2"] {
        ok(&w, &["ws", "new", name, "--rev", &c1, "--no-sync"]);
        ok(&w, &["ws", "release", name]);
    }
    let (held, free) = (w.ws("agent-1"), w.ws("agent-2"));
    let pushed = ["update-ref", "refs/remotes/origin/main", "HEAD"];
    w.git(&w.proj(), &pushed);
    let env = [("HELD", held.to_str().unwrap())];
    let script = format!("(cd \"$HELD\" && exec sleep 60) & {START} shift 2; \"$@\"");
    let args = ["ws", "reclaim", "--stale", "--yes", "--idle", "0s"];
    let Some(out) = alone(&w, &script, &env, &args) else {
        return;
    };
    assert!(held.exists(), "{}{}", out.stdout, out.stderr);
    assert!(!free.exists(), "{}{}", out.stdout, out.stderr);
}
