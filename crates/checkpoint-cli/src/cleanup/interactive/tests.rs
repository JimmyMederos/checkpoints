use super::*;
use checkpoint_testdir::TestDir;

fn options() -> Options {
    Options {
        idle: stale::DEFAULT_IDLE,
        sudo_scan: false,
        handoff: false,
        output_only: false,
        archive_output: false,
        recommend: false,
    }
}

fn fixture() -> Plan {
    let dir = TestDir::new("cleanup-screen");
    let root = dir.join("my-project");
    let project = Project {
        dir: root.clone(),
        common: root.join(".git"),
    };
    let rows = (0..12)
        .map(|i| {
            let blocked = i == 2;
            let handoff = i == 1;
            let output = (i as u64 + 1) * 1024;
            Row {
                signals: context::Signals::default(),
                project: 0,
                path: format!("/work/tree-{}", i + 1),
                branch: Some(format!("topic-{i}")),
                head: None,
                record: None,
                ownership: if handoff { "external" } else { "managed" },
                released: (!handoff).then_some("explicit"),
                reasons: if blocked {
                    vec![plan::Reason {
                        code: "ws/reclaim-staged",
                        message: "staged draft".into(),
                        unknown: false,
                    }]
                } else {
                    vec![]
                },
                facts: Some(inventory::Facts {
                    allocated_bytes: output + 512,
                    output_bytes: output,
                    rescue_bytes: 512,
                    staged: blocked,
                    untracked: u64::from(handoff),
                    unpushed: Some(0),
                    excluded: vec![inventory::Excluded {
                        path: "target".into(),
                        source: "cachedir-tag".into(),
                        allocated_bytes: output,
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                idle: Some(Duration::from_secs(if handoff { 864_000 } else { 86_400 })),
                checkpoint: None,
                selection: (!blocked).then(|| format!("tree-{i:024x}")),
                held: 0,
                unreadable: Some(0),
            }
        })
        .collect();
    Plan {
        ownership_key: String::new(),
        history_find: None,
        context: None,
        projects: vec![plan::Repo::discover(project, true)],
        rows,
        unavailable: vec![],
    }
}

fn session(plan: &Plan, commands: &str) -> (Next, String) {
    let mut out = Vec::new();
    let result = Screen::new(plan, false)
        .browse(&[], options(), &mut commands.as_bytes(), &mut out)
        .unwrap();
    (result, String::from_utf8(out).unwrap())
}

#[test]
fn stable_numbers_across_pages_and_sort_orders() {
    let plan = fixture();
    let mut screen = Screen::new(&plan, false);
    screen.toggle("1,12").unwrap();
    screen.sort_by("space");
    assert_eq!(screen.order[0], 11);
    screen.sort_by("idle");
    assert_eq!(screen.order[0], 1);
    screen.sort_by("ready");
    assert_eq!(screen.order[0], 0);
    let mut out = Vec::new();
    let result = screen
        .browse(
            &[],
            options(),
            &mut &b"n\np\nidle\nspace\na\nyes\n"[..],
            &mut out,
        )
        .unwrap();
    assert_eq!(
        result,
        Next::Apply {
            ids: vec![format!("tree-{:024x}", 0), format!("tree-{:024x}", 11)],
            handoff: false
        }
    );
    let output = String::from_utf8(out).unwrap();
    assert!(output.contains("page 2/2"));
    assert!(output.contains("13.0 KiB output now"));
    assert!(!output.contains("Type handoff"));
    assert!(!output.contains("ckpt cleanup apply"));
}

#[test]
fn blocked_duplicate_and_out_of_range_numbers_never_partly_select() {
    let plan = fixture();
    let mut screen = Screen::new(&plan, false);
    screen.toggle("1").unwrap();
    for bad in ["0", "1 2 3", "2,2", "2 13", "1 2 garbage", "*", "1-2", ","] {
        assert!(screen.toggle(bad).is_err());
        assert_eq!(screen.selected, BTreeSet::from([0]));
    }
    let (action, out) = session(&plan, "3\ns 1,3\na\nyes\nq\n");
    assert_eq!(action, Next::Quit);
    assert!(out.contains("staged draft"));
    assert!(out.contains("Selection unchanged"));
    assert!(!out.contains("Type yes"));
}

#[test]
fn full_review_and_owner_confirmation_precede_apply() {
    let plan = fixture();
    let (next, log) = session(&plan, "s 1 2\na\nhandoff\nyes\n");
    assert_eq!(
        next,
        Next::Apply {
            ids: vec![format!("tree-{:024x}", 0), format!("tree-{:024x}", 1)],
            handoff: true
        }
    );
    let review = log.split_once("REVIEW").unwrap().1;
    let (before, after) = review.split_once("Type handoff").unwrap();
    for required in [
        "/work/tree-1",
        "/work/tree-2",
        "1 untracked",
        "Excluded \"target\"",
        "DELETED IMMEDIATELY",
        "main project",
        "Owner handoff required for row 2",
    ] {
        assert!(before.contains(required), "{before}");
    }
    assert!(after.contains("Type yes"));
}

#[test]
fn cancellation_refresh_eof_and_partial_lines_never_approve() {
    let plan = fixture();
    for script in [
        "",
        "yes\n",
        "s 1\nq\n",
        "s 1\nx\na\nyes\n",
        "s 1\na\n",
        "s 1\na\nyes",
        "s 1\na\n\nq\n",
        "s 2\na\nyes\nyes\n",
        "s 2\na\nhandoff\n",
        "s 2\na\nhandoff\nno\na\nyes\n",
        "s 1\ns 1\na\nyes\n",
    ] {
        assert_eq!(session(&plan, script).0, Next::Quit, "{script:?}");
    }
    assert_eq!(session(&plan, "s 1\nr\na\nyes\n").0, Next::Refresh);
}

#[test]
fn row_text_cannot_drive_the_terminal() {
    let mut plan = fixture();
    plan.rows[0].path = "/tmp/tree\x1b[2J\nfake".into();
    plan.rows[0].branch = Some("a\u{202e}b".into());
    let (_, out) = session(&plan, "1\nq\n");
    assert!(!out.contains(['\x1b', '\u{202e}']));
    assert!(!out.contains("\nfake"));
    assert!(out.contains("tree"));
}

#[test]
fn suggestions_require_release_output_and_no_work_and_never_override_explicit_marks() {
    let mut plan = fixture();
    plan.rows[3].facts.as_mut().unwrap().ignored = 1;
    plan.rows[4].facts.as_mut().unwrap().output_bytes = 0;
    plan.rows[5].facts.as_mut().unwrap().tracked_stores = 1;
    let (next, log) = session(&plan, "suggest\na\nyes\n");
    assert_eq!(
        next,
        Next::Apply {
            ids: [0, 6, 7, 8, 9, 10, 11]
                .map(|i| format!("tree-{i:024x}"))
                .to_vec(),
            handoff: false
        }
    );
    assert!(log.contains("REVIEW  ·  7 selected"));
    let (next, _) = session(&plan, "s 4\nsuggest\na\nyes\n");
    assert_eq!(
        next,
        Next::Apply {
            ids: vec![format!("tree-{:024x}", 3)],
            handoff: false
        }
    );
    assert_eq!(session(&plan, "suggest\na\n\nq\n").0, Next::Quit);
}

#[test]
fn merged_only_marks_clean_visible_handoffs_on_request() {
    let mut plan = fixture();
    for r in &mut plan.rows {
        r.ownership = "external";
        r.released = None;
        let f = r.facts.as_mut().unwrap();
        f.merged = Some(true);
        f.untracked = 0;
        f.output_bytes = 0;
        f.excluded.clear();
    }
    // Row 3 is blocked. The first page ends at row 11.
    assert_eq!(session(&plan, "merged\na\nhandoff\nyes\nq\n").0, Next::Quit);
    let (next, log) = session(&plan, "merged\ns page\ns page\na\nhandoff\nyes\n");
    assert!(log.contains("11 clean handoffs"));
    assert!(log.contains("after separate purge"));
    assert_eq!(
        next,
        Next::Apply {
            ids: (0..11)
                .filter(|&i| i != 2)
                .map(|i| format!("tree-{i:024x}"))
                .collect(),
            handoff: true
        }
    );
    let last = session(&plan, "merged\nn\ns page\na\nhandoff\nyes\n").0;
    assert_eq!(
        last,
        Next::Apply {
            ids: vec![format!("tree-{:024x}", 11)],
            handoff: true
        }
    );
    plan.rows[0].facts.as_mut().unwrap().merged = Some(false);
    plan.rows[1].facts.as_mut().unwrap().ignored = 1;
    plan.rows[3].signals.pulls.push((7, "OPEN".into()));
    plan.rows[4]
        .facts
        .as_mut()
        .unwrap()
        .excluded
        .push(Default::default());
    plan.rows[5].facts.as_mut().unwrap().modified = 1;
    let (next, log) = session(&plan, "merged\ns page\na\nhandoff\nyes\n");
    assert!(log.contains("6 clean handoffs"));
    assert_eq!(
        next,
        Next::Apply {
            ids: (6..12).map(|i| format!("tree-{i:024x}")).collect(),
            handoff: true
        }
    );
    assert_eq!(
        session(&plan, "merged\ns page\na\nyes\nyes\nq\n").0,
        Next::Quit
    );
}

#[test]
fn desktop_picks_are_all_or_nothing_and_still_need_review() {
    let mut plan = fixture();
    let mut screen = Screen::new(&plan, false);
    let first = format!("tree-{:024x}", 0);
    let second = format!("tree-{:024x}", 1);
    assert!(screen.preselect(&format!("{first},{first}")).is_err());
    assert!(screen
        .preselect(&format!("{first},tree-{:024x}", 2))
        .is_err());
    assert!(screen.selected.is_empty());
    assert!(screen.preselect(&format!("{second},{first}")).is_ok());
    assert_eq!(screen.selected, BTreeSet::from([0, 1]));
    assert!(screen
        .review(&mut &b"\n"[..], &mut Vec::new())
        .unwrap()
        .is_none());
    plan.rows[1].selection = Some(first.clone());
    assert!(Screen::new(&plan, false).preselect(&first).is_err());
}

#[test]
fn triage_orders_evidence_without_selecting_anything() {
    let (next, log) = session(&fixture(), "triage\ns page\na\nyes\nyes\nq\n");
    assert_eq!(next, Next::Quit);
    assert!(
        log.contains("Order [triage]") && log.contains("review excluded output"),
        "{log}"
    );
}

#[test]
fn batch_only_marks_clean_merged_rows_and_requires_owner_confirmation() {
    let mut plan = fixture();
    for row in &mut plan.rows {
        let f = row.facts.as_mut().unwrap();
        f.merged = Some(true);
        f.has_remote_refs = true;
        f.output_bytes = 0;
        f.excluded.clear();
        f.untracked = 0;
    }
    plan.rows[3].signals.pulls.push((9, "OPEN".into()));
    plan.rows[4].facts.as_mut().unwrap().ignored = 1;
    plan.rows[5]
        .facts
        .as_mut()
        .unwrap()
        .excluded
        .push(Default::default());
    plan.rows[6].facts.as_mut().unwrap().merged = Some(false);
    plan.rows[7].facts.as_mut().unwrap().nested = true;
    plan.rows[8].facts.as_mut().unwrap().unpushed = Some(1);
    let (next, out) = session(&plan, "batch\na\nyes\nq\n");
    assert_eq!(next, Next::Quit);
    assert!(out.contains("Owner handoff required"));
    let (next, _) = session(&plan, "batch\na\nhandoff\nyes\n");
    let Next::Apply { ids, handoff } = next else {
        panic!()
    };
    assert!(handoff);
    let expected: Vec<_> = [0, 1, 9, 10, 11]
        .iter()
        .map(|&i: &usize| plan.rows[i].selection.clone().unwrap())
        .collect();
    assert_eq!(ids, expected);
    let (next, out) = session(&plan, "s 1\nbatch\nq\n");
    assert_eq!(next, Next::Quit);
    assert!(out.contains("Clear your selection"));
}
