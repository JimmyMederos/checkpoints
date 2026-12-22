//! Whether a recycle is expected to pay off: the rule `ws new` follows when
//! no route flag (`--fresh`, `--recycle`, `--recycle-from`) is given.
//!
//! A recycle pays when the build it saves is more than the extra time the
//! switch itself costs: `B_cold − B_inc(D) > T_rec − T_fresh`. The plan
//! knows the switch's inputs (tracked entries N of the new commit, paths D
//! that differ from the tree's commit, carried build-output entries C) and
//! not the build, so:
//!
//! 1. a tree carrying fewer than [`MIN_CARRIED_ENTRIES`] entries of build
//!    output is never recycled (a cost and no benefit);
//! 2. the gap `G = T_rec − T_fresh` is estimated with the coefficients below,
//!    plus the time to save the R bytes that no commit holds;
//! 3. the saving is `S = build_seconds × (1 − D/N)`, `build_seconds` being
//!    `ckpt.buildSeconds` from the project's git configuration, or
//!    [`DEFAULT_BUILD_SECONDS`];
//! 4. recycle when `G < S`; otherwise a fresh tree, and the output says why.
//!
//! The coefficients come from the recycle-speed benchmark, phase 2
//! (REPORT-phase2, section 5, 2026-12-19: the recycle after the speed-up of PR #173,
//! re-fitted on Windows without that PR's dropped survey change), on a
//! 48-thread Linux machine on a shared NVMe (ext4, fsync p50 12–15 ms) and
//! a 16-thread Windows PC on NVMe with Defender on, over this repository
//! (1,422 files) and the Linux kernel (97k files):
//! - Linux: `T_rec ≈ 1.7 s + 0.137 ms × N + 0.4 ms × D + c × C`, c ≈ 2.5 µs
//!   per carried entry (names only), and `T_fresh ≈ 0.5 s + 0.1 ms × N`, so
//!   `G ≈ 1.2 s + 0.037 ms × N + 0.4 ms × D + c × C`: ~1.3 s on this
//!   repository, ~4.8 s on the kernel. The serial barriers add
//!   `~100 × (fsync − 15 ms)`, nothing at the latency the fit was made at,
//!   so that term is left out.
//! - Windows: `T_rec ≈ 2.4 s + 0.5 ms × D + 81 µs × C` and `T_fresh ≈ 2 s`;
//!   no slope in N was measured there (only this repository ran), so none
//!   is assumed. The per-entry cost is a straight line through 4k and 567k
//!   carried entries, the safe side for large trees.
//! - Saving what the previous agent left took 7.1 s for 573 MB and 82 s for
//!   6 GiB of git-ignored data on that Linux machine: 13 ms × R in MiB. It
//!   was not measured on Windows, which takes the same.
//! - macOS was not measured: it takes the Linux numbers (and the automatic
//!   route does not recycle there yet).
//! - The cold build of this repository took 39–47 s (Linux) and 20–50 s
//!   (Windows), an incremental one 1.5–31 s (phase 1): the 20 s default is
//!   the low end of what a warm tree saved there.

use checkpoint_format::{JsonObject, JsonValue};

/// Fewer carried entries than this is no real build output: recycling
/// would save nothing worth its cost. The count, not the size, decides, on
/// every platform: the plan always counts the carried entries, and does
/// not always measure their bytes (on Linux the per-file stat was a real
/// cost of the plan, so it lists the carried output by name only). For
/// scale: `cargo new` and one `cargo build` leave 23 files in `target/`,
/// and a real build output (this repository's `target/`, a `node_modules/`)
/// holds thousands; a stray log, a lock file or a few objects of a C
/// program that builds in a second stay under it.
pub const MIN_CARRIED_ENTRIES: u64 = 16;

/// The build a warm tree saves when nothing changed, in seconds, unless
/// `ckpt.buildSeconds` says otherwise.
pub const DEFAULT_BUILD_SECONDS: u64 = 20;

/// The largest `ckpt.buildSeconds` taken (a day): a typo guard.
pub const MAX_BUILD_SECONDS: u64 = 86_400;

/// The git configuration key that overrides [`DEFAULT_BUILD_SECONDS`].
pub const BUILD_SECONDS_KEY: &str = "ckpt.buildSeconds";

/// The extra time a recycle costs over a fresh tree, per platform, in
/// microseconds so every term is a whole number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Gap {
    base_us: u64,
    per_tracked_us: u64,
    per_changed_us: u64,
    /// Per carried entry, in nanoseconds (2.5 µs does not fit microseconds).
    per_carried_ns: u64,
}

/// `T_rec − T_fresh` = (1.7 s − 0.5 s) + (0.137 − 0.1) ms × N + 0.4 ms × D
/// + 2.5 µs × C.
const LINUX: Gap = Gap {
    base_us: 1_200_000,
    per_tracked_us: 37,
    per_changed_us: 400,
    per_carried_ns: 2_500,
};

/// `T_rec − T_fresh` = (2.4 s − 2 s) + 0.5 ms × D + 81 µs × C.
const WINDOWS: Gap = Gap {
    base_us: 400_000,
    per_tracked_us: 0,
    per_changed_us: 500,
    per_carried_ns: 81_000,
};

const GAP: Gap = if cfg!(windows) { WINDOWS } else { LINUX };

/// To save one MiB that no commit holds and prove it saved, in microseconds.
const PER_RESCUED_MIB_US: u64 = 13_000;

/// How long builds take in this project, as far as the route knows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSeconds {
    pub seconds: u64,
    /// Read from `ckpt.buildSeconds` (else the default).
    pub configured: bool,
    /// A `ckpt.buildSeconds` that is not a whole number of seconds from 0
    /// to [`MAX_BUILD_SECONDS`]: the default is used, and the reason says so.
    pub invalid: Option<String>,
}

impl BuildSeconds {
    /// From the raw value of `ckpt.buildSeconds`, if any.
    pub fn from_config(raw: Option<&str>) -> BuildSeconds {
        let default = BuildSeconds {
            seconds: DEFAULT_BUILD_SECONDS,
            configured: false,
            invalid: None,
        };
        let Some(raw) = raw.map(str::trim) else {
            return default;
        };
        match raw.parse::<u64>() {
            Ok(n) if n <= MAX_BUILD_SECONDS => BuildSeconds {
                seconds: n,
                configured: true,
                invalid: None,
            },
            _ => BuildSeconds {
                invalid: Some(raw.to_string()),
                ..default
            },
        }
    }

    /// `ckpt.buildSeconds` of the project's repository (git's own lookup:
    /// the repository, then the user's and the system's configuration).
    pub fn of_project(project: &std::path::Path) -> BuildSeconds {
        let raw = crate::git::run(project, &["config", "--get", BUILD_SECONDS_KEY])
            .ok()
            .map(|out| String::from_utf8_lossy(&out).into_owned());
        BuildSeconds::from_config(raw.as_deref())
    }
}

/// What the estimate concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// `G < S`: recycle.
    Pays,
    /// Fewer than [`MIN_CARRIED_ENTRIES`] carried entries.
    NoOutput,
    /// `G ≥ S`: a fresh tree is expected to be ready sooner.
    Slower,
}

/// One candidate's estimate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Estimate {
    /// Entries of the new commit (N).
    pub tracked: u64,
    /// Paths that differ from the tree's commit (D); `None` when unknown,
    /// which counts as all of them.
    pub drift: Option<u64>,
    /// Carried build output (entries, and bytes when the plan measured
    /// them: reported, never decided on); `None` before the tree was looked
    /// at, when the gap is a lower bound.
    pub carried: Option<(u64, Option<u64>)>,
    /// Bytes to save first that no commit holds (R); 0 before the tree was
    /// looked at.
    pub rescue_bytes: u64,
    /// `G`, in milliseconds.
    pub gap_ms: u64,
    /// `S`, in milliseconds.
    pub saving_ms: u64,
    pub build: BuildSeconds,
    pub verdict: Verdict,
}

/// The estimate for a tree. With `carried` unknown the gap leaves out the
/// carried and the rescue terms, so `Slower` is already certain and `Pays` is provisional.
pub fn estimate(
    tracked: u64,
    drift: Option<u64>,
    carried: Option<(u64, Option<u64>)>,
    rescue_bytes: u64,
    build: &BuildSeconds,
) -> Estimate {
    estimate_with(GAP, tracked, drift, carried, rescue_bytes, build)
}

fn estimate_with(
    gap: Gap,
    tracked: u64,
    drift: Option<u64>,
    carried: Option<(u64, Option<u64>)>,
    rescue_bytes: u64,
    build: &BuildSeconds,
) -> Estimate {
    let changed = drift.unwrap_or(tracked);
    let entries = carried.map_or(0, |(entries, _)| entries);
    let gap_us = gap
        .base_us
        .saturating_add(gap.per_tracked_us.saturating_mul(tracked))
        .saturating_add(gap.per_changed_us.saturating_mul(changed))
        .saturating_add(gap.per_carried_ns.saturating_mul(entries) / 1_000)
        .saturating_add(rescue_bytes.saturating_mul(PER_RESCUED_MIB_US) >> 20);
    // The unchanged fraction; an empty commit has nothing to build.
    let unchanged = if tracked == 0 {
        0.0
    } else {
        1.0 - (changed.min(tracked) as f64 / tracked as f64)
    };
    let saving_ms = (build.seconds as f64 * 1000.0 * unchanged) as u64;
    let gap_ms = gap_us / 1_000;
    let verdict = if carried.is_some_and(|(entries, _)| entries < MIN_CARRIED_ENTRIES) {
        Verdict::NoOutput
    } else if gap_ms >= saving_ms {
        Verdict::Slower
    } else {
        Verdict::Pays
    };
    Estimate {
        tracked,
        drift,
        carried,
        rescue_bytes,
        gap_ms,
        saving_ms,
        build: build.clone(),
        verdict,
    }
}

/// Seconds with one decimal.
pub fn seconds(ms: u64) -> String {
    format!("{}.{}", ms / 1000, (ms % 1000) / 100)
}

impl Estimate {
    /// The estimate in words, for a `considered` row and the route's reason.
    pub fn describe(&self) -> String {
        let build = match (&self.build.invalid, self.build.configured) {
            (Some(raw), _) => format!(
                "{BUILD_SECONDS_KEY} is {raw:?}, not a whole number of seconds up to \
                 {MAX_BUILD_SECONDS}, so {} s is assumed",
                self.build.seconds
            ),
            (None, true) => format!("{BUILD_SECONDS_KEY} = {}", self.build.seconds),
            (None, false) => format!(
                "{} s by default; {BUILD_SECONDS_KEY} sets it",
                self.build.seconds
            ),
        };
        let changed = match self.drift {
            Some(d) => format!("{d} of {} path(s) differ", self.tracked),
            None => "how many paths differ is unknown, so all count".to_string(),
        };
        let switch = format!(
            "recycling costs {} {} s more than a fresh tree{}",
            if self.carried.is_none() {
                "at least"
            } else {
                "about"
            },
            seconds(self.gap_ms),
            if self.rescue_bytes < 1 << 20 {
                String::new()
            } else {
                let mib = self.rescue_bytes as f64 / f64::from(1 << 20);
                format!(" ({mib:.1} MiB to save first)")
            }
        );
        let saving = format!(
            "a warm build saves about {} s ({build}; {changed})",
            seconds(self.saving_ms)
        );
        match self.verdict {
            Verdict::NoOutput => {
                let n = self.carried.map_or(0, |(n, _)| n);
                format!(
                    "it carries {n} entr{} of build output, fewer than the \
                     {MIN_CARRIED_ENTRIES} worth recycling",
                    if n == 1 { "y" } else { "ies" },
                )
            }
            Verdict::Slower => format!("{switch}, and {saving}: a fresh tree is sooner"),
            Verdict::Pays => format!("{saving}, and {switch}"),
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let int = |n: u64| JsonValue::Int(n.min(i64::MAX as u64) as i64);
        let (files, bytes) = match self.carried {
            Some((f, b)) => (int(f), b.map_or(JsonValue::Null, int)),
            None => (JsonValue::Null, JsonValue::Null),
        };
        JsonValue::Object(JsonObject::from([
            ("tracked", int(self.tracked)),
            ("drift", self.drift.map_or(JsonValue::Null, int)),
            ("carried_files", files),
            ("carried_bytes", bytes),
            (
                "rescue_bytes",
                self.carried
                    .map_or(JsonValue::Null, |_| int(self.rescue_bytes)),
            ),
            ("gap_ms", int(self.gap_ms)),
            ("saving_ms", int(self.saving_ms)),
            ("build_seconds", int(self.build.seconds)),
            (
                "build_seconds_configured",
                JsonValue::Bool(self.build.configured),
            ),
            (
                "verdict",
                JsonValue::from(match self.verdict {
                    Verdict::Pays => "pays",
                    Verdict::NoOutput => "no-output",
                    Verdict::Slower => "slower",
                }),
            ),
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default() -> BuildSeconds {
        BuildSeconds::from_config(None)
    }

    const MIB: u64 = 1 << 20;

    #[test]
    fn this_repository_recycles_on_both_platforms() {
        // 1,422 tracked files, nothing changed, a 30k-entry target/.
        let linux = estimate_with(
            LINUX,
            1422,
            Some(0),
            Some((30_000, Some(900 * MIB))),
            0,
            &default(),
        );
        assert_eq!(linux.verdict, Verdict::Pays, "{linux:?}");
        assert!((1_300..1_400).contains(&linux.gap_ms), "{linux:?}");
        assert_eq!(linux.saving_ms, 20_000);
        let windows = estimate_with(
            WINDOWS,
            1422,
            Some(0),
            Some((30_000, Some(900 * MIB))),
            0,
            &default(),
        );
        assert_eq!(windows.verdict, Verdict::Pays, "{windows:?}");
        assert_eq!(windows.gap_ms, 400 + 2_430);
    }

    #[test]
    fn a_huge_carried_tree_on_windows_does_not() {
        let e = estimate_with(
            WINDOWS,
            1422,
            Some(0),
            Some((567_188, Some(9_000 * MIB))),
            0,
            &default(),
        );
        // ~46 s: a recycle wins only when the build saves more.
        assert_eq!(e.verdict, Verdict::Slower, "{e:?}");
        assert!((46_000..47_000).contains(&e.gap_ms), "{e:?}");
        assert!(
            e.describe().contains("a fresh tree is sooner"),
            "{}",
            e.describe()
        );
    }

    #[test]
    fn the_kernel_recycles_by_default_and_not_when_builds_are_quick() {
        let e = estimate_with(
            LINUX,
            97_000,
            Some(10),
            Some((50_000, Some(500 * MIB))),
            0,
            &default(),
        );
        assert_eq!(e.verdict, Verdict::Pays, "{e:?}");
        assert!((4_800..5_000).contains(&e.gap_ms), "{e:?}");
        let quick = BuildSeconds::from_config(Some("4"));
        let e = estimate_with(
            LINUX,
            97_000,
            Some(10),
            Some((50_000, Some(500 * MIB))),
            0,
            &quick,
        );
        assert_eq!(e.verdict, Verdict::Slower, "{e:?}");
    }

    #[test]
    fn little_or_no_output_is_never_recycled() {
        // The count decides, whatever the bytes are, or when they are not
        // measured (Linux lists the carried output by name only).
        for carried in [(0, Some(0)), (15, Some(900 * MIB)), (3, None)] {
            let e = estimate_with(LINUX, 100, Some(0), Some(carried), 0, &default());
            assert_eq!(e.verdict, Verdict::NoOutput, "{e:?}");
            assert!(
                e.describe().contains("fewer than the 16"),
                "{}",
                e.describe()
            );
        }
        for carried in [(16, Some(10)), (16, None)] {
            let e = estimate_with(LINUX, 100, Some(0), Some(carried), 0, &default());
            assert_eq!(e.verdict, Verdict::Pays, "{e:?}");
        }
        let unmeasured = estimate_with(LINUX, 100, Some(0), Some((40, None)), 0, &default());
        let JsonValue::Object(o) = unmeasured.to_json() else {
            panic!("an object")
        };
        assert_eq!(o.get("carried_files"), Some(&JsonValue::Int(40)));
        assert_eq!(o.get("carried_bytes"), Some(&JsonValue::Null));
    }

    #[test]
    fn drift_shrinks_the_saving_and_grows_the_gap() {
        let e = estimate_with(
            LINUX,
            1000,
            Some(500),
            Some((100, Some(10 * MIB))),
            0,
            &default(),
        );
        assert_eq!(e.saving_ms, 10_000);
        assert_eq!(e.gap_ms, 1_200 + 37 + 200);
        assert_eq!(e.verdict, Verdict::Pays);
        // More paths differ than the commit has: nothing is saved.
        let e = estimate_with(
            LINUX,
            10,
            Some(40),
            Some((100, Some(10 * MIB))),
            0,
            &default(),
        );
        assert_eq!((e.saving_ms, e.verdict), (0, Verdict::Slower));
        // Unknown drift counts as all of it.
        let e = estimate_with(LINUX, 10, None, Some((100, Some(10 * MIB))), 0, &default());
        assert_eq!((e.saving_ms, e.verdict), (0, Verdict::Slower));
        // An empty commit saves nothing.
        let e = estimate_with(
            LINUX,
            0,
            Some(0),
            Some((100, Some(10 * MIB))),
            0,
            &default(),
        );
        assert_eq!(e.verdict, Verdict::Slower);
    }

    #[test]
    fn what_must_be_saved_first_costs_its_time() {
        let with =
            |bytes| estimate_with(LINUX, 1422, Some(0), Some((100, None)), bytes, &default());
        // 573 MB took 7.1 s more, 6 GiB 82 s.
        let e = with(573_000_000);
        assert!((8_000..8_700).contains(&e.gap_ms), "{e:?}");
        assert_eq!(e.verdict, Verdict::Pays);
        assert!(e.describe().contains("(546.5 MiB to save first)"));
        let e = with(6 << 30);
        assert!((80_000..83_000).contains(&e.gap_ms), "{e:?}");
        assert_eq!(e.verdict, Verdict::Slower);
        assert!(!with(4096).describe().contains("to save first"));
        assert_eq!(with(u64::MAX).verdict, Verdict::Slower);
    }

    #[test]
    fn before_the_tree_is_looked_at_the_gap_is_a_lower_bound() {
        let e = estimate_with(LINUX, 1422, Some(0), None, 0, &default());
        assert_eq!(e.verdict, Verdict::Pays, "{e:?}");
        assert!(
            e.describe().contains("costs at least 1.2 s more"),
            "{}",
            e.describe()
        );
    }

    #[test]
    fn the_setting_is_read_strictly() {
        assert_eq!(BuildSeconds::from_config(Some(" 90\n")).seconds, 90);
        assert!(BuildSeconds::from_config(Some("0")).configured);
        for bad in ["-1", "1.5", "abc", "86401", ""] {
            let b = BuildSeconds::from_config(Some(bad));
            assert_eq!(b.seconds, DEFAULT_BUILD_SECONDS, "{bad}");
            assert_eq!(b.invalid.as_deref(), Some(bad.trim()), "{bad}");
        }
        // 0: never worth it.
        let zero = BuildSeconds::from_config(Some("0"));
        let e = estimate_with(LINUX, 1422, Some(0), Some((100, Some(10 * MIB))), 0, &zero);
        assert_eq!(e.verdict, Verdict::Slower);
    }
}
