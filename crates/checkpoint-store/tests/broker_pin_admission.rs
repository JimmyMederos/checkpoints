//! These checks deliberately call the ordinary public collector, with the
//! existing pending-recovery fixture, rather than a broker-specific wrapper.
// Reuse the complete compatibility fixture; its unrelated corruption-case
// constructors are exercised by gc_compatibility, not this admission suite.
#[allow(dead_code)]
#[path = "gc/compat_support.rs"]
mod support;

use checkpoint_format::{canonical_bytes, stamp_config, JsonObject, JsonValue};
use checkpoint_store::{garbage_collect, GcRequest};
use support::Fixture;

fn mark(fixture: &Fixture, registry: Option<&[u8]>) {
    let path = fixture.root.join("store.json");
    let mut config = checkpoint_format::parse_json_bytes(&std::fs::read(&path).unwrap())
        .unwrap()
        .into_object()
        .unwrap();
    config.set(
        "broker_pins",
        JsonValue::Object(JsonObject::from([
            ("version", JsonValue::Int(1)),
            ("instance_id", JsonValue::from("instance")),
            ("registry", JsonValue::from("broker-pins.json")),
        ])),
    );
    std::fs::write(
        path,
        canonical_bytes(&JsonValue::Object(stamp_config(&config).unwrap())).unwrap(),
    )
    .unwrap();
    if let Some(bytes) = registry {
        std::fs::write(fixture.root.join("broker-pins.json"), bytes).unwrap();
    }
}

#[test]
fn mandatory_pin_registry_failure_precedes_pending_recovery_in_both_gc_routes() {
    for registry in [None, Some(b"not JSON".as_slice())] {
        for consented in [false, true] {
            let fixture = Fixture::new();
            mark(&fixture, registry);
            let before = fixture.inventory();
            let result = garbage_collect(GcRequest {
                root: fixture.root.clone(),
                consented,
                project_id: Some(support::PROJECT.to_string()),
            });
            assert!(result.is_err());
            fixture.assert_unchanged(&before, consented.then_some(std::process::id()));
        }
    }
}

#[cfg(not(feature = "broker-prototype"))]
#[test]
fn normal_build_refuses_even_a_valid_empty_managed_registry_without_effects() {
    for consented in [false, true] {
        let fixture = Fixture::new();
        let config = checkpoint_format::parse_json_bytes(
            &std::fs::read(fixture.root.join("store.json")).unwrap(),
        )
        .unwrap();
        let config = config.as_object().unwrap();
        let registry = JsonObject::from([
            ("version", JsonValue::Int(1)),
            ("instance_id", JsonValue::from("instance")),
            ("project_id", config.get("project_id").unwrap().clone()),
            ("root_id", config.get("root_id").unwrap().clone()),
            ("operations", JsonValue::Array(Vec::new())),
        ]);
        let bytes = canonical_bytes(&JsonValue::Object(stamp_config(&registry).unwrap())).unwrap();
        mark(&fixture, Some(&bytes));
        let before = fixture.inventory();
        let error = garbage_collect(GcRequest {
            root: fixture.root.clone(),
            consented,
            project_id: Some(support::PROJECT.to_string()),
        })
        .unwrap_err();
        assert_eq!(error.code, "broker/pins-unavailable");
        fixture.assert_unchanged(&before, None);
    }
}
