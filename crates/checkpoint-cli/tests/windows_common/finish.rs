//! Wait for a child no longer than it may take.

use std::io::Read;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

/// A child that does not outlive the test: dropped while it runs, because the
/// test failed, it is ended with everything it started.
#[allow(dead_code)] // not every suite pauses one
pub struct Running(Option<Child>);

#[allow(dead_code)]
impl Running {
    pub fn new(child: Child) -> Running {
        Running(Some(child))
    }

    pub fn child(&mut self) -> &mut Child {
        self.0.as_mut().expect("it is not finished")
    }

    /// [`finish`] it.
    pub fn finish(mut self, limit: Duration, what: &str) -> Output {
        finish(self.0.take().expect("it is not finished"), limit, what)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            end(&mut child);
        }
    }
}

/// End `child` and every process below it: one of them left over would keep the
/// pipes open.
fn end(child: &mut Child) {
    if cfg!(windows) {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn reader(pipe: Option<impl Read + Send + 'static>) -> Receiver<Vec<u8>> {
    let (done, said) = channel();
    std::thread::spawn(move || {
        let mut all = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut all);
        }
        let _ = done.send(all);
    });
    said
}

/// What `child` says, and how it ends. One that is still there after `limit`
/// is ended, with all it started, and fails the test: a hang must not hang the
/// suite. Both its pipes are read meanwhile, and no longer than that either.
pub fn finish(mut child: Child, limit: Duration, what: &str) -> Output {
    let (stdout, stderr) = (reader(child.stdout.take()), reader(child.stderr.take()));
    let deadline = Instant::now() + limit;
    let mut hangs = false;
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                hangs = true;
                end(&mut child);
                break child.wait().unwrap();
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    // Whatever it started can hold them still.
    let rest = Duration::from_secs(20);
    let (stdout, stderr) = (stdout.recv_timeout(rest), stderr.recv_timeout(rest));
    let open = stdout.is_err() || stderr.is_err();
    let output = Output {
        status,
        stdout: stdout.unwrap_or_default(),
        stderr: stderr.unwrap_or_default(),
    };
    assert!(!hangs, "{what}: not done after {limit:?}: {output:?}");
    assert!(!open, "{what}: something it started still runs: {output:?}");
    output
}
