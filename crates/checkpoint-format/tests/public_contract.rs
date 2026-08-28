use checkpoint_format::{CheckpointError, JsonValue, RecordId};

#[test]
fn persisted_record_id_field_owner_is_public_and_typed() {
    let constructor: fn(Option<&JsonValue>) -> Result<RecordId, CheckpointError> =
        RecordId::from_json_field;
    let error = constructor(Some(&JsonValue::Bool(false))).unwrap_err();
    assert_eq!(error.code, "record/bad-id");
    assert_eq!(error.message, "not a checkpoint id: false");
    assert_eq!(error.detail.get("id"), Some(&JsonValue::Bool(false)));
}
