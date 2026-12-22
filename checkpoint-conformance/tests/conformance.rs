//! The executable conformance gate (STORE-FORMAT §8).
//!
//! One `#[test]` runs the whole suite sequentially, so the fixture-hash
//! bracket is guaranteed: BEFORE any fixture read, AFTER all reads. Flow:
//!
//! 1. Fixture-hash gate (BEFORE) — any drift fails loudly, naming the file.
//! 2. Every fixture × every answer key in its expected doc: reproduce in pure
//!    Rust or mark blocked. Every row is tiered (`matrix::tier_of`): a failed
//!    row always fails the suite, and a blocked GATE-1-REQUIRED row fails it
//!    too, in either mode (a certificate
//!    carries zero blocked requirements). gate-2-future rows are visible but
//!    never gating.
//! 3. A loud stderr banner lists every blocked row, its tier, and its
//!    dependency, plus the certification command.
//! 4. `CKPT_CONFORMANCE=certify`: node is HARD-required, the recapture runs
//!    into a fresh temp dir, and every recaptured doc is byte-compared
//!    against the committed expected doc in Rust. An unavailable oracle or a
//!    DIFF is a test failure. Any other env value: oracle legs are `not-run`
//!    and loudly marked.
//! 5. Fixture-hash gate (AFTER) — a code path that dirtied a fixture fails.
//! 6. `CONFORMANCE.md` is rendered in both modes but PUBLISHED only by a
//!    green CERTIFICATION run: the committed file is the certification
//!    rendering, so a green developer run must not downgrade it, and a
//!    failed run must not leave the committed evidence file describing
//!    that failure. A developer run prints its matrix summary only.
//!
//! Runnable from any cwd (everything anchors at `CARGO_MANIFEST_DIR`).

use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_conformance::answers::{produce, removed, Produced};
use checkpoint_conformance::compare::{compare_answer, Verdict};
use checkpoint_conformance::expected::ExpectedDoc;
use checkpoint_conformance::hashgate;
use checkpoint_conformance::inventory;
use checkpoint_conformance::matrix::{self, GateTier, Matrix, Mode};
use checkpoint_conformance::tempdir::TempDir;

const CERTIFY_COMMAND: &str = "CKPT_CONFORMANCE=certify cargo test -p checkpoint-conformance";

fn conformance_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

/// Rows whose expected bytes cannot exist on this platform, reported as
/// not-run with the reason (never answered with an invented value, never
/// silently dropped). Windows observes no POSIX file modes, and the writer
/// journey's files manifest hash covers the mode of every entry.
fn not_comparable_on_this_platform(fixture: &str, key: &str) -> Option<&'static str> {
    if cfg!(windows) && fixture == "writer-lanes" && key == "writer_lanes_files_entry" {
        return Some(
            "Windows observes no POSIX file modes, so the files manifest (which hashes them)              cannot equal the corpus's",
        );
    }
    None
}

fn hash_gate(root: &Path, when: &str) {
    let manifest = hashgate::load(&root.join("fixture-hashes.txt"))
        .unwrap_or_else(|err| panic!("fixture hash gate ({when}): {err}"));
    hashgate::verify(&root.join("fixtures"), &manifest)
        .unwrap_or_else(|err| panic!("fixture hash gate ({when}) FAILED:\n{err}"));
}

/// The node recapture oracle leg. Returns one verdict per fixture; any
/// unavailability or DIFF is also pushed onto `failures`.
fn certification_leg(
    root: &Path,
    fixture_names: &[String],
    failures: &mut Vec<String>,
) -> Vec<(String, Verdict)> {
    // Node is HARD-required in certification mode: an unavailable oracle is a
    // failure, never a skip.
    let node_version = match Command::new("node").arg("--version").output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        Ok(output) => {
            failures.push(format!(
                "certification: `node --version` exited with {}",
                output.status
            ));
            return fixture_names
                .iter()
                .map(|name| {
                    (
                        name.clone(),
                        Verdict::NotRun("node --version failed".to_string()),
                    )
                })
                .collect();
        }
        Err(err) => {
            failures.push(format!(
                "certification: `node` is not runnable ({err}); an unavailable oracle is never green"
            ));
            return fixture_names
                .iter()
                .map(|name| {
                    (
                        name.clone(),
                        Verdict::NotRun("node unavailable — certification FAILED".to_string()),
                    )
                })
                .collect();
        }
    };
    eprintln!("certification: node {node_version}");

    let scratch = match TempDir::new("ckpt-conformance-certify") {
        Ok(scratch) => scratch,
        Err(err) => {
            failures.push(format!("certification: cannot create temp dir: {err}"));
            return fixture_names
                .iter()
                .map(|name| {
                    (
                        name.clone(),
                        Verdict::NotRun(format!("temp dir unavailable: {err}")),
                    )
                })
                .collect();
        }
    };
    let out_dir = scratch.path().join("recaptured");
    let output = match Command::new("node")
        .arg(root.join("gen/recapture.mjs"))
        .arg("--fixtures")
        .arg(root.join("fixtures"))
        .arg("--expected")
        .arg(root.join("expected"))
        .arg("--out")
        .arg(&out_dir)
        .output()
    {
        Ok(output) => output,
        Err(err) => {
            failures.push(format!("certification: cannot spawn recapture: {err}"));
            return fixture_names
                .iter()
                .map(|name| {
                    (
                        name.clone(),
                        Verdict::NotRun(format!("recapture did not run: {err}")),
                    )
                })
                .collect();
        }
    };
    if !output.status.success() {
        failures.push(format!(
            "certification: recapture exited with {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let mut verdicts = Vec::new();
    for name in fixture_names {
        let committed = root.join("expected").join(format!("{name}.json"));
        let recaptured = out_dir.join(format!("{name}.json"));
        let verdict = match (std::fs::read(&committed), std::fs::read(&recaptured)) {
            (Ok(committed), Ok(recaptured)) => {
                if committed == recaptured {
                    Verdict::Green("recapture byte-identical to committed expected doc".to_string())
                } else {
                    let at = committed
                        .iter()
                        .zip(recaptured.iter())
                        .position(|(a, b)| a != b)
                        .unwrap_or(committed.len().min(recaptured.len()));
                    let evidence = format!(
                        "recapture DIFF: first differing byte {at} (committed {} bytes, recaptured {} bytes)",
                        committed.len(),
                        recaptured.len()
                    );
                    failures.push(format!("certification: {name}: {evidence}"));
                    Verdict::Failed(evidence)
                }
            }
            (Ok(_), Err(err)) => {
                let evidence = format!("recapture did not produce {name}.json: {err}");
                failures.push(format!("certification: {name}: {evidence}"));
                Verdict::Failed(evidence)
            }
            (Err(err), _) => {
                let evidence = format!("committed expected/{name}.json unreadable: {err}");
                failures.push(format!("certification: {name}: {evidence}"));
                Verdict::Failed(evidence)
            }
        };
        eprintln!(
            "certification oracle: {} {name}",
            match &verdict {
                Verdict::Green(_) => "OK  ",
                _ => "DIFF",
            }
        );
        verdicts.push((name.clone(), verdict));
    }
    verdicts
}

#[test]
fn conformance_gate() {
    let root = conformance_root();

    // 1. BEFORE: the fixtures must be exactly what the manifest pins before
    //    any read trusts them.
    hash_gate(&root, "before");

    // 2. Inventory + answer battery.
    let corpus = inventory::discover(&root).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        corpus.fixtures.len(),
        17,
        "the corpus is 17 fixtures; found {}",
        corpus.fixtures.len()
    );

    let certify = std::env::var("CKPT_CONFORMANCE").as_deref() == Ok("certify");
    let mode = if certify {
        Mode::Certification
    } else {
        Mode::Developer
    };

    let mut matrix = Matrix::default();
    let mut failures: Vec<String> = Vec::new();

    for fixture in &corpus.fixtures {
        let expected = ExpectedDoc::load(&fixture.name, &fixture.expected_file)
            .unwrap_or_else(|err| panic!("{err}"));
        let answers = expected
            .answers()
            .unwrap_or_else(|err| panic!("{err}"))
            .clone();
        // One fresh scratch dir per fixture: the prove legs stage their
        // `into` trees and throwaway damaged copies here (never in the
        // fixture), and the Drop guard removes it even on a failing unwind.
        let work = TempDir::new(&format!("ckpt-conformance-{}", fixture.name))
            .unwrap_or_else(|err| panic!("cannot create scratch dir for {}: {err}", fixture.name));
        for (key, expected_answer) in answers.iter() {
            if let Some(reason) = removed(&fixture.name, key)
                .or_else(|| not_comparable_on_this_platform(&fixture.name, key))
            {
                matrix.push(&fixture.name, key, Verdict::NotRun(reason.to_string()));
                continue;
            }
            let verdict = match produce(fixture, key, &expected, work.path()) {
                Produced::Answer(produced) => {
                    compare_answer(key, expected_answer, &produced, &fixture.store_dir)
                }
                Produced::Blocked { dependency, note } => Verdict::Blocked {
                    dependency: dependency.to_string(),
                    evidence: note,
                },
            };
            match &verdict {
                Verdict::Failed(evidence) => {
                    failures.push(format!("{}::{key}: {evidence}", fixture.name));
                }
                // A blocked GATING row fails the gate in
                // BOTH modes — a generator skip, an unlanded gate-1 verb, or
                // an UNANSWERED gate-2-required row (the capability landed;
                // divergence is not allowed to hide inside "blocked") may not
                // hide. gate-2-future rows stay visible and non-gating.
                Verdict::Blocked {
                    dependency,
                    evidence,
                } if matrix::tier_of(key).gates() => {
                    failures.push(format!(
                        "{}::{key}: gate-1-required row blocked ({dependency}): {evidence}",
                        fixture.name
                    ));
                }
                _ => {}
            }
            matrix.push(&fixture.name, key, verdict);
        }
    }

    // 3. The blocked-row banner: loud, on stderr. gate-2-future blocked rows
    //    are visible but never fail; a blocked gate-1-required row already
    //    failed the gate above.
    let blocked: Vec<&checkpoint_conformance::matrix::Row> = matrix
        .rows
        .iter()
        .filter(|row| matches!(row.verdict, Verdict::Blocked { .. }))
        .collect();
    eprintln!("================================================================================");
    eprintln!(
        " CHECKPOINT-CONFORMANCE: {} blocked row(s) (gate-2-future rows never fail; a blocked gating row — gate-1-required or gate-2-required — FAILS the gate)",
        blocked.len()
    );
    for row in &blocked {
        if let Verdict::Blocked {
            dependency,
            evidence,
        } = &row.verdict
        {
            eprintln!(
                "   {} :: {} [{}] — {dependency}",
                row.fixture,
                row.key,
                row.tier.label()
            );
            eprintln!("       {evidence}");
        }
    }
    eprintln!(" Certification (node oracle byte-compare): {CERTIFY_COMMAND}");
    eprintln!("================================================================================");

    // 4. The oracle leg.
    let fixture_names: Vec<String> = corpus.fixtures.iter().map(|f| f.name.clone()).collect();
    if certify {
        for (name, verdict) in certification_leg(&root, &fixture_names, &mut failures) {
            matrix.push(&name, "recapture", verdict);
        }
    } else {
        eprintln!(
            " ORACLE LEGS NOT RUN (developer mode): certification requires `{CERTIFY_COMMAND}`;"
        );
        eprintln!(" a green developer run is NOT certification evidence.");
        for name in &fixture_names {
            matrix.push(
                name,
                "recapture",
                Verdict::NotRun(format!(
                    "developer mode; run `{CERTIFY_COMMAND}` for the node byte-compare"
                )),
            );
        }
    }

    // 5. AFTER: nothing — Rust or node — may have dirtied a fixture.
    hash_gate(&root, "after");

    // 6. The matrix document: rendered always (the summary line is run
    //    evidence either way). PUBLISHED only by a green CERTIFICATION run —
    //    the committed CONFORMANCE.md is the certification rendering, so a
    //    green developer run must not downgrade it, and a failed run must
    //    not leave the committed evidence file describing that failure.
    let markdown = matrix.render(mode);
    eprintln!(
        "conformance matrix ({}): {} rows — {} green / {} blocked / {} failed / {} not-run",
        mode.label(),
        matrix.rows.len(),
        matrix
            .rows
            .iter()
            .filter(|r| r.verdict.word() == "green")
            .count(),
        matrix
            .rows
            .iter()
            .filter(|r| r.verdict.word() == "blocked")
            .count(),
        matrix
            .rows
            .iter()
            .filter(|r| r.verdict.word() == "failed")
            .count(),
        matrix
            .rows
            .iter()
            .filter(|r| r.verdict.word() == "not-run")
            .count(),
    );
    for tier in [
        GateTier::Gate1Required,
        GateTier::Gate2Required,
        GateTier::Gate2Future,
    ] {
        eprintln!(
            "  {}: {} green / {} blocked / {} failed / {} not-run{}",
            tier.label(),
            matrix.count_tier(tier, "green"),
            matrix.count_tier(tier, "blocked"),
            matrix.count_tier(tier, "failed"),
            matrix.count_tier(tier, "not-run"),
            match tier {
                GateTier::Gate2Future => " (visible, non-gating)",
                _ => " (GATING)",
            },
        );
    }

    assert!(
        failures.is_empty(),
        "conformance gate FAILED ({} failure(s)) — CONFORMANCE.md NOT written:\n  {}",
        failures.len(),
        failures.join("\n  ")
    );

    if certify {
        std::fs::write(root.join("CONFORMANCE.md"), &markdown)
            .unwrap_or_else(|err| panic!("cannot write CONFORMANCE.md: {err}"));
        eprintln!("gate green — wrote CONFORMANCE.md (certification rendering)");
    } else {
        eprintln!(
            "gate green (developer) — CONFORMANCE.md NOT written: the committed file is the certification rendering; run `{CERTIFY_COMMAND}` to publish"
        );
    }
}
