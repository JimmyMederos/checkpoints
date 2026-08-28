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

#[test]
fn load_plan_to_confirm_pause_surface_is_exact() {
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
}
