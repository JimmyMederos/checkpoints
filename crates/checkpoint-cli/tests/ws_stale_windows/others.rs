//! A stale run goes through every workspace of the store: one that is bad, or
//! one that a stuck program holds, is skipped with its reason and the others
//! are done all the same.

use super::holder::{Break, Hold, Holder, Lease};
use super::*;

/// Another workspace of `w`'s project, with work in it.
fn another(w: &World, name: &str) -> (PathBuf, String) {
    let out = w.sb.ckpt(&["ws", "new", name, "--json"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let made = json(&out);
    let tree = PathBuf::from(text(&made, &["workspace", "path"]));
    write(&tree, "notes/todo.md", &format!("the work of {name}\n"));
    write(&tree, "build/out.bin", "zzzz\n");
    let id = text(&made, &["workspace", "workspace_id"]).to_string();
    (tree, id)
}

fn record_file(w: &World, id: &str) -> PathBuf {
    w.sb.store().join("workspaces").join(format!("{id}.json"))
}

fn state(w: &World, id: &str) -> String {
    text(&w.sb.record(id), &["state"]).to_string()
}

/// Bad ones of every kind, and a good one before and after them.
#[test]
fn one_bad_workspace_does_not_stop_the_others() {
    let w = World::new("others-bad");
    let names = ["denied", "gone", "damaged", "foreign", "locked", "stream"];
    let made: BTreeMap<&str, (PathBuf, String)> = names
        .iter()
        .map(|name| (*name, another(&w, name)))
        .collect();
    let (good, good_id) = another(&w, "good");
    let tree = |name: &str| made[name].0.as_path();
    let id = |name: &str| made[name].1.as_str();

    std::fs::rename(tree("gone"), w.sb.0.join("moved-away")).unwrap();
    std::fs::write(record_file(&w, id("damaged")), "{ not json").unwrap();
    let project = w.sb.project();
    let path = tree("locked").to_str().unwrap().to_string();
    git(&project, &["worktree", "lock", "--reason", "mine", &path]);
    let given = tree("foreign").join("notes/todo.md");
    run("icacls", &[&given, &"/setowner", &"*S-1-5-18"]);
    let stream = tree("stream").join("notes/todo.md:late");
    std::fs::write(&stream, "in no checkpoint\n").unwrap();
    let guard = ws_sandbox::unreadable(&tree("denied").join("notes")).unwrap();

    let left: Vec<&str> = names.into_iter().filter(|name| *name != "gone").collect();
    let before: Vec<_> = left.iter().map(|name| everything(tree(name))).collect();
    let records: Vec<_> = names
        .iter()
        .map(|name| std::fs::read(record_file(&w, id(name))).unwrap())
        .collect();
    let untouched = || {
        for (name, before) in left.iter().zip(&before) {
            same(&everything(tree(name)), before);
        }
        for (name, before) in names.iter().zip(&records) {
            let now = std::fs::read(record_file(&w, id(name))).unwrap();
            assert!(&now == before, "the record of {name}");
        }
        let held = std::fs::read_to_string(&stream).unwrap();
        assert_eq!(held, "in no checkpoint\n");
    };

    let work = everything(&w.tree);
    for run in ["--dry-run", "--yes"] {
        let (out, doc) = stale(&w.sb, &[run, "--idle", "0s", "--grace", "0s"]);
        assert_eq!(out.code, 3, "{}", out.stdout);
        assert_eq!(int(&doc, &["damaged_registry_files"]), 1);
        for (name, code, verdict) in [
            ("denied", "stale/unreadable", "cannot_tell"),
            ("gone", "stale/not-present", "skip"),
            ("foreign", "stale/foreign-owned", "skip"),
            ("locked", "ws/worktree-locked", "skip"),
            ("stream", "ws/named-streams", "skip"),
        ] {
            let row = row(&doc, name);
            let codes = codes(row);
            assert!(codes.contains(&code.to_string()), "{name}: {codes:?}");
            assert_eq!(text(row, &["verdict"]), verdict, "{name}: {codes:?}");
        }
        untouched();
        if run == "--yes" {
            for name in ["alpha", "good"] {
                let action = action(&doc, name).unwrap();
                assert_eq!(text(action, &["result"]), "quarantined", "{}", out.stdout);
            }
            assert_eq!(get(&doc, &["actions"]).as_array().unwrap().len(), 2);
        }
    }
    assert!(!w.tree.exists() && !good.exists());
    let (out, doc) = stale(&w.sb, &["--yes", "--purge-only"]);
    assert_eq!(get(&doc, &["actions"]).as_array().unwrap().len(), 2);
    assert_eq!(out.code, 3, "the damaged record is still there");
    untouched();
    assert_eq!(state(&w, &w.id), "reclaimed");
    assert_eq!(state(&w, &good_id), "reclaimed");
    w.rescue_holds(&work);
    drop(guard);
}

/// The time a command may wait for programs that do not answer belongs to the
/// command. A stuck program uses it up; the other workspaces are then judged
/// as ever, but none is begun, since a move may have to be undone.
#[test]
fn a_stuck_program_costs_the_other_workspaces_a_run_and_not_their_safety() {
    let w = World::new("others-stuck");
    let (first, first_id) = another(&w, "aaa");
    let (last, last_id) = another(&w, "zzz");
    let mut held = vec![(w.tree.clone(), w.id.clone())];
    held.extend(["m1", "m2", "m3"].map(|name| another(&w, name)));
    let mut stuck = Vec::new();
    for (tree, _) in &held {
        for n in 0..8 {
            let file = tree.join(format!("notes/stuck-{n}.md"));
            std::fs::write(&file, "stuck\n").unwrap();
            stuck.push(file);
        }
    }
    let others = [(first, first_id), (last, last_id)];
    let all: Vec<_> = held.iter().chain(&others).collect();
    let trees: Vec<_> = all.iter().map(|(tree, _)| everything(tree)).collect();
    let env = [
        ("CHECKPOINT_ALLOW_TEST_HOOKS", "1"),
        ("CHECKPOINT_TEST_WAIT_LIMIT_MS", "300"),
        ("CKPT_GIT_TIMEOUT_SECS", "5"),
    ];
    let stuck: Vec<&Path> = stuck.iter().map(PathBuf::as_path).collect();
    let program = Holder::of_all(Hold::Lease(Lease::Batch, Break::Ignored), &stuck);
    let started = Instant::now();
    let args = [&STALE[..], &NOW[..]].concat();
    let child = std::process::Command::new(ws_sandbox::BIN)
        .current_dir(w.sb.project())
        .args(args)
        .envs(env)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let out = finish::finish(child, ENDS, "a stale run beside a stuck program");
    let took = started.elapsed();
    eprintln!("with a stuck program: {} after {took:?}", out.status);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let doc = checkpoint_format::parse_json(&String::from_utf8_lossy(&out.stdout)).unwrap();
    for name in ["alpha", "m1", "m2", "m3"] {
        assert_eq!(text(row(&doc, name), &["verdict"]), "cannot_tell", "{name}");
        assert!(action(&doc, name).is_none());
    }
    for name in ["aaa", "zzz"] {
        let action = action(&doc, name).unwrap_or_else(|| panic!("{:?}", row(&doc, name)));
        assert_eq!(text(action, &["result"]), "cannot_tell", "{action:?}");
        let said = text(action, &["message"]);
        assert!(said.contains("begins no move or delete"), "{name}: {said}");
    }
    for (_, id) in &all {
        assert!(w.sb.head(id).is_none(), "nothing was begun");
    }
    assert!(!w.trash().exists());
    // Reading the files waits for the program, so not before it is gone.
    program.release();
    for ((tree, id), was) in all.iter().zip(&trees) {
        same(&everything(tree), was);
        assert_eq!(state(&w, id), "ready", "{}", tree.display());
    }
    // With nothing stuck all of them are taken.
    let (out, doc) = stale(&w.sb, &NOW);
    for name in ["aaa", "alpha", "m1", "m2", "m3", "zzz"] {
        let action = action(&doc, name).unwrap_or_else(|| panic!("{name}: {}", out.stdout));
        assert_eq!(text(action, &["result"]), "quarantined");
    }
}

/// `ws run` is Linux only, so a session in a record is one that Windows cannot
/// judge, whatever the record says of its start: never "ended", which would be
/// a release. A `systemctl` that some other software put on the path, and that
/// knows no such unit, is no witness: it is not even asked.
#[test]
fn a_session_that_cannot_be_judged_is_never_called_ended() {
    let w = World::new("others-session");
    let body = "std::fs::write(std::env::current_exe().unwrap().with_extension(\"asked\"), \"\")\
                .unwrap(); println!(\"LoadState=not-found\\nActiveState=inactive\")";
    let bin = ws_sandbox::fake_program(&w.sb, "systemctl", body);
    let path = ws_sandbox::path_with(&bin);
    let env = [("PATH", path.to_str().unwrap())];
    let asked = bin.join("systemctl.asked");
    let alone = std::process::Command::new(bin.join("systemctl.exe"))
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&alone.stdout).contains("LoadState=not-found"));
    std::fs::remove_file(&asked).unwrap();
    let record = w.sb.record(&w.id);
    for (runner, keep) in [
        (JsonValue::from("1:1"), false),
        // A process that has ended, in this boot or in an earlier one.
        (JsonValue::from("999999:133000000000000000"), false),
        (JsonValue::Null, false),
        (JsonValue::Null, true),
    ] {
        let session = JsonValue::Object(checkpoint_format::JsonObject::from([
            (
                "unit",
                JsonValue::from(format!("ckpt-ws-{}-00112233.scope", w.id)),
            ),
            ("started_at", JsonValue::from("2020-01-01T00:00:00.000Z")),
            ("runner", runner),
            ("keep", JsonValue::Bool(keep)),
        ]));
        let mut with_session = record.as_object().unwrap().clone();
        with_session.set("session", session.clone());
        let bytes = checkpoint_format::canonical_bytes(&JsonValue::Object(with_session)).unwrap();
        std::fs::write(record_file(&w, &w.id), bytes).unwrap();
        let before = everything(&w.tree);
        let stored = w.sb.record(&w.id);
        for flags in [
            &["--dry-run"][..],
            &["--yes"],
            &["--yes", "--released-only"],
        ] {
            let args = [&STALE[..], flags, &["--idle", "0s"]].concat();
            let out = w.sb.ckpt_env(&env, &args);
            assert_eq!(out.code, 3, "{}", out.stdout);
            assert!(!asked.exists(), "systemctl was asked");
            let doc = json(&out);
            let alpha = row(&doc, "alpha");
            let codes = codes(alpha);
            assert!(
                codes.contains(&"stale/session-unknown".to_string()),
                "{codes:?}"
            );
            assert_eq!(text(alpha, &["verdict"]), "cannot_tell");
            assert!(flags[0] != "--yes" || action(&doc, "alpha").is_none());
            w.untouched(&before);
            assert_eq!(w.sb.record(&w.id), stored);
            assert!(w.sb.head(&w.id).is_none());
        }
    }
}

/// `--sudo-scan` is for Linux. It is taken, changes nothing, and is said once.
#[test]
fn sudo_scan_is_taken_and_does_nothing() {
    let w = World::new("others-sudo");
    let (_, with) = stale(&w.sb, &["--dry-run", "--idle", "0s", "--sudo-scan"]);
    let (_, without) = stale(&w.sb, &["--dry-run", "--idle", "0s"]);
    assert!(text(&with, &["note"]).contains("does nothing on Windows"));
    let mut rest = with.as_object().unwrap().clone();
    rest.remove("note");
    for doc in [&JsonValue::Object(rest), &without] {
        assert_eq!(text(row(doc, "alpha"), &["verdict"]), "candidate");
        assert!(get(doc, &["next"]).as_array().unwrap().is_empty());
    }
    assert!(without.as_object().unwrap().get("note").is_none());
    let env = [("CKPT_SUDO_SCAN", "1")];
    let plain = ["ws", "reclaim", "--stale", "--dry-run", "--idle", "0s"];
    for (env, flag, times) in [
        (&env[..0], true, 1),
        (&env[..], false, 0),
        (&env[..], true, 1),
    ] {
        let more: &[&str] = if flag { &["--sudo-scan"] } else { &[] };
        let out = w.sb.ckpt_env(env, &[&plain[..], more].concat());
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        let said = out.stdout.matches("--sudo-scan does nothing").count();
        assert_eq!(said, times, "{}", out.stdout);
        assert!(!out.stdout.contains("setup-holder-scan"), "{}", out.stdout);
    }
    assert_eq!(w.state(), "ready");
}
