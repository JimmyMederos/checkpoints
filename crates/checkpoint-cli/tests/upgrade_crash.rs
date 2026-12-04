//! Real-process kill proofs for `ckpt upgrade --repack`.
//!
//! Every crash seam in `checkpoint_format::seam::UPGRADE_CRASH_POINTS` (and
//! the three pack-write windows the repack also crosses) is armed in a child
//! `ckpt` that is killed at that exact boundary. At every one of them the store
//! must be valid: `verify` says INTACT (every object read back and
//! re-hashed), `prove` restores the head hash for hash, and no object has been
//! lost. Then the same command run again must finish the job, and the finished
//! store must still be valid and take a save.
//!
//! The executed set is asserted equal to the declared slice, so a seam that
//! is declared but not killed here, or killed here but not declared, fails.
#![cfg(unix)]
#![allow(dead_code)]

#[path = "cli/upgrade_world.rs"]
mod upgrade_world;
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use upgrade_world::{files_in, Legacy};

/// The pack-write windows `finalize_pack` fires: not this suite's seams (the
/// pack suite proves them for saves) but crossed by the repack, so killed
/// here too.
const PACK_WINDOWS: &[&str] = &[
    "save:pack-written-unsynced",
    "save:pack-synced-unrenamed",
    "save:pack-renamed-dir-unsynced",
];

/// What the wreckage must look like at each window.
struct Expect {
    /// Packs on disk after the crash.
    packs: usize,
    /// Small loose objects still present, as `(all, all but one, none)`.
    loose: Loose,
}

#[derive(PartialEq, Debug)]
enum Loose {
    All,
    AllButOne,
    None,
}

fn expect(seam: &str) -> Expect {
    match seam {
        "upgrade:config-written-nothing-repacked"
        | "save:pack-written-unsynced"
        | "save:pack-synced-unrenamed" => Expect {
            packs: 0,
            loose: Loose::All,
        },
        "save:pack-renamed-dir-unsynced"
        | "upgrade:packs-durable-loose-present"
        | "upgrade:verified-loose-present" => Expect {
            packs: 1,
            loose: Loose::All,
        },
        "upgrade:loose-mid-removal" => Expect {
            packs: 1,
            loose: Loose::AllButOne,
        },
        "upgrade:loose-removed-dirs-unsynced" => Expect {
            packs: 1,
            loose: Loose::None,
        },
        other => panic!("no expectation for {other}"),
    }
}

fn kill_at(seam: &str, executed: &mut Vec<String>) {
    let w = Legacy::new("crash");
    let (small_before, large_before) = w.loose();
    w.assert_valid("before the upgrade");

    let out = w.ckpt_crash(seam, &["upgrade", "--repack"]);
    assert_eq!(
        out.code, -1,
        "{seam}: must die by abort: {}{}",
        out.stdout, out.stderr
    );
    assert!(
        out.stdout
            .trim_end()
            .ends_with(&format!("CRASH-POINT {seam}")),
        "{seam}: the announce marker must be the last stdout: {}",
        out.stdout
    );
    executed.push(seam.to_string());

    // The wreckage.
    let want = expect(seam);
    assert_eq!(
        w.schema(),
        "2.0",
        "{seam}: the schema bump is the first step"
    );
    assert_eq!(w.packs().len(), want.packs, "{seam}: packs on disk");
    let (small_now, large_now) = w.loose();
    match want.loose {
        Loose::All => assert_eq!(small_now, small_before, "{seam}: loose objects"),
        Loose::AllButOne => assert_eq!(
            small_now.len() + 1,
            small_before.len(),
            "{seam}: exactly one loose object removed"
        ),
        Loose::None => assert!(small_now.is_empty(), "{seam}: {small_now:?}"),
    }
    assert_eq!(large_now, large_before, "{seam}: large objects never move");

    // Valid as it lies: every object readable, the head restores.
    w.assert_valid(&format!("after a kill at {seam}"));

    // The same command again finishes the job.
    let again = w.ckpt(&["upgrade", "--repack"]);
    assert_eq!(
        again.code, 0,
        "{seam}: rerun: {}{}",
        again.stdout, again.stderr
    );
    assert!(
        w.loose().0.is_empty(),
        "{seam}: small loose left after the rerun"
    );
    assert!(!w.packs().is_empty(), "{seam}: no pack after the rerun");
    assert_eq!(w.loose().1, large_before);
    w.assert_valid(&format!("after finishing a kill at {seam}"));

    // And the store is a working 2.0 store.
    std::fs::write(w.project().join("after.txt"), "written after the upgrade\n").unwrap();
    assert_eq!(w.ckpt(&["save", "--files", "--root", "."]).code, 0);
    w.assert_valid(&format!("after a save following {seam}"));
    assert!(
        files_in(&w.store().join("tmp")).len() <= 1,
        "{seam}: at most the one staging file the kill orphaned"
    );
}

#[test]
fn every_upgrade_seam_leaves_a_valid_store_that_the_rerun_finishes() {
    let mut executed: Vec<String> = Vec::new();
    for seam in checkpoint_store::seam::UPGRADE_CRASH_POINTS {
        kill_at(seam, &mut executed);
    }
    executed.sort();
    let mut declared: Vec<String> = checkpoint_store::seam::UPGRADE_CRASH_POINTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    declared.sort();
    assert_eq!(
        executed, declared,
        "executed kill proofs == UPGRADE_CRASH_POINTS"
    );

    // The pack windows of the repack: killed too, not counted.
    let mut scratch = Vec::new();
    for seam in PACK_WINDOWS {
        kill_at(seam, &mut scratch);
    }
    assert_eq!(scratch.len(), PACK_WINDOWS.len());
}

#[test]
fn an_unarmed_run_fires_no_upgrade_seam() {
    for seam in checkpoint_store::seam::UPGRADE_CRASH_POINTS {
        let w = Legacy::new("unarmed");
        // Armed by name but without the allow flag: inert.
        let mut command = w.command(&["upgrade", "--repack"]);
        command.env("CHECKPOINT_CRASH_AT", seam);
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(0), "{seam}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("CRASH-POINT"));
    }
}
