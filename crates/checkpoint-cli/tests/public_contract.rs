//! Executable Wave 8A freeze for answer composition.

use checkpoint_format::JsonValue;
use checkpoint_history::error::Error;
use checkpoint_history::store::StoreReader;

#[test]
fn frozen_answer_signatures_compile() {
    let _: fn(&StoreReader) -> Result<JsonValue, Error> = checkpoint_cli::answers::ids_answer;
    let _: fn(&StoreReader, &str) -> Result<JsonValue, Error> =
        checkpoint_cli::answers::list_heads_answer;
    let _: fn(&StoreReader, f64) -> Result<JsonValue, Error> =
        checkpoint_cli::answers::reachability_answer;
    let _: fn(&StoreReader, Option<&str>) -> Result<JsonValue, Error> =
        checkpoint_cli::answers::show_answer;
}

#[test]
fn answer_owners_are_exactly_private_and_refusal_is_retained() {
    let facade = include_str!("../src/answers.rs");
    for owner in ["heads", "reachability", "semantics", "show"] {
        assert!(
            facade
                .lines()
                .any(|line| line.trim() == format!("mod {owner};")),
            "missing exact private owner {owner}"
        );
        assert!(!facade.contains(&format!("pub mod {owner};")));
        assert!(!facade.contains(&format!("pub(crate) mod {owner};")));
    }
    let heads = include_str!("../src/answers/heads.rs");
    assert_eq!(heads.matches("\"cli/current-head-nameless\"").count(), 1);
}
