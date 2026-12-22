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

/// The corpus has the bytes that codec 1 of the files lane writes. ckpt writes
/// codec 2 now, so the rows that hash a new lane entry have an answer of our
/// own here, as canonical JSON. What codec 1 stored is still read, by every
/// other row.
const WRITTEN_AS_CODEC_2: &[(&str, &str, &str)] = &[
    (
        "writer-basics",
        "writer_config_integrity",
        r#"{"config":{"created_at":"2026-01-05T00:00:00.000Z","integrity":"1c8966325ce139922eabe8fa173ef7afc266471c53339c9d381ab9a6cdd3473e","lanes":[{"capabilities":{"report_only":false,"restorable":true,"scopes":["process","shell","user","machine","toolchain"]},"codec_version":1,"name":"env"},{"capabilities":{"report_only":false,"restorable":true,"scopes":[]},"codec_version":2,"name":"files"},{"capabilities":{"report_only":true,"restorable":false,"scopes":[]},"codec_version":1,"name":"state"}],"project_id":"conformance/project","record_schema_version":"1.0","root_id":"conformance/root","schema_version":"1.0","settings":{"env_key_kdf":{"N":32768,"algorithm":"scrypt","p":1,"r":8,"salt":"d3JpdGVyLWJhc2ljcy0xNg=="}}},"integrity":"1c8966325ce139922eabe8fa173ef7afc266471c53339c9d381ab9a6cdd3473e","matches_recomputed":true}"#,
    ),
    (
        "writer-basics",
        "writer_manifest_hash",
        r#"{"codec_version":2,"entries":2,"manifest_hash":"682f021d1280258f4cb1db40ff1197a5b761857a1a87e1511147ce949d225ebd"}"#,
    ),
    (
        "writer-basics",
        "writer_record_id",
        r#""a2ce9313d722b4245e813c851c7d5b278e1cbda4998cafbb0541b5254c6f718a""#,
    ),
    (
        "writer-basics",
        "writer_record_integrity",
        r#""92aa1cfb27551976bc2eb04f3b8a3489aeb19e23090761bd84def2542c088bff""#,
    ),
    ("writer-basics", "writer_record_serial", r#""a2ce9313""#),
    (
        "writer-lanes",
        "writer_lanes_files_entry",
        r#"{"codec_version":2,"manifest_hash":"00a36b4b4f958b03fbaacaa76ea3665b902da5a7a843ce62519783edf4de9cad","mode_fact":384,"paths":["etc/app.conf","notes.txt","run.sh"]}"#,
    ),
    (
        "writer-lanes",
        "writer_lanes_lane_entries",
        r#"{"env":{"codec_version":1,"manifest_hash":"b7da239b0c65828562852489ca213cf4e0815089962cbe08dcb03ada8f7f59c1"},"files":{"codec_version":2,"manifest_hash":"5743872acee183710a41f0d13c953b91a1ad4a8fc8dfe4102b9372811e1a2261"},"state":{"codec_version":1,"manifest_hash":"a9416b6c75272e6f9fb886032fb2c001961db13cf7ef4bffa2fbf85bfab15eae"}}"#,
    ),
    (
        "writer-lanes",
        "writer_lanes_record_id",
        r#""753cef8967df73b7fc08a0c91399089df4ae3ecdea7dbb8b2360ba3000ee0246""#,
    ),
    (
        "writer-lanes",
        "writer_lanes_record_integrity",
        r#""f8b6558d5d29772510740745fc0be4cc82ef4abb37489aea7bdf0db3526af242""#,
    ),
    ("writer-lanes", "writer_lanes_serial", r#""753cef89""#),
];

fn codec_2_answer(fixture: &str, key: &str) -> Option<&'static str> {
    WRITTEN_AS_CODEC_2
        .iter()
        .find(|(of, row, _)| (*of, *row) == (fixture, key))
        .map(|(_, _, answer)| *answer)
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
                    if let Some(ours) = codec_2_answer(&fixture.name, key) {
                        let produced = checkpoint_format::canonicalize(&produced).unwrap();
                        if produced != ours {
                            failures.push(format!("{row}: expected {ours} got {produced}"));
                        }
                        continue;
                    }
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
