//! Machine-readable outcomes. With `--json` every outcome of every verb
//! prints exactly one JSON document on stdout and nothing else there; a
//! refusal is the envelope `{"ok":false,"code","message","exit","details"}`
//! and the human line goes to stderr. Without `--json` a refusal is one plain
//! `REFUSED [code] message` line plus at most one hint line, never a raw JSON
//! blob. Usage errors (unknown command, unknown or valueless flag, wrong
//! arguments) exit 2 and never dump the usage text.

use std::path::PathBuf;
use std::process::Command;

use checkpoint_format::{canonicalize, JsonObject, JsonValue};

use super::support::BIN;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

struct Fixture {
    base: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let base =
            std::env::temp_dir().join(format!("ckpt-json-errors-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("project")).unwrap();
        std::fs::write(base.join("project").join("f.txt"), "hello\n").unwrap();
        let fixture = Fixture { base };
        let init = fixture.run(&["init", "--project", "p"]);
        assert_eq!(init.code, 0, "{}", init.stderr);
        let save = fixture.run(&["save", "--files", "--root", "."]);
        assert_eq!(save.code, 0, "{}", save.stderr);
        fixture
    }

    fn project(&self) -> PathBuf {
        self.base.join("project")
    }

    /// A second working tree, for `ws adopt` (the project itself is refused).
    fn tree(&self) -> PathBuf {
        let tree = self.base.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        tree
    }

    fn run(&self, args: &[&str]) -> Run {
        let output = Command::new(BIN)
            .current_dir(self.project())
            .args(args)
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .output()
            .expect("spawn ckpt");
        Run {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// A lock held by a process on another machine: never judged dead, so a
    /// writer waits it out. Planted only for the cases that name it
    /// (`{LOCKED}` as their first argument), removed afterwards.
    fn with_lock<T>(&self, locked: bool, run: impl FnOnce() -> T) -> T {
        let path = self.project().join(".checkpoints").join("lock.json");
        if locked {
            std::fs::write(
                &path,
                "{\"command\":\"checkpoint\",\"host\":\"some-other-machine\",\"pid\":1,\"started_at\":\"2026-10-21T00:00:00.000Z\"}",
            )
            .unwrap();
        }
        let out = run();
        if locked {
            let _ = std::fs::remove_file(&path);
        }
        out
    }

    /// `{NOSTORE}` and `{PROJECT}` expand to paths in this fixture.
    fn expand(&self, args: &[&str]) -> Vec<String> {
        args.iter()
            .map(|arg| {
                arg.replace(
                    "{NOSTORE}",
                    &self.base.join("nostore").display().to_string(),
                )
                .replace("{PROJECT}", &self.project().display().to_string())
                .replace("{TREE}", &self.tree().display().to_string())
            })
            .collect()
    }

    fn run_case(&self, args: &[&str], json: bool) -> Run {
        let locked = args.first() == Some(&"{LOCKED}");
        let args = if locked { &args[1..] } else { args };
        self.with_lock(locked, || self.run_case_unlocked(args, json))
    }

    fn run_case_unlocked(&self, args: &[&str], json: bool) -> Run {
        let mut full = self.expand(args);
        if json {
            // Before any `--`, which would turn it into operand text.
            full.insert(0, "--json".to_string());
        }
        let refs: Vec<&str> = full.iter().map(String::as_str).collect();
        self.run(&refs)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

fn get<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// stdout must be exactly one JSON document and a newline.
fn one_document(run: &Run, context: &str) -> JsonValue {
    assert!(
        run.stdout.ends_with('\n') && !run.stdout.ends_with("\n\n"),
        "{context}: stdout must be one document and a newline, got {:?}\nstderr: {}",
        run.stdout,
        run.stderr
    );
    checkpoint_format::parse_json(&run.stdout).unwrap_or_else(|err| {
        panic!(
            "{context}: stdout is not exactly one JSON document ({err:?}):\n{}\nstderr: {}",
            run.stdout, run.stderr
        )
    })
}

/// (name, args without --json, expected code or None to accept any typed
/// code, expected exit).
const REFUSALS: &[(&str, &[&str], Option<&str>, i32)] = &[
    // No store at all: every store-reading verb refuses the same way.
    (
        "heads",
        &["heads", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "log",
        &["log", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "journal",
        &["journal", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "show",
        &["show", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "graph",
        &["graph", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "verify",
        &["verify", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "prove",
        &["prove", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "ids",
        &["ids", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "reachability",
        &["reachability", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "fork",
        &["fork", "a", "b", "--yes", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "delete",
        &["delete", "a", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "overwrite",
        &["overwrite", "a", "b", "--yes", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "undo",
        &["undo", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "redo",
        &["redo", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "load",
        &["load", "a", "--yes", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "diff",
        &["diff", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "restore",
        &["restore", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "gc",
        &["gc", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "restore-files",
        &["restore-files", "--dry-run", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "ws list",
        &["ws", "list", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "ws adopt",
        &["ws", "adopt", "{PROJECT}", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "ws save",
        &["ws", "save", "a", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "ws reclaim",
        &["ws", "reclaim", "a", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    // The example from the brief.
    (
        "load unknown head",
        &["load", "nope", "--yes"],
        Some("head/missing"),
        1,
    ),
    // Refusals that come from the verb itself, with a store.
    (
        "save of a directory that is not the saved project",
        &["save", "--root", "{PROJECT}/nowhere"],
        Some("save/root-mismatch"),
        1,
    ),
    (
        "take bad ref",
        &["take", "nope", "--yes", "--", "x"],
        Some("record/bad-reference"),
        1,
    ),
    (
        "delete unknown head",
        &["delete", "nope"],
        Some("head/missing"),
        1,
    ),
    (
        "show unknown ref",
        &["show", "nope"],
        Some("record/bad-reference"),
        1,
    ),
    (
        "diff unknown ref",
        &["diff", "nope"],
        Some("record/bad-reference"),
        1,
    ),
    (
        "size-report missing root",
        &["size-report", "--root", "{PROJECT}/nowhere"],
        Some("ENOENT"),
        1,
    ),
    (
        "ws status missing path",
        &["ws", "status", "{PROJECT}/nowhere"],
        Some("ws/no-such-path"),
        1,
    ),
    (
        "ws save unknown workspace",
        &["ws", "save", "nope"],
        Some("ws/no-such-workspace"),
        1,
    ),
    (
        "ws reclaim unknown workspace",
        &["ws", "reclaim", "nope"],
        Some("ws/no-such-workspace"),
        1,
    ),
    (
        "ws adopt missing path",
        &["ws", "adopt", "{PROJECT}/nowhere"],
        Some("ws/no-such-path"),
        1,
    ),
    // `upgrade`: no store, a misspelt flag, and a busy store.
    (
        "upgrade without a store",
        &["upgrade", "--store", "{NOSTORE}"],
        Some("cli/no-project"),
        1,
    ),
    (
        "upgrade misspelt repack",
        &["upgrade", "--repak"],
        Some("cli/unknown-flag"),
        2,
    ),
    (
        "upgrade into a busy store",
        &["{LOCKED}", "upgrade", "--repack", "--lock-timeout", "0"],
        Some("lock/timeout"),
        4,
    ),
    // A busy store: exit 4, retryable.
    (
        "save into a busy store",
        &[
            "{LOCKED}",
            "save",
            "--files",
            "--root",
            ".",
            "--lock-timeout",
            "0",
        ],
        Some("lock/timeout"),
        4,
    ),
    // Usage errors exit 2.
    (
        "unknown command",
        &["bogus"],
        Some("cli/unknown-command"),
        2,
    ),
    (
        "flag without value",
        &["log", "--limit"],
        Some("cli/flag-missing-value"),
        2,
    ),
    (
        "unknown flag",
        &["heads", "--jsno"],
        Some("cli/unknown-flag"),
        2,
    ),
    (
        "misspelt dry-run",
        &["load", "main", "--dryrun", "--yes"],
        Some("cli/unknown-flag"),
        2,
    ),
    (
        "bad limit",
        &["log", "--limit", "abc"],
        Some("cli/usage"),
        2,
    ),
    ("ws without subcommand", &["ws"], Some("cli/usage"), 2),
    ("delete without head", &["delete"], Some("cli/usage"), 2),
    (
        "ws reclaim without target",
        &["ws", "reclaim"],
        Some("cli/usage"),
        2,
    ),
];

#[test]
fn every_refusal_is_one_envelope_on_stdout_and_one_line_on_stderr() {
    let fixture = Fixture::new("refusals");
    for (name, args, want_code, want_exit) in REFUSALS {
        // `ckpt ws ...` answers `cli/unsupported-on-windows` on Windows
        // before any of these checks apply (tests/windows_scope.rs).
        if cfg!(windows) && args.first() == Some(&"ws") {
            continue;
        }
        let json = fixture.run_case(args, true);
        let context = format!("{name} {args:?} --json");
        let doc = one_document(&json, &context);
        assert_eq!(
            get(&doc, "ok"),
            Some(&JsonValue::Bool(false)),
            "{context}: {doc:?}"
        );
        let code = get(&doc, "code")
            .and_then(JsonValue::as_str)
            .unwrap_or_else(|| panic!("{context}: envelope has no code: {doc:?}"));
        if let Some(want) = want_code {
            assert_eq!(code, *want, "{context}");
        }
        let message = get(&doc, "message")
            .and_then(JsonValue::as_str)
            .unwrap_or_else(|| panic!("{context}: envelope has no message"));
        assert!(!message.is_empty(), "{context}");
        assert_eq!(
            get(&doc, "exit").and_then(JsonValue::as_int),
            Some(i64::from(*want_exit)),
            "{context}: envelope exit"
        );
        assert_eq!(
            json.code, *want_exit,
            "{context}: process exit\n{}",
            json.stderr
        );
        assert!(
            get(&doc, "details").is_some_and(|d| d.as_object().is_some()),
            "{context}: details must be an object"
        );
        // Human text goes to stderr, and only there.
        assert!(
            json.stderr
                .starts_with(&format!("REFUSED [{code}] {message}")),
            "{context}: stderr {:?}",
            json.stderr
        );
        assert!(
            !json.stdout.contains("REFUSED"),
            "{context}: {}",
            json.stdout
        );

        // The same refusal without --json: a plain line, at most one hint.
        let text = fixture.run_case(args, false);
        let context = format!("{name} {args:?}");
        assert_eq!(text.code, *want_exit, "{context}");
        assert!(
            text.stdout.is_empty(),
            "{context}: stdout {:?}",
            text.stdout
        );
        let lines: Vec<&str> = text.stderr.lines().collect();
        assert!(
            lines
                .first()
                .is_some_and(|l| l.starts_with(&format!("REFUSED [{code}] "))),
            "{context}: {:?}",
            text.stderr
        );
        assert!(
            lines.len() <= 2,
            "{context}: a refusal is one line plus at most one hint line, got {:?}",
            text.stderr
        );
        if let Some(hint) = lines.get(1) {
            assert!(hint.starts_with("hint: "), "{context}: {hint:?}");
        }
        assert!(
            !text
                .stderr
                .lines()
                .any(|l| l.trim_start().starts_with(['{', '}'])),
            "{context}: raw JSON in a plain refusal: {:?}",
            text.stderr
        );
    }
}

#[test]
fn usage_errors_do_not_dump_the_usage_text() {
    let fixture = Fixture::new("usage");
    let out = fixture.run(&["bogus"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("ckpt --help"), "{}", out.stderr);
    assert!(
        out.stderr.lines().count() <= 2 && out.stderr.len() < 300,
        "unknown command must be short, got:\n{}",
        out.stderr
    );
    assert!(out.stdout.is_empty());
    let out = fixture.run(&["log", "--limit"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("ckpt --help"), "{}", out.stderr);
}

/// Success keeps its current document shape: no `ok` key is added (several
/// documents are arrays, and the shapes are pinned by the conformance
/// corpus); the exit code is the success signal.
const SUCCESSES: &[(&str, &[&str])] = &[
    ("heads", &["heads"]),
    ("log", &["log"]),
    ("journal", &["journal"]),
    ("show", &["show"]),
    ("graph", &["graph"]),
    ("verify", &["verify"]),
    ("ids", &["ids"]),
    ("reachability", &["reachability"]),
    ("size-report", &["size-report", "--root", "."]),
    ("diff", &["diff", "--root", "."]),
    ("ws list", &["ws", "list"]),
    ("ws status", &["ws", "status", "."]),
    ("ws adopt", &["ws", "adopt", "{TREE}"]),
    ("save unchanged", &["save", "--files", "--root", "."]),
    ("gc dry run", &["gc", "--dry-run"]),
    ("help", &["help"]),
    ("no command", &[]),
];

#[test]
fn every_success_is_exactly_one_document_on_stdout() {
    let fixture = Fixture::new("successes");
    for (name, args) in SUCCESSES {
        if cfg!(windows) && args.first() == Some(&"ws") {
            continue; // refused on Windows (tests/windows_scope.rs)
        }
        let run = fixture.run_case(args, true);
        let context = format!("{name} {args:?} --json");
        assert_eq!(run.code, 0, "{context}: {}", run.stderr);
        let doc = one_document(&run, &context);
        assert_ne!(
            get(&doc, "ok"),
            Some(&JsonValue::Bool(false)),
            "{context}: a success must not look like a refusal"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_refusal_that_had_already_printed_a_plan_is_still_one_document() {
    // `ws reclaim` prints its plan and then refuses for want of --yes. Under
    // --json the plan rides inside the single envelope as `details.document`.
    let fixture = Fixture::new("plan-then-refusal");
    let tree = fixture.base.join("tree");
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::write(tree.join("a.txt"), "a\n").unwrap();
    let adopt = fixture.run(&["ws", "adopt", &tree.display().to_string(), "--name", "t"]);
    assert_eq!(adopt.code, 0, "{}", adopt.stderr);
    let run = fixture.run(&["ws", "reclaim", "t", "--json"]);
    let doc = one_document(&run, "ws reclaim without --yes");
    assert_eq!(get(&doc, "ok"), Some(&JsonValue::Bool(false)));
    assert_eq!(run.code, 1, "{}", run.stderr);
    let plan = get(&doc, "details")
        .and_then(|d| get(d, "document"))
        .unwrap_or_else(|| panic!("the plan must survive inside the envelope: {doc:?}"));
    assert!(get(plan, "verdict").is_some(), "{plan:?}");
    assert!(tree.join("a.txt").exists(), "nothing may be deleted");
}

#[test]
fn a_load_awaiting_yes_names_what_it_would_delete_without_json() {
    let fixture = Fixture::new("load-human");
    std::fs::write(
        fixture.project().join("extra.txt"),
        "extra
",
    )
    .unwrap();
    let out = fixture.run(&["load", "main"]);
    assert_eq!(out.code, 1, "{}", out.stderr);
    assert!(out
        .stderr
        .starts_with("REFUSED [ceremony/confirmation-required]"));
    assert!(out.stderr.contains("--dry-run"), "{}", out.stderr);
    assert!(
        out.stdout.contains("delete: extra.txt (6 bytes)"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("in no checkpoint yet: extra.txt"),
        "{}",
        out.stdout
    );
    assert!(!out.stderr.contains('{'));
    assert!(fixture.project().join("extra.txt").exists());
}

/// With `--json` the detail is in the envelope on stdout, so stderr must not
/// tell the reader to re-run with `--json`; without it, that hint stays.
#[test]
fn the_json_hint_is_only_offered_when_json_was_not_asked_for() {
    let fixture = Fixture::new("json-hint");
    let args = [
        "{LOCKED}",
        "save",
        "--files",
        "--root",
        ".",
        "--lock-timeout",
        "0",
    ];
    let json = fixture.run_case(&args, true);
    assert_eq!(json.code, 4, "{}", json.stderr);
    assert!(
        json.stderr.starts_with("REFUSED [lock/timeout] "),
        "{:?}",
        json.stderr
    );
    assert!(
        !json.stderr.contains("--json"),
        "no hint to re-run with --json under --json: {:?}",
        json.stderr
    );
    let text = fixture.run_case(&args, false);
    assert!(
        text.stderr
            .contains("hint: re-run with --json for the details"),
        "{:?}",
        text.stderr
    );
}

#[test]
fn gc_refuses_a_bad_record_id_that_collides_with_an_old_journal_walk_key() {
    let fixture = Fixture::new("gc-journal-nul");
    let store = fixture.project().join(".checkpoints");
    let head = checkpoint_format::parse_json(
        &std::fs::read_to_string(store.join("heads/main.json")).unwrap(),
    )
    .unwrap();
    let head = head.as_object().unwrap();
    let valid_id = head
        .get("checkpoint_id")
        .and_then(JsonValue::as_str)
        .unwrap();
    let bad_id = format!("{valid_id}\0journal:save:valid");
    let snapshot = |name, id: &str| {
        JsonValue::Object(JsonObject::from([(
            "heads",
            JsonValue::Object(JsonObject::from([(
                name,
                JsonValue::Object(JsonObject::from([("checkpoint_id", JsonValue::from(id))])),
            )])),
        )]))
    };
    // Forward is visited first. Its old NUL-delimited key matched the
    // inverse root's key, so the walk skipped validation of the bad ID.
    let row = JsonValue::Object(JsonObject::from([
        ("seq", JsonValue::Int(1)),
        ("kind", JsonValue::from("command")),
        ("command", JsonValue::from("save")),
        ("ts", head.get("updated_at").unwrap().clone()),
        ("inverse", snapshot("broken", &bad_id)),
        ("forward", snapshot("valid\0journal:save:broken", valid_id)),
    ]));
    let journal = store.join("journal.jsonl");
    let journal_bytes = format!("{}\n", canonicalize(&row).unwrap());
    std::fs::write(&journal, &journal_bytes).unwrap();

    let preview = fixture.run(&["gc", "--dry-run", "--json"]);
    assert_eq!(preview.code, 1, "{}{}", preview.stdout, preview.stderr);
    let refusal = checkpoint_format::parse_json(preview.stdout.trim()).unwrap();
    let response = refusal.as_object().unwrap();
    assert_eq!(
        response.get("code").and_then(JsonValue::as_str),
        Some("gc/cannot-assess")
    );
    let details = response
        .get("details")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(
        details.get("reason").and_then(JsonValue::as_str),
        Some("record-unreadable")
    );
    let record = details
        .get("detail")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(
        record.get("id").and_then(JsonValue::as_str),
        Some(bad_id.as_str())
    );
    assert_eq!(
        record.get("code").and_then(JsonValue::as_str),
        Some("record/bad-id")
    );
    assert_eq!(std::fs::read_to_string(journal).unwrap(), journal_bytes);
}

#[test]
fn verify_separates_unknown_schemas_from_damage_and_success() {
    let fixture = Fixture::new("verify-schema");
    let store = fixture.project().join(".checkpoints");
    let head_path = store.join("heads/main.json");
    let original_head = std::fs::read(&head_path).unwrap();
    let mut head = checkpoint_format::parse_json_bytes(&original_head)
        .unwrap()
        .into_object()
        .unwrap();
    head.set("schema_version", JsonValue::from("99.0"));
    std::fs::write(&head_path, canonicalize(&JsonValue::Object(head)).unwrap()).unwrap();
    let verify = fixture.run(&["verify", "--json"]);
    assert_eq!(verify.code, 3, "{}{}", verify.stdout, verify.stderr);
    let report = one_document(&verify, "unsupported head schema");
    assert_eq!(
        report
            .as_object()
            .unwrap()
            .get("state")
            .and_then(JsonValue::as_str),
        Some("unknown-schema")
    );
    // The human footer names the newer schema as the cause, with or without
    // --quick, never "--quick did not read the contents".
    for args in [&["verify", "--quick"][..], &["verify"][..]] {
        let human = fixture.run(args);
        assert_eq!(human.code, 3, "{args:?}: {}{}", human.stdout, human.stderr);
        assert!(
            human.stdout.contains("written by a newer version of ckpt"),
            "{args:?}: {}",
            human.stdout
        );
        assert!(
            !human.stdout.contains("--quick did not read the contents"),
            "{args:?}: {}",
            human.stdout
        );
    }
    std::fs::write(head_path, original_head).unwrap();

    let config_path = store.join("store.json");
    let mut config = checkpoint_format::parse_json_bytes(&std::fs::read(&config_path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    let original = config.clone();
    for version in [Some(JsonValue::from("x.0")), Some(JsonValue::Null), None] {
        config = original.clone();
        config.remove("schema_version");
        if let Some(version) = version {
            config.set("schema_version", version);
        }
        std::fs::write(
            &config_path,
            canonicalize(&JsonValue::Object(config.clone())).unwrap(),
        )
        .unwrap();
        let verify = fixture.run(&["verify", "--json"]);
        assert_eq!(verify.code, 1, "{}{}", verify.stdout, verify.stderr);
        assert_eq!(
            one_document(&verify, "tampered config")
                .as_object()
                .unwrap()
                .get("code")
                .and_then(JsonValue::as_str),
            Some("store/config-tampered")
        );
    }

    std::fs::write(
        &config_path,
        r#"{"schema_version":"3.0","project":{"id":"demo"}}"#,
    )
    .unwrap();
    let verify = fixture.run(&["verify", "--json"]);
    assert_eq!(verify.code, 3, "{}{}", verify.stdout, verify.stderr);
    let error = checkpoint_format::parse_json(&verify.stdout).unwrap();
    assert_eq!(
        error
            .as_object()
            .unwrap()
            .get("code")
            .and_then(JsonValue::as_str),
        Some("verify/unknown-store-schema")
    );

    // A config the system will not open is not evidence of damage.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |bits| std::fs::Permissions::from_mode(bits);
        std::fs::set_permissions(&config_path, mode(0o000)).unwrap();
        // Root reads it anyway.
        let readable = std::fs::read(&config_path).is_ok();
        let verify = fixture.run(&["verify", "--json"]);
        std::fs::set_permissions(&config_path, mode(0o644)).unwrap();
        assert_eq!(verify.code, 3, "{}{}", verify.stdout, verify.stderr);
        if !readable {
            let error = checkpoint_format::parse_json(&verify.stdout).unwrap();
            let error = error.as_object().unwrap();
            assert_eq!(
                error.get("code").and_then(JsonValue::as_str),
                Some("verify/store-unreadable")
            );
        }

        // A file where the store belongs is damage, not a failed look.
        let moved = store.with_extension("moved");
        std::fs::rename(&store, &moved).unwrap();
        std::fs::write(&store, "").unwrap();
        let verify = fixture.run(&["verify", "--json"]);
        assert_eq!(verify.code, 1, "{}{}", verify.stdout, verify.stderr);
    }
}
