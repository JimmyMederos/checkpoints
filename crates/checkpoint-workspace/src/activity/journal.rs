//! Since when a tree has been quiet, as its volume's change journal shows it
//! (Windows; DESIGN B8). Elsewhere the kernel's `ctime` cannot be set back and
//! none of this is needed.
//!
//! On NTFS every time of a file can be set back, the change time too, so a
//! tree's own times do not show that it is idle. The number the volume's
//! change journal gives each change (the USN) only ever grows. So ckpt writes
//! down now and then how far the journal of a volume is ([`Sample`]: at
//! `ws new`, at `ws release` and at every `ws reclaim --stale --yes`). A tree
//! in which every number is below such a sample has not been changed since it
//! was taken, whatever its times say. Nothing else shows that: without a
//! sample that old, the age is not known.
//!
//! The samples are kept for each volume, not for each workspace, in one file
//! beside the registry's records. They come from the volume the TREE is on,
//! wherever the store is. Losing one only loses proof, so the file is written
//! without the store's lock and a damaged one counts as empty.
//!
//! What ends a sample's worth: another journal id (the journal was deleted and
//! made anew, and its numbers began again), and a journal that is behind the
//! sample (the volume was put back to an earlier state).
//!
//! The clock can be set back and forth, and the numbers cannot. So a sample
//! with a higher number than another was taken after it, whatever the clock
//! said, and counts as no older ([`judge`]); it is written down that way
//! ([`with`]), so that thinning takes no such evidence away. When the latest of
//! them is still to come, nothing is shown until the clock has passed it.

#![cfg_attr(not(windows), allow(dead_code))]

use std::path::Path;
use std::time::SystemTime;

use checkpoint_format::{parse_json_bytes, JsonObject, JsonValue};
use checkpoint_fs::{PlatformRootedDir, PublishOptions};

use crate::registry::{Registry, RECORD_BUDGET, REGISTRY_DIR};

const FILE: &str = "change-journal.json";
/// The most samples kept of one volume, and of all.
const PER_VOLUME: usize = 100;
const ALL: usize = 1000;

/// How far the change journal of a volume was at some time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Sample {
    pub volume: u64,
    pub journal: u64,
    /// Every change made before `at` has a lower number.
    pub next_usn: i64,
    /// Milliseconds since 1970, UTC. Never less than that of a sample of the
    /// same journal with a lower number.
    pub at: i64,
}

/// What the journal showed of a tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Quiet {
    /// Nothing in the tree changed after this, whatever its times say.
    pub since: Option<SystemTime>,
    /// Something in the tree changed after this: the entry with the highest
    /// number.
    pub changed_after: Option<(SystemTime, String)>,
    /// Why `since` is not known.
    pub why: Option<String>,
}

/// What a look at a tree gave.
pub(super) struct Seen<'a> {
    pub volume: u64,
    /// The journal's id and its next number.
    pub journal: Option<(u64, i64)>,
    /// The highest number in the tree, and the entry that has it.
    pub newest: Option<(i64, &'a str)>,
    /// How many entries the journal has no number for, and the first of them.
    pub unnumbered: Option<(u64, &'a str)>,
}

pub(super) fn ms(at: SystemTime) -> i64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn time(ms: i64) -> SystemTime {
    SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// Since when the tree `seen` has been quiet, by `samples`, at `now`.
pub(super) fn judge(samples: &[Sample], seen: &Seen<'_>, now: i64) -> Quiet {
    let unknown = |why: String| Quiet {
        why: Some(why),
        ..Quiet::default()
    };
    let Some((journal, next_usn)) = seen.journal else {
        return unknown(
            "the volume keeps no change journal, and without one the times of its files, which \
             any program can set back, are all there is"
                .into(),
        );
    };
    let mut usable: Vec<&Sample> = samples
        .iter()
        .filter(|s| (s.volume, s.journal) == (seen.volume, journal))
        .filter(|s| s.next_usn > 0 && s.next_usn <= next_usn)
        .collect();
    usable.sort_by_key(|s| (s.next_usn, s.at));
    let highest = seen.newest.map_or(i64::MIN, |(usn, _)| usn);
    // A sample with a higher number than another was taken after it, whatever
    // the clock said then.
    let mut latest = None;
    let mut quiet = Quiet::default();
    for group in usable.chunk_by(|a, b| a.next_usn == b.next_usn) {
        // The last of a group has its latest time.
        let sample = group[group.len() - 1];
        latest = latest.max(Some(sample.at));
        if sample.next_usn > highest {
            quiet.since = latest.map(time);
            break;
        }
        quiet.changed_after = latest.map(|at| {
            let path = seen.newest.map_or(".", |(_, path)| path);
            (time(at), path.to_string())
        });
    }
    if let Some(ahead) = latest.filter(|at| *at > now) {
        // What was before it and what after it, the clock does not say.
        return unknown(format!(
            "the clock was set back: ckpt looked at the volume's change journal at {}, which is \
             still to come. From then on it can tell; if that time was wrong, remove \
             workspaces/{FILE} from the store, and the looks begin anew",
            checkpoint_store::iso_ms_utc(ahead)
        ));
    }
    if let Some((entries, first)) = seen.unnumbered {
        quiet.since = None;
        quiet.why = Some(format!(
            "the volume's change journal has no number for {entries} entr{} ({first}{}), which \
             have not changed since the journal began",
            if entries == 1 { "y" } else { "ies" },
            if entries == 1 { "" } else { ", ..." },
        ));
    } else if quiet.since.is_none() {
        quiet.why = Some(
            "ckpt has not looked at the volume's change journal since the tree last changed, or \
             the journal was made anew"
                .into(),
        );
    }
    quiet
}

/// `samples` with `new` in it, without those that are worth nothing any more
/// and no longer than the limits. `None`: nothing to write.
fn with(samples: &[Sample], mut new: Sample) -> Option<Vec<Sample>> {
    let dead = |s: &Sample| {
        s.volume == new.volume && (s.journal != new.journal || s.next_usn > new.next_usn)
    };
    let mut kept: Vec<Sample> = samples.iter().copied().filter(|s| !dead(s)).collect();
    let of_volume = |s: &&Sample| s.volume == new.volume;
    // The journal has not moved: the earlier sample shows all this one would.
    // Taking the later time instead would make a volume that nobody writes to
    // look used at every run.
    if kept
        .iter()
        .any(|s| of_volume(&s) && s.next_usn == new.next_usn)
    {
        return (kept.len() != samples.len()).then_some(kept);
    }
    // All that is left of this volume was taken before it.
    let before = kept.iter().filter(of_volume).map(|s| s.at).max();
    new.at = before.map_or(new.at, |at| at.max(new.at));
    kept.push(new);
    kept.sort_by_key(|s| (s.volume, s.next_usn));
    while kept.iter().filter(of_volume).count() > PER_VOLUME {
        let at = most_dispensable(&kept, new)?;
        kept.remove(at);
    }
    // Whole volumes go, the one not looked at for longest first.
    while kept.len() > ALL {
        let others = kept.iter().filter(|s| !of_volume(s));
        let mut last = std::collections::BTreeMap::new();
        for s in others {
            let at = last.entry(s.volume).or_insert(s.at);
            *at = s.at.max(*at);
        }
        let (gone, _) = last.into_iter().min_by_key(|(_, at)| *at)?;
        kept.retain(|s| s.volume != gone);
    }
    Some(kept)
}

/// The sample of the volume of `new` that is missed least: the one whose going
/// leaves the smallest gap for its age. Old ones lie far apart and recent ones
/// close together, and neither the first nor the last goes.
fn most_dispensable(samples: &[Sample], new: Sample) -> Option<usize> {
    let of_volume: Vec<usize> = (0..samples.len())
        .filter(|&i| samples[i].volume == new.volume)
        .collect();
    let gap = |w: &[usize]| {
        let (before, after) = (samples[w[0]].at, samples[w[2]].at);
        (after - before) as f64 / (new.at - before).max(1) as f64
    };
    of_volume
        .windows(3)
        .min_by(|a, b| gap(a).total_cmp(&gap(b)))
        .map(|w| w[1])
}

fn to_json(samples: &[Sample]) -> JsonValue {
    let rows = samples.iter().map(|s| {
        JsonValue::Object(JsonObject::from([
            ("volume", JsonValue::from(format!("{:016x}", s.volume))),
            ("journal", JsonValue::from(format!("{:016x}", s.journal))),
            ("next_usn", JsonValue::Int(s.next_usn)),
            ("at", JsonValue::from(checkpoint_store::iso_ms_utc(s.at))),
        ]))
    });
    JsonValue::Object(JsonObject::from([
        ("schema", JsonValue::Int(1)),
        ("samples", JsonValue::Array(rows.collect())),
    ]))
}

fn from_json(value: &JsonValue) -> Option<Vec<Sample>> {
    let o = value.as_object()?;
    if o.get("schema")?.as_int() != Some(1) {
        return None;
    }
    let Some(JsonValue::Array(rows)) = o.get("samples") else {
        return None;
    };
    let one = |row: &JsonValue| {
        let row = row.as_object()?;
        let hex = |key| u64::from_str_radix(row.get(key)?.as_str()?, 16).ok();
        Some(Sample {
            volume: hex("volume")?,
            journal: hex("journal")?,
            next_usn: row.get("next_usn")?.as_int()?,
            at: checkpoint_format::parse_iso_ms_utc(row.get("at")?.as_str()?)?,
        })
    };
    rows.iter().map(one).collect()
}

/// The samples kept in `store`; none when they cannot be read.
pub(super) fn read(store: &Path) -> Vec<Sample> {
    let read = || {
        let store = PlatformRootedDir::open(store).ok()?;
        let rel = format!("{REGISTRY_DIR}/{FILE}");
        let bytes = store.read_file_bounded(&rel, RECORD_BUDGET).ok()??;
        from_json(&parse_json_bytes(&bytes).ok()?)
    };
    read().unwrap_or_default()
}

/// Write down how far the change journal of the volume `tree` is on is now.
/// Best effort: without it a later `--stale` cannot show how long a tree has
/// been idle, and leaves it alone. Does nothing but on Windows.
pub fn note(registry: &Registry, tree: &Path) {
    #[cfg(windows)]
    {
        let asked = PlatformRootedDir::open(tree).and_then(|root| root.change_journal());
        let Ok((volume, Some(journal))) = asked else {
            return;
        };
        let new = Sample {
            volume,
            journal: journal.id,
            next_usn: journal.next_usn,
            // After the question: what was changed before it has a lower number.
            at: ms(SystemTime::now()),
        };
        add(registry.store(), new);
    }
    #[cfg(not(windows))]
    let _ = (registry, tree);
}

fn add(store: &Path, new: Sample) {
    let Some(samples) = with(&read(store), new) else {
        return;
    };
    let write = || {
        let bytes = checkpoint_format::canonical_bytes(&to_json(&samples)).ok()?;
        let store = PlatformRootedDir::open(store).ok()?;
        let rel = format!("{REGISTRY_DIR}/{FILE}");
        store
            .durable_write(&rel, &bytes, PublishOptions::DURABLE)
            .ok()
    };
    let _ = write();
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;

    fn sample(next_usn: i64, at: i64) -> Sample {
        Sample {
            volume: 7,
            journal: 5,
            next_usn,
            at,
        }
    }

    fn seen(newest: i64) -> Seen<'static> {
        Seen {
            volume: 7,
            journal: Some((5, 1000)),
            newest: Some((newest, "src/a.rs")),
            unnumbered: None,
        }
    }

    fn since(quiet: &Quiet) -> Option<i64> {
        quiet.since.map(ms)
    }

    #[test]
    fn a_tree_is_quiet_since_the_first_sample_above_its_highest_number() {
        let samples = [
            sample(300, 3 * HOUR),
            sample(100, HOUR),
            sample(200, 2 * HOUR),
        ];
        let quiet = judge(&samples, &seen(150), 10 * HOUR);
        assert_eq!(since(&quiet), Some(2 * HOUR));
        let after = quiet.changed_after.unwrap();
        assert_eq!((ms(after.0), &*after.1), (HOUR, "src/a.rs"));
        // The number a sample names is the one the NEXT change got.
        assert_eq!(
            since(&judge(&samples, &seen(199), 10 * HOUR)),
            Some(2 * HOUR)
        );
        assert_eq!(
            since(&judge(&samples, &seen(200), 10 * HOUR)),
            Some(3 * HOUR)
        );
        // Changed after the last one: not known, and said so.
        let quiet = judge(&samples, &seen(300), 10 * HOUR);
        assert_eq!(quiet.since, None);
        assert_eq!(ms(quiet.changed_after.unwrap().0), 3 * HOUR);
        assert!(quiet.why.is_some());
        assert_eq!(judge(&[], &seen(1), HOUR).since, None);
    }

    #[test]
    fn a_sample_that_cannot_be_trusted_proves_nothing() {
        let good = sample(200, HOUR);
        let shown = |s: Sample| judge(&[s], &seen(100), 10 * HOUR).since.is_some();
        assert!(shown(good));
        // Another volume, a journal made anew, one that went back, a clock
        // that was set back, and no number at all.
        assert!(!shown(Sample { volume: 8, ..good }));
        assert!(!shown(Sample { journal: 6, ..good }));
        assert!(!shown(Sample {
            next_usn: 1001,
            ..good
        }));
        assert!(!shown(Sample {
            at: 11 * HOUR,
            ..good
        }));
        assert!(judge(&[sample(0, HOUR)], &seen(-1), 10 * HOUR)
            .since
            .is_none());
    }

    /// The clock steps back, a file is edited, a second sample is taken, and the
    /// clock is put right: the edit was minutes ago, whatever it and the second
    /// sample say.
    #[test]
    fn a_clock_that_was_wrong_for_a_while_makes_nothing_look_old() {
        let edited = 1050;
        let later = 100 * HOUR + HOUR / 10;
        let tree = Seen {
            journal: Some((5, 1200)),
            ..seen(edited)
        };
        let mut samples = with(&[], sample(1000, 100 * HOUR)).unwrap();
        samples = with(&samples, sample(1100, 50 * HOUR)).unwrap();
        assert_eq!(since(&judge(&samples, &tree, later)), Some(100 * HOUR));
        // Nor after any number of others, however they are thinned.
        for n in 0..3 * PER_VOLUME as i64 {
            let next = sample(1101 + n, 50 * HOUR + n * HOUR / 100);
            samples = with(&samples, next).unwrap();
            let tree = Seen {
                journal: Some((5, 5000)),
                ..seen(edited)
            };
            let quiet = judge(&samples, &tree, later);
            assert!(since(&quiet).is_some_and(|at| at >= 100 * HOUR), "{n}");
        }
        assert_eq!(samples.len(), PER_VOLUME);
        // While the clock is still wrong nothing is shown, and it says why.
        let quiet = judge(&samples, &tree, 60 * HOUR);
        assert!(quiet.since.is_none() && quiet.changed_after.is_none());
        assert!(quiet.why.unwrap().contains("the clock was set back"));
    }

    #[test]
    fn of_two_samples_with_one_number_the_later_counts() {
        for samples in [
            [sample(200, HOUR), sample(200, 5 * HOUR)],
            [sample(200, 5 * HOUR), sample(200, HOUR)],
        ] {
            let quiet = judge(&samples, &seen(150), 9 * HOUR);
            assert_eq!(since(&quiet), Some(5 * HOUR));
        }
    }

    #[test]
    fn too_many_volumes_lose_the_one_not_looked_at_for_longest() {
        let of = |volume, n: i64| Sample {
            volume,
            ..sample(n, (volume as i64 * 100 + n) * HOUR)
        };
        let mut samples = Vec::new();
        for volume in [3, 1, 2, 4, 5, 6, 8, 9, 10, 11] {
            samples.extend((1..=PER_VOLUME as i64).map(|n| of(volume, n)));
        }
        assert_eq!(samples.len(), ALL);
        // The one written to now is the oldest of all, and stays.
        let kept = with(&samples, of(1, 101)).unwrap();
        assert_eq!(kept.len(), ALL);
        let new = Sample {
            volume: 12,
            ..sample(1, HOUR)
        };
        let kept = with(&kept, new).unwrap();
        let left: std::collections::BTreeSet<u64> = kept.iter().map(|s| s.volume).collect();
        assert!(!left.contains(&1) && left.contains(&12) && left.len() == 10);
        assert_eq!(kept.len(), ALL - PER_VOLUME + 1);
    }

    #[test]
    fn the_clock_of_an_earlier_sample_is_not_trusted_over_the_journal() {
        // The clock stood wrong, years back, when the second one was taken.
        let samples = [sample(100, 5 * HOUR), sample(200, HOUR)];
        assert_eq!(
            since(&judge(&samples, &seen(150), 9 * HOUR)),
            Some(5 * HOUR)
        );
    }

    #[test]
    fn no_journal_and_no_number_are_not_an_answer() {
        let samples = [sample(200, HOUR)];
        let none = Seen {
            journal: None,
            ..seen(100)
        };
        let quiet = judge(&samples, &none, 2 * HOUR);
        assert!(quiet.since.is_none() && quiet.why.unwrap().contains("no change journal"));
        let some = Seen {
            unnumbered: Some((2, "old.txt")),
            ..seen(100)
        };
        let quiet = judge(&samples, &some, 2 * HOUR);
        assert!(quiet.since.is_none() && quiet.why.unwrap().contains("old.txt"));
        // What changed after a sample did, whatever else is not known.
        let some = Seen {
            unnumbered: Some((2, "old.txt")),
            ..seen(300)
        };
        assert!(judge(&samples, &some, 2 * HOUR).changed_after.is_some());
    }

    #[test]
    fn a_new_sample_takes_the_dead_ones_out() {
        let new = sample(500, 10 * HOUR);
        let dead = [
            Sample {
                journal: 4,
                ..sample(1, HOUR)
            },
            sample(501, HOUR),
        ];
        let other = Sample {
            volume: 8,
            ..dead[0]
        };
        let samples = [dead[0], sample(100, HOUR), dead[1], other];
        let kept = with(&samples, new).unwrap();
        assert_eq!(kept, [sample(100, HOUR), new, other]);
        // One from a later time is no dead one: the clock was set back since,
        // and the new one was taken after it all the same.
        let ahead = [sample(400, 11 * HOUR)];
        let kept_ahead = with(&ahead, new).unwrap();
        assert_eq!(kept_ahead, [ahead[0], sample(500, 11 * HOUR)]);
        // The journal did not move: the earlier one stays, nothing is written.
        let again = sample(500, 12 * HOUR);
        assert_eq!(with(&kept, again), None);
    }

    #[test]
    fn many_samples_are_thinned_and_keep_the_first_and_the_last() {
        let mut samples = Vec::new();
        for hour in 1..=1000 {
            samples = with(&samples, sample(hour, hour * HOUR)).unwrap();
        }
        assert_eq!(samples.len(), PER_VOLUME);
        assert_eq!(samples[0], sample(1, HOUR));
        assert_eq!(samples.last(), Some(&sample(1000, 1000 * HOUR)));
        assert!(samples.windows(2).all(|w| w[0].at < w[1].at));
        // The last day is dense: a run each hour still has what it needs.
        let day = samples.iter().filter(|s| s.at > 976 * HOUR).count();
        assert!(day >= 10, "{day}");
        // And another volume's are not what pays for it.
        let other = Sample {
            volume: 8,
            ..sample(1, HOUR)
        };
        assert_eq!(with(&samples, other).unwrap().len(), PER_VOLUME + 1);
    }

    #[test]
    fn the_file_keeps_them_and_a_damaged_one_counts_as_none() {
        let samples = vec![
            sample(i64::MAX, HOUR),
            Sample {
                volume: u64::MAX,
                journal: 0,
                ..sample(0, 0)
            },
        ];
        assert_eq!(from_json(&to_json(&samples)), Some(samples));
        for bad in [
            r#"{}"#,
            r#"{"schema":2,"samples":[]}"#,
            r#"{"schema":1,"samples":[{}]}"#,
        ] {
            assert_eq!(from_json(&parse_json_bytes(bad.as_bytes()).unwrap()), None);
        }
    }

    #[test]
    fn a_sample_is_written_beside_the_records_and_read_back() {
        let store = std::env::temp_dir().join(format!("ckpt-journal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&store);
        let _cleanup = checkpoint_testdir::TestDir::adopt(store.clone());
        std::fs::create_dir_all(store.join(REGISTRY_DIR)).unwrap();
        assert_eq!(read(&store), []);
        add(&store, sample(10, HOUR));
        add(&store, sample(20, 2 * HOUR));
        assert_eq!(read(&store), [sample(10, HOUR), sample(20, 2 * HOUR)]);
        // The registry does not take it for a record, nor for a damaged one.
        let listing = Registry::open(&store).list().unwrap();
        assert!(listing.records.is_empty() && listing.damaged.is_empty());
        std::fs::write(store.join(REGISTRY_DIR).join(FILE), b"{").unwrap();
        assert_eq!(read(&store), []);
        add(&store, sample(30, 3 * HOUR));
        assert_eq!(read(&store), [sample(30, 3 * HOUR)]);
        std::fs::remove_dir_all(&store).unwrap();
    }
}
