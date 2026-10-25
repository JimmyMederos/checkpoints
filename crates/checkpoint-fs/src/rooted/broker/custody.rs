//! Root supervisor channel for the fresh managed-writer experiment. A JSON
//! file, environment assertion, user-owned pipe or socket is not authority.
use super::*;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

/// Consume a complete, already closed, root-owned anonymous pipe. The trusted
/// supervisor creates this pipe only after its controlled writer namespace
/// has stopped and passes only its read end to the broker. Payload semantics
/// and exact enrollment binding belong to the coordinator. Root/T and B are
/// trusted; this is not authentication against either principal.
/// The trusted launcher must reserve this exact channel and keep every write
/// end away from U. Root ownership alone does not authenticate arbitrary
/// pipes: for example, a root-created stdout pipe delegated to U is unsuitable.
pub fn read_supervisor_handover_pipe(fd: u32) -> Result<Vec<u8>, CheckpointError> {
    let fail = || {
        refused(
            "fs/broker-handover-unavailable",
            "managed handover requires a complete root-owned anonymous supervisor pipe",
        )
    };
    if !(3..=1024).contains(&fd) {
        return Err(fail());
    }
    let path = format!("/proc/self/fd/{fd}");
    let link = std::fs::read_link(&path).map_err(|_| fail())?;
    let inode = link
        .to_str()
        .and_then(|label| label.strip_prefix("pipe:["))
        .and_then(|label| label.strip_suffix(']'))
        .and_then(|label| label.parse::<u64>().ok())
        .ok_or_else(fail)?;
    // NONBLOCK belongs on the open itself: reopening a pipe with no writers
    // must not wait for a writer before we can inspect the returned handle.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(&path)
        .map_err(|_| fail())?;
    let metadata = file.metadata().map_err(|_| fail())?;
    let acquired_link =
        std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(|_| fail())?;
    if !metadata.file_type().is_fifo()
        || metadata.uid() != 0
        || metadata.ino() != inode
        || metadata.mode() & 0o222 != 0
        || acquired_link != link
    {
        return Err(fail());
    }
    // An idle/unclosed channel refuses immediately. No external process can
    // keep this admission call blocked waiting for an asserted handover.
    let mut bytes = Vec::new();
    file.take(4097)
        .read_to_end(&mut bytes)
        .map_err(|_| fail())?;
    if bytes.is_empty() || bytes.len() > 4096 {
        return Err(fail());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn bounded_read(fd: u32) -> Result<Vec<u8>, CheckpointError> {
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            send.send(read_supervisor_handover_pipe(fd)).ok();
        });
        receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("handover inspection blocked on a pipe")
    }

    #[test]
    fn anonymous_pipe_owner_must_be_root() {
        let mut child = Command::new("/usr/bin/printf")
            .arg("closed receipt")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pipe = child.stdout.take().unwrap();
        rustix::fs::fchmod(&pipe, rustix::fs::Mode::from_raw_mode(0o444)).unwrap();
        assert!(child.wait().unwrap().success());
        let result = bounded_read(pipe.as_raw_fd() as u32);
        if rustix::process::geteuid().as_raw() == 0 {
            assert_eq!(result.unwrap(), b"closed receipt");
        } else {
            assert_eq!(result.unwrap_err().code, "fs/broker-handover-unavailable");
        }
    }

    #[test]
    fn open_writer_and_empty_closed_pipe_refuse_without_waiting_for_a_writer() {
        let mut child = Command::new("/usr/bin/python3")
            .args([
                "-I",
                "-c",
                "import os; os.write(1,b'open receipt'); os.write(2,b'R'); os.read(0,1)",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let pipe = child.stdout.take().unwrap();
        rustix::fs::fchmod(&pipe, rustix::fs::Mode::from_raw_mode(0o444)).unwrap();
        child
            .stderr
            .take()
            .unwrap()
            .read_exact(&mut [0_u8; 1])
            .unwrap();
        assert_eq!(
            bounded_read(pipe.as_raw_fd() as u32).unwrap_err().code,
            "fs/broker-handover-unavailable"
        );
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());

        let mut child = Command::new("/usr/bin/true")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pipe = child.stdout.take().unwrap();
        rustix::fs::fchmod(&pipe, rustix::fs::Mode::from_raw_mode(0o444)).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(
            bounded_read(pipe.as_raw_fd() as u32).unwrap_err().code,
            "fs/broker-handover-unavailable"
        );
    }

    #[test]
    fn standard_descriptors_and_nonpipes_are_not_handover_authority() {
        for fd in 0..=2 {
            assert_eq!(
                read_supervisor_handover_pipe(fd).unwrap_err().code,
                "fs/broker-handover-unavailable"
            );
        }
        let file = File::open("/dev/null").unwrap();
        assert_eq!(
            read_supervisor_handover_pipe(file.as_raw_fd() as u32)
                .unwrap_err()
                .code,
            "fs/broker-handover-unavailable"
        );
    }
}
