#[path = "gc/compat_support.rs"]
mod support;
use checkpoint_store::{garbage_collect, GcRequest};
use support::{Fixture, Issue, NOW, PROJECT, RUN};

static CLOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
fn invoke(
    fixture: &Fixture,
    consented: bool,
    project: &str,
) -> Result<checkpoint_store::GcOutcome, checkpoint_format::CheckpointError> {
    let _lock = CLOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("CHECKPOINT_RS_NOW_MS", NOW);
    let result = garbage_collect(GcRequest {
        root: fixture.root.to_path_buf(),
        consented,
        project_id: Some(project.to_owned()),
    });
    std::env::remove_var("CHECKPOINT_RS_NOW_MS");
    result
}
fn refuses(issue: Issue) {
    for consented in [false, true] {
        let fixture = Fixture::new();
        issue.apply(&fixture);
        let before = fixture.inventory();
        let error = invoke(&fixture, consented, issue.project()).unwrap_err();
        assert_eq!(
            error.code,
            issue.code(false),
            "{issue:?}, consented={consented}"
        );
        fixture.assert_unchanged(&before);
    }
}
#[test]
fn unsupported_schema_refuses_before_recovery() {
    refuses(Issue::Unsupported);
}
#[test]
fn tampered_config_refuses_before_recovery() {
    refuses(Issue::Tampered);
}
#[test]
fn malformed_config_refuses_before_recovery() {
    refuses(Issue::Malformed);
}
#[test]
fn missing_config_refuses_before_recovery() {
    refuses(Issue::Missing);
}
#[test]
fn foreign_project_refuses_before_recovery() {
    refuses(Issue::ForeignProject);
}
#[test]
fn invalid_rescue_limit_refuses_before_recovery() {
    refuses(Issue::RescueLimit);
}
#[test]
fn invalid_rescue_age_refuses_before_recovery() {
    refuses(Issue::RescueAge);
}
#[test]
fn unsupported_schema_refuses_before_decoding_pending_receipts() {
    let fixture = Fixture::new();
    Issue::Unsupported.apply(&fixture);
    std::fs::write(
        fixture.root.join(format!("gc/{RUN}/decisions.jsonl")),
        b"not JSON\n",
    )
    .unwrap();
    let before = fixture.inventory();
    assert_eq!(
        invoke(&fixture, true, PROJECT).unwrap_err().code,
        Issue::Unsupported.code(false)
    );
    fixture.assert_unchanged(&before);
}
#[test]
fn malformed_restore_intent_refuses_before_recovering_pending_removals() {
    let fixture = Fixture::new();
    let restore = fixture.root.join("restore");
    std::fs::create_dir_all(&restore).unwrap();
    std::fs::write(
        restore.join("restore-intent.json"),
        br#"{"rescue_head":null,"phase":"complete"}"#,
    )
    .unwrap();
    let before = fixture.inventory();
    for consented in [false, true] {
        let error = invoke(&fixture, consented, PROJECT).unwrap_err();
        assert_eq!(error.code, "gc/cannot-assess");
        assert_eq!(
            error
                .detail
                .get("reason")
                .and_then(checkpoint_format::JsonValue::as_str),
            Some("restore-intent-unreadable")
        );
        fixture.assert_unchanged(&before);
    }
}

#[test]
fn supported_store_recovers_record_blob_and_pack_before_marking() {
    let fixture = Fixture::new();
    invoke(&fixture, true, PROJECT).unwrap();
    fixture.assert_recovered();
}
#[test]
fn supported_preview_preserves_pending_recovery() {
    let fixture = Fixture::new();
    let before = fixture.inventory();
    // The live tip is stranded; preview cannot finish its mark. It must not
    // repair the store to make that read-only request succeed.
    assert_eq!(
        invoke(&fixture, false, PROJECT).unwrap_err().code,
        "gc/cannot-assess"
    );
    fixture.assert_unchanged(&before);
}

#[test]
fn finished_run_refusal_preserves_the_store_inventory() {
    let fixture = Fixture::new();
    // A readable done marker excludes this run from pending recovery even on
    // the old collector. This isolates lock bookkeeping for a base witness.
    std::fs::write(fixture.root.join(format!("gc/{RUN}/done.json")), b"{}\n").unwrap();
    Issue::Unsupported.apply(&fixture);
    let before = fixture.inventory();
    assert_eq!(
        invoke(&fixture, true, PROJECT).unwrap_err().code,
        Issue::Unsupported.code(false)
    );
    fixture.assert_unchanged(&before);
}
