//! The holder scan, made again while a process that cannot be inspected may be
//! over in a moment (`sudo`, `apport`, `sshd-session`): one that is gone holds
//! nothing. What cannot be told at the end is still "cannot tell".

use super::*;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Instant;

/// No look is made again later than this after the first.
const AT_MOST: Duration = Duration::from_secs(2);

/// The longest pause between two looks. It ends sooner when those that could
/// not be inspected are gone: where crash after crash is reported, the time
/// without an `apport` is short.
const PAUSE: Duration = Duration::from_millis(400);

/// A process that was started this much before this run is there to stay
/// (`systemd --user`, `ssh-agent`), in the clock ticks of `/proc/<pid>/stat`,
/// of which Linux shows 100 a second.
const LONG_BEFORE: u64 = 10 * 100;

/// Which of the user's processes hold `tree`, and which could not be inspected:
/// with `sudo_scan`, neither by the helper that [`rescan_with_sudo`] runs, and
/// what stopped that if it did not run. Each look is a whole one, so a process
/// that began meanwhile is looked at too.
pub fn holders(tree: &Path, sudo_scan: bool) -> (Activity, Result<(), String>) {
    // Those a wait did not outlast: a run that looks at many trees waits once.
    static STAYED: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());
    let stayed = || STAYED.lock().unwrap_or_else(|p| p.into_inner());
    let first = Instant::now();
    let ((seen, asked), waited) = again_while_passing(
        || {
            let mut seen = Activity::default();
            scan_processes(tree, &mut seen);
            let asked = match sudo_scan {
                true => rescan_with_sudo(tree, &mut seen),
                false => Ok(()),
            };
            (seen, asked)
        },
        |pid| stayed().contains(&pid) || began_long_before(pid),
        |unread| {
            let until = (first.elapsed() + PAUSE).min(AT_MOST);
            loop {
                std::thread::sleep(Duration::from_millis(25));
                if first.elapsed() >= until || unread.iter().all(|(pid, _)| gone(*pid)) {
                    return first.elapsed();
                }
            }
        },
    );
    // Only after the whole wait: a holder ends the looks at once.
    if waited >= AT_MOST {
        stayed().extend(seen.unreadable_processes.iter().map(|(pid, _)| *pid));
    }
    (seen, asked)
}

type Look = (Activity, Result<(), String>);

/// `pause` waits a little, and says how long ago the first look was. With what
/// was found, how long it took.
fn again_while_passing(
    mut look: impl FnMut() -> Look,
    stays: impl Fn(u32) -> bool,
    mut pause: impl FnMut(&[(u32, String)]) -> Duration,
) -> (Look, Duration) {
    let mut found = look();
    let mut since = Duration::ZERO;
    while since < AT_MOST {
        let seen = &found.0;
        let unread = &seen.unreadable_processes;
        let settled = unread.is_empty()
            || !seen.holders.is_empty()
            || unread.iter().any(|(pid, _)| stays(*pid));
        if settled {
            break;
        }
        since = pause(unread);
        found = look();
    }
    (found, since)
}

/// Only a reason to look again now, never an answer.
fn gone(pid: u32) -> bool {
    // waits: no, Linux only.
    cfg!(target_os = "linux") && !Path::new(&format!("/proc/{pid}")).exists()
}

/// `false` when that cannot be told: then it is waited for.
fn began_long_before(pid: u32) -> bool {
    let started = |who: &str| {
        // waits: no, Linux only.
        let stat = std::fs::read_to_string(format!("/proc/{who}/stat")).ok()?;
        checkpoint_holder_scan::stat_start_time(&stat)
    };
    match (started(&pid.to_string()), started("self")) {
        (Some(its), Some(ours)) => its.saturating_add(LONG_BEFORE) < ours,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unreadable(pids: &[u32]) -> Look {
        let unreadable_processes = pids.iter().map(|pid| (*pid, "sudo".into())).collect();
        let seen = Activity {
            process_scan: true,
            unreadable_processes,
            ..Activity::default()
        };
        (seen, Ok(()))
    }

    /// The looks in turn (the last one again and again), what is left
    /// uninspected, how many looks and how long.
    fn run(looks: &[Look], stays: &[u32]) -> (Look, usize, Duration) {
        let (mut made, mut waited) = (0, Duration::ZERO);
        let (found, since) = again_while_passing(
            || {
                made += 1;
                looks[(made - 1).min(looks.len() - 1)].clone()
            },
            |pid| stays.contains(&pid),
            |_| {
                waited += PAUSE;
                waited
            },
        );
        assert_eq!(since, waited);
        (found, made, waited)
    }

    #[test]
    fn one_that_is_gone_is_forgotten_and_a_new_one_is_looked_at() {
        let (found, made, _) = run(&[unreadable(&[7]), unreadable(&[])], &[]);
        assert!(found.0.unreadable_processes.is_empty());
        assert_eq!(made, 2);
        let looks = [unreadable(&[7]), unreadable(&[8]), unreadable(&[])];
        assert_eq!(run(&looks, &[]).1, 3);
        // The new one can be read, and holds the tree.
        let mut holds = unreadable(&[]);
        holds.0.holders.push(Holder {
            pid: 9,
            command: "vim".into(),
            how: "cwd",
            path: "/w".into(),
        });
        let (found, ..) = run(&[unreadable(&[7]), holds], &[]);
        assert_eq!(found.0.holders[0].pid, 9);
    }

    #[test]
    fn one_that_stays_cannot_be_told_after_two_seconds() {
        let (found, made, waited) = run(&[unreadable(&[7])], &[]);
        assert_eq!(found.0.unreadable_processes, [(7, "sudo".to_string())]);
        assert_eq!((made, waited), (6, AT_MOST));
        // Known to stay: no wait, also beside one that may be over soon.
        let (found, made, _) = run(&[unreadable(&[6, 7])], &[7]);
        assert_eq!((found.0.unreadable_processes.len(), made), (2, 1));
    }

    /// The helper failing is asked again too, and what it said is kept.
    #[test]
    fn a_failed_helper_is_not_an_answer() {
        let failed = (unreadable(&[7]).0, Err("no helper".to_string()));
        let (found, made, _) = run(std::slice::from_ref(&failed), &[]);
        assert_eq!((found.1.is_err(), made), (true, 6));
        let (found, made, _) = run(&[failed, unreadable(&[])], &[]);
        assert_eq!((found.1, made), (Ok(()), 2));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_age_of_a_process_is_told_from_proc() {
        assert!(!began_long_before(std::process::id()));
        assert!(!began_long_before(u32::MAX - 1), "there is none");
        let up = std::fs::read_to_string("/proc/uptime").unwrap();
        let up: f64 = up.split(' ').next().unwrap().parse().unwrap();
        if up > 60.0 {
            assert!(began_long_before(1));
        }
    }
}
