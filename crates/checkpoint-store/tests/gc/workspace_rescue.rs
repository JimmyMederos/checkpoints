//! Workspace rescues through the public GC surface: kept per workspace by
//! age, never counted against the store-wide rescue bound, closed only once
//! older than `retention.workspace_rescue_days`.

use checkpoint_format::{iso_ms_utc, JsonObject, JsonValue};

use super::support::{add_rescue_heads, fixture, gc, names, set_retention, write_head, TIP};

const CLOCK: &str = "4102444800000";
const CLOCK_MS: i64 = 4_102_444_800_000;
const DAY_MS: i64 = 86_400_000;

fn days_before_clock(days: i64) -> String {
    iso_ms_utc(CLOCK_MS - days * DAY_MS)
}

/// A head as `ws save` / `ws reclaim` leave it: a `workspace` id, and, once
/// reclaimed, `rescue: true` plus `reclaimed_at`.
fn write_workspace_head(
    root: &std::path::Path,
    id: &str,
    reclaimed_at: Option<&str>,
    created_at: &str,
    promoted: bool,
) {
    let name = format!("ws-{id}");
    let mut head = JsonObject::from([
        ("name", JsonValue::from(name.as_str())),
        ("checkpoint_id", JsonValue::from(TIP)),
        ("promoted", JsonValue::Bool(promoted)),
        ("forked_from", JsonValue::Null),
        ("created_at", JsonValue::from(created_at)),
        (
            "updated_at",
            JsonValue::from(reclaimed_at.unwrap_or(created_at)),
        ),
        ("workspace", JsonValue::from(format!("ws-{id}"))),
    ]);
    if let Some(at) = reclaimed_at {
        head.set("rescue", JsonValue::Bool(true));
        head.set("reclaimed_at", JsonValue::from(at));
    }
    let path = root
        .join("heads")
        .join(checkpoint_format::heads::head_filename(&name).unwrap());
    std::fs::write(
        path,
        checkpoint_format::canonicalize(&JsonValue::Object(head)).unwrap(),
    )
    .unwrap();
}

fn head_exists(root: &std::path::Path, name: &str) -> bool {
    root.join("heads")
        .join(checkpoint_format::heads::head_filename(name).unwrap())
        .exists()
}

fn rescue_report(outcome: &checkpoint_store::GcOutcome) -> JsonValue {
    outcome.payload.get("rescue_heads").unwrap().clone()
}

#[test]
fn a_workspace_rescue_older_than_thirty_days_is_collectable_and_a_younger_one_is_kept() {
    let root = fixture();
    let old = days_before_clock(31);
    let young = days_before_clock(29);
    write_workspace_head(&root, "0000000000000001", Some(&old), &old, false);
    write_workspace_head(&root, "0000000000000002", Some(&young), &young, false);

    let dry = gc(&root, false, CLOCK);
    assert_eq!(
        names(&rescue_report(&dry), "will_close"),
        vec!["ws-0000000000000001"],
        "the dry run names exactly the aged rescue"
    );
    assert!(
        head_exists(&root, "ws-0000000000000001"),
        "dry run writes nothing"
    );
    assert!(dry
        .lines
        .iter()
        .any(|line| line.contains("workspace rescue past its age")));

    let done = gc(&root, true, CLOCK);
    assert_eq!(
        names(&rescue_report(&done), "closed"),
        vec!["ws-0000000000000001"]
    );
    assert!(!head_exists(&root, "ws-0000000000000001"));
    assert!(head_exists(&root, "ws-0000000000000002"));
    let report = rescue_report(&done);
    let workspace = report
        .as_object()
        .unwrap()
        .get("workspace_rescues")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(workspace.get("max_age_days"), Some(&JsonValue::Int(30)));
    assert_eq!(workspace.get("retained"), Some(&JsonValue::Int(1)));
}

#[test]
fn age_runs_from_reclaim_not_from_the_workspaces_first_save() {
    let root = fixture();
    // Saved long ago, reclaimed yesterday: its rescue is one day old.
    write_workspace_head(
        &root,
        "0000000000000003",
        Some(&days_before_clock(1)),
        &days_before_clock(400),
        false,
    );
    let done = gc(&root, true, CLOCK);
    assert!(names(&rescue_report(&done), "closed").is_empty());
    assert!(head_exists(&root, "ws-0000000000000003"));
}

#[test]
fn a_hundred_fresh_workspace_rescues_all_survive_while_the_count_cap_still_binds_ordinary_rescues()
{
    let root = fixture();
    let fresh = days_before_clock(2);
    for index in 0..100 {
        write_workspace_head(&root, &format!("{index:016x}"), Some(&fresh), &fresh, false);
    }
    // Twelve ordinary stamped rescues: the bound of 8 closes the 4 oldest.
    let ordinary = add_rescue_heads(&root, 12);

    let done = gc(&root, true, CLOCK);
    let report = rescue_report(&done);
    assert_eq!(
        names(&report, "closed"),
        ordinary[..4].to_vec(),
        "only ordinary rescues are closed by the count"
    );
    for index in 0..100 {
        assert!(
            head_exists(&root, &format!("ws-{index:016x}")),
            "workspace rescue {index} must survive"
        );
    }
    for name in &ordinary[4..] {
        assert!(head_exists(&root, name));
    }
    let object = report.as_object().unwrap();
    assert_eq!(object.get("stamped"), Some(&JsonValue::Int(12)));
    assert_eq!(object.get("counted"), Some(&JsonValue::Int(12)));
}

#[test]
fn a_live_workspace_head_is_never_closed_however_old() {
    let root = fixture();
    // No rescue stamp: a workspace that is still alive and saving.
    write_workspace_head(
        &root,
        "00000000000000aa",
        None,
        &days_before_clock(900),
        false,
    );
    let done = gc(&root, true, CLOCK);
    assert!(names(&rescue_report(&done), "closed").is_empty());
    assert!(head_exists(&root, "ws-00000000000000aa"));
}

#[test]
fn a_promoted_workspace_rescue_is_a_pin_and_survives_its_age() {
    let root = fixture();
    let old = days_before_clock(90);
    write_workspace_head(&root, "00000000000000bb", Some(&old), &old, true);
    let done = gc(&root, true, CLOCK);
    assert!(names(&rescue_report(&done), "closed").is_empty());
    assert!(head_exists(&root, "ws-00000000000000bb"));
}

#[test]
fn the_age_is_configurable_in_the_store_config() {
    let root = fixture();
    set_retention(
        &root,
        Some(JsonValue::Object(JsonObject::from([(
            "workspace_rescue_days",
            JsonValue::Int(7),
        )]))),
    );
    let eight = days_before_clock(8);
    let six = days_before_clock(6);
    write_workspace_head(&root, "00000000000000c1", Some(&eight), &eight, false);
    write_workspace_head(&root, "00000000000000c2", Some(&six), &six, false);
    let done = gc(&root, true, CLOCK);
    assert_eq!(
        names(&rescue_report(&done), "closed"),
        vec!["ws-00000000000000c1"]
    );
    assert!(head_exists(&root, "ws-00000000000000c2"));
}

#[test]
fn an_ordinary_head_that_merely_has_a_workspace_looking_name_stays_under_the_count() {
    let root = fixture();
    // Stamped rescue, no `workspace` field: ordinary, counted.
    for index in 0..10 {
        write_head(
            &root,
            &format!("ws-ordinary-{index}"),
            TIP,
            &format!("2026-03-01T00:00:{index:02}.000Z"),
            true,
            false,
        );
    }
    let done = gc(&root, true, CLOCK);
    assert_eq!(names(&rescue_report(&done), "closed").len(), 2);
}

/// By the age, and by the count for one that does not say whose it is.
#[test]
fn a_stamped_head_of_a_workspace_that_is_not_reclaimed_stays() {
    let root = fixture();
    let old = days_before_clock(400);
    write_workspace_head(&root, "00000000000000d1", Some(&old), &old, false);
    // Older than the others, so the first that the count would close.
    let first = "2026-01-01T00:00:00.000Z";
    write_head(&root, "ws-00000000000000d2", TIP, first, true, false);
    add_rescue_heads(&root, 10);
    let not_reclaimed = ["ws-00000000000000d1", "ws-00000000000000d2"];
    let run = |consented| {
        let request = checkpoint_store::GcRequest {
            root: root.to_path_buf(),
            consented,
            project_id: None,
        };
        let ask = |_| {
            Ok(checkpoint_store::Workspaces {
                expired: Vec::new(),
                not_reclaimed: not_reclaimed.map(str::to_owned).to_vec(),
            })
        };
        super::support::with_clock(CLOCK, || {
            checkpoint_store::garbage_collect_with(request, &ask).unwrap()
        })
    };
    let preview = rescue_report(&run(false));
    assert_eq!(names(&preview, "outside_bound"), not_reclaimed);
    let named = names(&preview, "will_close");
    assert_eq!(named.len(), 2, "{named:?}");
    assert!(named.iter().all(|name| name.starts_with("pre-")));
    assert_eq!(names(&rescue_report(&run(true)), "closed"), named);
    assert!(not_reclaimed.iter().all(|name| head_exists(&root, name)));
    // Of nobody who says so, both go.
    let closed = names(&rescue_report(&gc(&root, true, CLOCK)), "closed");
    assert!(not_reclaimed
        .iter()
        .all(|name| closed.iter().any(|c| c == name)));
}

#[test]
fn a_workspace_rescue_with_an_unreadable_age_is_reported_not_closed() {
    let root = fixture();
    write_workspace_head(
        &root,
        "00000000000000dd",
        Some("last tuesday"),
        "also not a date",
        false,
    );
    let done = gc(&root, true, CLOCK);
    let report = rescue_report(&done);
    assert!(names(&report, "closed").is_empty());
    assert_eq!(names(&report, "outside_bound"), vec!["ws-00000000000000dd"]);
    // An unreadable age is `malformed-head`; `bad-name` is kept for a name
    // outside the head-name rule.
    let reason = report
        .as_object()
        .unwrap()
        .get("outside_bound")
        .unwrap()
        .as_array()
        .unwrap()[0]
        .as_object()
        .unwrap()
        .get("reason")
        .cloned();
    assert_eq!(reason, Some(JsonValue::from("malformed-head")));
    assert!(head_exists(&root, "ws-00000000000000dd"));
}

#[test]
fn an_invalid_clock_refuses_before_recovery_or_closing_workspace_rescues() {
    let root = fixture();
    let fresh = days_before_clock(1);
    write_workspace_head(&root, "00000000000000ee", Some(&fresh), &fresh, false);

    // Plant a pending GC run so we also prove invalid clocks refuse BEFORE
    // pending-run recovery touches gc/.
    let pending_run = root.join("gc/pending-run");
    std::fs::create_dir_all(&pending_run).unwrap();
    let decision = JsonValue::Object(JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-decision")),
        ("run", JsonValue::from("pending-run")),
        ("kind", JsonValue::from("record")),
        ("id", JsonValue::from(TIP)),
        ("bytes", JsonValue::Int(1)),
        ("age_ms", JsonValue::Int(4_000_000)),
        ("verdict", JsonValue::from("collectable")),
        ("reason", JsonValue::from("pending decision")),
        ("swept", JsonValue::Bool(false)),
    ]));
    std::fs::write(
        pending_run.join("decisions.jsonl"),
        format!("{}\n", checkpoint_format::canonicalize(&decision).unwrap()),
    )
    .unwrap();

    for bad_clock in ["inf", "-inf", "NaN", "not-a-number", "-1", "-0.5"] {
        for consented in [false, true] {
            let err = super::support::with_clock(bad_clock, || {
                checkpoint_store::garbage_collect(checkpoint_store::GcRequest {
                    root: root.to_path_buf(),
                    consented,
                    project_id: None,
                })
                .unwrap_err()
            });
            assert_eq!(
                err.code, "gc/cannot-assess",
                "clock={bad_clock} consented={consented}: {err:?}"
            );
            assert_eq!(
                err.detail.get("reason"),
                Some(&JsonValue::from("invalid-clock")),
                "clock={bad_clock} consented={consented}: {err:?}"
            );
            assert!(
                head_exists(&root, "ws-00000000000000ee"),
                "clock={bad_clock} consented={consented} must not close the workspace rescue"
            );
            assert!(
                !pending_run.join("done.json").exists(),
                "clock={bad_clock} consented={consented} must not recover or close the pending run"
            );
            let runs: Vec<_> = std::fs::read_dir(root.join("gc"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                runs,
                vec!["pending-run"],
                "clock={bad_clock} consented={consented} must not mint a new run dir"
            );
        }
    }

    // Boundary: epoch 0 (`0.0`) is finite and non-negative, so GC accepts it.
    let zero_preview = gc(&root, false, "0");
    assert!(names(&rescue_report(&zero_preview), "will_close").is_empty());
    assert!(head_exists(&root, "ws-00000000000000ee"));
}
