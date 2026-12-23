//! `ckpt gc` lets go of the saves of a removed worktree some time after that
//! (`retention.removed_worktree_days`), and of nothing else.

use super::*;

const DAY: i64 = 86_400_000;

impl World {
    fn removed_at(&self, id: &str) -> i64 {
        let record = fs::read_to_string(self.record_file(id)).unwrap();
        let record = checkpoint_format::parse_json(&record).unwrap();
        checkpoint_format::parse_iso_ms_utc(text(&record, &["worktree", "removed_at"])).unwrap()
    }

    fn gc_command(&self, id: &str, days: i64, args: &[&str]) -> Command {
        let now = (self.removed_at(id) + days * DAY + DAY / 2).to_string();
        let mut command = self.0.command(&[&["gc"], args].concat());
        command.current_dir(self.app());
        command.env("CHECKPOINT_RS_NOW_MS", now);
        command
    }

    /// `gc` on the day `days` after the worktree `id` was removed.
    fn gc_env(&self, id: &str, days: i64, args: &[&str], env: &[(&str, &str)]) -> Out {
        let mut command = self.gc_command(id, days, args);
        let output = command.envs(env.iter().copied()).output().unwrap();
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// The paths of the worktrees that such a `gc` names.
    fn gc(&self, id: &str, days: i64, args: &[&str]) -> Vec<String> {
        let out = self.gc_env(id, days, &[args, &["--json"]].concat(), &[]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let doc = json(&out);
        let gone = get(&doc, &["removed_worktrees"]).as_array().unwrap().iter();
        gone.map(|gone| text(gone, &["workspace", "path"]).to_string())
            .collect()
    }

    /// A `gc --yes` on day 91 that has come to the pause point `at`, and what lets it
    /// go on: that returns whether it ended well, and what it said.
    fn gc_paused(&self, id: &str, at: &str) -> impl FnOnce() -> (bool, String) {
        let signal = self.at(&format!("signal-{}", at.replace(':', "-")));
        let args = ["--yes", "--json", "--lock-timeout", "1"];
        let mut gc = self.gc_command(id, 91, &args);
        gc.env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1");
        gc.env("CHECKPOINT_PAUSE_AT", at);
        gc.env("CHECKPOINT_PAUSE_SIGNAL", &signal);
        gc.env("CHECKPOINT_PAUSE_RELEASE", signal.with_extension("go"));
        gc.stdout(std::process::Stdio::piped());
        gc.stderr(std::process::Stdio::piped());
        let child = gc.spawn().unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(25);
        while !signal.exists() {
            assert!(std::time::Instant::now() < until, "{at}");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        move || {
            fs::write(signal.with_extension("go"), "").unwrap();
            let out = child.wait_with_output().unwrap();
            (out.status.success(), String::from_utf8(out.stdout).unwrap())
        }
    }

    fn has_head(&self, name: &str) -> bool {
        self.store()
            .join("heads")
            .join(format!("{name}.json"))
            .exists()
    }

    /// Change the file `file` of the store with `change`, and see that neither a
    /// preview nor a `gc` long after lets go of anything of `id`.
    fn keeps_with(&self, id: &str, file: &Path, change: &dyn Fn(&str) -> String) {
        let was = fs::read_to_string(file).unwrap();
        let now = change(&was);
        assert_ne!(was, now);
        let long_after = [("CHECKPOINT_RS_NOW_MS", "4102444800000")];
        fs::write(file, &now).unwrap();
        for args in [&["gc", "--json"][..], &["gc", "--yes", "--json"]] {
            let mut gc = self.0.command(args);
            let out = gc.current_dir(self.app()).envs(long_after).output();
            let out = String::from_utf8(out.unwrap().stdout).unwrap();
            assert!(out.contains("\"removed_worktrees\": []"), "{now}\n{out}");
            assert!(self.has_head(id) && self.record_file(id).exists(), "{now}");
        }
        fs::write(file, was).unwrap();
    }

    fn can_bring_back(&self, what: &str) -> bool {
        let into = self.at(&format!("again-{what}"));
        let out = self.ckpt(&["materialize", what, into.to_str().unwrap()]);
        out.code == 0 && into.join(".env").exists()
    }
}

/// A change of the file's text `from` to `to`.
fn put<'a>(from: &'a str, to: &'a str) -> impl Fn(&str) -> String + 'a {
    move |text| text.replacen(from, to, 1)
}

/// A change of the text value of `key` to `to`, which is JSON.
fn set<'a>(key: &'a str, to: &'a str) -> impl Fn(&str) -> String + 'a {
    move |text| {
        let start = text.find(&format!("\"{key}\":")).unwrap() + key.len() + 3;
        let end = start + 1 + text[start + 1..].find([',', '}']).unwrap();
        format!("{}{to}{}", &text[..start], &text[end..])
    }
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    let cp = Command::new("cp").arg("-a").args([from, to]).status();
    assert!(cp.unwrap().success());
}

/// A project of which the worktree `one` was saved and removed, and its id.
fn removed(tag: &str) -> (World, String) {
    let world = World::new(tag);
    let one = id(&world.set_up(), "one");
    world.remove("one");
    world.run(0);
    (world, one)
}

/// Another head with saves of the worktree `one`.
fn second_head(world: &World, one: &str) -> String {
    let auto = format!("{one}-auto");
    let heads = world.store().join("heads");
    let own = fs::read_to_string(heads.join(format!("{one}.json"))).unwrap();
    let (from, to) = (
        format!("\"name\":\"{one}\""),
        format!("\"name\":\"{auto}\""),
    );
    fs::write(heads.join(format!("{auto}.json")), put(&from, &to)(&own)).unwrap();
    auto
}

fn tip(world: &World, head: &str) -> String {
    let file = world.store().join("heads").join(format!("{head}.json"));
    let head = checkpoint_format::parse_json(&fs::read_to_string(file).unwrap()).unwrap();
    // 0.1.1 closes a head with this after 30 days.
    assert!(head.as_object().unwrap().get("rescue").is_none());
    text(&head, &["checkpoint_id"]).to_string()
}

#[test]
fn the_saves_of_a_removed_worktree_go_after_ninety_days_and_not_before() {
    let world = World::new("ninety");
    git(&world.at("one"), &["switch", "-q", "-c", "feat/x"]);
    let one = id(&world.set_up(), "one");
    world.remove("one");
    // Apps use the same name again.
    world.add("one");
    let two = id(&world.run(0), "one");
    assert_ne!(one, two);
    // Another head with saves of it.
    let auto = second_head(&world, &one);
    let saved = tip(&world, &one);
    // The undo history keeps what the last ten commands made, whatever their age.
    for n in 0..11 {
        fs::write(world.app().join("a.txt"), n.to_string()).unwrap();
        assert_eq!(world.ckpt(&["save"]).code, 0);
    }

    assert!(world.gc(&one, 89, &["--yes"]).is_empty());
    assert!(world.has_head(&one) && world.has_head(&auto));
    let path = world.at("one").to_str().unwrap().to_string();
    assert_eq!(world.gc(&one, 91, &["--dry-run"]), [path.as_str()]);
    let said = world.gc_env(&one, 91, &[], &[]).stdout;
    for part in [
        &path,
        "(branch feat/x)",
        "removed 20",
        "last saved 20",
        "--keep-removed",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert!(said.contains(&format!("`ckpt fork {saved}")), "{said}");
    assert!(world.can_bring_back(&one) && world.record_file(&one).exists());

    let done = world.gc_env(&one, 91, &["--yes"], &[]);
    assert_eq!(done.code, 0, "{}{}", done.stdout, done.stderr);
    assert!(done.stdout.contains(&path), "{}", done.stdout);
    assert!(!world.has_head(&one) && !world.has_head(&auto));
    assert!(!world.can_bring_back(&saved));
    assert!(!world.record_file(&one).exists());
    let status = world.status(0);
    assert!(get(&status, &["removed"]).as_array().unwrap().is_empty());
    assert_eq!(id(&status, "one"), two);
    assert!(world.can_bring_back(&two) && world.can_bring_back("main"));
    assert_eq!(world.ckpt(&["verify"]).code, 0);
}

#[test]
fn how_long_they_are_kept_can_be_set() {
    let (world, one) = removed("setting");
    let days = |doc: &JsonValue| get(doc, &["keep_removed_days"]).as_int();
    assert_eq!(days(&world.status(0)), Some(90));
    for bad in ["0", "-1", "36501", "soon", ""] {
        let out = world.ckpt(&["protect", "--keep-removed", bad]);
        assert_ne!(out.code, 0, "{bad}: {}", out.stdout);
    }
    let config = world.store().join("store.json");
    let before = fs::read_to_string(&config).unwrap();
    assert!(!before.contains("retention"));
    assert_eq!(
        days(&world.doc(&["protect", "--keep-removed", "never"], 0)),
        None
    );
    assert_eq!(days(&world.status(0)), None);
    assert!(world.gc(&one, 9999, &["--yes"]).is_empty());
    assert_eq!(
        days(&world.doc(&["protect", "--keep-removed", "7"], 0)),
        Some(7)
    );
    assert!(world.gc(&one, 6, &["--yes"]).is_empty());
    assert!(world.has_head(&one));
    assert_eq!(world.gc(&one, 8, &["--yes"]).len(), 1);
    assert!(!world.has_head(&one));
}

/// Adopted, and an unfinished reclaim by ckpt 0.1.1 left its stamp: those are no
/// saves of 30 days.
#[test]
fn a_stamp_does_not_make_the_time_of_a_removed_worktree_shorter() {
    let (world, one) = removed("stamped");
    let head = world.store().join("heads").join(format!("{one}.json"));
    let text = fs::read_to_string(&head).unwrap();
    let stamp = r#"{"rescue":true,"reclaimed_at":"2026-01-01T00:00:00.000Z","#;
    fs::write(&head, text.replacen('{', stamp, 1)).unwrap();
    assert!(world.gc(&one, 0, &["--yes"]).is_empty());
    assert!(world.gc(&one, 89, &["--yes"]).is_empty());
    assert!(world.has_head(&one));
    assert_eq!(world.gc(&one, 91, &["--dry-run"]).len(), 1);
    assert_eq!(world.gc(&one, 91, &["--yes"]).len(), 1);
    assert!(!world.has_head(&one) && !world.record_file(&one).exists());
}

/// From a backup, or with the disk that it is on.
#[test]
fn a_worktree_that_came_back_goes_on_and_never_expires() {
    let world = World::new("came-back");
    // With a marker too, which agrees when it is back.
    let adopt = |world: &World| {
        let out = world.ckpt(&["ws", "adopt", world.at("one").to_str().unwrap()]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    };
    world.set_up();
    adopt(&world);
    let one = id(&world.run(0), "one");
    let (tree, git_dir) = (world.at("one"), git_dir(&world.at("one")));
    let kept = [world.at("kept-tree"), world.at("kept-git")];
    copy(&tree, &kept[0]);
    copy(&git_dir, &kept[1]);
    world.remove("one");
    world.run(0);
    // First its folder alone, then Git knows it again too.
    copy(&kept[0], &tree);
    assert!(world.gc(&one, 91, &["--yes"]).is_empty());
    copy(&kept[1], &git_dir);
    let removed_at = world.removed_at(&one);
    assert!(world.gc(&one, 91, &["--yes"]).is_empty());
    assert_eq!(id(&world.run(0), "one"), one);
    let record = fs::read_to_string(world.record_file(&one)).unwrap();
    assert!(record.contains("\"removed_at\":null") && record.contains("\"state\":\"ready\""));
    assert!(get(&world.status(0), &["removed"])
        .as_array()
        .unwrap()
        .is_empty());
    let now = (removed_at + 91 * DAY).to_string();
    let mut gc = world.0.command(&["gc", "--yes"]);
    gc.current_dir(world.app()).env("CHECKPOINT_RS_NOW_MS", now);
    assert!(gc.status().unwrap().success());
    assert!(world.has_head(&one) && world.can_bring_back(&one));
}

/// While `gc` reads the whole store, after it has asked.
#[test]
fn a_worktree_that_comes_back_during_a_gc_keeps_them() {
    let world = World::new("back-in-gc");
    let one = id(&world.set_up(), "one");
    let tree = world.at("one");
    let kept = world.at("kept");
    copy(&tree, &kept);
    world.remove("one");
    // Of this one everything still holds.
    world.add("two");
    let two = id(&world.run(0), "two");
    world.remove("two");
    world.run(0);
    let go_on = world.gc_paused(&two, "gc:marked-before-plan");
    assert!(world.has_head(&one) && world.has_head(&two));
    copy(&kept, &tree);
    let (ok, said) = go_on();
    let doc = checkpoint_format::parse_json(&said).unwrap();
    let gone = get(&doc, &["removed_worktrees"]).as_array().unwrap();
    assert!(ok && gone.len() == 1, "{said}");
    assert_eq!(text(&gone[0], &["workspace", "workspace_id"]), two);
    assert!(world.has_head(&one) && world.can_bring_back(&one));
    assert!(world.record_file(&one).exists() && !world.has_head(&two));
}

#[test]
fn a_time_that_cannot_be_told_keeps_them() {
    let (world, one) = removed("clock");
    assert!(world.gc(&one, -200, &["--yes"]).is_empty());
    let record = world.record_file(&one);
    for bad in ["\"soon\"", "null"] {
        world.keeps_with(&one, &record, &set("removed_at", bad));
    }
    assert_eq!(world.gc(&one, 91, &["--yes"]).len(), 1);
}

#[test]
fn a_record_that_is_damaged_keeps_them() {
    let (world, one) = removed("damaged");
    let record = world.record_file(&one);
    for key in ["git_dir", "removed_at", "branch"] {
        world.keeps_with(&one, &record, &set(key, "7"));
    }
    for key in ["git_dir", "store"] {
        world.keeps_with(&one, &record, &set(key, "null"));
    }
}

/// Also when the first one is done with the worktree, and has no record any more.
#[test]
fn a_copied_or_moved_project_and_a_copied_store_let_nothing_go() {
    let (world, one) = removed("copied");
    let (copied, backup) = (world.at("copied"), world.app().join(".checkpoints-backup"));
    copy(&world.app(), &copied);
    copy(&world.store(), &backup);
    let days_after = world.gc_command(&one, 91, &[]);
    let now = days_after
        .get_envs()
        .find(|(key, _)| *key == "CHECKPOINT_RS_NOW_MS");
    let now = now.unwrap().1.unwrap().to_owned();
    assert_eq!(world.gc(&one, 91, &["--yes"]).len(), 1);
    let moved = world.at("moved");
    let keeps = |store: &Path| {
        let mut gc = world
            .0
            .command(&["gc", "--yes", "--store", store.to_str().unwrap()]);
        gc.current_dir(store.parent().unwrap());
        assert!(gc
            .env("CHECKPOINT_RS_NOW_MS", &now)
            .status()
            .unwrap()
            .success());
        assert!(
            store.join(format!("heads/{one}.json")).exists(),
            "{store:?}"
        );
        assert!(store.join(format!("workspaces/{one}.json")).exists());
    };
    keeps(&backup);
    // In the project's folder, but with a name that `protect` does not take.
    let other = world.app().join("my-store");
    copy(&backup, &other);
    let record = other.join(format!("workspaces/{one}.json"));
    let path = format!("\"{}\"", other.display());
    let of_other = set("store", &path)(&fs::read_to_string(&record).unwrap());
    fs::write(&record, of_other).unwrap();
    keeps(&other);
    keeps(&copied.join(".checkpoints"));
    fs::remove_dir_all(world.app()).unwrap();
    keeps(&copied.join(".checkpoints"));
    fs::rename(&copied, &moved).unwrap();
    keeps(&moved.join(".checkpoints"));
}

#[test]
fn a_record_of_another_place_keeps_them() {
    let (world, one) = removed("places");
    let record = world.record_file(&one);
    // The first can be there, on a disk that is not attached now.
    let elsewhere = ["\"/mnt/ckpt-no-disk/a/one\"", "\"one\"", "\"\""];
    for path in elsewhere {
        world.keeps_with(&one, &record, &set("path", path));
    }
    for key in ["store", "git_dir"] {
        for path in elsewhere {
            world.keeps_with(&one, &record, &set(key, path));
        }
    }
    // A submodule's worktree.
    let of_module = put(".git/worktrees/", ".git/modules/sub/worktrees/");
    world.keeps_with(&one, &record, &of_module);
    // Git's folders are something else, or are elsewhere.
    let keeps = || world.keeps_with(&one, &record, &put("\"schema\":1", "\"schema\": 1"));
    let link = |to: &Path, at: &Path| std::os::unix::fs::symlink(to, at).unwrap();
    let (git, worktrees) = (world.app().join(".git"), world.app().join(".git/worktrees"));
    assert!(!worktrees.exists());
    fs::write(&worktrees, "").unwrap();
    keeps();
    fs::remove_file(&worktrees).unwrap();
    fs::create_dir(world.at("empty")).unwrap();
    link(&world.at("empty"), &worktrees);
    keeps();
    fs::remove_file(&worktrees).unwrap();
    fs::rename(&git, world.at("git")).unwrap();
    keeps();
    link(&world.at("git"), &git);
    keeps();
    fs::remove_file(&git).unwrap();
    fs::rename(world.at("git"), &git).unwrap();
    assert_eq!(world.gc(&one, 91, &["--yes"]).len(), 1);
}

/// Git's folder of a worktree has another name than before, or no id: it can be this one.
#[test]
fn a_worktree_that_git_has_or_that_has_no_id_keeps_them() {
    let world = World::new("in-git");
    world.add("two");
    let one = id(&world.set_up(), "one");
    let (first, second) = (git_dir(&world.at("one")), git_dir(&world.at("two")));
    let kept = world.at("kept");
    copy(&first, &kept);
    world.remove("one");
    world.run(0);
    copy(&kept, &first.with_file_name("three"));
    assert!(world.gc(&one, 91, &["--yes"]).is_empty());
    fs::remove_dir_all(first.with_file_name("three")).unwrap();
    let its = fs::read_to_string(second.join("ckpt-id")).unwrap();
    for bad in [None, Some("soon")] {
        fs::remove_file(second.join("ckpt-id")).unwrap();
        if let Some(bad) = bad {
            fs::write(second.join("ckpt-id"), bad).unwrap();
        }
        assert!(world.gc(&one, 91, &["--yes"]).is_empty(), "{bad:?}");
        fs::write(second.join("ckpt-id"), &its).unwrap();
    }
    assert_eq!(world.gc(&one, 91, &["--yes"]).len(), 1);
}

/// The clock was behind when the removal was noted.
#[test]
fn a_removal_noted_before_the_worktree_was_last_seen_keeps_them() {
    let (world, one) = removed("clock-behind");
    let record = world.record_file(&one);
    for key in ["created_at", "last_seen_at"] {
        for bad in ["\"2090-01-01T00:00:00.000Z\"", "\"soon\""] {
            world.keeps_with(&one, &record, &set(key, bad));
        }
    }
    for bad in ["\"2090-01-01T00:00:00.000Z\"", "\"soon\"", "7"] {
        let released = format!("\"released_at\":{bad},\"schema\"");
        world.keeps_with(&one, &record, &put("\"schema\"", &released));
    }
}

#[test]
fn a_head_that_somebody_touched_since_keeps_them() {
    let (world, one) = removed("touched");
    let head = world.store().join(format!("heads/{one}.json"));
    let late = "\"2090-01-01T00:00:00.000Z\"";
    for key in ["created_at", "updated_at"] {
        for bad in ["null", "\"soon\"", late] {
            world.keeps_with(&one, &head, &set(key, bad));
        }
    }
    world.keeps_with(&one, &head, &set("forked_from", "\"main\""));
    for bad in ["null", "0", "\"\"", "true"] {
        world.keeps_with(&one, &head, &set("promoted", bad));
    }
    for key in ["workspace", "forked_from", "created_at", "updated_at"] {
        world.keeps_with(&one, &head, &set(key, "7"));
    }
    let name = format!("\"{one}\"");
    world.keeps_with(&one, &head, &|text| {
        let unstamped = set("workspace", "null")(text);
        assert!(unstamped.contains(&name));
        set("forked_from", "\"main\"")(&unstamped)
    });
    // Somebody put an older checkpoint on it.
    let out = world.ckpt(&["overwrite", &one, "main", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(world.gc(&one, 91, &["--yes"]).is_empty());
    assert!(world.has_head(&one));
}

/// All of its heads stay when an open load needs one.
#[test]
fn an_open_load_of_one_of_its_heads_keeps_them() {
    let (world, one) = removed("open-load");
    let auto = second_head(&world, &one);
    let mut load = world.0.command(&["load", &one, "--yes"]);
    load.args(["--confirm-unusual", "--accept-different-root"]);
    load.current_dir(world.app());
    load.env("CHECKPOINT_ALLOW_CRASH_POINTS", "1");
    load.env("CHECKPOINT_CRASH_AT", "restore:rescued-nothing-deleted");
    assert!(!load.status().unwrap().success());
    for args in [&[][..], &["--yes"]] {
        assert!(world.gc(&one, 91, args).is_empty());
        assert!(world.has_head(&one) && world.has_head(&auto));
    }
    let out = world.ckpt(&["load", "--abort", "--yes"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(world.gc(&one, 91, &["--yes"]).len(), 1);
    assert!(!world.has_head(&one) && !world.has_head(&auto));
}

/// A head that cannot be closed by its name: nothing is said to go, and nothing goes.
#[test]
fn what_is_named_is_what_goes() {
    let (world, one) = removed("named");
    let heads = world.store().join("heads");
    let own = fs::read_to_string(heads.join(format!("{one}.json"))).unwrap();
    let bad = "x".repeat(140);
    let named = put(
        &format!("\"name\":\"{one}\""),
        &format!("\"name\":\"{bad}\""),
    )(&own);
    assert_ne!(own, named);
    let file = heads.join(format!("{bad}.json"));
    fs::write(&file, named).unwrap();
    for args in [&[][..], &["--yes"]] {
        assert!(world.gc(&one, 91, args).is_empty());
        assert!(world.has_head(&one) && file.exists());
    }
    fs::remove_file(&file).unwrap();
    let auto = second_head(&world, &one);
    for rescue in ["true", "\"yes\""] {
        let stamp = format!("\"rescue\":{rescue},\"updated_at\"");
        let file = heads.join(format!("{auto}.json"));
        world.keeps_with(&one, &file, &put("\"updated_at\"", &stamp));
        let own = own.replace(
            &format!("\"name\":\"{one}\""),
            &format!("\"name\":\"{auto}\""),
        );
        fs::write(file, own).unwrap();
    }
    let heads = |args: &[&str]| {
        let doc = json(&world.gc_env(&one, 91, &[args, &["--json"]].concat(), &[]));
        let gone = &get(&doc, &["removed_worktrees"]).as_array().unwrap()[0];
        let heads = get(gone, &["heads"]).as_array().unwrap().iter();
        let mut heads: Vec<_> = heads.map(|h| h.as_str().unwrap().to_string()).collect();
        heads.sort();
        heads
    };
    assert_eq!(heads(&[]), [one.clone(), auto.clone()]);
    assert_eq!(heads(&["--yes"]), [one.clone(), auto]);
}

#[test]
fn a_damaged_setting_refuses_also_when_no_worktree_is_removed() {
    let world = World::new("bad-setting");
    world.set_up();
    let out = world.ckpt(&["protect", "--keep-removed", "7"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let config = world.store().join("store.json");
    let was = fs::read_to_string(&config).unwrap();
    let was = set("integrity", "null")(&was);
    fs::write(&config, set("removed_worktree_days", "\"soon\"")(&was)).unwrap();
    for args in [&["gc"][..], &["gc", "--yes"]] {
        let out = world.ckpt(args);
        assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("removed_worktree_days"),
            "{}",
            out.stderr
        );
    }
}

/// Another command takes the lock when the heads are gone and the record is not.
#[test]
fn a_record_that_waits_for_the_next_gc_is_no_error() {
    let (world, one) = removed("lock-taken");
    let first = world.gc_paused(&one, "ws-expiry:heads-gone-before-records");
    assert!(!world.has_head(&one));
    let second = world.gc_paused(&one, "gc:lock-bound-before-mark");
    let (ok, receipt) = first();
    assert!(ok && receipt.contains(&one), "{receipt}");
    assert!(world.record_file(&one).exists());
    assert!(second().0);
    assert!(!world.record_file(&one).exists());
}

#[test]
fn a_gc_that_is_killed_between_the_head_and_the_record_is_finished_by_the_next() {
    let (world, one) = removed("killed");
    let crash = [
        ("CHECKPOINT_ALLOW_CRASH_POINTS", "1"),
        ("CHECKPOINT_CRASH_AT", "gc:head-removed-progress-unwritten"),
    ];
    let out = world.gc_env(&one, 91, &["--yes"], &crash);
    assert!(
        out.stdout.contains("CRASH-POINT"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    assert!(!world.has_head(&one) && world.record_file(&one).exists());
    world.status(0);
    world.gc(&one, 91, &["--yes"]);
    assert!(!world.record_file(&one).exists());
    assert_eq!(world.ckpt(&["verify"]).code, 0);
}

#[test]
fn what_something_else_needs_stays() {
    // A head of its own, as the preview says it.
    let (world, one) = removed("forked");
    let saved = tip(&world, &one);
    assert_eq!(world.ckpt(&["fork", &saved, "mine", "--yes"]).code, 0);
    assert_eq!(world.gc(&one, 91, &["--yes"]).len(), 1);
    assert!(!world.has_head(&one) && world.can_bring_back("mine"));

    // The head itself is in use: as the current one, and then with later work.
    let (world, one) = removed("in-use");
    let load = |head: &str| {
        let elsewhere = "--accept-different-root";
        let out = world.ckpt(&["load", head, "--yes", "--confirm-unusual", elsewhere]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    };
    load(&one);
    assert!(world.gc(&one, 91, &["--yes"]).is_empty());
    fs::write(world.app().join("a.txt"), "later\n").unwrap();
    let (app, store) = (world.app(), world.store());
    let at = [
        "--root",
        app.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ];
    let out = world.ckpt(&[&["save"][..], &at].concat());
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    load("main");
    assert!(world.gc(&one, 91, &["--yes"]).is_empty());
    assert!(world.has_head(&one) && world.record_file(&one).exists());
}
