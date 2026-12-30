//! A purge preview cannot refer to a later quarantine of the same workspace.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::JsonValue;
use std::{fs, path::Path, process::Command};
use ws_sandbox::{get, json, snapshot, text, Sandbox};

const PURGE: &[&str] = &["ws", "reclaim", "--stale", "--purge-only"];

fn cli(s: &Sandbox, args: &[&str], code: i32) -> JsonValue {
    let out = s.ckpt(&[&["--json"][..], args].concat());
    assert_eq!(out.code, code, "{args:?}: {} {}", out.stdout, out.stderr);
    json(&out)
}

fn rows(doc: &JsonValue) -> &[JsonValue] {
    get(doc, &["workspaces"]).as_array().unwrap()
}

fn row<'a>(doc: &'a JsonValue, name: &str) -> &'a JsonValue {
    rows(doc)
        .iter()
        .find(|r| text(r, &["workspace", "name"]) == name)
        .unwrap()
}

fn selection<'a>(doc: &'a JsonValue, name: &str) -> &'a str {
    text(row(doc, name), &["purge_selection"])
}

fn preview(s: &Sandbox, extra: &[&str]) -> JsonValue {
    cli(s, &[PURGE, &["--dry-run"], extra].concat(), 0)
}

fn quarantine(s: &Sandbox, age: &str) -> Option<Vec<&'static str>> {
    // Run in a private PID namespace without sudo, or use the same
    // passwordless helper as the lifecycle tests on the CI host.
    let mut scan = Vec::new();
    if Command::new("sudo")
        .args(["-n", "true"])
        .output()
        .is_ok_and(|x| x.status.success())
    {
        scan.push("--sudo-scan");
    }
    let args = [
        "ws", "reclaim", "--stale", "--yes", "--idle", "0s", "--grace", age, "--json",
    ];
    let out = s.ckpt(&[&args[..], &scan].concat());
    if scan.is_empty() && out.code == 3 && out.stdout.contains("stale/process-unreadable") {
        assert!(std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none());
        eprintln!("SKIPPED targeted purge needs a complete process scan");
        return None;
    }
    assert_eq!(out.code, 0, "{} {}", out.stdout, out.stderr);
    Some(scan)
}

#[test]
fn a_selection_only_purges_the_reviewed_operations() {
    let sb = Sandbox::new("picked");
    let ids = ["first", "second", "third"].map(|name| sb.adopt(&sb.tree(name)));
    let Some(scan) = quarantine(&sb, "0s") else {
        return;
    };
    let active = sb.tree("fourth");
    sb.adopt(&active);
    let before = snapshot(&sb.ws_dir());
    let doc = preview(&sb, &scan);
    assert_eq!(rows(&doc).len(), 3);
    let a = selection(&doc, "first");
    let b = selection(&doc, "second");
    let c = selection(&doc, "third");
    let picked = format!("{a},{b}");
    let show = cli(&sb, &[PURGE, &["--pick", &picked]].concat(), 0);
    assert_eq!(rows(&show).len(), 2);
    assert_eq!(get(&show, &["dry_run"]), &true.into());
    assert_eq!(snapshot(&sb.ws_dir()), before);
    // A single stale ID refuses the entire request before the first purge.
    let missing = format!("{a},{}", "0".repeat(64));
    let stale = cli(&sb, &[PURGE, &["--pick", &missing, "--yes"]].concat(), 1);
    assert_eq!(text(&stale, &["code"]), "ws/stale-changed");
    assert_eq!(snapshot(&sb.ws_dir()), before);
    // A valid pick without --purge-only must never start a full sweep.
    cli(&sb, &["ws", "reclaim", "--stale", "--pick", a, "--yes"], 2);
    for flags in [
        vec!["--pick", a, "--pick", b],
        vec!["--pick", "bad"],
        vec!["--pick", &format!("{a},{a}")],
        vec!["--pick", &format!("{b},")],
        vec!["--", "--pick", b],
    ] {
        cli(&sb, &[PURGE, &["--yes"], &flags].concat(), 2);
    }
    assert_eq!(snapshot(&sb.ws_dir()), before);
    let done = cli(
        &sb,
        &[PURGE, &["--pick", &picked, "--yes"], &scan].concat(),
        0,
    );
    assert_eq!(get(&done, &["actions"]).as_array().unwrap().len(), 2);
    for id in &ids[..2] {
        assert_eq!(text(&sb.record(id), &["state"]), "reclaimed");
    }
    assert!(active.join("target").exists());
    assert_eq!(selection(&preview(&sb, &scan), "third"), c);
    let back = sb.restored(&ids[0], &sb.0.join("recovered"));
    assert!(back
        .iter()
        .any(|(path, body)| path == "docs/notes.md" && body == "uncommitted thoughts\n"));
}

#[test]
fn approval_cannot_follow_a_move_back_and_requarantine_or_bypass_a_hold() {
    let sb = Sandbox::new("picked-identity");
    let id = sb.adopt(&sb.tree("one"));
    let Some(scan) = quarantine(&sb, "0s") else {
        return;
    };
    let old = preview(&sb, &scan);
    let prior = selection(&old, "one");
    cli(&sb, &["ws", "reclaim", &id, "--move-back"], 0);
    quarantine(&sb, "0s").unwrap();
    let new = preview(&sb, &scan);
    assert_ne!(prior, selection(&new, "one"));
    cli(&sb, &[PURGE, &["--pick", prior, "--yes"]].concat(), 1);
    let rec = sb.record(&id);
    let note = Path::new(text(&rec, &["reclaim", "trash_path"])).join("docs/notes.md");
    fs::write(&note, "late edit").unwrap();
    let argv = get(row(&new, "one"), &["purge_argv"])
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(argv[0], "ckpt");
    let applied = cli(&sb, &argv[1..], 3);
    assert_eq!(
        text(
            &get(&applied, &["actions"]).as_array().unwrap()[0],
            &["result"]
        ),
        "held"
    );
    cli(&sb, &argv[1..], 1);
    assert_eq!(fs::read_to_string(note).unwrap(), "late edit");
    assert!(!row(&preview(&sb, &scan), "one")
        .as_object()
        .unwrap()
        .contains_key("purge_selection"));
}

#[test]
fn purge_preview_skips_pre_move_intents_and_reports_interrupted_purges() {
    use checkpoint_workspace::registry::{
        Registry, PHASE_DELETING, PHASE_INTENT, STATE_RECLAIMING,
    };

    let sb = Sandbox::new("purge-scope");
    let tree = sb.tree("before-move");
    let intent = sb.adopt(&tree);
    let deleting = sb.adopt(&sb.tree("deleting"));
    let retry = sb.adopt(&sb.tree("retry"));
    let legacy = sb.adopt(&sb.tree("legacy"));
    let Some(scan) = quarantine(&sb, "0s") else {
        return;
    };
    let registry = Registry::open(sb.store());
    for (id, phase, started) in [
        (&intent, PHASE_INTENT, false),
        (&deleting, PHASE_DELETING, true),
        (&retry, "purging", false),
        (&legacy, PHASE_DELETING, false),
    ] {
        registry
            .update("fixture", id, |r| {
                r.state = STATE_RECLAIMING.into();
                let q = r.reclaim.as_mut().unwrap();
                q.phase = phase.into();
                q.delete_started = started;
                Ok(())
            })
            .unwrap();
    }
    fs::rename(text(&sb.record(&intent), &["reclaim", "trash_path"]), &tree).unwrap();
    let before = snapshot(&sb.0);
    let doc = preview(&sb, &scan);
    assert_eq!(rows(&doc).len(), 3);
    for (name, verdict) in [("deleting", "finish"), ("retry", "due"), ("legacy", "due")] {
        let interrupted = row(&doc, name);
        assert_eq!(text(interrupted, &["verdict"]), verdict);
        assert!(!interrupted
            .as_object()
            .unwrap()
            .contains_key("purge_selection"));
    }
    assert_eq!(snapshot(&sb.0), before);
}

#[test]
fn a_minimum_age_can_only_defer_a_due_purge_and_is_bound_to_the_approval() {
    let sb = Sandbox::new("picked-age");
    let id = sb.adopt(&sb.tree("one"));
    let Some(scan) = quarantine(&sb, "0s") else {
        return;
    };
    let wait = preview(&sb, &["--grace", "7d"]);
    assert_eq!(text(row(&wait, "one"), &["verdict"]), "quarantined");
    let now = preview(&sb, &["--grace", "0s"]);
    let key = selection(&now, "one");
    cli(&sb, &[PURGE, &["--pick", key, "--yes"]].concat(), 1);
    cli(
        &sb,
        &[PURGE, &["--pick", key, "--yes", "--grace", "7d"]].concat(),
        1,
    );
    cli(
        &sb,
        &[PURGE, &["--yes", "--grace", "7d"], &scan].concat(),
        0,
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "quarantined");
    cli(&sb, &["ws", "reclaim", &id, "--move-back"], 0);
    quarantine(&sb, "7d").unwrap();
    let early = preview(&sb, &["--grace", "0s"]);
    assert_eq!(text(row(&early, "one"), &["verdict"]), "quarantined");
    cli(
        &sb,
        &[PURGE, &["--yes", "--grace", "0s"], &scan].concat(),
        0,
    );
    assert_eq!(text(&sb.record(&id), &["state"]), "quarantined");
}
