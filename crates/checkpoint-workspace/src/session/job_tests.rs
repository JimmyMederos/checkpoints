//! The Windows rule ([`judge_job_session`]), tested on every system.

use super::*;

const GUID: &str = "8a1c2b3d-0000-4000-8000-0123456789ab";

fn job(runner: &str, boot: &str) -> Session {
    Session {
        unit: "job:0123456789ab".into(),
        started_at: "now".into(),
        runner: Some(runner.into()),
        boot: Some(boot.into()),
        keep: false,
    }
}

#[test]
fn only_linux_and_windows_are_asked_about_a_session() {
    let session = Session {
        unit: "ckpt-ws-test-never-created.scope".into(),
        started_at: "now".into(),
        runner: Some("1:1".into()),
        boot: None,
        keep: false,
    };
    assert_eq!(
        NO_SESSIONS_ON.is_none(),
        cfg!(any(target_os = "linux", windows))
    );
    if let Some(os) = NO_SESSIONS_ON {
        let ScopeState::CannotTell(why) = session_state(&session) else {
            panic!("{os} told the state of a session");
        };
        assert!(why.starts_with(os), "{why}");
    }
}

/// A session of the other system is never judged ended: Linux has no scope
/// for a Windows one, Windows no runner it can ask about for a Linux one.
#[test]
fn a_session_of_the_other_system_is_cannot_tell() {
    let windows = job("4242:133000000000000000", &format!("{GUID}/1330"));
    let linux = Session {
        unit: "ckpt-ws-ws-0001-0123.scope".into(),
        boot: None,
        runner: Some("4242:1234".into()),
        ..windows.clone()
    };
    let other = if cfg!(windows) { linux } else { windows };
    if NO_SESSIONS_ON.is_none() {
        assert!(
            matches!(session_state(&other), ScopeState::CannotTell(_)),
            "{other:?}"
        );
        assert!(!restarted_since(&other));
    }
}

/// DESIGN §6 and §13: alive is running; gone in the same boot is ended;
/// another boot is never ended; anything not known is cannot tell.
#[test]
fn a_job_session_is_live_exactly_while_its_runner_is() {
    let here = format!("{GUID}/1000");
    let session = job("77:555", &here);
    let judge = |now: &str, answer: RunnerProbe| {
        judge_job_session(&session, Some(now), |pid| {
            assert_eq!(pid, 77);
            answer
        })
    };
    let alive = RunnerProbe::Present(Some("555".into()));
    assert_eq!(judge(&here, alive.clone()), JobVerdict::Running);
    assert_eq!(judge(&here, RunnerProbe::Absent), JobVerdict::Ended);
    // The pid was taken by a process created at another time.
    let reused = RunnerProbe::Present(Some("556".into()));
    assert_eq!(judge(&here, reused.clone()), JobVerdict::Ended);
    for unknown in [RunnerProbe::Present(None), RunnerProbe::Unknown] {
        assert!(matches!(judge(&here, unknown), JobVerdict::CannotTell(_)));
    }
    // Another boot of this machine: never ended, whatever the pid is now.
    let later = format!("{GUID}/2000");
    for answer in [
        RunnerProbe::Absent,
        reused,
        RunnerProbe::Present(None),
        RunnerProbe::Unknown,
    ] {
        assert_eq!(judge(&later, answer), JobVerdict::Restarted);
    }
    // The runner itself answers, so the boot id moved within one boot (a
    // wrong guess about the clock): still running.
    assert_eq!(judge(&later, alive), JobVerdict::Running);
    // The installation id is compared without case.
    let upper = format!("{}/1000", GUID.to_ascii_uppercase());
    assert_eq!(judge(&upper, RunnerProbe::Absent), JobVerdict::Ended);
    // What a restart reads as: cannot tell, naming the person's way out.
    let ScopeState::CannotTell(why) = JobVerdict::Restarted.into_state() else {
        panic!("a restart read as known");
    };
    assert!(why.contains("ckpt ws release"), "{why}");
}

#[test]
fn a_job_session_from_elsewhere_or_unreadable_is_cannot_tell_never_ended() {
    let here = format!("{GUID}/1000");
    let never = |_: u32| -> RunnerProbe { panic!("a pid of elsewhere was asked about") };
    let cannot = |verdict: JobVerdict| matches!(verdict, JobVerdict::CannotTell(_));
    // Another installation.
    let there = job("77:555", "11111111-2222-4333-8444-555555555555/1000");
    assert!(cannot(judge_job_session(&there, Some(&here), never)));
    // This boot unreadable.
    let session = job("77:555", &here);
    assert!(cannot(judge_job_session(&session, None, never)));
    // No boot recorded (Linux's), a runner that is not `<pid>:<time>`, a
    // boot that is not `<guid>/<id>`.
    let mut linux = session.clone();
    linux.boot = None;
    assert!(cannot(judge_job_session(&linux, Some(&here), never)));
    for runner in [Some("seventy-seven".to_string()), None] {
        let mut odd = session.clone();
        odd.runner = runner;
        assert!(cannot(judge_job_session(&odd, Some(&here), never)));
    }
    let odd = job("77:555", "1000");
    assert!(cannot(judge_job_session(&odd, Some(&here), never)));
    assert!(cannot(judge_job_session(&session, Some("1000"), never)));
}
