//! How `ws list` names every state.

use super::*;

fn row_with_state(state: &str, live: Liveness) -> Row {
    Row {
        record: Record {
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
            rescue_head: None,
            released_at: None,
            worktree: None,
            session: None,
            marker_nonce: "nonce".to_string(),
            reclaim: None,
            restore: None,
            create: None,
            recycle: None,
            recycled_from: None,
            store: None,
        },
        live,
        other_store: None,
        status: None,
    }
}

#[test]
fn row_health_and_text_word_cover_every_registry_state() {
    let missing = Liveness {
        path: PathState::Missing,
        marker: MarkerState::NotChecked,
    };
    let listing = Listing {
        records: Vec::new(),
        damaged: Vec::new(),
    };
    for state in RecordState::ALL {
        let row = row_with_state(state.as_str(), missing.clone());
        let expected_json = if state == RecordState::Ready {
            "missing"
        } else {
            state.as_str()
        };
        assert_eq!(row_health(&row), expected_json, "{state:?}");

        let store = std::path::Path::new("/tmp/store");
        let lines = list_lines(store, &listing, std::slice::from_ref(&row), true);
        let expected_word = expected_json.to_ascii_uppercase();
        assert!(
            lines[1].contains(&expected_word),
            "{state:?}: expected {expected_word} in {:?}",
            lines[1]
        );
        // Without --all only the finished are hidden, and counted.
        let short = list_lines(store, &listing, &[row], false);
        let hidden = matches!(
            state,
            RecordState::Reclaimed | RecordState::Recycled | RecordState::Removed
        );
        if hidden {
            assert_eq!(short.len(), 2, "{state:?}: {short:?}");
            assert_eq!(
                short[1],
                "1 finished workspace(s) (reclaimed, recycled or removed) hidden; --all shows them"
            );
        } else {
            assert_eq!(short, lines, "{state:?}");
        }
    }

    let unknown = row_with_state("future-state", missing);
    assert_eq!(row_health(&unknown), "missing");
}
