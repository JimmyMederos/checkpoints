//! What a job says still runs (`ws run` names and counts it): never the
//! command that has returned, always what it left running (#185).

#![cfg(windows)]

use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use checkpoint_fs::windows_job::{process_names, spawn_in_job, JobChild};

/// `cmd.exe /d /c <words>` in a job of its own.
fn cmd(words: &[&str]) -> JobChild {
    let program = PathBuf::from(std::env::var_os("ComSpec").unwrap());
    let args: Vec<&OsStr> = ["/d", "/c"]
        .iter()
        .chain(words)
        .map(|word| OsStr::new(*word))
        .collect();
    spawn_in_job(&program, &args, &std::env::temp_dir()).unwrap()
}

fn runs_ping(job: &JobChild) -> bool {
    process_names(&job.running().unwrap())
        .values()
        .any(|name| name.eq_ignore_ascii_case("ping.exe"))
}

fn end(job: &JobChild) {
    job.terminate(1).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !job.running().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the job never emptied");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Windows can go on listing the command for a moment after the wait for it
/// returned, so this looks at once, and often.
#[test]
fn a_command_that_returned_is_not_running_and_what_it_left_is() {
    for _ in 0..30 {
        let job = cmd(&["start", "/b", "ping", "-n", "120", "127.0.0.1", ">nul"]);
        assert_eq!(job.wait(None).unwrap(), Some(0));
        let running = job.running().unwrap();
        assert!(!running.contains(&job.pid()), "{running:?}");
        assert!(runs_ping(&job), "{running:?}");
        end(&job);
    }
}

#[test]
fn a_command_that_runs_is_running() {
    let job = cmd(&["ping", "-n", "120", "127.0.0.1", ">nul"]);
    assert_eq!(job.wait(Some(Duration::ZERO)).unwrap(), None);
    assert!(job.running().unwrap().contains(&job.pid()));
    end(&job);
}
