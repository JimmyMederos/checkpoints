use super::*;

const DEV: u64 = 7;

#[derive(Debug, Clone, PartialEq, Eq)]
enum HookPoint {
    BeforeList(usize),
    BeforeLookup { call: usize, name: String },
    AfterLookup { call: usize, name: String },
}

struct FakeDirState {
    case_insensitive: bool,
    unicode_normalize: bool,
    entries: Vec<(OsString, EntryStamp)>,
    dir_stamp: DirStamp,
    next_inode: u64,
    tick: i64,
}

impl FakeDirState {
    fn new(case_insensitive: bool, unicode_normalize: bool) -> Self {
        let t0 = Timespec { sec: 100, nsec: 0 };
        Self {
            case_insensitive,
            unicode_normalize,
            entries: Vec::new(),
            dir_stamp: DirStamp {
                device: DEV,
                inode: 1,
                mtime: t0,
                ctime: t0,
            },
            next_inode: 10,
            tick: 1,
        }
    }

    fn next_time(&mut self) -> Timespec {
        self.tick += 1;
        Timespec {
            sec: 100,
            nsec: self.tick,
        }
    }

    fn bump_dir(&mut self) -> Timespec {
        let now = self.next_time();
        self.dir_stamp.mtime = now;
        self.dir_stamp.ctime = now;
        now
    }

    fn add_file(&mut self, name: &str) -> u64 {
        let inode = self.next_inode;
        self.next_inode += 1;
        let ctime = self.dir_stamp.ctime;
        self.entries.push((
            OsString::from(name),
            EntryStamp {
                device: DEV,
                inode,
                ctime,
            },
        ));
        inode
    }

    fn hard_link(&mut self, existing: &str, alias: &str) {
        let stamp = self
            .entries
            .iter()
            .find(|(n, _)| n == existing)
            .expect("hard_link target missing")
            .1;
        self.entries.push((OsString::from(alias), stamp));
    }

    fn atomic_replace(&mut self, name: &str) -> u64 {
        let now = self.bump_dir();
        let inode = self.next_inode;
        self.next_inode += 1;
        let slot = self
            .entries
            .iter_mut()
            .find(|(n, _)| n == name)
            .expect("atomic_replace target missing");
        slot.1 = EntryStamp {
            device: DEV,
            inode,
            ctime: now,
        };
        inode
    }

    fn atomic_replace_same_tick(&mut self, name: &str, inode: u64) {
        let slot = self
            .entries
            .iter_mut()
            .find(|(n, _)| n == name)
            .expect("atomic_replace_same_tick target missing");
        slot.1.inode = inode;
    }

    fn unlink(&mut self, name: &str, bump_timestamps: bool) {
        let removed = self
            .entries
            .iter()
            .position(|(n, _)| n == name)
            .map(|idx| self.entries.remove(idx).1);
        if bump_timestamps {
            let now = self.bump_dir();
            if let Some(removed) = removed {
                for (_, stamp) in &mut self.entries {
                    if stamp.same_file(removed) {
                        stamp.ctime = now;
                    }
                }
            }
        }
    }

    fn recreate(&mut self, name: &str, inode: Option<u64>, bump_timestamps: bool) -> u64 {
        let inode = inode.unwrap_or_else(|| {
            let id = self.next_inode;
            self.next_inode += 1;
            id
        });
        let ctime = if bump_timestamps {
            self.bump_dir()
        } else {
            self.dir_stamp.ctime
        };
        self.entries.push((
            OsString::from(name),
            EntryStamp {
                device: DEV,
                inode,
                ctime,
            },
        ));
        inode
    }

    fn rename(&mut self, from: &str, to: &str, bump_file_ctime: bool) {
        let now = self.bump_dir();
        let slot = self
            .entries
            .iter_mut()
            .find(|(n, _)| n == from)
            .expect("rename source missing");
        slot.0 = OsString::from(to);
        if bump_file_ctime {
            slot.1.ctime = now;
        }
    }

    fn lookup_key(&self, name: &str) -> String {
        let normalized: String = if self.unicode_normalize {
            name.nfd()
                .filter(|&ch| !crate::apfs::default_ignorable(ch))
                .nfd()
                .collect()
        } else {
            name.to_string()
        };
        if self.case_insensitive {
            normalized.to_ascii_lowercase()
        } else {
            normalized
        }
    }

    fn resolve(&self, name: &str) -> io::Result<EntryStamp> {
        let wanted = self.lookup_key(name);
        self.entries
            .iter()
            .find(|(stored, _)| {
                stored
                    .to_str()
                    .is_some_and(|s| self.lookup_key(s) == wanted)
            })
            .map(|(_, stamp)| *stamp)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }
}

struct FakeDir<F> {
    state: FakeDirState,
    list_calls: usize,
    lookup_calls: usize,
    hook: F,
}

impl FakeDir<fn(&mut FakeDirState, &HookPoint)> {
    fn quiet(state: FakeDirState) -> Self {
        Self {
            state,
            list_calls: 0,
            lookup_calls: 0,
            hook: |_, _| {},
        }
    }
}

impl<F: FnMut(&mut FakeDirState, &HookPoint)> FakeDir<F> {
    fn with_hook(state: FakeDirState, hook: F) -> Self {
        Self {
            state,
            list_calls: 0,
            lookup_calls: 0,
            hook,
        }
    }
}

impl<F: FnMut(&mut FakeDirState, &HookPoint)> CaseProbeOps for FakeDir<F> {
    fn dir_stamp(&mut self) -> io::Result<DirStamp> {
        Ok(self.state.dir_stamp)
    }

    fn list_entries(&mut self) -> io::Result<Vec<OsString>> {
        self.list_calls += 1;
        let point = HookPoint::BeforeList(self.list_calls);
        (self.hook)(&mut self.state, &point);
        Ok(self.state.entries.iter().map(|(n, _)| n.clone()).collect())
    }

    fn lookup(&mut self, name: &str) -> io::Result<EntryStamp> {
        self.lookup_calls += 1;
        let before = HookPoint::BeforeLookup {
            call: self.lookup_calls,
            name: name.to_string(),
        };
        (self.hook)(&mut self.state, &before);
        let result = self.state.resolve(name);
        let after = HookPoint::AfterLookup {
            call: self.lookup_calls,
            name: name.to_string(),
        };
        (self.hook)(&mut self.state, &after);
        result
    }
}

#[test]
fn quiet_probe_distinguishes_folding_exact_and_hard_link_directories() {
    let mut folding = FakeDirState::new(true, false);
    folding.add_file("Readme.txt");
    assert_eq!(probe_case(&mut FakeDir::quiet(folding)), Some(true));

    let mut exact = FakeDirState::new(false, false);
    exact.add_file("Readme.txt");
    assert_eq!(probe_case(&mut FakeDir::quiet(exact)), Some(false));

    let mut distinct_pair = FakeDirState::new(false, false);
    distinct_pair.add_file("Readme.txt");
    distinct_pair.add_file("rEADME.TXT");
    assert_eq!(probe_case(&mut FakeDir::quiet(distinct_pair)), Some(false));

    let mut hard_links_only = FakeDirState::new(false, false);
    hard_links_only.add_file("alpha");
    hard_links_only.hard_link("alpha", "ALPHA");
    assert_eq!(probe_case(&mut FakeDir::quiet(hard_links_only)), None);

    let mut hard_links_plus_quiet = FakeDirState::new(false, false);
    hard_links_plus_quiet.add_file("alpha");
    hard_links_plus_quiet.hard_link("alpha", "ALPHA");
    hard_links_plus_quiet.add_file("beta");
    assert_eq!(
        probe_case(&mut FakeDir::quiet(hard_links_plus_quiet)),
        Some(false)
    );

    let mut digits = FakeDirState::new(false, false);
    digits.add_file("123");
    digits.add_file("4-5_6");
    assert_eq!(probe_case(&mut FakeDir::quiet(digits)), None);

    let empty = FakeDirState::new(true, false);
    assert_eq!(probe_case(&mut FakeDir::quiet(empty)), None);
}

/// Scenario 1(a): an atomic `rename(tmp, alpha)` lands between lookups on
/// a case-insensitive volume. The probe must never return `Some(false)`.
#[test]
fn case_insensitive_atomic_rename_between_lookups_does_not_return_exact() {
    // Replacement lands immediately after the flipped lookup.
    let mut state = FakeDirState::new(true, false);
    state.add_file("alpha");
    let mut replaced = false;
    let mut dir = FakeDir::with_hook(state, |dir, point| {
        if !replaced && matches!(point, HookPoint::AfterLookup { name, .. } if name == "ALPHA") {
            replaced = true;
            dir.atomic_replace("alpha");
        }
    });
    assert_eq!(probe_case(&mut dir), None);

    // Replacement lands immediately before the flipped lookup.
    let mut state = FakeDirState::new(true, false);
    state.add_file("alpha");
    let mut replaced = false;
    let mut dir = FakeDir::with_hook(state, |dir, point| {
        if !replaced && matches!(point, HookPoint::BeforeLookup { name, .. } if name == "ALPHA") {
            replaced = true;
            dir.atomic_replace("alpha");
        }
    });
    assert_eq!(probe_case(&mut dir), None);

    // Same-tick ABA replacement around the flipped lookup (no timestamp tick).
    let mut state = FakeDirState::new(true, false);
    let original_inode = state.add_file("alpha");
    let mut phase = 0;
    let mut dir = FakeDir::with_hook(state, |dir, point| match (phase, point) {
        (0, HookPoint::BeforeLookup { name, .. }) if name == "ALPHA" => {
            phase = 1;
            dir.atomic_replace_same_tick("alpha", original_inode + 99);
        }
        (1, HookPoint::AfterLookup { name, .. }) if name == "ALPHA" => {
            phase = 2;
            dir.atomic_replace_same_tick("alpha", original_inode);
        }
        _ => {}
    });
    assert_eq!(probe_case(&mut dir), None);

    // With a second quiet candidate, the inconsistency skips `alpha` and
    // probes `beta`.
    let mut state = FakeDirState::new(true, false);
    state.add_file("alpha");
    state.add_file("beta");
    let mut replaced = false;
    let mut dir = FakeDir::with_hook(state, |dir, point| {
        if !replaced && matches!(point, HookPoint::AfterLookup { name, .. } if name == "ALPHA") {
            replaced = true;
            dir.atomic_replace("alpha");
        }
    });
    assert_eq!(probe_case(&mut dir), Some(true));
}

/// Scenario 1(b): on a case-insensitive volume, `alpha` is unlinked before
/// the flipped lookup and recreated before the follow-up original lookup.
#[test]
fn case_insensitive_remove_and_recreate_around_flipped_lookup_does_not_return_exact() {
    // Fresh inode on recreate.
    let mut state = FakeDirState::new(true, false);
    state.add_file("alpha");
    let mut phase = 0;
    let mut dir = FakeDir::with_hook(state, |dir, point| match (phase, point) {
        (0, HookPoint::BeforeLookup { name, .. }) if name == "ALPHA" => {
            phase = 1;
            dir.unlink("alpha", true);
        }
        (1, HookPoint::AfterLookup { name, .. }) if name == "ALPHA" => {
            phase = 2;
            dir.recreate("alpha", None, true);
        }
        _ => {}
    });
    assert_eq!(probe_case(&mut dir), None);

    // Recycled inode even without a timestamp advance.
    let mut state = FakeDirState::new(true, false);
    let original_inode = state.add_file("alpha");
    let mut phase = 0;
    let mut dir = FakeDir::with_hook(state, |dir, point| match (phase, point) {
        (0, HookPoint::BeforeLookup { name, .. }) if name == "ALPHA" => {
            phase = 1;
            dir.unlink("alpha", false);
        }
        (1, HookPoint::AfterLookup { name, .. }) if name == "ALPHA" => {
            phase = 2;
            dir.recreate("alpha", Some(original_inode), false);
        }
        _ => {}
    });
    assert_eq!(probe_case(&mut dir), None);

    // Falls through to the next quiet candidate.
    let mut state = FakeDirState::new(true, false);
    state.add_file("alpha");
    state.add_file("beta");
    let mut phase = 0;
    let mut dir = FakeDir::with_hook(state, |dir, point| match (phase, point) {
        (0, HookPoint::BeforeLookup { name, .. }) if name == "ALPHA" => {
            phase = 1;
            dir.unlink("alpha", true);
        }
        (1, HookPoint::AfterLookup { name, .. }) if name == "ALPHA" => {
            phase = 2;
            dir.recreate("alpha", None, true);
        }
        _ => {}
    });
    assert_eq!(probe_case(&mut dir), Some(true));
}

/// Scenario 1(c): on a case-sensitive directory with hard links `alpha`
/// and `ALPHA`, `ALPHA` is unlinked or renamed before the follow-up listing.
#[test]
fn case_sensitive_hard_link_unlinked_before_second_listing_does_not_return_folding() {
    // Unlinked before the second listing, even without timestamp ticks.
    let mut state = FakeDirState::new(false, false);
    state.add_file("alpha");
    state.hard_link("alpha", "ALPHA");
    let mut unlinked = false;
    let mut dir = FakeDir::with_hook(state, |dir, point| {
        if !unlinked && matches!(point, HookPoint::BeforeList(2)) {
            unlinked = true;
            dir.unlink("ALPHA", false);
        }
    });
    assert_eq!(probe_case(&mut dir), None);

    // Renamed away before the second listing.
    let mut state = FakeDirState::new(false, false);
    state.add_file("alpha");
    state.hard_link("alpha", "ALPHA");
    let mut renamed = false;
    let mut dir = FakeDir::with_hook(state, |dir, point| {
        if !renamed && matches!(point, HookPoint::BeforeList(2)) {
            renamed = true;
            dir.rename("ALPHA", "moved", false);
        }
    });
    assert_eq!(probe_case(&mut dir), None);

    // Falls through to the next quiet candidate.
    let mut state = FakeDirState::new(false, false);
    state.add_file("alpha");
    state.hard_link("alpha", "ALPHA");
    state.add_file("beta");
    let mut unlinked = false;
    let mut dir = FakeDir::with_hook(state, |dir, point| {
        if !unlinked && matches!(point, HookPoint::BeforeList(2)) {
            unlinked = true;
            dir.unlink("ALPHA", true);
        }
    });
    assert_eq!(probe_case(&mut dir), Some(false));
}

/// Scenario 1(d): on a case-sensitive directory, `alpha` is renamed to
/// `ALPHA` and back between lookups.
#[test]
fn case_sensitive_rename_to_flipped_and_back_between_lookups_does_not_return_folding() {
    // Rename before the first lookup and back right after the flipped lookup.
    let mut state = FakeDirState::new(false, false);
    state.add_file("alpha");
    let mut phase = 0;
    let mut dir = FakeDir::with_hook(state, |dir, point| match (phase, point) {
        (0, HookPoint::BeforeLookup { call: 1, .. }) => {
            phase = 1;
            dir.rename("alpha", "ALPHA", true);
        }
        (1, HookPoint::AfterLookup { name, .. }) if name == "ALPHA" => {
            phase = 2;
            dir.rename("ALPHA", "alpha", true);
        }
        _ => {}
    });
    assert_eq!(probe_case(&mut dir), None);

    // Rename sandwiched strictly between `before("alpha")`, `lookup("ALPHA")`,
    // and `after("alpha")`, even when only the directory stamp advances.
    let mut state = FakeDirState::new(false, false);
    state.add_file("alpha");
    let mut phase = 0;
    let mut dir = FakeDir::with_hook(state, |dir, point| match (phase, point) {
        (0, HookPoint::BeforeLookup { name, .. }) if name == "ALPHA" => {
            phase = 1;
            dir.rename("alpha", "ALPHA", false);
        }
        (1, HookPoint::AfterLookup { name, .. }) if name == "ALPHA" => {
            phase = 2;
            dir.rename("ALPHA", "alpha", false);
        }
        _ => {}
    });
    assert_eq!(probe_case(&mut dir), None);

    // Same sandwiched rename with a second quiet candidate falls through to `beta`.
    let mut state = FakeDirState::new(false, false);
    state.add_file("alpha");
    state.add_file("beta");
    let mut phase = 0;
    let mut dir = FakeDir::with_hook(state, |dir, point| match (phase, point) {
        (0, HookPoint::BeforeLookup { name, .. }) if name == "ALPHA" => {
            phase = 1;
            dir.rename("alpha", "ALPHA", false);
        }
        (1, HookPoint::AfterLookup { name, .. }) if name == "ALPHA" => {
            phase = 2;
            dir.rename("ALPHA", "alpha", false);
        }
        _ => {}
    });
    assert_eq!(probe_case(&mut dir), Some(false));
}

/// Scenario 2: Unicode-normalising and ignorable-stripping case-sensitive
/// volumes (case-sensitive APFS, ZFS `normalization=`).
#[test]
fn unicode_normalizing_case_sensitive_hard_links_do_not_return_folding() {
    // Hard links `"café"` (NFC) and `"CAFe\u{301}"` (NFD of ASCII-flipped `"CAFé"`),
    // and `"cafÉ"` (NFC) with `"CAFE\u{301}"` (NFD of ASCII-flipped `"CAFÉ"`), to one inode.
    // On the old probe, the flipped NFC lookup hits the NFD hard link (same inode),
    // the byte-exact listing check misses, and the probe wrongly returns `Some(true)`.
    let mut nfc_nfd = FakeDirState::new(false, true);
    nfc_nfd.add_file("caf\u{00E9}");
    nfc_nfd.hard_link("caf\u{00E9}", "CAFe\u{0301}");
    assert_eq!(probe_case(&mut FakeDir::quiet(nfc_nfd)), None);

    let mut upper_nfc_nfd = FakeDirState::new(false, true);
    upper_nfc_nfd.add_file("caf\u{00C9}");
    upper_nfc_nfd.hard_link("caf\u{00C9}", "CAFE\u{0301}");
    assert_eq!(probe_case(&mut FakeDir::quiet(upper_nfc_nfd)), None);

    // Pure-ASCII `"alpha"` hard-linked to `"ALPHA\u{200B}"` (ignorable U+200B).
    let mut ignorable = FakeDirState::new(false, true);
    ignorable.add_file("alpha");
    ignorable.hard_link("alpha", "ALPHA\u{200B}");
    assert_eq!(probe_case(&mut FakeDir::quiet(ignorable)), None);

    // Pure-ASCII `"k"` hard-linked to U+212A KELVIN SIGN (NFD = `K`).
    let mut kelvin = FakeDirState::new(false, true);
    kelvin.add_file("k");
    kelvin.hard_link("k", "\u{212A}");
    assert_eq!(probe_case(&mut FakeDir::quiet(kelvin)), None);

    // A directory with only non-ASCII names answers `None` even when quiet.
    let mut non_ascii_only = FakeDirState::new(false, true);
    non_ascii_only.add_file("caf\u{00E9}");
    assert_eq!(probe_case(&mut FakeDir::quiet(non_ascii_only)), None);

    // A quiet pure-ASCII candidate alongside the Unicode hard links still proves exact.
    let mut mixed = FakeDirState::new(false, true);
    mixed.add_file("caf\u{00E9}");
    mixed.hard_link("caf\u{00E9}", "CAFe\u{0301}");
    mixed.add_file("plain.txt");
    assert_eq!(probe_case(&mut FakeDir::quiet(mixed)), Some(false));
}

#[test]
fn macos_name_semantics_prefers_pathconf_before_probing() {
    use crate::backend::NameSemantics;

    assert_eq!(parse_pathconf_case_sensitive(1), Some(true));
    assert_eq!(parse_pathconf_case_sensitive(0), Some(false));
    assert_eq!(parse_pathconf_case_sensitive(-1), None);
    assert_eq!(parse_pathconf_case_sensitive(2), None);

    let insensitive = NameSemantics {
        case_insensitive: true,
        ..NameSemantics::default()
    };
    let may_fold = NameSemantics {
        may_fold_case: true,
        ..NameSemantics::default()
    };

    assert_eq!(
        macos_case_semantics(Some(true), || panic!("probe must not run")),
        NameSemantics::default()
    );
    assert_eq!(
        macos_case_semantics(Some(false), || panic!("probe must not run")),
        insensitive
    );
    assert_eq!(
        macos_case_semantics(None, || Some(false)),
        NameSemantics::default()
    );
    assert_eq!(macos_case_semantics(None, || Some(true)), insensitive);
    assert_eq!(macos_case_semantics(None, || None), may_fold);
}

#[cfg(target_os = "linux")]
fn dir(tag: &str) -> checkpoint_testdir::TestDir {
    let path = std::env::temp_dir().join(format!("ckpt-probe-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    checkpoint_testdir::TestDir::adopt(path)
}

/// W24, third review: the probe answered "exact" when it had nothing to
/// ask (an empty directory, names without an ASCII letter), so an empty
/// xfs ascii-ci or zfs-insensitive root read as exact. Nothing
/// conclusive is now `None`, which folds the boundaries on those types.
#[cfg(target_os = "linux")]
#[test]
fn the_case_probe_never_answers_exact_without_evidence() {
    let probe = |path: &std::path::Path| StdDir::open_root(path).unwrap().case_probe();
    let empty = dir("empty");
    assert_eq!(probe(&empty), None, "an empty directory proves nothing");

    let digits = dir("digits");
    std::fs::write(digits.join("123"), b"x").unwrap();
    std::fs::write(digits.join("4-5_6"), b"x").unwrap();
    assert_eq!(
        probe(&digits),
        None,
        "names without a cased letter prove nothing"
    );

    let non_ascii = dir("non-ascii");
    std::fs::write(non_ascii.join("caf\u{00E9}"), b"x").unwrap();
    assert_eq!(probe(&non_ascii), None, "non-ASCII names are not probed");

    // On this case-sensitive temp filesystem, evidence says exact.
    let lettered = dir("lettered");
    std::fs::write(lettered.join("Readme.txt"), b"x").unwrap();
    assert_eq!(probe(&lettered), Some(false));
    // Both spellings present as two files: still exact.
    std::fs::write(lettered.join("rEADME.TXT"), b"y").unwrap();
    assert_eq!(probe(&lettered), Some(false));

    for path in [empty, digits, non_ascii, lettered] {
        let _ = std::fs::remove_dir_all(&path);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn hard_links_are_not_case_folding_when_the_flag_query_fails() {
    use crate::backend::NameSemantics;
    use rustix::io::Errno;

    let path = dir("hard-linked-case-pair");
    std::fs::write(path.join("alpha"), b"shared inode").unwrap();
    std::fs::hard_link(path.join("alpha"), path.join("ALPHA")).unwrap();
    let dir = StdDir::open_root(&path).unwrap();
    let semantics = NameSemantics::for_linux_directory(Err(Errno::IO), false, || dir.case_probe());
    std::fs::remove_dir_all(&path).unwrap();

    assert!(!semantics.case_insensitive, "{semantics:?}");
    assert!(semantics.may_fold_case, "{semantics:?}");
}
