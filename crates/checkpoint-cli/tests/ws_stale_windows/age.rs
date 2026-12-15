//! How long a tree was idle. Every time of a file can be set back on Windows,
//! so the times alone prove nothing, and what is not proven is left alone.

use super::holder::set_all_times;
use super::*;

const DAY: i64 = 24 * 3600;

fn ticks_ago(seconds: i64) -> i64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    116_444_736_000_000_000 + (since.as_secs() as i64 - seconds) * 10_000_000
}

/// Every time of the tree, and of all in it, says `seconds` ago.
fn age_everything(tree: &Path, seconds: i64) {
    let ticks = ticks_ago(seconds);
    for path in everything(tree).keys() {
        set_all_times(&verbatim(&tree.join(path)), ticks);
    }
    set_all_times(tree, ticks);
}

fn samples_file(w: &World) -> PathBuf {
    w.sb.store().join("workspaces/change-journal.json")
}

/// The samples as the file holds them, oldest first.
fn samples(w: &World) -> Vec<JsonValue> {
    let Ok(text) = std::fs::read_to_string(samples_file(w)) else {
        return Vec::new();
    };
    let doc = checkpoint_format::parse_json(&text).unwrap();
    get(&doc, &["samples"]).as_array().unwrap().to_vec()
}

fn set_samples(w: &World, samples: Vec<JsonValue>) {
    let doc = JsonValue::Object(checkpoint_format::JsonObject::from([
        ("schema", JsonValue::Int(1)),
        ("samples", JsonValue::Array(samples)),
    ]));
    let bytes = checkpoint_format::canonical_bytes(&doc).unwrap();
    std::fs::write(samples_file(w), bytes).unwrap();
}

/// A sample with `field` set to `value`.
fn with(sample: &JsonValue, field: &str, value: JsonValue) -> JsonValue {
    let mut sample = sample.as_object().unwrap().clone();
    sample.set(field, value);
    JsonValue::Object(sample)
}

/// `sample` as if it had been taken `seconds` ago. Nothing but the time it
/// names is made up: the numbers are the volume's.
fn taken(sample: &JsonValue, seconds: i64) -> JsonValue {
    let at = (ticks_ago(seconds) - 116_444_736_000_000_000) / 10_000;
    with(
        sample,
        "at",
        JsonValue::from(checkpoint_store::iso_ms_utc(at)),
    )
}

/// A sample taken now, by `ws release`.
fn sample_now(w: &World) -> JsonValue {
    let out = w.sb.ckpt(&["ws", "release", "alpha"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    samples(w).last().expect("a sample").clone()
}

/// A workspace that has not been touched for three days, which the change
/// journal shows since a sample two days ago.
fn idle_world(tag: &str) -> (World, JsonValue) {
    let w = World::new(tag);
    age_everything(&w.tree, 3 * DAY);
    let sample = sample_now(&w);
    set_samples(&w, vec![taken(&sample, 2 * DAY)]);
    (w, sample)
}

fn is_candidate(w: &World, flags: &[&str]) {
    let (out, doc) = stale(&w.sb, &[&["--dry-run"], flags].concat());
    let alpha = row(&doc, "alpha");
    assert_eq!(text(alpha, &["verdict"]), "candidate", "{}", out.stdout);
    assert_eq!(out.code, 0);
}

#[test]
fn a_tree_left_alone_since_a_sample_is_idle_and_is_taken() {
    let (w, _) = idle_world("age-idle");
    is_candidate(&w, &[]);
    let (_, doc) = stale(&w.sb, &["--dry-run"]);
    assert!(int(row(&doc, "alpha"), &["idle_seconds"]) >= 2 * DAY);
    assert!(get(row(&doc, "alpha"), &["quiet_since"]).as_str().is_some());
    // Shown for two days and not for more.
    let row = w.skipped("stale/age-unproven", &["--idle", "60h"]);
    let why = reasons(&row)["stale/age-unproven"].clone();
    // A clock that is set by a server may step while this runs.
    let shown = ["unchanged for 2d 0h only", "unchanged for 1d 23h only"];
    assert!(shown.iter().any(|shown| why.contains(shown)), "{why}");
    let work = everything(&w.tree);
    let (out, doc) = stale(&w.sb, &["--yes", "--grace", "0s"]);
    assert_eq!(result(&doc), "quarantined", "{}", out.stdout);
    w.purges(&work);
}

/// A file that was written and given its old times back is not old: the number
/// the journal gave the change is above a sample's.
#[test]
fn a_file_with_its_times_set_back_reads_as_used() {
    let (w, sample) = idle_world("age-backdated");
    let old = taken(&sample, 2 * DAY);
    set_samples(&w, vec![old.clone(), taken(&sample_now(&w), 3600)]);
    is_candidate(&w, &[]);
    write(&w.tree, "notes/todo.md", "written just now\n");
    age_everything(&w.tree, 3 * DAY);
    // Changed after the sample of an hour ago.
    let row = w.skipped("stale/recent-change", &[]);
    let why = reasons(&row)["stale/recent-change"].clone();
    assert!(why.contains("change journal shows a change"), "{why}");
    assert!(int(&row, &["idle_seconds"]) >= 2 * DAY, "{row:?}");
    // With the old one alone it cannot be told how recent: skipped too.
    set_samples(&w, vec![old]);
    w.skipped("stale/age-unproven", &[]);
}

/// A child that is gone leaves nothing to ask, but its folder changed: by its
/// time, and by its number once that is set back.
#[test]
fn a_deleted_child_moves_the_age() {
    for set_back in [false, true] {
        for (gone, folder) in [("notes/deep/er/more.md", "notes/deep/er"), ("notes", "")] {
            let (w, sample) = idle_world("age-deleted");
            set_samples(
                &w,
                vec![taken(&sample, 2 * DAY), taken(&sample_now(&w), 3600)],
            );
            let path = w.at(gone);
            if path.is_dir() {
                std::fs::remove_dir_all(&path).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
            if set_back {
                let folder = if folder.is_empty() {
                    w.tree.clone()
                } else {
                    w.at(folder)
                };
                set_all_times(&folder, ticks_ago(3 * DAY));
            }
            w.skipped("stale/recent-change", &[]);
        }
    }
}

/// What a sample says counts only for its own volume and its own journal, and
/// only while the journal is not behind it: a journal deleted and made anew
/// has another id, and a volume put back to an earlier state a lower number.
/// (Deleting a real journal would change the machine, so the file is changed
/// instead: the two sides of the comparison are the same.)
#[test]
fn a_sample_of_another_journal_volume_or_time_proves_nothing() {
    let (w, sample) = idle_world("age-journal");
    let good = taken(&sample, 2 * DAY);
    let next = int(&sample, &["next_usn"]);
    for (field, value) in [
        ("journal", JsonValue::from("00000000000000aa")),
        ("volume", JsonValue::from("00000000000000aa")),
        ("next_usn", JsonValue::Int(next + (1 << 40))),
        ("at", JsonValue::from("2999-01-01T00:00:00.000Z")),
    ] {
        set_samples(&w, vec![with(&good, field, value)]);
        let (out, doc) = stale(&w.sb, &["--dry-run"]);
        assert_eq!(out.code, 3, "{field}: {}", out.stdout);
        assert_eq!(codes(row(&doc, "alpha")), ["stale/age-unproven"], "{field}");
    }
    std::fs::write(samples_file(&w), b"not json").unwrap();
    let (_, doc) = stale(&w.sb, &["--dry-run"]);
    assert_eq!(codes(row(&doc, "alpha")), ["stale/age-unproven"]);
    set_samples(&w, vec![good]);
    is_candidate(&w, &[]);
}

/// A volume that keeps no journal, or whose journal is being deleted, or a
/// file that has not changed since the journal was made (the answer is made
/// up; the rest of the run is real).
#[test]
fn without_a_change_journal_the_age_is_not_known() {
    let (w, _) = idle_world("age-no-journal");
    let before = everything(&w.tree);
    let record = w.sb.record(&w.id);
    // The volume's journal, and what it says of a file.
    for (asked, said) in [
        ("usn-journal=1179", "keeps no change journal"),
        ("usn-journal=1178", "keeps no change journal"),
        ("file-usn=1179", "has no number for"),
        // A number like any other, but Windows gives it to what has none.
        ("file-usn=0", "has no number for"),
    ] {
        let env = [
            ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
            ("CHECKPOINT_RS_FORCE_WIN32_ERROR", asked),
        ];
        for run in ["--dry-run", "--yes"] {
            let out = w.sb.ckpt_env(&env, &[&STALE[..], &[run]].concat());
            assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
            let doc = json(&out);
            let why = reasons(row(&doc, "alpha"));
            assert!(why["stale/age-unproven"].contains(said), "{why:?}");
        }
        // Whoever asks for no idle time needs no proof of one.
        let out =
            w.sb.ckpt_env(&env, &[&STALE[..], &["--dry-run", "--idle", "0s"]].concat());
        let doc = json(&out);
        assert_eq!(text(row(&doc, "alpha"), &["verdict"]), "candidate");
    }
    w.untouched(&before);
    assert_eq!(w.sb.record(&w.id), record);
}

/// The samples come from the volume the TREE is on, at `ws new`, `ws release`
/// and every `--stale --yes`; a dry run writes nothing.
#[test]
fn each_run_that_acts_writes_down_how_far_the_journal_is() {
    let w = World::new("age-samples");
    let root = checkpoint_fs::WinRootedDir::open(&w.tree).unwrap();
    let (volume, journal) = root.change_journal().unwrap();
    let journal = journal.expect("the test volume keeps a change journal");
    drop(root);
    let check = |count: usize| {
        let samples = samples(&w);
        assert_eq!(samples.len(), count, "{samples:?}");
        for sample in &samples {
            assert_eq!(text(sample, &["volume"]), format!("{volume:016x}"));
            assert_eq!(text(sample, &["journal"]), format!("{:016x}", journal.id));
        }
        samples.last().map(|last| int(last, &["next_usn"]))
    };
    let made = check(1).unwrap();
    assert!(
        made <= journal.next_usn,
        "`ws new` took one before the edits"
    );

    let (_, doc) = stale(&w.sb, &["--dry-run", "--idle", "1s"]);
    assert_ne!(text(row(&doc, "alpha"), &["verdict"]), "candidate");
    assert_eq!(check(1), Some(made));
    let (_, doc) = stale(&w.sb, &["--yes", "--idle", "1h"]);
    assert!(action(&doc, "alpha").is_none());
    let swept = check(2).unwrap();
    assert!(swept > made);
    write(&w.tree, "notes/todo.md", "more\n");
    assert_eq!(w.sb.ckpt(&["ws", "release", "alpha"]).code, 0);
    assert!(check(3).unwrap() > swept);

    // With no made-up time anywhere: two seconds after the sweep's sample a
    // tree that nobody touches is idle for two seconds.
    std::thread::sleep(Duration::from_millis(2500));
    is_candidate(&w, &["--idle", "2s"]);
}

/// Judged idle, and then used before the move, or between the move and the
/// second look: not taken, though its content is what was saved, and its times
/// are set back.
#[test]
fn a_tree_used_after_it_was_judged_is_not_taken() {
    for seam in [
        "store:lock-held-before-work",
        "ws-reclaim:moved-before-second-look",
    ] {
        let (w, sample) = idle_world("age-since");
        set_samples(
            &w,
            vec![taken(&sample, 2 * DAY), taken(&sample_now(&w), 3600)],
        );
        let before = everything(&w.tree);
        let args = [&STALE[..], &["--yes"]].concat();
        let out = w.paused_command(&args, seam, &[], || {
            let tree = if w.tree.exists() {
                w.tree.clone()
            } else {
                w.trashed()
            };
            let file = tree.join("notes/todo.md");
            let same = std::fs::read(&file).unwrap();
            std::fs::write(&file, same).unwrap();
            age_everything(&tree, 3 * DAY);
        });
        let doc = json(&out);
        let action = action(&doc, "alpha").unwrap_or_else(|| panic!("{seam}: {}", out.stdout));
        assert_eq!(text(action, &["code"]), "ws/stale-changed", "{seam}");
        assert_eq!(w.state(), "ready", "{seam}");
        let now = everything(&w.tree);
        assert_eq!(
            now.keys().collect::<Vec<_>>(),
            before.keys().collect::<Vec<_>>()
        );
        assert!(now.iter().all(|(path, entry)| entry.3 == before[path].3));
    }
}

/// A volume whose journal was deleted while the tree was looked at (the answer
/// is made up): the numbers of that look are no proof.
#[test]
fn a_journal_that_goes_during_the_look_proves_nothing() {
    let (w, _) = idle_world("age-journal-goes");
    let before = everything(&w.tree);
    let env = [
        ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
        ("CHECKPOINT_RS_FORCE_WIN32_ERROR", "usn-journal-last=1179"),
    ];
    for run in ["--dry-run", "--yes"] {
        let out = w.sb.ckpt_env(&env, &[&STALE[..], &[run]].concat());
        assert_eq!(out.code, 3, "{}{}", out.stdout, out.stderr);
        let doc = json(&out);
        let why = reasons(row(&doc, "alpha"));
        assert!(
            why["stale/unreadable"].contains("made anew during the look"),
            "{why:?}"
        );
    }
    w.untouched(&before);
}

/// Work that reaches the tree without a new time in it: a folder moved in with
/// old files, and a file written by its other name, which is elsewhere.
#[test]
fn what_is_moved_in_or_written_from_outside_is_a_change() {
    for moved_in in [true, false] {
        let (w, _) = idle_world("age-from-outside");
        let outside = w.sb.0.join("outside");
        if moved_in {
            write(&outside, "deep/old.txt", "old work\n");
            age_everything(&outside, 3 * DAY);
        } else {
            std::fs::create_dir(&outside).unwrap();
            std::fs::hard_link(w.at("notes/todo.md"), outside.join("twin.txt")).unwrap();
            set_all_times(&w.at("notes/todo.md"), ticks_ago(3 * DAY));
        }
        // The change so far is old: two samples after it.
        let sample = taken(&sample_now(&w), 2 * DAY);
        let later = taken(&sample_now(&w), 3600);
        set_samples(&w, vec![sample, later]);
        is_candidate(&w, &[]);
        if moved_in {
            std::fs::rename(&outside, w.at("notes/moved")).unwrap();
            set_all_times(&w.at("notes"), ticks_ago(3 * DAY));
        } else {
            let twin = outside.join("twin.txt");
            std::fs::write(&twin, "written by its other name\n").unwrap();
            set_all_times(&twin, ticks_ago(3 * DAY));
        }
        w.skipped("stale/recent-change", &[]);
    }
}

/// The samples are for later. When one cannot be written, `ws new` and
/// `ws release` do their work all the same, and no age is made up.
#[test]
fn a_sample_that_cannot_be_written_stops_nothing() {
    let (w, _) = idle_world("age-no-sample");
    std::fs::remove_file(samples_file(&w)).unwrap();
    std::fs::create_dir(samples_file(&w)).unwrap();
    write(&samples_file(&w), "in-the-way.txt", "x");
    let out = w.sb.ckpt(&["ws", "new", "beta", "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let out = w.sb.ckpt(&["ws", "release", "alpha"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    for run in ["--dry-run", "--yes"] {
        let (_, doc) = stale(&w.sb, &[run]);
        assert_eq!(codes(row(&doc, "alpha")), ["stale/age-unproven"]);
    }
    assert!(samples_file(&w).join("in-the-way.txt").exists());
}

/// Between the last look and the move nothing is asked of the top folder; in
/// the trash its write time tells what came to it or went from it then. An
/// ignored file there is in no rescue, so nothing else could.
#[test]
fn what_came_or_went_at_the_top_just_before_the_move_is_seen_after_it() {
    for goes in [true, false] {
        let (w, _) = idle_world("age-top-late");
        // Another build folder than the one that is there.
        write(&w.tree, "build/late.bin", "z");
        std::fs::write(w.at("build.log"), "log\n").unwrap();
        write(&w.tree, ".ckptignore", "build/\nbuild.log\n");
        let ignored = "build/\n.checkpoints/\n.ckptignore\nbuild.log\n";
        write(&w.tree, ".gitignore", ignored);
        age_everything(&w.tree, 3 * DAY);
        let sample = sample_now(&w);
        set_samples(&w, vec![taken(&sample, 2 * DAY)]);
        is_candidate(&w, &[]);
        let args = [&STALE[..], &["--yes"]].concat();
        let seam = "ws-reclaim:intent-recorded-before-rename";
        let out = w.paused_command(&args, seam, &[], || {
            if goes {
                std::fs::remove_file(w.at("build.log")).unwrap();
            } else {
                std::fs::write(w.at("passing.txt"), "here and gone\n").unwrap();
                std::fs::remove_file(w.at("passing.txt")).unwrap();
            }
        });
        let doc = json(&out);
        let action = action(&doc, "alpha").unwrap_or_else(|| panic!("{}", out.stdout));
        assert_eq!(text(action, &["code"]), "ws/stale-changed", "{action:?}");
        assert!(text(action, &["message"]).contains("moved back"));
        assert_eq!(w.state(), "ready");
        assert!(w.at("build/late.bin").exists());
    }
}

/// Right before the move the top folder is asked too.
#[test]
fn a_file_that_came_and_went_at_the_top_is_seen_before_the_move() {
    let (w, _) = idle_world("age-top");
    let before = everything(&w.tree);
    let args = [&STALE[..], &["--yes"]].concat();
    let out = w.paused_command(&args, "store:lock-held-before-work", &[], || {
        write(&w.tree, "passing.txt", "here and gone\n");
        std::fs::remove_file(w.at("passing.txt")).unwrap();
    });
    let doc = json(&out);
    let action = action(&doc, "alpha").unwrap_or_else(|| panic!("{}", out.stdout));
    assert_eq!(text(action, &["code"]), "ws/stale-changed", "{action:?}");
    assert!(text(action, &["message"]).contains("left in place"));
    w.untouched(&before);
}
