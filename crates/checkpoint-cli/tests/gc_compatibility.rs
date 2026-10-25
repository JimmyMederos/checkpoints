//! Compiled CLI compatibility checks with real stranded record/blob/pack
//! transitions. No JS oracle, ignored cases, or new production seam.

#[path = "../../checkpoint-store/tests/gc/compat_support.rs"]
mod support;

use checkpoint_format::{canonicalize, parse_json, stamp_config, JsonValue};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use support::{Fixture, Issue, NOW, PROJECT, RUN};

const SEAM: &str = "gc:authority-opened-before-lock";
const ENGAGEMENT_TIMEOUT: Duration = Duration::from_secs(15);
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(5);

fn command(fixture: &Fixture, consented: bool, project: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ckpt"));
    command
        .arg("gc")
        .arg("--store")
        .arg(&fixture.root)
        .arg("--project")
        .arg(project)
        .arg("--json")
        .env("CHECKPOINT_RS_NOW_MS", NOW)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_CRASH_AT")
        .env_remove("CHECKPOINT_ALLOW_PAUSE_POINTS")
        .env_remove("CHECKPOINT_PAUSE_AT")
        .env_remove("CHECKPOINT_PAUSE_SIGNAL")
        .env_remove("CHECKPOINT_PAUSE_RELEASE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if consented {
        command.arg("--yes");
    }
    command
}

/// The child stays owned through engagement, fixture changes and completion.
/// Panic/timeout cleanup kills and reaps only this child. Output pipes are
/// read only after try_wait reports exit, or after timeout kill + wait.
struct OwnedChild(Option<Child>);

impl OwnedChild {
    fn spawn(command: &mut Command) -> Self {
        Self(Some(command.spawn().expect("spawn compiled ckpt")))
    }

    fn id(&self) -> u32 {
        self.0.as_ref().unwrap().id()
    }

    fn exited(&mut self) -> bool {
        self.0
            .as_mut()
            .unwrap()
            .try_wait()
            .expect("poll owned ckpt")
            .is_some()
    }

    fn kill_and_reap(&mut self) {
        if let Some(child) = self.0.as_mut() {
            // A natural exit can race kill. wait must still reap that child.
            let _ = child.kill();
            child.wait().expect("reap owned ckpt after kill");
        }
    }

    /// Call only after observing exit or completing kill_and_reap.
    fn exited_output(&mut self) -> Output {
        self.0
            .take()
            .unwrap()
            .wait_with_output()
            .expect("read exited ckpt output")
    }

    fn finish(mut self) -> Output {
        let deadline = Instant::now() + COMPLETION_TIMEOUT;
        let timed_out = loop {
            if self.exited() {
                break false;
            }
            if Instant::now() >= deadline {
                self.kill_and_reap();
                break true;
            }
            std::thread::sleep(POLL);
        };
        let output = self.exited_output();
        assert!(
            !timed_out,
            "compiled ckpt timed out (killed and reaped): {output:?}"
        );
        output
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn run(fixture: &Fixture, consented: bool, project: &str) -> (u32, Output) {
    let child = OwnedChild::spawn(&mut command(fixture, consented, project));
    (child.id(), child.finish())
}

fn assert_refusal(output: &Output, code: &str) {
    assert!(
        !output.status.success(),
        "refusal unexpectedly succeeded: {output:?}"
    );
    let text = std::str::from_utf8(&output.stdout).expect("UTF-8 CLI output");
    let value = parse_json(text)
        .unwrap_or_else(|error| panic!("CLI did not emit one JSON refusal: {error:?}; {output:?}"));
    let row = value.as_object().expect("JSON refusal object");
    assert_eq!(row.get("ok"), Some(&JsonValue::Bool(false)), "{output:?}");
    assert_eq!(
        row.get("code").and_then(JsonValue::as_str),
        Some(code),
        "{output:?}"
    );
    assert_eq!(
        row.get("exit").and_then(JsonValue::as_int),
        output.status.code().map(i64::from),
        "{output:?}"
    );
    let expected_exit = if code == "store/config-unreadable" {
        3
    } else {
        1
    };
    assert_eq!(output.status.code(), Some(expected_exit), "{output:?}");
}

fn initial_refusal(issue: Issue) {
    for consented in [false, true] {
        let fixture = Fixture::new();
        issue.apply(&fixture);
        let before = fixture.inventory();
        let (pid, output) = run(&fixture, consented, issue.project());
        assert_refusal(&output, issue.code(true));
        fixture.assert_unchanged(&before, consented.then_some(pid));
    }
}

macro_rules! initial_refusal_case {
    ($name:ident, $issue:ident) => {
        #[test]
        fn $name() {
            initial_refusal(Issue::$issue);
        }
    };
}

initial_refusal_case!(
    unsupported_config_preserves_pending_transitions,
    Unsupported
);
initial_refusal_case!(tampered_config_preserves_pending_transitions, Tampered);
initial_refusal_case!(malformed_config_preserves_pending_transitions, Malformed);
initial_refusal_case!(missing_config_preserves_pending_transitions, Missing);
initial_refusal_case!(
    foreign_project_preserves_pending_transitions,
    ForeignProject
);
initial_refusal_case!(
    invalid_rescue_limit_preserves_pending_transitions,
    RescueLimit
);
initial_refusal_case!(invalid_rescue_age_preserves_pending_transitions, RescueAge);

#[test]
fn supported_consented_cli_recovers_all_pending_object_kinds() {
    let fixture = Fixture::new();
    let (_, output) = run(&fixture, true, PROJECT);
    assert!(output.status.success(), "supported GC failed: {output:?}");
    let value = parse_json(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
    assert_eq!(
        value.as_object().and_then(|row| row.get("consented")),
        Some(&JsonValue::Bool(true)),
        "{output:?}"
    );
    fixture.assert_recovered();
    assert!(fixture.root.join(format!("gc/{RUN}/done.json")).is_file());
}

#[test]
fn supported_preview_refuses_incomplete_roots_without_recovering() {
    let fixture = Fixture::new();
    let before = fixture.inventory();
    // The main head's record is stranded. Preview cannot produce a complete
    // mark and must refuse rather than quietly repairing the store first.
    let (_, output) = run(&fixture, false, PROJECT);
    assert_refusal(&output, "gc/cannot-assess");
    fixture.assert_unchanged(&before, None);
}

/// Signal/release paths are outside the checkpoint store so a GC inventory
/// cannot mistake harness state for product effects. A fresh directory and
/// process/counter suffix prevent reuse; Drop removes only our created tree.
struct Rendezvous {
    root: PathBuf,
    signal: PathBuf,
    release: PathBuf,
}

impl Rendezvous {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "ckpt-gc-cli-rendezvous-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).expect("create fresh rendezvous directory");
        Self {
            signal: root.join("engaged.json"),
            release: root.join("release"),
            root,
        }
    }

    fn start(&self, fixture: &Fixture) -> OwnedChild {
        assert!(!self.signal.exists() && !self.release.exists());
        let mut command = command(fixture, true, PROJECT);
        command
            .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
            .env("CHECKPOINT_PAUSE_AT", SEAM)
            .env("CHECKPOINT_PAUSE_SIGNAL", &self.signal)
            .env("CHECKPOINT_PAUSE_RELEASE", &self.release);
        OwnedChild::spawn(&mut command)
    }

    fn await_engagement(&self, child: &mut OwnedChild) {
        let deadline = Instant::now() + ENGAGEMENT_TIMEOUT;
        loop {
            let engaged = match fs::read_to_string(&self.signal) {
                Ok(text) => parse_json(&text).ok().is_some_and(|value| {
                    value.as_object().is_some_and(|row| {
                        row.get("event").and_then(JsonValue::as_str) == Some("pause-point-engaged")
                            && row.get("point").and_then(JsonValue::as_str) == Some(SEAM)
                    })
                }),
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => panic!("read engagement receipt: {error}"),
            };
            if child.exited() {
                let output = child.exited_output();
                panic!("compiled CLI exited before a live {SEAM} rendezvous: {output:?}");
            }
            if engaged {
                assert!(!self.release.exists(), "release existed before engagement");
                return;
            }
            if Instant::now() >= deadline {
                // Reap before any output read. Drop also handles earlier
                // assertion/read failures while this child remains owned.
                child.kill_and_reap();
                let output = child.exited_output();
                panic!(
                    "compiled CLI never supplied its exact {SEAM} engagement receipt \
                     (killed and reaped): {output:?}"
                );
            }
            // Only receipt content establishes engagement; polling delay
            // supplies backoff and never substitutes for the handshake.
            std::thread::sleep(POLL);
        }
    }
}

impl Drop for Rendezvous {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn changed_after_cli_validation(issue: Issue) {
    let fixture = Fixture::new();
    let rendezvous = Rendezvous::new();
    assert!(!rendezvous.root.starts_with(&fixture.root));
    let before = fixture.inventory();
    let mut child = rendezvous.start(&fixture);
    let pid = child.id();
    rendezvous.await_engagement(&mut child);
    // Reaching this library seam proves crate::open already accepted the
    // original CLI configuration/project. No recovery occurs before this seam.
    fixture.assert_unchanged(&before, None);
    match issue {
        Issue::Unsupported => issue.apply(&fixture),
        Issue::ForeignProject => {
            let path = fixture.root.join("store.json");
            let mut config = parse_json(&fs::read_to_string(&path).unwrap())
                .unwrap()
                .into_object()
                .unwrap();
            config.set("project_id", JsonValue::from("changed-after-cli-open"));
            fs::write(
                path,
                canonicalize(&JsonValue::Object(stamp_config(&config).unwrap())).unwrap(),
            )
            .unwrap();
        }
        _ => unreachable!("only the two declared post-validation mutations"),
    }
    let changed = fixture.inventory();
    fixture.assert_stranded();
    fs::write(&rendezvous.release, b"release").unwrap();
    let output = child.finish();
    assert_refusal(&output, issue.code(true));
    fixture.assert_unchanged(&changed, Some(pid));
}

#[test]
fn unsupported_config_after_cli_validation_refuses_before_recovery() {
    changed_after_cli_validation(Issue::Unsupported);
}

#[test]
fn restamped_foreign_project_after_cli_validation_refuses_before_recovery() {
    changed_after_cli_validation(Issue::ForeignProject);
}
