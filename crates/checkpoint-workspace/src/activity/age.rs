//! Is a tree idle for long enough? The one rule, for the report of a stale
//! reclaim and for its look right before it moves a tree.

use std::time::{Duration, SystemTime};

use super::Activity;
use crate::reclaim::Blocker;

/// `3d 4h`, `5h 12m`, `40s`: the two largest units, for people.
pub fn age(duration: Duration) -> String {
    let s = duration.as_secs();
    let (d, h, m) = (s / 86_400, s % 86_400 / 3_600, s % 3_600 / 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {}s", s % 60)
    } else {
        format!("{s}s")
    }
}

/// Up to the next whole second: "in 0s" would say now.
fn whole_seconds(duration: Duration) -> Duration {
    Duration::from_secs(duration.as_secs() + u64::from(duration.subsec_nanos() > 0))
}

/// Why the tree does not count as idle for `idle` at `now`; `None`: it does.
pub fn age_blocker(seen: &Activity, idle: Duration, now: SystemTime) -> Option<Blocker> {
    let recent = |message| Some(Blocker::verdict("stale/recent-change", message));
    match (seen.idle_for(now), &seen.newest_change) {
        (Some(quiet), Some((_, path))) if quiet < idle => {
            return recent(format!(
                "changed {} ago ({path}); idle needs {}",
                age(quiet),
                age(idle)
            ))
        }
        (None, Some((_, path))) => {
            return recent(format!("{path} has a change time in the future"))
        }
        _ => {}
    }
    // Windows: the times above are only what the files say of themselves.
    let journal = seen.quiet.as_ref()?;
    if idle.is_zero() {
        return None;
    }
    let ago = |at: SystemTime| now.duration_since(at).unwrap_or_default();
    if let Some((after, path)) = &journal.changed_after {
        if ago(*after) < idle {
            return recent(format!(
                "{path} says that it is older, but the volume's change journal shows a change to \
                 it in the last {}; idle needs {}",
                age(ago(*after)),
                age(idle)
            ));
        }
    }
    let again =
        "Every `ckpt ws new`, `ws adopt`, `ws release` and `ws reclaim --stale --yes` writes \
                 down how far the journal is, so a later run can tell; `ckpt ws reclaim <name>` \
                 takes a workspace by its name, whatever its age";
    let why = match (journal.since, &journal.why) {
        (Some(since), _) if ago(since) >= idle => return None,
        (Some(since), _) => format!(
            "the volume's change journal shows it unchanged for {} only, and the times of its \
             files, which any program can set back, are no proof of more; idle needs {}. A run \
             in {} can tell",
            age(ago(since)),
            age(idle),
            age(whole_seconds(idle.saturating_sub(ago(since))))
        ),
        (None, why) => format!(
            "whether it was idle for {} cannot be shown: {}. {again}",
            age(idle),
            why.as_deref()
                .unwrap_or("the change journal gave no answer")
        ),
    };
    Some(Blocker::cannot_tell("stale/age-unproven", why))
}

#[cfg(test)]
mod tests {
    use super::super::Quiet;
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    /// The code `age_blocker` gives for a tree whose times say `claimed` hours,
    /// with an idle time of 24 hours.
    fn code(claimed: u32, quiet: Option<Quiet>) -> Option<(&'static str, bool)> {
        let now = SystemTime::now();
        let seen = Activity {
            newest_change: Some((now - claimed * HOUR, "a.txt".into())),
            quiet,
            ..Activity::default()
        };
        age_blocker(&seen, 24 * HOUR, now).map(|b| (b.code, b.cannot_tell))
    }

    fn shown(since: Option<u32>, changed_after: Option<u32>) -> Option<Quiet> {
        let at = |hours: u32| SystemTime::now() - hours * HOUR;
        Some(Quiet {
            since: since.map(at),
            changed_after: changed_after.map(|hours| (at(hours), "a.txt".into())),
            why: None,
        })
    }

    const RECENT: Option<(&str, bool)> = Some(("stale/recent-change", false));
    const UNPROVEN: Option<(&str, bool)> = Some(("stale/age-unproven", true));

    #[test]
    fn the_change_time_alone_decides_where_there_is_no_journal_to_ask() {
        assert_eq!(code(30, None), None);
        assert_eq!(code(5, None), RECENT);
    }

    #[test]
    fn an_old_change_time_needs_the_journal_to_agree() {
        assert_eq!(code(30, shown(Some(25), Some(40))), None);
        // Backdated: the journal shows a change after a recent sample.
        assert_eq!(code(30, shown(None, Some(2))), RECENT);
        assert_eq!(code(30, shown(Some(1), Some(2))), RECENT);
        // Quiet since a sample that is too young, or no sample at all.
        assert_eq!(code(30, shown(Some(20), Some(40))), UNPROVEN);
        assert_eq!(code(30, shown(Some(20), None)), UNPROVEN);
        assert_eq!(code(30, shown(None, Some(40))), UNPROVEN);
        assert_eq!(code(30, shown(None, None)), UNPROVEN);
        // A new change time is believed, whatever the journal shows.
        assert_eq!(code(5, shown(Some(25), None)), RECENT);
    }

    #[test]
    fn no_idle_time_needs_no_proof_and_a_future_change_time_is_never_idle() {
        let now = SystemTime::now();
        let mut seen = Activity {
            newest_change: Some((now - HOUR, "a.txt".into())),
            quiet: shown(None, None),
            ..Activity::default()
        };
        assert_eq!(age_blocker(&seen, Duration::ZERO, now), None);
        seen.newest_change = Some((now + HOUR, "a.txt".into()));
        let blocker = age_blocker(&seen, Duration::ZERO, now).unwrap();
        assert_eq!(blocker.code, "stale/recent-change");
    }
}
