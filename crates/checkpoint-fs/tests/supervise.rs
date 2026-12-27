//! Keep this as one test in its own process. A subreaper owns all children.
#![cfg(target_os = "linux")]

use checkpoint_fs::process::{run_supervised, SuperviseError};
use rustix::process::{child_subreaper, set_child_subreaper, wait, Pid, WaitOptions};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::time::Duration;

#[test]
fn supervision_waits_only_for_the_direct_child_and_restores_the_setting() {
    let previous = child_subreaper().unwrap();
    assert!(matches!(
        run_supervised(&mut Command::new("/dev/null/missing")),
        Err(SuperviseError::BeforeSpawn(_))
    ));
    assert_eq!(child_subreaper().unwrap(), previous);

    let (status, clear) = run_supervised(Command::new("/bin/sh").args(["-c", "exit 19"])).unwrap();
    assert_eq!(status.code(), Some(19));
    assert!(clear);
    assert_eq!(child_subreaper().unwrap(), previous);

    // The detached reader survives two shells. Hold it open until the
    // supervisor returns, with a timeout to avoid hanging on regressions.
    let (reader, writer) = UnixStream::pair().unwrap();
    reader
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (status, clear) = run_supervised(
        Command::new("/bin/sh")
            .args(["-c", "(setsid cat <&3 >/dev/null &) 3<&0; exit 23"])
            .stdin(OwnedFd::from(reader)),
    )
    .unwrap();
    drop(writer);
    let (_, adopted) = wait(WaitOptions::empty()).unwrap().unwrap();
    assert_eq!(adopted.exit_status(), Some(0));
    assert_eq!(status.code(), Some(23));
    assert!(!clear);
    assert_eq!(child_subreaper().unwrap(), previous);

    set_child_subreaper(Some(Pid::INIT)).unwrap();
    let (_, clear) = run_supervised(Command::new("/bin/sh").args(["-c", "exit 0"])).unwrap();
    assert!(clear);
    assert_eq!(child_subreaper().unwrap(), Some(Pid::INIT));
    set_child_subreaper(previous).unwrap();
}
