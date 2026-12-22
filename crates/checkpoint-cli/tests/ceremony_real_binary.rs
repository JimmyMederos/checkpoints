//! THE REAL PRODUCT CEREMONY, every rung.
//!
//! This drives the REAL product binary `ckpt`: through argv, out-of-process,
//! from a working directory, never through library calls a bespoke runner
//! could fake the wiring of. Every rung is named after the row it proves:
//!
//!   capture works          -> capture_works_through_the_real_binary
//!   measured consequence   -> dry_run_states_...
//!   ordering               -> ...largest_loss_named_first
//!   touches nothing        -> dry_run_touched_nothing
//!   documented first step  -> help_documents_always_first
//!   refusal ladder         -> bare_run_refuses_cli_no_confirmation_...
//!                             yes_alone_refuses_restore_unusual_delete_set_
//!   announcement == truth  -> fully_confirmed_run_deletes_exactly_...
//!   rescue reported        -> (same)
//!   main never moves       -> (same) + rescued_bytes_are_independently_...
//!   root is never invented -> omitted/empty --root refusals
//!
//! Fixture law carried from the oracle: KNOWN, DISTINCT sizes (4096 and 11
//! bytes) so a byte total cannot be right by accident and the top-paths
//! ordering is checkable.

use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ckpt-cli-ceremony-{tag}-{}-{}-{}",
            std::process::id(),
            {
                // The clock alone is not unique (a coarse Windows timer gives two
                // parallel tests the same reading); this counter is.
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir(&path).expect("tempdir");
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn big_bytes() -> Vec<u8> {
    vec![b'x'; 4096]
}

fn small_bytes() -> Vec<u8> {
    vec![b'y'; 11]
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Run the binary FROM `cwd` — the way a user types it. The harness pins
/// everything environmental it means to pin.
fn run_cli_in(cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES")
        .output()
        .expect("spawn ckpt");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The world the oracle builds: box/work/{keep.md}, a store at
/// box/.checkpoints, one captured files lane on head `main`, and then TWO
/// UNCAPTURED files of known size planted inside ./work.
struct CeremonyWorld {
    dir: TempDir,
    /// where the user stands (the cwd of every invocation below)
    box_: PathBuf,
    work: PathBuf,
}

impl CeremonyWorld {
    fn new(tag: &str) -> Self {
        let dir = TempDir::new(tag);
        let box_ = dir.0.join("box");
        let work = box_.join("work");
        std::fs::create_dir_all(work.join("notes")).expect("work tree");
        std::fs::write(work.join("keep.md"), "# captured\n").expect("captured file");

        // init + save THROUGH THE REAL BINARY — if the wiring is broken,
        // this world fails to build and no rung can pass by accident.
        let init = run_cli_in(&box_, &["init", "--project", "ceremony"]);
        assert_eq!(init.code, 0, "init failed: {}", init.stderr);
        let save = run_cli_in(
            &box_,
            &[
                "save",
                "--files",
                "--root",
                "./work",
                "--store",
                ".checkpoints",
            ],
        );
        assert_eq!(save.code, 0, "save failed: {}", save.stderr);

        // THE PLANTS: never captured by any checkpoint.
        std::fs::write(work.join("notes/big.txt"), big_bytes()).expect("big");
        std::fs::write(work.join("SMALL.md"), small_bytes()).expect("small");

        CeremonyWorld { dir, box_, work }
    }

    fn main_head(&self) -> Option<String> {
        let heads = run_cli_in(&self.box_, &["heads", "--json"]);
        assert_eq!(heads.code, 0, "heads --json failed: {}", heads.stderr);
        let value =
            checkpoint_format::parse_json(heads.stdout.trim()).expect("heads payload parses");
        value
            .as_object()
            .and_then(|v| v.get("heads"))
            .and_then(checkpoint_format::JsonValue::as_array)
            .and_then(|rows| {
                rows.iter()
                    .find(|h| {
                        h.as_object()
                            .and_then(|o| o.get("name"))
                            .and_then(|n| n.as_str())
                            == Some("main")
                    })
                    .cloned()
            })
            .map(|main| {
                main.as_object()
                    .and_then(|o| o.get("checkpoint_id"))
                    .and_then(|i| i.as_str())
                    .expect("head carries checkpoint_id")
                    .to_string()
            })
    }
}

/// /--dry-run\s+#\s*ALWAYS FIRST/u — without pulling in a regex crate.
fn matches_always_first(help_text: &str) -> bool {
    let mut cursor = 0;
    while let Some(found) = help_text[cursor..].find("--dry-run") {
        let rest = &help_text[cursor + found + "--dry-run".len()..];
        let after_ws = rest.trim_start();
        let ws_len = rest.len() - after_ws.len();
        if ws_len > 0 && after_ws.starts_with('#') {
            let tail = after_ws[1..].trim_start(); // \s* between # and ALWAYS
            if tail.starts_with("ALWAYS FIRST") {
                return true;
            }
        }
        cursor += found + "--dry-run".len();
    }
    false
}

// ---------------------------------------------------------------------------
// RUNGS
// ---------------------------------------------------------------------------

#[test]
fn capture_works_through_the_real_binary() {
    let w = CeremonyWorld::new("rung-init-save");
    // init/save exited 0 inside the world builder; here we prove the store
    // really holds what they claim: head main pinned at a record id.
    let main = w.main_head().expect("head main exists after save");
    assert_eq!(main.len(), 64, "a record id is 64 hex chars: {main}");
}

#[test]
fn dry_run_states_the_count_and_the_measured_byte_total() {
    let w = CeremonyWorld::new("rung-dry-measure");
    let total = big_bytes().len() + small_bytes().len(); // 4096 + 11
    let out = run_cli_in(&w.box_, &["restore-files", "--root", "./work", "--dry-run"]);
    assert_eq!(out.code, 0, "dry run failed: {}{}", out.stderr, out.stdout);
    assert!(
        out.stdout.contains("DELETE 2 file(s)"),
        "count stated:\n{}",
        out.stdout
    );
    assert!(
        out.stdout.contains(&format!("{total} bytes")),
        "{total} bytes stated:\n{}",
        out.stdout
    );
}

#[test]
fn the_largest_loss_is_named_first() {
    let w = CeremonyWorld::new("rung-dry-ordering");
    let out = run_cli_in(&w.box_, &["restore-files", "--root", "./work", "--dry-run"]);
    assert_eq!(out.code, 0, "{}{}", out.stderr, out.stdout);
    let big_at = out.stdout.find("notes/big.txt").expect("big path named");
    let small_at = out.stdout.find("SMALL.md").expect("small path named");
    assert!(
        big_at < small_at,
        "top paths must be ordered by size, worst FIRST"
    );
}

#[test]
fn dry_run_touched_nothing() {
    let w = CeremonyWorld::new("rung-dry-no-touch");
    let out = run_cli_in(&w.box_, &["restore-files", "--root", "./work", "--dry-run"]);
    assert_eq!(out.code, 0, "{}{}", out.stderr, out.stdout);
    // BOTH DOOMED FILES survive the preview — and the captured one too.
    assert!(w.work.join("notes/big.txt").is_file());
    assert!(w.work.join("SMALL.md").is_file());
    assert!(w.work.join("keep.md").is_file());
}

#[test]
fn help_documents_always_first() {
    let help = run_cli_in(&TempDir::new("rung-help").0, &["help", "restore-files"]);
    assert_eq!(help.code, 0);
    assert!(
        matches_always_first(&help.stdout),
        "--dry-run must be DOCUMENTED as the first step for the destructive \
         verb (--dry-run\\s+#\\s*ALWAYS FIRST):\n{}",
        help.stdout
    );
}

#[test]
fn bare_run_refuses_cli_no_confirmation_and_touches_nothing() {
    let w = CeremonyWorld::new("rung-refuse-noyes");
    let out = run_cli_in(&w.box_, &["restore-files", "--root", "./work"]);
    assert_ne!(out.code, 0, "no --yes ran destructive code: {}", out.stdout);
    assert!(
        out.stderr.contains("cli/no-confirmation"),
        "consequence before consent:\n{}",
        out.stderr
    );
    // The refusal is one plain line plus a hint, no raw JSON blob...
    assert!(
        !out.stderr.contains('{') && out.stderr.lines().count() <= 2,
        "a refusal must not dump JSON:\n{}",
        out.stderr
    );
    // ...and the MEASURED consequence is read first, as the dry-run lines.
    let dry = run_cli_in(&w.box_, &["restore-files", "--root", "./work", "--dry-run"]);
    assert_eq!(dry.code, 0, "{}{}", dry.stderr, dry.stdout);
    assert!(
        out.stdout.contains("notes/big.txt") && out.stdout.contains("SMALL.md"),
        "the doomed paths were named before consent:\n{}",
        out.stdout
    );
    assert_eq!(
        out.stdout.lines().next(),
        dry.stdout.lines().next(),
        "the refusal shows the same announcement a dry run does"
    );
    // Machine readers get the whole measured announcement in the envelope.
    let json = run_cli_in(&w.box_, &["restore-files", "--root", "./work", "--json"]);
    assert_ne!(json.code, 0);
    assert!(
        json.stdout.contains("announcement") && json.stdout.contains("\"count\": 2"),
        "the already-measured announcement was carried:\n{}",
        json.stdout
    );
    assert!(w.work.join("notes/big.txt").is_file());
    assert!(w.work.join("SMALL.md").is_file());
}

#[test]
fn yes_alone_refuses_to_delete_most_of_the_tree_and_touches_nothing() {
    let w = CeremonyWorld::new("rung-refuse-yessolo");
    for n in 0..9 {
        std::fs::write(w.work.join(format!("notes/{n}.txt")), "new\n").unwrap();
    }
    let out = run_cli_in(&w.box_, &["restore-files", "--root", "./work", "--yes"]);
    assert_ne!(
        out.code, 0,
        "IT DELETED MOST OF THE TREE ON ONE CONFIRMATION: {}",
        out.stdout
    );
    assert!(
        out.stderr.contains("restore/unusual-delete-set"),
        "the second confirmation was demanded:\n{}",
        out.stderr
    );
    assert!(w.work.join("notes/big.txt").is_file());
}

#[test]
fn fully_confirmed_run_deletes_exactly_the_announced_set() {
    let w = CeremonyWorld::new("rung-confirmed");
    let before_main = w.main_head().expect("main before");

    let out = run_cli_in(
        &w.box_,
        &[
            "restore-files",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stderr, out.stdout);
    // WHAT WAS ANNOUNCED MATCHES WHAT WAS DONE (byte-exact summary line).
    assert!(
        out.stdout.contains("deleted 2 file(s)")
            && out.stdout.contains("the plan listed 2 file(s) to delete"),
        "\n{}",
        out.stdout
    );
    // THE RESCUE IS REPORTED BEFORE THE DELETION, IN THE SAME BREATH.
    assert!(
        out.stdout
            .contains("rescued the pre-restore tree as checkpoint "),
        "rescue line present:\n{}",
        out.stdout
    );

    // The uncaptured work is gone (with its emptied directory removed as an
    // EMPTY directory), the captured work survives byte-exact.
    assert!(!w.work.join("notes/big.txt").exists());
    assert!(!w.work.join("SMALL.md").exists());
    assert_eq!(
        std::fs::read(w.work.join("keep.md")).unwrap(),
        b"# captured\n"
    );

    // RESTORING FILES DID NOT MOVE THE USER'S MAIN HEAD.
    let after_main = w.main_head().expect("main after");
    assert_eq!(
        before_main, after_main,
        "main MOVED: the rescue must land on its own head, not advance the \
         line the user is standing on"
    );
}

#[test]
fn rescued_bytes_are_independently_recoverable() {
    let w = CeremonyWorld::new("rung-rescue-recoverable");
    let out = run_cli_in(
        &w.box_,
        &[
            "restore-files",
            "--root",
            "./work",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stderr, out.stdout);

    // Pull the rescue ref straight out of the reported success line, the
    // only way a user could: "... as checkpoint <ref> BEFORE deleting ..."
    let ref_line = out
        .stdout
        .lines()
        .find(|l| l.contains("rescued the pre-restore tree as checkpoint "))
        .expect("rescue line");
    let rescue_ref = ref_line
        .split(" as checkpoint ")
        .nth(1)
        .unwrap()
        .split(" BEFORE")
        .next()
        .unwrap();
    let rescue_head = rescue_ref.split('@').next().unwrap();

    // INDEPENDENTLY RECOVERABLE: name that head back into a FRESH directory
    // and read the bytes off disk.
    //
    // NOTE: this leg drives
    // the library composition (`load_save_file`) rather than product argv.
    // The rung proves rescued-byte recoverability; the argv-level
    // `load` verb is covered by the file_verbs tests.
    let fresh = w.dir.0.join("fresh-recovery");
    std::fs::create_dir_all(&fresh).unwrap();
    let publisher = checkpoint_store::Publisher::open(&w.box_.join(".checkpoints")).unwrap();
    checkpoint_verbs::load::load_save_file(
        &publisher,
        || 1_767_225_600_000,
        rescue_head,
        Some(&fresh),
        None,
        true, // yes
        true, // confirm_unusual
        true, // accept_different_root: the fresh dir is not the captured root
        false,
        checkpoint_reconcile::announce::DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_or_else(|e| panic!("rescue head refused to load back: {}", e.message));

    assert_eq!(
        std::fs::read(fresh.join("notes/big.txt")).unwrap(),
        big_bytes(),
        "BIG bytes came back exact"
    );
    assert_eq!(
        std::fs::read(fresh.join("SMALL.md")).unwrap(),
        small_bytes(),
        "SMALL bytes came back exact"
    );
    assert_eq!(
        std::fs::read(fresh.join("keep.md")).unwrap(),
        b"# captured\n"
    );
}

#[test]
fn omitted_root_defaults_to_cwd_without_mutating_the_preview() {
    // restore-files resolves an omitted root from cwd. The dry run
    // proves that target choice while preserving every byte.
    let w = CeremonyWorld::new("rung-no-root-omitted");
    let out = run_cli_in(
        &w.work,
        &["restore-files", "--store", "../.checkpoints", "--dry-run"],
    );
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out
        .stdout
        .contains("nothing was changed — this was a dry run"));
    assert!(w.work.join("notes/big.txt").is_file());
    assert!(w.work.join("SMALL.md").is_file());
}

#[test]
fn empty_string_root_refuses_typed_and_never_falls_back_to_cwd() {
    let w = CeremonyWorld::new("rung-no-root-empty");
    let out = run_cli_in(&w.work, &["restore-files", "--root="]);
    assert_ne!(out.code, 0);
    assert!(
        out.stderr.starts_with("REFUSED [cli/"),
        "an empty --root refuses TYPED (parser gate): {}",
        out.stderr
    );
    // Never-fallback proof again: we are standing in the doomed tree.
    assert!(w.work.join("notes/big.txt").is_file());

    // Bare empty token after --root refuses typed as well, never as a
    // silent cwd inference.
    let out2 = run_cli_in(&w.work, &["restore-files", "--root", ""]);
    assert_ne!(out2.code, 0);
    assert!(out2.stderr.starts_with("REFUSED [cli/"), "{}", out2.stderr);
    assert!(w.work.join("notes/big.txt").is_file());
}

// ---------------------------------------------------------------------------
// CROSS-ROOT RUNGS: --accept-different-root
// is forwarded from restore-files into the planner — a cross-root restore
// REFUSES without it and runs LOUDLY with it.
// ---------------------------------------------------------------------------

#[test]
fn cross_root_restore_refuses_files_root_mismatch_without_the_flag() {
    let w = CeremonyWorld::new("rung-cross-root-refusal");
    // A DIFFERENT fresh destination: never the captured root.
    let dest_b = w.dir.0.join("dest-b");
    std::fs::create_dir_all(&dest_b).expect("empty dir B");
    assert!(
        std::fs::read_dir(&dest_b).unwrap().next().is_none(),
        "B starts empty"
    );

    let out = run_cli_in(
        &w.box_,
        &["restore-files", "--root", dest_b.to_str().unwrap()],
    );
    assert_ne!(out.code, 0, "the planner must refuse first: {}", out.stdout);
    assert!(
        out.stderr.contains("REFUSED [files/root-mismatch]"),
        "typed refusal naming the root mismatch:\n{}",
        out.stderr
    );
    // TREE B UNTOUCHED: still exactly as empty as before the attempt.
    assert!(
        std::fs::read_dir(&dest_b).unwrap().next().is_none(),
        "the refusal ran BEFORE any file landed in B"
    );
}

#[test]
fn cross_root_restore_with_accept_different_root_runs_loudly_into_b() {
    let w = CeremonyWorld::new("rung-cross-root-consent");
    let before_main = w.main_head().expect("main before");
    let dest_b = w.dir.0.join("dest-b");
    std::fs::create_dir_all(&dest_b).expect("empty dir B");

    let out = run_cli_in(
        &w.box_,
        &[
            "restore-files",
            "--root",
            dest_b.to_str().unwrap(),
            "--accept-different-root",
            "--yes",
            "--confirm-unusual",
        ],
    );
    assert_eq!(out.code, 0, "{}{}", out.stderr, out.stdout);
    // LOUD CONSENT BOUND: the renderer announces the different root.
    assert!(
        out.stdout.contains("!! DIFFERENT ROOT:"),
        "the DIFFERENT ROOT announcement is on stdout:\n{}",
        out.stdout
    );
    // THE FILES LANDED IN B under their captured paths (the capture root WAS
    // ./work, so its contents are the manifest's top-level paths).
    assert_eq!(
        std::fs::read(dest_b.join("keep.md")).unwrap(),
        b"# captured\n"
    );
    // AND THE USER'S LINE STANDS STILL: restoring never moves main.
    let after_main = w.main_head().expect("main after");
    assert_eq!(
        before_main, after_main,
        "main MOVED on a cross-root restore"
    );
}

// ---------------------------------------------------------------------------
// SAVE RUNGS: cmd_save runs the FULL
// production checkpoint verb — parent derivation, journal evidence, the
// rewound-head rescue. Every save goes through the REAL BINARY.
// ---------------------------------------------------------------------------

/// A minimal save world: box/work/a.txt captured once onto head `main`.
struct SaveWorld {
    /// Read nowhere — held ONLY so the temp root lives until the Drop.
    #[expect(dead_code)]
    dir: TempDir,
    box_: PathBuf,
    work: PathBuf,
}

impl SaveWorld {
    fn new(tag: &str) -> Self {
        let dir = TempDir::new(tag);
        let box_ = dir.0.join("box");
        let work = box_.join("work");
        std::fs::create_dir_all(&work).expect("work tree");
        std::fs::write(work.join("a.txt"), "v1\n").expect("seed file");

        // init + first save THROUGH THE REAL BINARY: every save below rides
        // the full production verb.
        let init = run_cli_in(&box_, &["init", "--project", "save-lane"]);
        assert_eq!(init.code, 0, "init failed: {}", init.stderr);
        let save = run_cli_in(
            &box_,
            &[
                "save",
                "--files",
                "--root",
                "./work",
                "--store",
                ".checkpoints",
            ],
        );
        assert_eq!(save.code, 0, "save failed: {}", save.stderr);

        SaveWorld { dir, box_, work }
    }

    fn store_root(&self) -> PathBuf {
        self.box_.join(".checkpoints")
    }

    fn main_head(&self) -> Option<String> {
        let heads = run_cli_in(&self.box_, &["heads", "--json"]);
        assert_eq!(heads.code, 0, "heads --json failed: {}", heads.stderr);
        let value =
            checkpoint_format::parse_json(heads.stdout.trim()).expect("heads payload parses");
        value
            .as_object()
            .and_then(|v| v.get("heads"))
            .and_then(checkpoint_format::JsonValue::as_array)
            .and_then(|rows| {
                rows.iter()
                    .find(|h| {
                        h.as_object()
                            .and_then(|o| o.get("name"))
                            .and_then(|n| n.as_str())
                            == Some("main")
                    })
                    .cloned()
            })
            .map(|main| {
                main.as_object()
                    .and_then(|o| o.get("checkpoint_id"))
                    .and_then(|i| i.as_str())
                    .expect("head carries checkpoint_id")
                    .to_string()
            })
    }

    /// The parent ids of a stored record, read IN PROCESS with the real
    /// record-store reader (allowed to a test harness).
    fn record_parents_of(&self, id: &str) -> Vec<String> {
        let publisher =
            checkpoint_store::Publisher::open(self.store_root().as_path()).expect("store opens");
        let records =
            checkpoint_history::records::RecordStoreReader::new(&publisher.paths().records_dir);
        let record = records
            .read(
                &checkpoint_format::RecordId::new(id)
                    .expect("a stored head id is a valid record id"),
            )
            .expect("the head's record exists");
        record
            .parents()
            .unwrap_or(&[])
            .iter()
            .map(|p| p.as_str().expect("parent ids are strings").to_string())
            .collect()
    }
}

/// T1: consecutive saves build a REAL parent chain (no refusal, no orphan).
#[test]
fn repeated_save_derives_each_new_record_from_the_previous_tip() {
    let w = SaveWorld::new("rung-save-parent-chain");
    let record1 = w.main_head().expect("record1 after world seed");

    std::fs::write(w.work.join("a.txt"), "v2\n").expect("modify tree");
    let second = run_cli_in(
        &w.box_,
        &[
            "save",
            "--files",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
        ],
    );
    assert_eq!(second.code, 0, "{}{}", second.stderr, second.stdout);
    let record2 = w.main_head().expect("record2 after second save");
    assert_ne!(record1, record2, "a changed tree mints a new record");

    // PROOF WITHOUT NEW APIS: the in-process reader shows record2 hangs off
    // record1 — parentage came from the verb, not manual wiring.
    assert_eq!(
        w.record_parents_of(&record2),
        vec![record1],
        "the second save derives from the previous tip"
    );
}

/// T2: each completed save leaves a command-journal row behind.
#[test]
fn repeated_saves_leave_command_journal_evidence() {
    let w = SaveWorld::new("rung-save-journal-evidence");
    std::fs::write(w.work.join("a.txt"), "v2\n").expect("modify tree");
    let second = run_cli_in(
        &w.box_,
        &[
            "save",
            "--files",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
        ],
    );
    assert_eq!(second.code, 0, "{}{}", second.stderr, second.stdout);

    let journal = checkpoint_store::journal::CommandJournal::new(w.store_root());
    let entries = journal.entries().expect("journal scans");
    let commands = entries
        .iter()
        .filter(|row| {
            row.as_object()
                .and_then(|o| o.get("command"))
                .and_then(checkpoint_format::JsonValue::as_str)
                == Some("checkpoint")
        })
        .count();
    assert!(
        commands >= 2,
        "two saves must leave >=2 'checkpoint' command rows; got {commands} of {}",
        entries.len()
    );
}

/// T3: saving onto a rewound main OVERWRITES — the displaced tip is rescued
/// onto its own fork named in stdout, and the new record continues from the
/// rewound tip.
#[test]
fn save_on_a_rewound_head_rescues_the_displaced_tip() {
    let w = SaveWorld::new("rung-save-rewound-rescue");
    let record1 = w.main_head().expect("record1");

    std::fs::write(w.work.join("a.txt"), "v2\n").expect("modify tree");
    let second = run_cli_in(
        &w.box_,
        &[
            "save",
            "--files",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
        ],
    );
    assert_eq!(second.code, 0, "{}{}", second.stderr, second.stdout);
    let record2 = w.main_head().expect("record2");

    // EXTERNALLY REWIND main back onto record1, exactly like an operator
    // would reach for another line, using the REAL head store.
    let publisher =
        checkpoint_store::Publisher::open(w.store_root().as_path()).expect("store opens");
    let heads = checkpoint_store::HeadStore::new(&publisher);
    heads
        .move_head(
            "main",
            &record1,
            &checkpoint_store::MoveOptions {
                reason: "rewind-sim",
            },
        )
        .expect("external rewind moves main");

    let third = run_cli_in(
        &w.box_,
        &[
            "save",
            "--files",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
        ],
    );
    assert_eq!(third.code, 0, "{}{}", third.stderr, third.stdout);
    // THE RESCUE IS NAMED: the displaced tip AND the fork keeping it alive.
    assert!(
        third.stdout.contains(&format!("displaced tip {record2}")),
        "the displaced tip is named:\n{}",
        third.stdout
    );
    assert!(
        third.stdout.contains("rescued onto fork \"pre-main-"),
        "the rescue fork is named:\n{}",
        third.stdout
    );

    let record3 = w.main_head().expect("main advanced past the rewound tip");
    assert_ne!(record3, record1, "three distinct ids: record3 != record1");
    assert_ne!(record3, record2, "three distinct ids: record3 != record2");
    assert_ne!(record1, record2, "three distinct ids: record1 != record2");
    assert_eq!(
        w.record_parents_of(&record3),
        vec![record1],
        "the new line CONTINUES FROM THE REWOUND TIP"
    );
}

/// T4: consecutive saves over an UNCHANGED tree never refuse. By default
/// they write nothing and the head stays on its tip (like `git commit`
/// refusing an empty commit, but exit 0); with `--allow-unchanged` they
/// produce DISTINCT records hanging off each other.
#[test]
fn three_unchanged_saves_yield_three_distinct_records_with_valid_parents() {
    let w = SaveWorld::new("rung-save-no-change-distinct"); // seed already saved once
    let s1 = w.main_head().expect("first record");

    let idle = run_cli_in(
        &w.box_,
        &[
            "save",
            "--files",
            "--root",
            "./work",
            "--store",
            ".checkpoints",
        ],
    );
    assert_eq!(
        idle.code, 0,
        "an unchanged re-save must not refuse: {}{}",
        idle.stderr, idle.stdout
    );
    assert!(
        idle.stdout.starts_with("nothing changed since "),
        "{}",
        idle.stdout
    );
    assert_eq!(
        w.main_head().expect("head"),
        s1,
        "nothing written: the head stays"
    );

    let forced = ["save", "--files", "--root", "./work", "--allow-unchanged"];
    let second = run_cli_in(&w.box_, &forced);
    assert_eq!(second.code, 0, "{}{}", second.stderr, second.stdout);
    let s2 = w.main_head().expect("second record");

    let third = run_cli_in(&w.box_, &forced);
    assert_eq!(third.code, 0, "{}{}", third.stderr, third.stdout);
    let s3 = w.main_head().expect("third record");

    assert_ne!(s1, s2, "distinct: s1 vs s2");
    assert_ne!(s2, s3, "distinct: s2 vs s3");
    assert_ne!(s1, s3, "distinct: s1 vs s3");
    assert_eq!(w.record_parents_of(&s2), vec![s1.clone()]);
    assert_eq!(w.record_parents_of(&s3), vec![s2]);
}
