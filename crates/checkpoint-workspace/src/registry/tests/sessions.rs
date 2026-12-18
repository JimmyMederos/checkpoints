//! A record's `ws run` session: the schema a Windows one is written with,
//! and a release that clears one in its own update.

use super::*;

fn schema_on_disk(sb: &Sandbox, id: &str) -> i64 {
    let path = sb.0.join("project/.checkpoints").join(Registry::rel(id));
    let value = checkpoint_format::parse_json_bytes(&fs::read(path).unwrap()).unwrap();
    value
        .as_object()
        .unwrap()
        .get("schema")
        .unwrap()
        .as_int()
        .unwrap()
}

const BOOT: &str = "8a1c2b3d-0000-4000-8000-0123456789ab/1330";

/// Store format §12: a record that names a Windows session is schema 3, so
/// a binary that reads only 1 and 2 (0.1.1) lists it as damaged instead of
/// taking `job:` for a systemd scope that does not exist, or dropping the
/// boot when it rewrites the record. Without one it is schema 1 again.
#[test]
fn a_windows_session_is_written_with_a_schema_older_binaries_refuse() {
    let sb = Sandbox::new("session-schema");
    let registry = sb.registry();
    let id = adopt(&registry, &sb.tree("w1")).record.workspace_id;
    assert_eq!(schema_on_disk(&sb, &id), REGISTRY_SCHEMA);

    let runner = Some("77:133000000000000000".to_string());
    let begun = registry
        .begin_session_in(&id, "job:0123456789ab", runner, Some(BOOT.into()), None)
        .unwrap();
    assert_eq!(schema_on_disk(&sb, &id), JOB_SESSION_SCHEMA);
    assert_eq!(
        begun
            .to_json()
            .as_object()
            .unwrap()
            .get("schema")
            .and_then(JsonValue::as_int),
        Some(3)
    );
    // This binary reads it back whole.
    let read = registry.resolve(&id).unwrap();
    assert_eq!(read.session.unwrap().boot.as_deref(), Some(BOOT));
    // What 0.1.1 accepts.
    let old = |schema: i64| schema == 1 || schema == 2;
    assert!(!old(schema_on_disk(&sb, &id)));

    assert_eq!(
        registry.end_session(&id, "job:0123456789ab").unwrap(),
        SessionEnd::Released
    );
    assert_eq!(schema_on_disk(&sb, &id), REGISTRY_SCHEMA);

    // A Linux session (no boot) leaves the record readable by every binary.
    registry
        .begin_session(&id, "ckpt-ws-a.scope", Some("77:1".into()), None)
        .unwrap();
    assert_eq!(schema_on_disk(&sb, &id), REGISTRY_SCHEMA);
}

/// D1 / review B3: the session a release clears is cleared in the release's
/// own update. A workspace that is not ready is refused with nothing
/// changed, its session included; another session than the one named is
/// left alone.
#[test]
fn a_release_clears_a_session_only_in_its_own_update() {
    let sb = Sandbox::new("session-release");
    let registry = sb.registry();
    let id = adopt(&registry, &sb.tree("w1")).record.workspace_id;
    let runner = Some("77:133000000000000000".to_string());
    registry
        .begin_session_in(&id, "job:aaaaaaaaaaaa", runner, Some(BOOT.into()), None)
        .unwrap();

    // Another unit: the session stays, and its end is now a release.
    let (record, cleared) = registry
        .set_released_clearing(&id, true, Some("job:bbbbbbbbbbbb"))
        .unwrap();
    assert!(!cleared);
    assert_eq!(record.session.as_ref().unwrap().unit, "job:aaaaaaaaaaaa");

    // Not ready: refused, and the session is still recorded.
    registry
        .update("test", &id, |record| {
            record.state = STATE_QUARANTINED.to_string();
            Ok(())
        })
        .unwrap();
    let err = registry
        .set_released_clearing(&id, true, Some("job:aaaaaaaaaaaa"))
        .unwrap_err();
    assert_eq!(err.code, "ws/not-ready");
    let after = registry.resolve(&id).unwrap();
    assert_eq!(after.session.unwrap().unit, "job:aaaaaaaaaaaa");

    // Ready again: cleared and released together.
    registry
        .update("test", &id, |record| {
            record.state = STATE_READY.to_string();
            Ok(())
        })
        .unwrap();
    let (record, cleared) = registry
        .set_released_clearing(&id, true, Some("job:aaaaaaaaaaaa"))
        .unwrap();
    assert!(cleared);
    assert_eq!(record.session, None);
    assert!(record.released_at.is_some());
    assert_eq!(schema_on_disk(&sb, &id), REGISTRY_SCHEMA);
}

/// `ws release --undo` during a session: its end keeps the workspace, and
/// says so.
#[test]
fn a_session_kept_by_undo_ends_kept() {
    let sb = Sandbox::new("session-kept");
    let registry = sb.registry();
    let id = adopt(&registry, &sb.tree("w1")).record.workspace_id;
    registry
        .begin_session(&id, "ckpt-ws-a.scope", None, None)
        .unwrap();
    registry.set_released(&id, false).unwrap();
    assert_eq!(
        registry.end_session(&id, "ckpt-ws-a.scope").unwrap(),
        SessionEnd::Kept
    );
    let after = registry.resolve(&id).unwrap();
    assert_eq!((after.session, after.released_at), (None, None));
}

/// Re-check of 99e087ee, findings 1 and 5: under the store lock a reclaim
/// keeps to its plan. The ended session it judged is cleared in the update
/// that moves the record on (so no reclaimed record keeps a Windows
/// session); one cleared meanwhile is not one that began; another one stops
/// it.
#[test]
fn a_reclaim_clears_the_ended_session_it_planned_with_and_stops_at_a_new_one() {
    use crate::reclaim::hold_to_plan;
    let sb = Sandbox::new("session-hold-to-plan");
    let registry = sb.registry();
    let id = adopt(&registry, &sb.tree("w1")).record.workspace_id;
    let runner = Some("77:133000000000000000".to_string());
    let planned = registry
        .begin_session_in(&id, "job:aaaaaaaaaaaa", runner, Some(BOOT.into()), None)
        .unwrap();
    let mut other = planned.clone();
    other.session.as_mut().unwrap().unit = "job:bbbbbbbbbbbb".into();
    let mut cleared = planned.clone();
    cleared.session = None;

    for stale in [None, Some(false), Some(true)] {
        // The session it judged ended: cleared, and the record is schema 1.
        let mut now = planned.clone();
        now.released_at = Some("2026-12-18T00:00:00.000Z".into());
        hold_to_plan(&mut now, &planned, stale).unwrap();
        assert_eq!(now.session, None, "{stale:?}");
        let schema = now
            .to_json()
            .as_object()
            .unwrap()
            .get("schema")
            .and_then(JsonValue::as_int);
        assert_eq!(schema, Some(REGISTRY_SCHEMA));
        // Cleared meanwhile (an `--undo`, a stale run): not a new session.
        let mut now = cleared.clone();
        now.released_at = Some("2026-12-18T00:00:00.000Z".into());
        hold_to_plan(&mut now, &planned, stale).unwrap();
        // Another session: refused, nothing changed.
        let mut now = other.clone();
        let err = hold_to_plan(&mut now, &planned, stale).unwrap_err();
        let code = if stale.is_some() {
            "ws/stale-changed"
        } else {
            "ws/session-active"
        };
        assert_eq!(err.code, code);
        assert!(err.message.contains("began"), "{}", err.message);
        assert_eq!(now.session, other.session);
    }
    // Planned with none, one begun since: refused.
    let mut now = planned.clone();
    let err = hold_to_plan(&mut now, &cleared, None).unwrap_err();
    assert_eq!(err.code, "ws/session-active");
    // A `--released-only` stale run whose release was taken back.
    let mut now = cleared.clone();
    now.released_at = None;
    let err = hold_to_plan(&mut now, &cleared, Some(true)).unwrap_err();
    assert!(
        err.message.contains("release was taken back"),
        "{}",
        err.message
    );
}
