//! Executable Wave 8C freeze for the conformance answer dispatcher.

use checkpoint_conformance::answers::{self, Produced};
use checkpoint_conformance::expected::ExpectedDoc;
use checkpoint_conformance::inventory::Fixture;
use std::path::Path;

#[test]
fn frozen_answer_dispatch_surface_and_variants_compile() {
    let _: fn(&Fixture, &str, &ExpectedDoc, &Path) -> Produced = answers::produce;
    assert_eq!(
        answers::DEP_GENERATOR_SKIPPED,
        "no Rust gap — the generator deliberately never ran this verb against this fixture"
    );
    assert_eq!(
        answers::DEP_UNMAPPED,
        "no reproducer registered for this answer key — investigate before it can gate"
    );

    fn consume(value: Produced) {
        match value {
            Produced::Answer(answer) => {
                let _ = answer;
            }
            Produced::Blocked { dependency, note } => {
                let _ = (dependency, note);
            }
        }
    }
    let _ = consume as fn(Produced);
}

#[test]
fn answer_owners_are_exactly_private() {
    let facade = include_str!("../src/answers.rs");
    for owner in [
        "graph_answers",
        "prove_answers",
        "read_answers",
        "semantics",
        "writer_answers",
    ] {
        assert!(facade
            .lines()
            .any(|line| line.trim() == format!("mod {owner};")));
        assert!(!facade.contains(&format!("pub mod {owner};")));
        assert!(!facade.contains(&format!("pub(crate) mod {owner};")));
    }
}
