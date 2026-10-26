//! Exact operator intent, before any terminal publication. No new pin protocol.
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

const BINDINGS: &[&str] = &[
    "instance_id",
    "operation_id",
    "project_id",
    "workspace_id",
    "source_identity",
    "store_identity",
    "plan_digest",
    "pin_generation",
    "checkpoint_ids",
];

pub(super) fn validate_authorization(
    authorization: &JsonObject,
    journal: &JsonObject,
) -> Result<(), CheckpointError> {
    if authorization.len() != BINDINGS.len() + 2
        || authorization.get("schema") != Some(&JsonValue::Int(1))
        || authorization.get("purpose").and_then(JsonValue::as_str)
            != Some("release-linked-archives")
        || BINDINGS
            .iter()
            .any(|key| journal.get(key).is_none() || authorization.get(key) != journal.get(key))
    {
        return Err(super::failure(
            "archive release authorization differs from the exact operation/plan/generation/checkpoint union",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> (JsonObject, JsonObject) {
        let identity = JsonValue::Object(JsonObject::from([
            ("device", JsonValue::from("1")),
            ("inode", JsonValue::from("2")),
        ]));
        let journal = JsonObject::from([
            ("instance_id", JsonValue::from("instance")),
            ("operation_id", JsonValue::from("operation")),
            ("project_id", JsonValue::from("project")),
            ("workspace_id", JsonValue::from("ws-abcd")),
            ("source_identity", identity.clone()),
            ("store_identity", identity),
            ("plan_digest", JsonValue::from("exact-plan")),
            ("pin_generation", JsonValue::Int(2)),
            (
                "checkpoint_ids",
                JsonValue::Array(vec![JsonValue::from("one"), JsonValue::from("two")]),
            ),
        ]);
        let mut authorization = journal.clone();
        authorization.set("schema", JsonValue::Int(1));
        authorization.set("purpose", JsonValue::from("release-linked-archives"));
        (authorization, journal)
    }

    #[test]
    fn exact_request_and_repetition_match() {
        let (authorization, journal) = request();
        for _ in 0..2 {
            validate_authorization(&authorization, &journal).unwrap();
        }
    }

    #[test]
    fn each_missing_or_changed_binding_refuses() {
        let (authorization, journal) = request();
        for key in BINDINGS {
            let mut missing = authorization.clone();
            missing.remove(key);
            assert!(validate_authorization(&missing, &journal).is_err(), "{key}");
            let mut changed = authorization.clone();
            changed.set(*key, JsonValue::Null);
            assert!(validate_authorization(&changed, &journal).is_err(), "{key}");
        }
    }

    #[test]
    fn stale_generation_and_checkpoint_superset_refuse() {
        let (mut authorization, journal) = request();
        authorization.set("pin_generation", JsonValue::Int(1));
        assert!(validate_authorization(&authorization, &journal).is_err());
        authorization.set("pin_generation", JsonValue::Int(2));
        authorization.set(
            "checkpoint_ids",
            JsonValue::Array(vec![
                JsonValue::from("one"),
                JsonValue::from("two"),
                JsonValue::from("extra"),
            ]),
        );
        assert!(validate_authorization(&authorization, &journal).is_err());
    }

    #[test]
    fn malformed_schema_purpose_and_extra_field_refuse() {
        let (authorization, journal) = request();
        for (key, value) in [
            ("schema", JsonValue::Int(2)),
            ("purpose", JsonValue::from("preserve")),
            ("unexpected", JsonValue::Bool(true)),
        ] {
            let mut changed = authorization.clone();
            changed.set(key, value);
            assert!(validate_authorization(&changed, &journal).is_err());
        }
    }
}
