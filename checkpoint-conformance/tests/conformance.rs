//! The executable conformance gate (STORE-FORMAT §8).
//!
//! One `#[test]` runs the whole suite sequentially, so the fixture-hash
//! bracket is guaranteed: BEFORE any fixture read, AFTER all reads.
//!
//! 1. Fixture-hash gate (BEFORE): any drift fails, naming the file.
//! 2. Every fixture × every answer key in its expected doc is reproduced and
//!    compared. A mismatch fails the suite, and so does a key with no
//!    reproducer.
//! 3. Fixture-hash gate (AFTER): a code path that dirtied a fixture fails.
//!
//! Runnable from any cwd (everything anchors at `CARGO_MANIFEST_DIR`).

use std::path::Path;

use checkpoint_conformance::answers::{produce, removed, Produced};
use checkpoint_conformance::compare::{compare_answer, Verdict};
use checkpoint_conformance::expected::ExpectedDoc;
use checkpoint_conformance::hashgate;
use checkpoint_conformance::inventory;
use checkpoint_conformance::tempdir::TempDir;

/// Rows whose expected bytes cannot exist on this platform, reported with
/// the reason (never answered with an invented value, never silently
/// dropped). Windows observes no POSIX file modes, and the writer journey's
/// files manifest hash covers the mode of every entry.
fn not_comparable_on_this_platform(fixture: &str, key: &str) -> Option<&'static str> {
    if cfg!(windows) && fixture == "writer-lanes" && key == "writer_lanes_files_entry" {
        return Some(
            "Windows observes no POSIX file modes, so the files manifest (which hashes them) \
             cannot equal the corpus's",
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

#[test]
fn conformance_gate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    hash_gate(root, "before");

    let corpus = inventory::discover(root).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        corpus.fixtures.len(),
        17,
        "the corpus is 17 fixtures; found {}",
        corpus.fixtures.len()
    );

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
            let row = format!("{}::{key}", fixture.name);
            if let Some(reason) = removed(&fixture.name, key)
                .or_else(|| not_comparable_on_this_platform(&fixture.name, key))
            {
                eprintln!("{row}: not run: {reason}");
                continue;
            }
            match produce(fixture, key, &expected, work.path()) {
                Produced::Answer(produced) => {
                    match compare_answer(key, expected_answer, &produced, &fixture.store_dir) {
                        Verdict::Green(evidence) => eprintln!("{row}: green: {evidence}"),
                        Verdict::Failed(evidence) => failures.push(format!("{row}: {evidence}")),
                    }
                }
                Produced::Blocked { dependency, note } => {
                    failures.push(format!("{row}: not reproduced ({dependency}): {note}"));
                }
            }
        }
    }

    hash_gate(root, "after");
    assert!(
        failures.is_empty(),
        "conformance gate FAILED ({} failure(s)):\n  {}",
        failures.len(),
        failures.join("\n  ")
    );
}
