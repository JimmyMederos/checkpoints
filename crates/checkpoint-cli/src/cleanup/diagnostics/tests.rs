use super::*;

fn tree(path: &str, unreadable: Option<usize>) -> Row {
    Row {
        project: 0,
        signals: Default::default(),
        path: path.into(),
        record: None,
        ownership: "external",
        released: None,
        branch: None,
        head: None,
        reasons: Vec::new(),
        facts: Some(inventory::Facts {
            allocated_bytes: 4096,
            output_bytes: 2048,
            ..Default::default()
        }),
        idle: None,
        checkpoint: None,
        selection: None,
        held: 0,
        unreadable,
    }
}

#[test]
fn count_a_blocked_tree_once_and_never_sum_shared_processes() {
    let mut first = tree("first", Some(13));
    first.problem("stale/process-unreadable", "limited visibility");
    first.problem("stale/sudo-scan-failed", "helper did not answer");
    let mut second = tree("second", Some(13));
    second.problem("stale/process-unreadable", "limited visibility");
    let mut third = tree("third", Some(2));
    third.problem("stale/process-unreadable", "limited visibility");
    let mut skipped = tree("held", Some(30));
    skipped.reasons.push(plan::Reason {
        code: "stale/in-use",
        message: "held".into(),
        unknown: false,
    });

    let mut visibility = Visibility::default();
    for row in [first, second, third, skipped] {
        visibility.observe(&row);
    }
    assert_eq!(visibility.affected, 3);
    assert_eq!(visibility.unavailable, 0);
    assert_eq!(visibility.max_unreadable, Some(13));
}

#[test]
fn a_missing_process_list_is_unknown_and_cannot_be_fixed_by_a_helper_hint() {
    let mut row = tree("blocked", None);
    row.problem("stale/process-scan-unavailable", "missing process list");
    let mut visibility = Visibility::default();
    visibility.observe(&row);
    let mut doc = JsonObject::new();
    let mut lines = Vec::new();
    visibility.describe(false, &mut doc, &mut lines);
    let status = doc.get("process_visibility").unwrap().as_object().unwrap();
    assert_eq!(status.get("affected_trees"), Some(&1.into()));
    assert_eq!(status.get("scan_unavailable_trees"), Some(&1.into()));
    assert_eq!(status.get("max_unreadable_processes"), Some(&Value::Null));
    assert_eq!(status.get("helper_available"), Some(&Value::Null));
    assert!(lines.join("\n").contains("/proc"));
    assert!(!lines.join("\n").contains("sudo"));
    assert!(!doc.contains_key("next_diagnostic_argv"));
}

#[test]
fn partial_results_preserve_proposals_and_measurements_and_deduplicate_reasons() {
    let mut ready = tree("ready", Some(0));
    ready.selection = Some("tree-ready".into());
    let mut blocked = tree("unknown", Some(0));
    blocked.checkpoint = Some("saved".into());
    blocked.problem("cleanup/incomplete", "first file");
    blocked.problem("cleanup/incomplete", "second file");
    let plan = Plan {
        rows: vec![ready, blocked],
        projects: vec![plan::Repo {
            project: Project {
                dir: "/one project".into(),
                common: "/one project/.git".into(),
            },
            store_exists: true,
            errors: Vec::new(),
            records: Vec::new(),
            listed: Vec::new(),
        }],
        ..Default::default()
    };
    let actions = Value::Array(vec![
        JsonObject::from([("selection", "tree-ready".into())]).into()
    ]);
    let mut doc = JsonObject::from([("actions", actions.clone()), ("pick", "approval".into())]);
    let mut lines = vec!["Quarantine ready".into()];
    append(&plan, false, &mut doc, &mut lines);
    assert_eq!(doc.get("actions"), Some(&actions));
    assert_eq!(doc.get("pick"), Some(&"approval".into()));
    assert_eq!(lines.last().unwrap(), "Quarantine ready");
    assert_eq!(doc.get("completeness"), Some(&"incomplete".into()));
    let counts = doc.get("counts").unwrap().as_object().unwrap();
    assert_eq!(counts.get("incomplete_trees"), Some(&1.into()));
    assert_eq!(counts.get("trees_with_checkpoint"), Some(&1.into()));
    let totals = doc.get("totals").unwrap().as_object().unwrap();
    assert_eq!(totals.get("measured"), Some(&2.into()));
    assert_eq!(totals.get("allocated_bytes"), Some(&8192.into()));
    assert_eq!(totals.get("detected_output_bytes"), Some(&4096.into()));
    let blockers = doc.get("blockers").unwrap().as_array().unwrap();
    assert_eq!(blockers.len(), 1);
    assert_eq!(
        blockers[0].as_object().unwrap().get("trees"),
        Some(&1.into())
    );
    let rendered = lines.join("\n");
    assert!(rendered.contains("ckpt cleanup plan '/one project'"));
    assert!(!rendered.contains("No recommended actions"));
    assert!(!rendered.contains("setup-holder-scan"));
}

#[test]
fn known_activity_explains_a_complete_empty_result_without_helper_advice() {
    let mut recent = tree("recent", Some(0));
    recent.reasons.push(plan::Reason {
        code: "stale/recent-change",
        message: "recent activity".into(),
        unknown: false,
    });
    let plan = Plan {
        rows: vec![recent],
        ..Default::default()
    };
    let mut doc = JsonObject::from([("actions", Value::Array(Vec::new()))]);
    let mut lines = Vec::new();
    append(&plan, false, &mut doc, &mut lines);
    assert_eq!(doc.get("completeness"), Some(&"complete".into()));
    assert!(!doc.contains_key("next_diagnostic_argv"));
    assert!(!doc.contains_key("stale"));
    let screen = lines.join("\n");
    assert!(screen.contains("No worktree in scope met the recommendation criteria"));
    assert!(screen.contains("stale/recent-change (1)"));
    assert!(!screen.contains("helper"));
}
