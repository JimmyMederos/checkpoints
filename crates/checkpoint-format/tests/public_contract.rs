use checkpoint_format::canonical::{canonicalize, stringify_json};
use checkpoint_format::parse::parse_json;
use checkpoint_format::{ApiNumber, CheckpointError, JsonObject, JsonValue, RecordId};

#[test]
fn api_number_is_finite_public_and_never_persistable() {
    let constructor: fn(f64) -> Option<ApiNumber> = ApiNumber::finite;
    assert!(constructor(f64::NAN).is_none());
    assert!(constructor(f64::INFINITY).is_none());
    assert!(constructor(f64::NEG_INFINITY).is_none());

    let value = JsonValue::ApiNumber(constructor(42.0).unwrap());
    assert_eq!(value.as_api_number().unwrap().get(), 42.0);
    for error in [canonicalize(&value), stringify_json(&value)] {
        let error = error.unwrap_err();
        assert_eq!(error.code, "canonical/api-number");
        assert_eq!(
            error.message,
            "canonical encoding refuses an API-only number at $"
        );
        assert_eq!(error.detail.get("path"), Some(&JsonValue::from("$")));
        assert_eq!(error.detail.get("value"), Some(&JsonValue::from("42")));
    }
}

#[test]
fn api_compact_serializer_is_explicit_and_cannot_relax_persistence() {
    let number = checkpoint_format::ApiNumber::finite(1.5).unwrap();
    let value = checkpoint_format::JsonValue::Object(checkpoint_format::JsonObject::from([(
        "requested_bytes",
        checkpoint_format::JsonValue::ApiNumber(number),
    )]));
    assert_eq!(
        checkpoint_format::stringify_api_json(&value).unwrap(),
        r#"{"requested_bytes":1.5}"#
    );
    assert_eq!(
        checkpoint_format::stringify_json(&value).unwrap_err().code,
        "canonical/api-number"
    );
    assert_eq!(
        checkpoint_format::canonicalize(&value).unwrap_err().code,
        "canonical/api-number"
    );
}

#[test]
fn persisted_parser_never_constructs_api_numbers_and_existing_bytes_stay_exact() {
    fn assert_no_api_number(value: &JsonValue) {
        match value {
            JsonValue::ApiNumber(_) => panic!("persisted parser constructed an API number"),
            JsonValue::Array(entries) => entries.iter().for_each(assert_no_api_number),
            JsonValue::Object(object) => object.iter().for_each(|(_, v)| assert_no_api_number(v)),
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Int(_) | JsonValue::Str(_) => {}
        }
    }

    let parsed = parse_json(r#"{"z":[0,42,9007199254740991],"a":{"ok":true}}"#).unwrap();
    assert_no_api_number(&parsed);
    assert_eq!(
        stringify_json(&parsed).unwrap(),
        r#"{"z":[0,42,9007199254740991],"a":{"ok":true}}"#
    );
    assert_eq!(
        canonicalize(&parsed).unwrap(),
        r#"{"a":{"ok":true},"z":[0,42,9007199254740991]}"#
    );
    assert!(parse_json("9007199254740992").is_err());

    let hand_built = JsonValue::Object(JsonObject::from([
        ("a", JsonValue::Int(1)),
        ("b", JsonValue::from("same bytes")),
    ]));
    assert_eq!(
        canonicalize(&hand_built).unwrap(),
        r#"{"a":1,"b":"same bytes"}"#
    );
}

#[test]
fn persisted_record_id_field_owner_is_public_and_typed() {
    let constructor: fn(Option<&JsonValue>) -> Result<RecordId, CheckpointError> =
        RecordId::from_json_field;
    let error = constructor(Some(&JsonValue::Bool(false))).unwrap_err();
    assert_eq!(error.code, "record/bad-id");
    assert_eq!(error.message, "not a checkpoint id: false");
    assert_eq!(error.detail.get("id"), Some(&JsonValue::Bool(false)));
}

#[test]
fn verb_pause_surfaces_are_exact() {
    assert_eq!(
        checkpoint_format::seam::LOAD_PAUSE_POINTS,
        &["load:planned-before-confirm"]
    );
    assert!(checkpoint_format::seam::PAUSE_POINTS.contains(&"load:planned-before-confirm"));
    assert_eq!(
        checkpoint_format::seam::TAKE_PAUSE_POINTS,
        &["take:planned-before-confirm"]
    );
    assert!(checkpoint_format::seam::PAUSE_POINTS.contains(&"take:planned-before-confirm"));
    assert_eq!(
        checkpoint_format::seam::DIFF_PAUSE_POINTS,
        &["diff:tree-observed-before-compare"]
    );
    assert!(checkpoint_format::seam::PAUSE_POINTS.contains(&"diff:tree-observed-before-compare"));
}
