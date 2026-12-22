use super::*;
use checkpoint_workspace::reclaim::ReclaimReport;
use checkpoint_workspace::registry::{ReclaimInfo, STATE_DAMAGED};

fn sample_record(state: &str, due_at: Option<&str>) -> Record {
    Record {
        workspace_id: "ws-0123456789abcdef".to_string(),
        name: "w1".to_string(),
        path: "/tmp/w1".to_string(),
        project_id: Some("demo".to_string()),
        base_checkpoint: None,
        base_vcs_rev: None,
        policy_hash: None,
        backend: "adopted".to_string(),
        state: state.to_string(),
        created_at: "2026-11-01T00:00:00.000Z".to_string(),
        last_seen_at: "2026-11-01T00:00:00.000Z".to_string(),
        rescue_head: Some("ws/ws-0123456789abcdef".to_string()),
        released_at: None,
        worktree: None,
        session: None,
        marker_nonce: "nonce".to_string(),
        reclaim: due_at.map(|due| ReclaimInfo {
            op: "op-1".to_string(),
            phase: state.to_string(),
            trash_path: "/tmp/.ckpt-trash/op-1".to_string(),
            dir_identity: None,
            ignore_digest: None,
            delete_started: false,
            freeing_started: false,
            history_snapshot: None,
            gate_passed: false,
            rescue_checkpoint: Some("a".repeat(64)),
            started_at: "2026-11-01T00:00:00.000Z".to_string(),
            reclaimed_at: None,
            keep_branch: false,
            saved_files: 1,
            saved_bytes: 10,
            ignored_files: 1,
            ignored_bytes: 100,
            bytes_freed: Some(100),
            vcs_cleanup: None,
            note: None,
            streams: None,
            due_at: Some(due.to_string()),
            git: None,
            rescue_checkpoints: vec!["a".repeat(64)],
            parent_identity: None,
            inside_workspace: None,
        }),
        restore: None,
        create: None,
        recycle: None,
        recycled_from: None,
        store: None,
    }
}

fn sample_report(state: &str, due_at: Option<&str>) -> ReclaimReport {
    ReclaimReport {
        rescue_head: "ws/ws-0123456789abcdef".to_string(),
        rescue_checkpoint: Some("a".repeat(64)),
        bytes_freed: 1024,
        record: sample_record(state, due_at),
        already_reclaimed: false,
        resumed: false,
        wrote_checkpoint: true,
        delta_rescues: 0,
        objects_verified: 1,
        bytes_verified: 10,
    }
}

#[test]
fn ages_need_a_number_and_a_unit() {
    assert_eq!(parse_age("24h"), Some(Duration::from_secs(86_400)));
    assert_eq!(parse_age("0s"), Some(Duration::ZERO));
    assert_eq!(parse_age("90m"), Some(Duration::from_secs(5_400)));
    assert_eq!(parse_age("7d"), Some(Duration::from_secs(604_800)));
    for bad in ["", "24", "h", "1.5h", "-1h", "24hours", "2w", " 1h"] {
        assert_eq!(parse_age(bad), None, "{bad}");
    }
    assert_eq!(parse_age("99999999999999999999d"), None);
}

#[test]
fn ages_read_as_the_two_largest_units() {
    assert_eq!(age(Duration::from_secs(40)), "40s");
    assert_eq!(age(Duration::from_secs(5 * 60 + 3)), "5m 3s");
    assert_eq!(age(Duration::from_secs(5 * 3600 + 12 * 60)), "5h 12m");
    assert_eq!(age(Duration::from_secs(3 * 86_400 + 4 * 3600)), "3d 4h");
}

#[test]
fn unexpected_action_state_prints_only_unexpected_never_quarantined() {
    let (row, line, unknown) = record_action_outcome(
        "w1",
        "quarantine",
        Ok(sample_report(
            STATE_QUARANTINED,
            Some("2026-12-07T00:00:00.000Z"),
        )),
    );
    assert_eq!(
        row.get("result").and_then(JsonValue::as_str),
        Some("quarantined")
    );
    assert!(!unknown);
    assert!(line.starts_with("  QUARANTINED w1:"), "{line}");
    assert!(!line.contains("UNEXPECTED"), "{line}");

    let (row, line, unknown) =
        record_action_outcome("w1", "purge", Ok(sample_report(STATE_RECLAIMED, None)));
    assert_eq!(
        row.get("result").and_then(JsonValue::as_str),
        Some("purged")
    );
    assert!(!unknown);
    assert!(line.starts_with("  PURGED      w1:"), "{line}");
    assert!(!line.contains("QUARANTINED"), "{line}");

    for (action, state) in [
        ("quarantine", STATE_RECLAIMED),
        ("quarantine", STATE_READY),
        ("quarantine", STATE_DAMAGED),
        ("purge", STATE_DAMAGED),
        ("purge", STATE_READY),
    ] {
        let (row, line, unknown) =
            record_action_outcome("w1", action, Ok(sample_report(state, None)));
        assert_eq!(
            row.get("result").and_then(JsonValue::as_str),
            Some("unexpected"),
            "{action}/{state}"
        );
        assert!(unknown, "{action}/{state} must exit 3");
        assert!(
            line.starts_with("  UNEXPECTED  w1:"),
            "{action}/{state}: {line}"
        );
        assert!(
            line.contains(&format!("the {action} ended with the workspace {state}")),
            "{action}/{state}: {line}"
        );
        assert!(
            !line.contains("QUARANTINED") && !line.contains("PURGED"),
            "{action}/{state} must not emit a false QUARANTINED or PURGED line: {line}"
        );
    }
}

#[test]
fn every_cannot_tell_code_at_action_time_sets_cannot_tell_and_exits_three() {
    for &code in reclaim::CANNOT_TELL_CODES
        .iter()
        .chain(["files/mount-table-unreadable", "store/config-unreadable"].iter())
    {
        let err = refusal(code, "could not read", JsonObject::new());
        let (row, line, unknown) = record_action_outcome("w1", "purge", Err(err));
        assert_eq!(
            row.get("result").and_then(JsonValue::as_str),
            Some("cannot_tell"),
            "{code}"
        );
        assert_eq!(row.get("code").and_then(JsonValue::as_str), Some(code));
        assert!(unknown, "{code} must cause exit 3");
        assert!(line.starts_with("  CANNOT_TELL w1:"), "{code}: {line}");
    }

    let (row, line, unknown) = record_action_outcome(
        "w1",
        "purge",
        Err(refusal("ws/stale-held", "changed", JsonObject::new())),
    );
    assert_eq!(row.get("result").and_then(JsonValue::as_str), Some("held"));
    assert!(!unknown);
    assert!(line.starts_with("  HELD        w1:"), "{line}");

    let (row, line, unknown) = record_action_outcome(
        "w1",
        "purge",
        Err(refusal(
            "ws/restore-interrupted-here",
            "restore open",
            JsonObject::new(),
        )),
    );
    assert_eq!(
        row.get("result").and_then(JsonValue::as_str),
        Some("refused")
    );
    assert!(unknown, "interrupted restore must still exit 3");
    assert!(line.starts_with("  REFUSED     w1:"), "{line}");

    for code in ["ws/busy", "ws/stale-changed", "ws/stale-in-use"] {
        let (row, line, unknown) = record_action_outcome(
            "w1",
            "quarantine",
            Err(refusal(code, "refused", JsonObject::new())),
        );
        assert_eq!(
            row.get("result").and_then(JsonValue::as_str),
            Some("refused"),
            "{code}"
        );
        assert!(!unknown, "{code} should not force exit 3");
        assert!(line.starts_with("  REFUSED     w1:"), "{code}: {line}");
    }
}

/// A quarantine or purge stopped by processes the scan could not inspect
/// (issue #104 review): the row names them, which is what makes the run's
/// `next` name `--sudo-scan` after the actions.
#[test]
fn an_action_stopped_by_uninspectable_processes_names_them_in_its_row() {
    let processes = checkpoint_workspace::activity::uninspectable_json(&[(812, "systemd".into())]);
    let err = refusal(
        "ws/cannot-tell",
        "whether anything is using it cannot be told",
        JsonObject::from([(activity::UNINSPECTABLE, processes.clone())]),
    );
    let (row, _, unknown) = record_action_outcome("w1", "quarantine", Err(err));
    assert!(unknown);
    assert_eq!(row.get(activity::UNINSPECTABLE), Some(&processes));
    let err = refusal(
        "ws/cannot-tell",
        "a path could not be read",
        JsonObject::new(),
    );
    let (row, _, _) = record_action_outcome("w1", "purge", Err(err));
    assert!(!row.contains_key(activity::UNINSPECTABLE));
}
