//! Run against both APFS case modes through the staged manifest.
#![cfg(target_os = "macos")]
#![allow(dead_code)] // This target uses only the non-mount support helpers.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::{canonical_bytes, parse_json, JsonObject, JsonValue};
use checkpoint_workspace::registry::{Record, Registry, Session, MARKER_FILE};

mod macos_support;
use macos_support::{ckpt, listing, ok, Outcome, Scratch};

const AT: &str = "2026-11-01T00:00:00.000Z";

fn sandbox(tag: &str) -> (Scratch, PathBuf) {
    let scratch = Scratch::new(tag);
    ok(&scratch.0, &["init", "--project", "registry-test"]);
    let store = scratch.0.join(".checkpoints").canonicalize().unwrap();
    fs::create_dir_all(store.join("workspaces")).unwrap();
    (scratch, store)
}

fn write_record(store: &Path, id: &str, value: &JsonValue) {
    fs::write(
        store.join("workspaces").join(format!("{id}.json")),
        canonical_bytes(value).unwrap(),
    )
    .unwrap();
}

// A v1 record from before optional session, project and lifecycle fields.
fn legacy(store: &Path, id: &str, name: &str, folder: &str) -> Record {
    let path = store.parent().unwrap().join(folder);
    fs::create_dir(&path).unwrap();
    let value = JsonValue::Object(JsonObject::from([
        ("schema", JsonValue::Int(1)),
        ("workspace_id", JsonValue::from(id)),
        ("name", JsonValue::from(name)),
        ("path", JsonValue::from(path.to_str().unwrap())),
        ("state", JsonValue::from("ready")),
        ("backend", JsonValue::from("adopted")),
        ("created_at", JsonValue::from(AT)),
        ("last_seen_at", JsonValue::from(AT)),
        ("marker_nonce", JsonValue::from(id)),
    ]));
    write_record(store, id, &value);
    Record::from_json(&value).unwrap()
}

fn marker(tree: &Path, store: &Path, record: &Record, nonce: &str) {
    let value = JsonValue::Object(JsonObject::from([
        ("schema", JsonValue::Int(1)),
        (
            "workspace_id",
            JsonValue::from(record.workspace_id.as_str()),
        ),
        ("marker_nonce", JsonValue::from(nonce)),
        ("store", JsonValue::from(store.to_str().unwrap())),
    ]));
    fs::write(tree.join(MARKER_FILE), canonical_bytes(&value).unwrap()).unwrap();
}

fn json(out: &Outcome) -> JsonValue {
    parse_json(&out.stdout).unwrap_or_else(|err| panic!("{err:?}\n{}\n{}", out.stdout, out.stderr))
}

fn field<'a>(value: &'a JsonValue, key: &str) -> &'a JsonValue {
    value
        .as_object()
        .unwrap()
        .get(key)
        .unwrap_or_else(|| panic!("missing {key}: {value:?}"))
}

fn assert_refusal(out: &Outcome, exit: i32, code: &str) -> JsonValue {
    assert_eq!(out.code, exit, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains(code), "{}", out.stderr);
    let doc = json(out);
    assert_eq!(field(&doc, "code").as_str(), Some(code));
    doc
}

#[test]
fn list_reports_legacy_records_marker_health_and_damage_without_walking() {
    let (scratch, store) = sandbox("ws-list");
    let live = legacy(&store, "ws-a1", "Live", "slot-one");
    marker(Path::new(&live.path), &store, &live, &live.marker_nonce);
    legacy(&store, "ws-a2", "MissingMarker", "slot-two");
    let mismatch = legacy(&store, "ws-a3", "Mismatch", "slot-three");
    marker(Path::new(&mismatch.path), &store, &mismatch, "other-nonce");
    let gone = legacy(&store, "ws-a4", "Gone", "slot-four");
    fs::remove_dir(&gone.path).unwrap();
    fs::write(store.join("workspaces/ws-a5.json"), b"{broken").unwrap();
    let before = listing(&scratch.0);

    let text = ckpt(Path::new(&live.path), &["ws", "list"]);
    assert_eq!(text.code, 3, "{}{}", text.stdout, text.stderr);
    for word in ["Live", "NO MARKER", "MARKER MISMATCH", "MISSING", "DAMAGED"] {
        assert!(text.stdout.contains(word), "{}", text.stdout);
    }
    let out = ckpt(&scratch.0, &["ws", "list", "--json"]);
    assert_eq!(out.code, 3);
    let doc = json(&out);
    let rows = field(&doc, "workspaces").as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for (row, expected) in rows
        .iter()
        .zip(["ok", "marker_missing", "marker_mismatch", "missing"])
    {
        assert_eq!(field(row, "health").as_str(), Some(expected));
        let row = row.as_object().unwrap();
        assert!(row.get("status").is_none());
        assert!(row.get("marker_nonce").is_none());
    }
    let damaged = field(&doc, "damaged").as_array().unwrap();
    assert_eq!(damaged.len(), 1);
    assert_eq!(
        field(&damaged[0], "file").as_str(),
        Some("workspaces/ws-a5.json")
    );
    assert_eq!(listing(&scratch.0), before);
}

#[test]
fn path_uses_exact_name_or_id_independently_of_apfs_aliases() {
    let (scratch, store) = sandbox("ws-path");
    let row = legacy(&store, "ws-ab", "Café", "slot-one");
    assert_eq!(
        ok(&scratch.0, &["ws", "path", &row.name]).stdout,
        format!("{}\n", row.path)
    );
    let out = ok(&scratch.0, &["ws", "path", &row.workspace_id, "--json"]);
    let doc = json(&out);
    assert_eq!(field(&doc, "path").as_str(), Some(row.path.as_str()));
    assert_eq!(
        field(&doc, "workspace_id").as_str(),
        Some(row.workspace_id.as_str())
    );
    for alias in ["café", "Cafe\u{301}", "ws-AB", &row.path] {
        let out = ckpt(&scratch.0, &["ws", "path", alias, "--json"]);
        assert_refusal(&out, 1, "ws/no-such-workspace");
    }
}

#[test]
fn release_uses_exact_name_or_id_like_path() {
    let (scratch, store) = sandbox("ws-release-select");
    let row = legacy(&store, "ws-ab", "Café", "slot-one");
    for alias in ["café", "Cafe\u{301}", "ws-AB", &row.path] {
        let out = ckpt(&scratch.0, &["ws", "release", alias, "--json"]);
        assert_refusal(&out, 1, "ws/no-such-workspace");
    }
    let registry = Registry::open(&store);
    assert_eq!(registry.resolve(&row.workspace_id).unwrap(), row);
}

/// A copy of the project has the record, but the workspace is the first
/// project's as long as that is there (HAZARDS H199).
#[test]
fn a_copied_project_does_not_release_the_workspace_of_the_first() {
    let (scratch, store) = sandbox("ws-copied");
    let row = legacy(&store, "ws-ab", "agent", "slot-one");
    marker(Path::new(&row.path), &store, &row, &row.marker_nonce);
    let copy = Scratch::new("ws-copied-copy");
    let copied = Command::new("cp")
        .args(["-R"])
        .args([&store, &copy.0.join(".checkpoints")])
        .status();
    assert!(copied.unwrap().success());
    let before = listing(&scratch.0);
    for undo in [&["--json"][..], &["--undo", "--json"]] {
        let release = [&["ws", "release", "agent"], undo].concat();
        let out = ckpt(&copy.0, &release);
        assert_refusal(&out, 1, "ws/other-store");
    }
    let listed = json(&ok(&copy.0, &["ws", "list", "--json"]));
    let agent = &field(&listed, "workspaces").as_array().unwrap()[0];
    assert_eq!(field(agent, "other_store").as_str(), store.to_str());
    assert_eq!(listing(&scratch.0), before);
    ok(&scratch.0, &["ws", "release", "agent"]);

    // Once the first store is gone, the project was moved.
    fs::rename(&store, scratch.0.join("aside")).unwrap();
    let compared = ckpt(&copy.0, &["ws", "list", "--status", "--json"]);
    assert!(
        !compared.stdout.contains("ws/status-identity"),
        "{}",
        compared.stdout
    );
    ok(&copy.0, &["ws", "release", "agent"]);
    // The marker names the store that the project has now.
    let now = copy.0.join(".checkpoints").canonicalize().unwrap();
    let healed = fs::read_to_string(Path::new(&row.path).join(MARKER_FILE)).unwrap();
    assert!(healed.contains(now.to_str().unwrap()), "{healed}");
}

/// The copy can drop its record, and the project of the workspace cannot.
#[test]
fn a_copied_project_forgets_the_workspace_of_the_first() {
    let (scratch, store) = sandbox("ws-forget");
    let row = legacy(&store, "ws-ab", "agent", "slot-one");
    marker(Path::new(&row.path), &store, &row, &row.marker_nonce);
    let copy = Scratch::new("ws-forget-copy");
    let copied = Command::new("cp")
        .args(["-R"])
        .args([&store, &copy.0.join(".checkpoints")])
        .status();
    assert!(copied.unwrap().success());
    let before = listing(&scratch.0);
    let own = ckpt(&scratch.0, &["ws", "forget", "agent", "--json"]);
    assert_refusal(&own, 1, "ws/own-workspace");
    let record = copy.0.join(".checkpoints/workspaces/ws-ab.json");
    ok(&copy.0, &["ws", "forget", "agent"]);
    assert!(record.exists(), "only shown");
    let done = json(&ok(
        &copy.0,
        &["ws", "forget", "--all-foreign", "--yes", "--json"],
    ));
    assert_eq!(field(&done, "action").as_str(), Some("forgotten"));
    let forgotten = &field(&done, "workspaces").as_array().unwrap()[0];
    assert_eq!(field(forgotten, "other_store").as_str(), store.to_str());
    assert!(!record.exists());
    assert_eq!(Registry::open(&store).resolve("ws-ab").unwrap(), row);
    assert_eq!(listing(&scratch.0), before);

    // Where it cannot be told, no verb is advised that macOS refuses.
    let away = Path::new("/Volumes/ckpt no such disk/proj/.checkpoints");
    marker(Path::new(&row.path), away, &row, &row.marker_nonce);
    let out = ckpt(&scratch.0, &["ws", "forget", "agent", "--yes", "--json"]);
    let refused = assert_refusal(&out, 3, "ws/cannot-tell");
    let said = field(&refused, "message").as_str().unwrap().to_owned();
    assert!(!said.contains("ws adopt"), "{said}");
    assert_eq!(Registry::open(&store).resolve("ws-ab").unwrap(), row);
}

#[test]
fn release_and_undo_preserve_git_locks_and_a_competing_registry_update() {
    let (scratch, store) = sandbox("ws-release");
    let mut row = legacy(&store, "ws-c1", "Imported", "slot-one");
    let tree = Path::new(&row.path);
    marker(tree, &store, &row, &row.marker_nonce);
    let common = scratch.0.join("git-admin");
    let admin = common.join("worktrees/own");
    let other = common.join("worktrees/other");
    let other_tree = scratch.0.join("other-tree");
    fs::create_dir_all(&admin).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::create_dir(&other_tree).unwrap();
    fs::write(tree.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    fs::write(admin.join("gitdir"), tree.join(".git").to_str().unwrap()).unwrap();
    fs::write(admin.join("locked"), format!("ckpt {}\n", row.marker_nonce)).unwrap();
    fs::write(
        other_tree.join(".git"),
        format!("gitdir: {}\n", other.display()),
    )
    .unwrap();
    fs::write(
        other.join("gitdir"),
        other_tree.join(".git").to_str().unwrap(),
    )
    .unwrap();
    fs::write(other.join("locked"), "locked by the owner\n").unwrap();
    let mut value = row.to_json().into_object().unwrap();
    value.set(
        "create",
        JsonValue::Object(JsonObject::from([
            ("op", JsonValue::from("foreign-create")),
            ("phase", JsonValue::from("done")),
            ("method", JsonValue::from("git")),
            ("rev", JsonValue::from("HEAD")),
            ("commit", JsonValue::from("imported-commit")),
            ("common_dir", JsonValue::from(common.to_str().unwrap())),
            ("marker_nonce", JsonValue::from(row.marker_nonce.as_str())),
            ("started_at", JsonValue::from(AT)),
            ("tree_synced", JsonValue::Bool(false)),
        ])),
    );
    let value = JsonValue::Object(value);
    write_record(&store, &row.workspace_id, &value);
    row = Record::from_json(&value).unwrap();
    assert_eq!(
        checkpoint_workspace::registry::leftover_lock(&row),
        Some(admin.canonicalize().unwrap())
    );
    let tree = Path::new(&row.path);
    let before = (listing(tree), listing(&other_tree), listing(&common));

    let registry = Registry::open(&store);
    assert_refusal(
        &ckpt(
            tree,
            &["ws", "release", &row.name, "--json", "--", "--undo"],
        ),
        2,
        "cli/usage",
    );
    assert_eq!(registry.resolve(&row.workspace_id).unwrap(), row);
    let first = ok(tree, &["ws", "release", &row.name]);
    assert!(first.stdout.contains("in the workspace registry"));
    assert!(!first.stdout.contains("reclaim"));
    let released = registry.resolve(&row.workspace_id).unwrap();
    let repeat = ok(tree, &["ws", "release", &row.workspace_id, "--json"]);
    assert_eq!(field(&json(&repeat), "action").as_str(), Some("released"));
    assert_eq!(
        registry.resolve(&row.workspace_id).unwrap().released_at,
        released.released_at
    );

    // A writer holding the real store lock beats an undo with no wait budget.
    // After retry, the writer's update survives and the imported session is kept.
    let foreign_session = Session {
        unit: "ckpt-ws-c1-linux.scope".into(),
        started_at: AT.into(),
        runner: Some("1337:42".into()),
        boot: None,
        keep: false,
    };
    registry
        .update("competing update", &row.workspace_id, |current| {
            let blocked = ckpt(
                tree,
                &[
                    "ws",
                    "release",
                    &row.workspace_id,
                    "--undo",
                    "--lock-timeout=0",
                    "--json",
                ],
            );
            assert_refusal(&blocked, 4, "lock/timeout");
            current.last_seen_at = "2026-11-02T00:00:00.000Z".into();
            current.session = Some(foreign_session.clone());
            Ok(())
        })
        .unwrap();
    let human = ok(tree, &["ws", "list"]);
    assert!(human.stdout.contains("cannot tell"), "{}", human.stdout);
    assert!(human.stdout.contains("POSSIBLY TORN"), "{}", human.stdout);
    // `ws verify` runs on macOS; no other `ckpt ws` advice is given.
    assert!(
        human.stdout.contains("`ckpt ws verify "),
        "{}",
        human.stdout
    );
    assert!(
        !human
            .stdout
            .replace("`ckpt ws verify ", "")
            .contains("`ckpt ws"),
        "{}",
        human.stdout
    );
    let list = json(&ok(tree, &["ws", "list", "--json"]));
    let imported = &field(&list, "workspaces").as_array().unwrap()[0];
    assert_eq!(field(imported, "session_state").as_str(), Some("unknown"));

    // A probe would receive a successful "absent" answer and clear this
    // session if the macOS guard were removed.
    let bin = scratch.0.join("bin");
    fs::create_dir(&bin).unwrap();
    let systemctl = bin.join("systemctl");
    let call_log = scratch.0.join("systemctl-calls");
    fs::write(
        &systemctl,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$SYSTEMCTL_CALL_LOG\"\nprintf '%s\\n' LoadState=not-found ActiveState=inactive ControlGroup=\n",
    )
    .unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();

    let control = Command::new("systemctl")
        .arg("control")
        .env("PATH", &bin)
        .env("SYSTEMCTL_CALL_LOG", &call_log)
        .output()
        .unwrap();
    assert!(control.status.success(), "{control:?}");
    assert_eq!(fs::read_to_string(&call_log).unwrap(), "control\n");
    fs::remove_file(&call_log).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(["ws", "release", &row.workspace_id, "--undo", "--json"])
        .current_dir(&scratch.0)
        .env("PATH", &bin)
        .env("SYSTEMCTL_CALL_LOG", &call_log)
        .output()
        .unwrap();
    assert!(!call_log.exists(), "macOS ran systemctl: {output:?}");
    assert!(output.status.success(), "{output:?}");
    let undo = parse_json(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
    assert_eq!(field(&undo, "action").as_str(), Some("unreleased"));
    assert_eq!(field(&undo, "session_state").as_str(), Some("unknown"));
    let current = registry.resolve(&row.workspace_id).unwrap();
    assert_eq!(current.released_at, None);
    assert_eq!(current.last_seen_at, "2026-11-02T00:00:00.000Z");
    assert_eq!(
        current.session,
        Some(Session {
            keep: true,
            ..foreign_session
        })
    );
    let text = ok(tree, &["ws", "release", &row.name, "--undo"]);
    assert!(
        text.stdout.contains("session was preserved"),
        "{}",
        text.stdout
    );
    assert_eq!(
        (listing(tree), listing(&other_tree), listing(&common)),
        before
    );
}

#[test]
fn imported_interrupted_workspace_reports_guidance_without_macos_recovery_commands() {
    let (scratch, store) = sandbox("ws-interrupted");
    let mut row = legacy(&store, "ws-d1", "Interrupted", "slot-one");
    for state in [
        "creating",
        "reclaiming",
        "reclaimed",
        "quarantined",
        "held",
        "restoring",
        "recycling",
        "recycled",
    ] {
        row.state = state.into();
        write_record(&store, &row.workspace_id, &row.to_json());
        let before = listing(&store.join("workspaces"));
        // Reclaimed and recycled records are counted, not listed, without
        // --all; --all lists every state with its macOS guidance.
        let plain = ok(&scratch.0, &["ws", "list"]);
        let finished = matches!(state, "reclaimed" | "recycled");
        assert_eq!(
            plain.stdout.contains("1 finished workspace(s)"),
            finished,
            "{}",
            plain.stdout
        );
        assert!(!plain.stdout.contains("ckpt ws"), "{}", plain.stdout);
        let text = ok(&scratch.0, &["ws", "list", "--all"]);
        assert!(
            text.stdout
                .contains("Workspace recovery is unavailable on macOS"),
            "{}",
            text.stdout
        );
        assert!(!text.stdout.contains("ckpt ws"), "{}", text.stdout);
        let listed = json(&ok(&scratch.0, &["ws", "list", "--json"]));
        let listed_row = &field(&listed, "workspaces").as_array().unwrap()[0];
        assert_eq!(field(listed_row, "health").as_str(), Some(state));
        let refused = ckpt(&scratch.0, &["ws", "release", &row.name, "--json"]);
        assert_refusal(&refused, 1, "ws/not-ready");
        assert_eq!(listing(&store.join("workspaces")), before);
    }
}

#[test]
fn release_refusal_advice_binds_the_store_and_withholds_unsafe_paths() {
    for tag in ["ws-advice's store", "ws-advice\ncontrol"] {
        let (scratch, store) = sandbox(tag);
        let mut row = legacy(&store, "ws-e1", "Archived", "slot-one");
        row.state = "reclaimed".into();
        write_record(&store, &row.workspace_id, &row.to_json());
        let out = ckpt(&scratch.0, &["ws", "release", &row.name, "--json"]);
        let doc = assert_refusal(&out, 1, "ws/not-ready");
        let hint = field(field(&doc, "details"), "hint").as_str().unwrap();
        if tag.contains('\n') {
            assert!(hint.contains("original store's absolute path"), "{hint}");
            assert!(
                !hint.contains("ckpt ws list") && !hint.contains('\n'),
                "{hint}"
            );
        } else {
            let command = hint.split('`').nth(1).unwrap();
            let elsewhere = Scratch::new("ws-advice-other-cwd");
            // Supply the binary with a shell function, as the user would with PATH.
            let output = std::process::Command::new("sh")
                .args([
                    "-c",
                    &format!("ckpt() {{ \"$0\" \"$@\"; }}\n{command}"),
                    env!("CARGO_BIN_EXE_ckpt"),
                ])
                .current_dir(&elsewhere.0)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let listed = parse_json(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
            assert_eq!(field(&listed, "store").as_str(), store.to_str());
            assert_eq!(field(&listed, "count").as_int(), Some(1));
        }
    }
}

#[test]
fn every_unsupported_workspace_subcommand_and_option_refuses_before_discovery() {
    let scratch = Scratch::new("ws-gate");
    let commands: &[&[&str]] = &[
        &[],
        &["unknown"],
        &["save", "x"],
        &["adopt", "x"],
        &["adopt", "x", "--name=y"],
        &["run", "x", "--", "true"],
        &["new", "x", "--sync"],
        &["new", "x", "--no-sync"],
        &["new", "x", "--recycle"],
        &["new", "x", "--recycle-from=y"],
        &["new", "x", "--no-fallback"],
        &["new", "x", "--sudo-scan"],
        &["new", "x", "--continue"],
        &["new", "x", "--abandon"],
        &["reclaim", "x"],
        &["reclaim", "x", "--dry-run"],
        &["reclaim", "x", "--yes"],
        &["reclaim", "x", "--keep-branch"],
        &["reclaim", "x", "--move-back"],
        &["reclaim", "--stale"],
        &["reclaim", "--idle=1h"],
        &["reclaim", "--grace=1h"],
        &["reclaim", "--released-only"],
        &["reclaim", "--sudo-scan"],
        &["reclaim", "--purge-only"],
        &["restore", "x"],
        &["restore", "x", "--to=y"],
        &["restore", "x", "--name=y"],
        &["restore", "x", "--files-only"],
        &["restore", "x", "--dry-run"],
        &["restore", "x", "--yes"],
        &["restore", "x", "--abandon"],
    ];
    for planted in [false, true] {
        if planted {
            // Discovery would refuse this malformed marker, before opening a store.
            fs::write(scratch.0.join(MARKER_FILE), b"broken").unwrap();
            let probe = ckpt(&scratch.0, &["ws", "list"]);
            assert!(
                probe.stderr.contains("ws/status-identity"),
                "{}",
                probe.stderr
            );
        }
        let before = listing(&scratch.0);
        for tail in commands {
            let args = [&["ws", "--json"][..], tail].concat();
            let doc = assert_refusal(&ckpt(&scratch.0, &args), 1, "cli/unsupported-on-macos");
            let details = field(&doc, "details");
            assert_eq!(field(details, "verb").as_str(), Some("ws"), "{args:?}");
            assert_eq!(
                field(details, "platform").as_str(),
                Some("macos"),
                "{args:?}"
            );
            assert_eq!(
                field(details, "subcommand").as_str(),
                tail.first().copied(),
                "{args:?}"
            );
            let flag = tail.first().filter(|&&sub| sub == "new").and_then(|_| {
                tail[2]
                    .strip_prefix("--")
                    .map(|s| s.split('=').next().unwrap())
            });
            assert_eq!(field(details, "flag").as_str(), flag, "{args:?}");
        }
        assert_eq!(listing(&scratch.0), before);
    }
}

#[test]
fn help_and_usage_take_precedence_without_a_store() {
    let scratch = Scratch::new("ws-help");
    for sub in [
        "list", "path", "release", "forget", "new", "verify", "status", "reclaim", "run",
    ] {
        let out = ok(&scratch.0, &["ws", sub, "--help"]);
        assert!(
            out.stdout.contains(&format!("ckpt ws {sub}")),
            "{}",
            out.stdout
        );
        if matches!(sub, "new" | "verify") {
            assert!(out.stdout.contains("APFS"), "{}", out.stdout);
        }
    }
    let out = ok(&scratch.0, &["help", "ws", "--json"]);
    assert!(field(&json(&out), "usage")
        .as_str()
        .unwrap()
        .contains("release"));
    for (tail, code) in [
        (&["list", "extra", "--status"][..], "cli/usage"),
        (&["list", "--status="][..], "cli/usage"),
        (&["status", "--dry-run"][..], "cli/unknown-flag"),
        (&["status", "one", "two"][..], "cli/usage"),
        (&["reclaim", "x", "--dryrun"][..], "cli/unknown-flag"),
        (&["path", "x", "--undo"][..], "cli/unknown-flag"),
        (&["new", "x", "--threads"][..], "cli/flag-missing-value"),
    ] {
        let args = [&["ws", "--json"][..], tail].concat();
        assert_refusal(&ckpt(&scratch.0, &args), 2, code);
    }
    let refuse_list = |tail: &[&str]| {
        let args = [&["ws", "list", "--json", "--lock-timeout=1"][..], tail].concat();
        assert_refusal(&ckpt(&scratch.0, &args), 2, "cli/usage")
    };
    let stale = refuse_list(&["--stale"]);
    assert_eq!(stale, refuse_list(&["--stale="]));
    let bad_timeout = refuse_list(&["--lock-timeout=bad"]);
    assert_eq!(
        field(field(&bad_timeout, "details"), "value").as_str(),
        Some("bad")
    );
    for invalid in ["extra", "--stale", "--stale="] {
        assert_eq!(bad_timeout, refuse_list(&[invalid, "--lock-timeout=bad"]));
    }
    for tail in [
        &["list", "--", "extra"][..],
        &["path", "Agent", "--", "extra"],
        &["release", "Agent", "--", "--undo"],
    ] {
        let args = [&["ws", "--json"][..], tail].concat();
        assert_refusal(&ckpt(&scratch.0, &args), 2, "cli/usage");
    }
    assert!(listing(&scratch.0).is_empty());
}
