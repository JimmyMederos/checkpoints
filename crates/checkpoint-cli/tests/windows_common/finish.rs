//! Wait for a child no longer than it may take.

use std::io::Read;
use std::process::{Child, Output};
use std::time::{Duration, Instant};

/// What `child` says, and how it ends. One that is still there after `limit`
/// is ended and fails the test: a hang must not hang the suite. Both its pipes
/// are read meanwhile.
pub fn finish(mut child: Child, limit: Duration, what: &str) -> Output {
    fn reader(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut said = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut said);
            }
            said
        })
    }
    let (stdout, stderr) = (reader(child.stdout.take()), reader(child.stderr.take()));
    let deadline = Instant::now() + limit;
    let mut hangs = false;
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                hangs = true;
                child.kill().unwrap();
                break child.wait().unwrap();
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let output = Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    };
    assert!(!hangs, "{what}: not done after {limit:?}: {output:?}");
    output
}
