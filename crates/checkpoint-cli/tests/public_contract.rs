//! Executable Wave 8A freeze for answer composition.

use checkpoint_format::{ApiNumber, JsonObject, JsonValue};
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

#[test]
fn api_numbers_render_only_through_the_existing_machine_output_owner() {
    let cases = [
        (9_007_199_254_740_991_u64, "9007199254740991"),
        (9_007_199_254_740_992_u64, "9007199254740992"),
        (9_007_199_254_740_993_u64, "9007199254740992"),
        (18_014_398_509_481_987_u64, "18014398509481988"),
        (u64::MAX, "18446744073709552000"),
    ];
    for (input, expected) in cases {
        let value = JsonValue::Object(JsonObject::from([(
            "total_bytes",
            JsonValue::ApiNumber(ApiNumber::from_u64(input)),
        )]));
        assert_eq!(
            checkpoint_cli::emit::pretty(&value).unwrap(),
            format!("{{\n  \"total_bytes\": {expected}\n}}")
        );
    }

    let safe = JsonValue::Object(JsonObject::from([(
        "total_bytes",
        JsonValue::Int(9_007_199_254_740_991),
    )]));
    assert_eq!(
        checkpoint_cli::emit::pretty(&safe).unwrap(),
        "{\n  \"total_bytes\": 9007199254740991\n}"
    );
}
