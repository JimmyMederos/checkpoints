use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use checkpoint_format::JsonObject;
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_recover::recover::recover;

use super::common::{self, mint_record, mint_record_with_prefix, put_blob, put_manifest, TempDir};
use super::races::spawn_swap_attacker;
use super::support::{build_store, run_bin};

// ---------------------------------------------------------------------------
// Privileged modes, `--out`
// authority continuity, source/output relationship + store-subtree
// protection, and the bounded `dir-entries` enumeration.
// ---------------------------------------------------------------------------

/// A store with one checkpoint whose manifest carries one file entry
/// (`readme.md`, real content-addressed bytes). Returns `(dir, id)`.
fn store_with_readme() -> (TempDir, String) {
    let dir = TempDir::new("output-authority");
    let store = dir.path().join(".checkpoints");
    let readme = put_blob(&store, b"top level\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"readme.md\",\"kind\":\"file\",\"size\":10,\"hash\":\"{readme}\"}}]"
        ),
    );
    let id = mint_record(&store, &manifest);
    (dir, id)
}

/// Run the real binary against `dir`'s store recovering `id` into `out`.
pub(super) fn run_recover(
    dir: &TempDir,
    id: &str,
    out: &Path,
    extra: &[&str],
) -> (i32, String, String) {
    let store = dir.path().join(".checkpoints");
    let mut argv: Vec<String> = vec![
        "--store".to_string(),
        store.display().to_string(),
        "--ref".to_string(),
        id.to_string(),
        "--out".to_string(),
        out.display().to_string(),
    ];
    argv.extend(extra.iter().map(|arg| arg.to_string()));
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    run_bin(&refs, dir.path(), &[])
}

// the `--out` authority is bound by handle, never by name. -------

#[test]
fn out_final_component_symlink_is_refused_typed_and_never_followed() {
    // Case 1: the out NAME is a symlink to an outside directory.
    let (dir, id) = store_with_readme();
    let store = dir.path().join(".checkpoints");
    let store_tree = common::tree_snapshot(&store);
    let outside = TempDir::new("out-link-sentinel");
    let out = dir.path().join("rebuilt");
    symlink(outside.path(), &out).unwrap();

    let (code, stdout, stderr) = run_recover(&dir, &id, &out, &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "", "a followed link would print a receipt");
    assert!(
        stderr.contains("recover/out-exists"),
        "typed refusal expected: {stderr}"
    );
    assert!(
        std::fs::read_dir(outside.path()).unwrap().next().is_none(),
        "bytes were written through the symlink"
    );
    assert_eq!(common::tree_snapshot(&store), store_tree, "store mutated");

    // Case 2: the out NAME is a symlink pointing AT the source store. The
    // CLI's spelling-independent relationship check (F1) resolves the alias
    // and refuses out-is-store as usage class (exit 2) BEFORE acquisition —
    // the write layer's no-follow never even runs, and nothing is written.
    let (dir, id) = store_with_readme();
    let store = dir.path().join(".checkpoints");
    let store_tree = common::tree_snapshot(&store);
    let out = dir.path().join("rebuilt");
    symlink(&store, &out).unwrap();

    let (code, stdout, stderr) = run_recover(&dir, &id, &out, &[]);
    assert_eq!(code, 2, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("recover/out-is-store"),
        "spelling-independent usage refusal expected: {stderr}"
    );
    assert_eq!(
        common::tree_snapshot(&store),
        store_tree,
        "a followed link would have written readme.md INTO the store"
    );
}

#[test]
fn out_name_swap_before_acquisition_never_redirects_writes() {
    let (dir, id) = store_with_readme();
    let store = dir.path().join(".checkpoints");
    let store_tree = common::tree_snapshot(&store);
    // The swapped-in symlink points OUTSIDE everything; its tree must never
    // gain a byte.
    let outside = TempDir::new("out-race-sentinel");
    let outside_tree = common::tree_snapshot(outside.path());

    let out = dir.path().join("rebuilt");
    // This race covers refusal before acquisition. The library unit test
    // a_swap_after_output_acquisition_keeps_full_recovery_on_the_acquired_root
    // forces a swap after acquisition and requires successful file/link
    // readback through the pinned root, without relying on scheduling.
    // Both an existing directory and a symlink must refuse. The attacker
    // may briefly leave the name absent, when an exclusive claim can win.
    std::fs::create_dir(&out).unwrap();
    let parked = dir.path().join("parked");
    let attacker = spawn_swap_attacker(out.clone(), parked.clone(), outside.path().to_path_buf());

    let mut codes = std::collections::BTreeSet::new();
    for _ in 0..50 {
        let (code, _stdout, _stderr) = run_recover(&dir, &id, &out, &[]);
        // 0: bound the real out. 1: hit the symlink window (typed refusal)
        // or a mid-swap missing name. Both are honest; 2 is not.
        assert!(code == 0 || code == 1, "unexpected exit {code}");
        codes.insert(code);
        assert_eq!(
            common::tree_snapshot(outside.path()),
            outside_tree,
            "a write escaped through the swapped name"
        );
        assert_eq!(
            common::tree_snapshot(&store),
            store_tree,
            "the store was mutated"
        );
    }
    drop(attacker);
    assert!(
        codes.contains(&1),
        "the existing output never refused: {codes:?}"
    );
    // Quiescent: wherever the files landed (the bound inode may sit at
    // `parked` after a mid-run rename), they are the real bytes and only
    // ever inside the output authority.
    for candidate in [&out, &parked] {
        if let Ok(bytes) = std::fs::read(candidate.join("readme.md")) {
            assert_eq!(bytes, b"top level\n");
        }
    }
}

// setuid/setgid modes strip by default, restore when armed. ------

#[test]
fn setuid_mode_is_stripped_by_default_and_restored_when_armed() {
    let dir = TempDir::new("setuid-strip");
    let store = dir.path().join(".checkpoints");
    let hash = put_blob(&store, b"#!/bin/sh\n");
    // mode 0o4755 = 2541: setuid + 0755.
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"tool\",\"kind\":\"file\",\"size\":10,\"hash\":\"{hash}\",\"mode\":2541}}]"
        ),
    );
    let id = mint_record(&store, &manifest);

    // Default: the setuid bit is stripped, the receipt says so, and the
    // armed flag does not render.
    let out = dir.path().join("rebuilt");
    let (code, stdout, stderr) = run_recover(&dir, &id, &out, &[]);
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(common::mode_of(&out.join("tool")), 0o755, "{stdout}");
    assert!(
        stdout.contains("\"privileged_modes_stripped\": 1"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("privileged_modes_allowed"),
        "the armed flag must not render when not armed: {stdout}"
    );

    // Armed: the mode applies verbatim and the receipt records the arming.
    let out2 = dir.path().join("rebuilt-armed");
    let (code, stdout, stderr) = run_recover(&dir, &id, &out2, &["--allow-privileged-modes"]);
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(common::mode_of(&out2.join("tool")), 0o4755, "{stdout}");
    assert!(
        stdout.contains("\"privileged_modes_allowed\": true"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\"privileged_modes_stripped\": 0"),
        "armed renders the strip count even at zero: {stdout}"
    );
}

// the source/output relationship, by identity. -------------------

#[test]
fn out_is_store_or_beneath_it_is_a_usage_refusal() {
    let (dir, id, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    let store_tree = common::tree_snapshot(&store);

    // out == store.
    let store_s = store.display().to_string();
    let args: Vec<&str> = vec!["--store", &store_s, "--ref", &id, "--out", &store_s];
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 2, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("recover/out-is-store"), "{stderr}");

    // out beneath the store.
    let inside = store.join("rebuilt");
    let inside_s = inside.display().to_string();
    let args: Vec<&str> = vec!["--store", &store_s, "--ref", &id, "--out", &inside_s];
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 2, "stdout: {stdout} stderr: {stderr}");
    assert!(stderr.contains("recover/out-inside-store"), "{stderr}");

    assert_eq!(common::tree_snapshot(&store), store_tree, "store mutated");
}

#[test]
fn out_is_store_is_also_refused_by_handle_identity() {
    // The authoritative layer: the library call refuses by acquired
    // handle identity even with no CLI string check in front of it.
    let (dir, id, _manifest) = build_store();
    let store = dir.path().join(".checkpoints");
    let err = recover(
        &store,
        &id,
        Some(&store),
        false,
        &BudgetPolicy::new(),
        false,
    )
    .unwrap_err();
    assert!(
        err.message.contains("recover/out-is-store"),
        "{}",
        err.message
    );
}

#[test]
fn existing_project_root_above_store_is_refused_without_writes() {
    let dir = TempDir::new("store-beneath-out");
    let store = dir.path().join(".checkpoints");
    let good = put_blob(&store, b"good bytes\n");
    let evil = put_blob(&store, b"pwned\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\".checkpoints/pwned.txt\",\"kind\":\"file\",\"size\":6,\"hash\":\"{evil}\"}},{{\"path\":\"good.txt\",\"kind\":\"file\",\"size\":11,\"hash\":\"{good}\"}}]"
        ),
    );
    let id = mint_record(&store, &manifest);
    let store_tree = common::tree_snapshot(&store);

    // A project root is existing data, never an ordinary recovery target.
    let out = dir.path().to_path_buf();
    let (code, stdout, stderr) = run_recover(&dir, &id, &out, &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "", "refusal must not issue a success receipt");
    assert!(stderr.contains("recover/out-exists"), "{stderr}");
    assert_eq!(common::tree_snapshot(&store), store_tree, "store mutated");
    assert!(!store.join("pwned.txt").exists());
    assert!(!out.join("good.txt").exists());
}

// --- Bounded enumeration: the calibrated `dir-entries` role. ---------------

#[test]
fn record_enumeration_above_the_dir_entries_budget_refuses_naming_the_override() {
    const LIMIT: usize = 64 * 1024;
    let dir = TempDir::new("dir-entries-budget");
    let store = dir.path().join(".checkpoints");
    let (aa_id, _) = mint_record_with_prefix(
        &store,
        "aa",
        "2026-08-21T02:00:01.000Z",
        JsonObject::new(),
        None,
        0,
    );
    let shard = store.join("records").join("aa");
    // LIMIT stray entries alongside the 1 valid record = LIMIT+1 entries in
    // ONE shard, crossing the 65536 `dir-entries` ceiling while staying under
    // the 131072 `walk-entries` cap. Hard links keep the fixture cheap.
    let templates: Vec<PathBuf> = (0..8)
        .map(|i| {
            let p = dir.path().join(format!("tpl-{i}"));
            std::fs::write(&p, b"x").unwrap();
            p
        })
        .collect();
    for index in 0..LIMIT {
        std::fs::hard_link(
            &templates[index % templates.len()],
            shard.join(format!("e{index:05}.tmp")),
        )
        .unwrap();
    }

    let store_s = store.display().to_string();
    let args: Vec<&str> = vec!["--store", &store_s, "--list"];
    let (code, stdout, stderr) = run_bin(&args, dir.path(), &[]);
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(stderr.contains("fs/budget-exceeded"), "{stderr}");
    assert!(stderr.contains("'dir-entries'"), "{stderr}");
    assert!(
        stderr.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
        "{stderr}"
    );
    assert!(stderr.contains("--budget dir-entries="), "{stderr}");

    // The operator raise path admits the same tree (raise-only discipline:
    // the refusal above ran at the calibrated limit). Stray skip notices stay
    // bounded rather than dumping 65k lines to stderr.
    let (code, stdout, stderr) = run_bin(
        &args,
        dir.path(),
        &[("CHECKPOINT_RS_BUDGET_OVERRIDES", "dir-entries=131072")],
    );
    assert_eq!(code, 0, "raised override: {stderr}");
    assert!(stdout.contains(&aa_id[..12]), "{stdout}");
    assert_eq!(
        stderr.lines().count(),
        checkpoint_recover::store::MAX_SKIPPED_SHOWN + 1,
        "skipped notices must stay bounded: {stderr}"
    );
    assert!(
        stderr.contains(&format!("{LIMIT} skipped in total")),
        "missing total count: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// Boundary-review F1 (retained as regression coverage): symlink-aliased
// spellings of `--out` / `--store` must NOT disengage the
// store-subtree protection. Since the enforcement is
// forbidden-identity in the effect's own walk — spelling-independent by
// construction — so these tests prove the aliased spellings stay protected
// end to end (the counted refusal, the byte-identical store, the recovered
// good entry), and would fire if enforcement regressed to anything
// name-derived.
// ---------------------------------------------------------------------------

/// Fixture: `base/project` (real dirs) with the store at
/// `project/.checkpoints`, carrying one checkpoint whose manifest has a
/// hostile entry naming `.checkpoints/pwned.txt` plus one good entry.
/// Returns `(base, project, store, id, store byte-snapshot)`.
fn f1_fixture() -> (TempDir, PathBuf, PathBuf, String, Vec<(String, String)>) {
    let base = TempDir::new("f1-alias");
    let project = base.path().join("project");
    let store = project.join(".checkpoints");
    std::fs::create_dir_all(&store).unwrap();
    let good = put_blob(&store, b"good bytes\n");
    let evil = put_blob(&store, b"pwned\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\".checkpoints/pwned.txt\",\"kind\":\"file\",\"size\":6,\"hash\":\"{evil}\"}},{{\"path\":\"good.txt\",\"kind\":\"file\",\"size\":11,\"hash\":\"{good}\"}}]"
        ),
    );
    let id = mint_record(&store, &manifest);
    let store_tree = common::tree_snapshot(&store);
    (base, project, store, id, store_tree)
}

/// Existing project roots refuse under every spelling; neither the store
/// nor unrelated project data may be modified.
fn assert_f1_protected(
    project: &Path,
    store: &Path,
    store_tree: &[(String, String)],
    code: i32,
    stdout: &str,
    stderr: &str,
) {
    assert_eq!(code, 1, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(stdout, "");
    assert!(
        stderr.contains("recover/out-exists") || stderr.contains("fs/type-mismatch"),
        "{stderr}"
    );
    assert_eq!(common::tree_snapshot(store), store_tree);
    assert!(!store.join("pwned.txt").exists());
    assert!(!project.join("good.txt").exists());
}

#[test]
fn aliased_store_spelling_keeps_the_store_subtree_protected() {
    // The reviewer's exact repro: `--store` spelled through a symlink to the
    // real store, `--out` the direct project root above it.
    let (base, project, store, id, store_tree) = f1_fixture();
    let alias = base.path().join("store-alias");
    symlink(&store, &alias).unwrap();

    let alias_s = alias.display().to_string();
    let out_s = project.display().to_string();
    let args: Vec<&str> = vec!["--store", &alias_s, "--ref", &id, "--out", &out_s];
    let (code, stdout, stderr) = run_bin(&args, base.path(), &[]);
    assert_f1_protected(&project, &store, &store_tree, code, &stdout, &stderr);
}

#[test]
fn aliased_out_spelling_keeps_the_store_subtree_protected() {
    // `--out` spelled through a symlinked PARENT (the final component must
    // be a real directory — refuses a symlink AT it): `link/project`
    // where `link` aliases the project base. `--store` is direct.
    let (base, project, store, id, store_tree) = f1_fixture();
    let link_base = TempDir::new("f1-out-link");
    let link = link_base.path().join("base-link");
    symlink(base.path(), &link).unwrap();
    let out = link.join("project");

    let store_s = store.display().to_string();
    let out_s = out.display().to_string();
    let args: Vec<&str> = vec!["--store", &store_s, "--ref", &id, "--out", &out_s];
    let (code, stdout, stderr) = run_bin(&args, base.path(), &[]);
    assert_f1_protected(&project, &store, &store_tree, code, &stdout, &stderr);
}

#[test]
fn both_spellings_aliased_keep_the_store_subtree_protected() {
    // Different symlink spellings for BOTH sides.
    let (base, project, store, id, store_tree) = f1_fixture();
    let store_alias = base.path().join("store-alias");
    symlink(&store, &store_alias).unwrap();
    let link_base = TempDir::new("f1-both-link");
    let link = link_base.path().join("base-link");
    symlink(base.path(), &link).unwrap();
    let out = link.join("project");

    let store_s = store_alias.display().to_string();
    let out_s = out.display().to_string();
    let args: Vec<&str> = vec!["--store", &store_s, "--ref", &id, "--out", &out_s];
    let (code, stdout, stderr) = run_bin(&args, base.path(), &[]);
    assert_f1_protected(&project, &store, &store_tree, code, &stdout, &stderr);
}

// ---------------------------------------------------------------------------
// The cached store_prefix is gone; enforcement
// is forbidden-identity inside every effect's own walk. The deterministic
// half lives in checkpoint-fs (rooted.rs tests: authority acquired, store
// renamed beneath pending FILE and LINK paths, every effect refuses by
// inode, source bytes unchanged). This is the recover-level integration:
// the store swings beneath a pending entry path WHILE recoveries run.
// ---------------------------------------------------------------------------

#[test]
fn store_rename_swap_beneath_out_never_writes_into_the_store() {
    let dir = TempDir::new("race-store-beneath-out");
    let store = dir.path().join(".checkpoints");
    let lead = put_blob(&store, &vec![b'x'; 1024 * 1024]);
    let good = put_blob(&store, b"good bytes\n");
    let evil = put_blob(&store, b"pwned\n");
    let manifest = put_manifest(
        &store,
        &format!(
            "[{{\"path\":\"lead\",\"kind\":\"file\",\"size\":1048576,\"hash\":\"{lead}\"}},{{\"path\":\"victim/pwned.txt\",\"kind\":\"file\",\"size\":6,\"hash\":\"{evil}\"}},{{\"path\":\"good.txt\",\"kind\":\"file\",\"size\":11,\"hash\":\"{good}\"}}]"
        ),
    );
    let id = mint_record(&store, &manifest);
    let store_tree = common::tree_snapshot(&store);

    let out = dir.path().join("rebuilt");
    let victim = out.join("victim");
    let policy = BudgetPolicy::new();

    // The attacker: swing the OPEN source store between its real name and
    // the hostile entry's pending parent path. Both renames are atomic; a
    // rename onto a non-empty directory fails, which just narrows the state
    // space to honest ones (victim absent, victim IS the store, or victim
    // is a plain recovery-made dir). Store-side reads are handle-relative
    // and immune to the renames.
    //
    // R1 (review defect): the FIRST completed recovery populates `victim/`
    // and a rename onto a non-empty directory fails — an unmanaged attacker
    // is permanently disarmed after one honest write, so engagement must
    // land in the first recovery (a startup scheduling race that full-suite
    // load starves). The fix is a pause/ack handshake: the main thread
    // pauses the attacker BETWEEN recoveries, waits for the quiesced ack
    // (store back at its real name), and removes the recovery-made victim,
    // so EVERY recovery faces a live swapper.
    let stop = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(false));
    let acked = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let pause = Arc::clone(&paused);
    let ack = Arc::clone(&acked);
    let store_c = store.clone();
    let victim_c = victim.clone();
    let attacker = std::thread::spawn(move || {
        // Quiescence duty, shared by the pause handshake and the final
        // stop: if the store is parked at `victim` (it carries `records/`;
        // a recovery-made plain victim dir does not), move it back.
        fn quiesce(store: &Path, victim: &Path) {
            if store.join("records").metadata().is_err()
                && victim.join("records").metadata().is_ok()
            {
                std::fs::rename(victim, store).ok();
            }
        }
        while !flag.load(Ordering::SeqCst) {
            if pause.load(Ordering::SeqCst) {
                quiesce(&store_c, &victim_c);
                ack.store(true, Ordering::SeqCst);
                while pause.load(Ordering::SeqCst) && !flag.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                ack.store(false, Ordering::SeqCst);
                continue;
            }
            std::fs::rename(&store_c, &victim_c).ok();
            // Leave the HOSTILE state (the store parked at the pending
            // parent path) in place long enough that recoveries regularly
            // run entirely inside it too — without dwell here the forbidden
            // state is a zero-width window between two renames and the race
            // only ever shows the honest side under load.
            std::thread::sleep(std::time::Duration::from_millis(1));
            std::fs::rename(&victim_c, &store_c).ok();
            // Leave the honest state in place long enough that recoveries
            // regularly run entirely inside it (race.rs discipline): the
            // race must prove BOTH outcomes honest, not starve one side —
            // an unslept swapper phase-locks against recover's near-constant
            // runtime and only ever shows one state.
            std::thread::sleep(std::time::Duration::from_millis(1));
            std::thread::yield_now();
        }
        quiesce(&store_c, &victim_c);
    });

    let mut refused = 0;
    let mut written = 0;
    let mut transient = 0;
    // Count COMPLETED recoveries, not attempts: the store path itself is
    // mid-swap for a share of wall time (that share grows under parallel
    // test load), and a StoreRoot::open failure is neither outcome. The
    // attempt cap keeps a pathological scheduler from spinning forever.
    let mut attempts = 0;
    // Keep going past 200 until both outcomes have been seen: how often the
    // swap lands inside a recovery depends on the scheduler (a slow two-core
    // CI runner sampled only one state in 200 runs), and the assertions below
    // still demand both.
    while (refused + written < 200 || refused == 0 || written == 0) && attempts < 4000 {
        attempts += 1;
        match recover(&store, &id, Some(&out), false, &policy, false) {
            Ok(outcome) => {
                assert!(
                    outcome.exit_code == 0 || outcome.exit_code == 1,
                    "exit {}",
                    outcome.exit_code
                );
                match outcome
                    .receipt
                    .bad
                    .iter()
                    .find(|entry| entry.path == "victim/pwned.txt")
                {
                    Some(entry) => {
                        // Caught: the write's own walk entered the store's
                        // inode, and the entry is NAMED in `bad`.
                        assert!(
                            entry.error.contains("fs/forbidden-identity"),
                            "{}",
                            entry.error
                        );
                        refused += 1;
                    }
                    None => {
                        // The write went through while the store sat at its
                        // real name: the bytes under `victim` are the real
                        // blob's, and the store was elsewhere.
                        assert_eq!(std::fs::read(victim.join("pwned.txt")).unwrap(), b"pwned\n");
                        written += 1;
                    }
                }
            }
            // The store path itself was mid-swap when StoreRoot::open ran —
            // the named cannot-read refusal is the honest transient answer.
            Err(_) => transient += 1,
        }
        // Re-arm (R1): pause the attacker and wait for the quiesced ack —
        // after it, the store is at its real name and `victim`, if present,
        // is recovery-made, so removing it cannot race a swap.
        paused.store(true, Ordering::SeqCst);
        while !acked.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        if out.exists() {
            std::fs::remove_dir_all(&out).unwrap();
        }
        paused.store(false, Ordering::SeqCst);
        // The re-arm phase-locks the attacker's cycle to the recovery
        // boundary; jitter the next recovery's start across the attacker's
        // 2ms cycle so BOTH states are sampled (race.rs discipline).
        std::thread::sleep(std::time::Duration::from_micros((attempts * 700) % 2000));
    }
    stop.store(true, Ordering::SeqCst);
    attacker.join().expect("attacker thread");
    // Joined: the tree is quiescent for these assertions.
    assert_eq!(
        common::tree_snapshot(&store),
        store_tree,
        "the source store was mutated across 200 raced recoveries"
    );
    assert_eq!(
        (refused + written).min(200),
        200,
        "the attempt cap exhausted before 200 recoveries completed (refused={refused}, written={written}, transient={transient})"
    );
    assert!(
        refused > 0,
        "the race never caught the store beneath the pending path (refused={refused}, written={written}, transient={transient})"
    );
    assert!(
        written > 0,
        "the race never let an honest write through (refused={refused}, written={written}, transient={transient})"
    );
}
