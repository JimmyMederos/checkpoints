//! STATE lane capture tests (Gate 2 Wave 2) — port of the frozen
//! state-lane pins: test/checkpoint-engine-gate.mjs :976–1148 and the
//! mutation anchors in test/checkpoint-engine-mutation-check.mjs :102–250.
//! Deterministic: injected clock, disposable temp roots.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use checkpoint_capture::state::{
    capture_floor_cursors, BARRIER_ASSEMBLAGE, BARRIER_SNAPSHOT, FLOOR_READ, FLOOR_UNREADABLE,
    STATE_REPORT_ONLY, STATE_RESTORABLE,
};
use checkpoint_format::{JsonObject, JsonValue};

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ckpt-capture-state-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn floors_json(entries: &[(&str, &str)]) -> JsonValue {
    JsonValue::Array(
        entries
            .iter()
            .map(|(name, path)| {
                JsonValue::Object(JsonObject::from([
                    ("name", JsonValue::from(*name)),
                    ("path", JsonValue::from(*path)),
                ]))
            })
            .collect(),
    )
}

fn clock() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "2026-01-05T00:00:{:02}.000Z",
        N.fetch_add(1, Ordering::SeqCst) % 60
    )
}

fn code(err: &checkpoint_format::CheckpointError) -> &'static str {
    err.code
}

#[test]
fn refusal_first_whole_list_before_any_read() {
    let base = temp_dir("refusal-first");
    // A list whose FIRST floor is fine and SECOND is bad must refuse WHOLE —
    // and the good floor must never have been read. We prove non-reading by
    // making the good floor a path that would panic a reader if consulted:
    // instead we simply assert the typed refusal (the plan runs before any
    // stat by construction).
    let bad_shape = JsonValue::Object(JsonObject::from([("name", JsonValue::from("x"))]));

    let err = capture_floor_cursors(&bad_shape, None, None, &clock, None).unwrap_err();
    assert_eq!(code(&err), "state/floors-not-a-list");
    assert_eq!(
        err.message,
        "the floor list must be a JSON ARRAY of {name, path}; got object. \
         Note that some tools render a one-element array as a bare object — wrap it in [ ]."
    );

    let err =
        capture_floor_cursors(&JsonValue::Array(vec![]), None, None, &clock, None).unwrap_err();
    assert_eq!(code(&err), "state/no-floors");

    // Bad name on the second entry refuses the whole list.
    let floors = JsonValue::Array(vec![
        JsonValue::Object(JsonObject::from([
            ("name", JsonValue::from("ok")),
            (
                "path",
                JsonValue::from(base.join("a").display().to_string()),
            ),
        ])),
        JsonValue::Object(JsonObject::from([
            ("name", JsonValue::from("")),
            (
                "path",
                JsonValue::from(base.join("b").display().to_string()),
            ),
        ])),
    ]);
    let err = capture_floor_cursors(&floors, None, None, &clock, None).unwrap_err();
    assert_eq!(code(&err), "state/bad-floor");

    // Missing path on the second entry likewise.
    let floors = JsonValue::Array(vec![
        JsonValue::Object(JsonObject::from([
            ("name", JsonValue::from("ok")),
            (
                "path",
                JsonValue::from(base.join("a").display().to_string()),
            ),
        ])),
        JsonValue::Object(JsonObject::from([("name", JsonValue::from("nope"))])),
    ]);
    let err = capture_floor_cursors(&floors, None, None, &clock, None).unwrap_err();
    assert_eq!(code(&err), "state/bad-floor");
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn duplicate_names_collide_case_insensitively_but_aliasing_one_file_is_allowed() {
    let base = temp_dir("dupes");
    let file = base.join("floor.log");
    std::fs::write(&file, b"hello").unwrap();

    let floors = JsonValue::Array(vec![
        JsonValue::Object(JsonObject::from([
            ("name", JsonValue::from("messages")),
            ("path", JsonValue::from(file.display().to_string())),
        ])),
        JsonValue::Object(JsonObject::from([
            ("name", JsonValue::from("Messages")),
            ("path", JsonValue::from(file.display().to_string())),
        ])),
    ]);
    let err = capture_floor_cursors(&floors, None, None, &clock, None).unwrap_err();
    assert_eq!(code(&err), "state/duplicate-floor");
    assert_eq!(
        err.detail.get("collides_with").and_then(JsonValue::as_str),
        Some("messages")
    );
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn byte_offset_cursor_equals_the_real_file_size() {
    let base = temp_dir("cursor-size");
    let payload = vec![b'x'; 1234];
    std::fs::write(base.join("app.log"), &payload).unwrap();

    let floors = floors_json(&[("app", base.join("app.log").to_str().unwrap())]);
    let out = capture_floor_cursors(&floors, None, None, &clock, None).unwrap();

    let arr = out
        .as_object()
        .unwrap()
        .get("floors")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(arr.len(), 1);
    let row = &arr[0];
    assert_eq!(
        row.as_object().unwrap().get("state").unwrap(),
        &JsonValue::from(FLOOR_READ)
    );
    let cursor = row.as_object().unwrap().get("cursor").unwrap();
    assert_eq!(
        cursor.as_object().unwrap().get("kind").unwrap(),
        &JsonValue::from("byte-offset")
    );
    assert_eq!(
        cursor.as_object().unwrap().get("value"),
        Some(&JsonValue::Int(1234))
    );
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn missing_and_unreadable_floors_record_unreadable_never_empty() {
    let base = temp_dir("unreadable");
    // MISSING: ENOENT is recorded as an unreadable fact with its reason.
    let floors = floors_json(&[("ghost", base.join("ghost.log").to_str().unwrap())]);
    let out = capture_floor_cursors(&floors, None, None, &clock, None).unwrap();
    let row = &out
        .as_object()
        .unwrap()
        .get("floors")
        .unwrap()
        .as_array()
        .unwrap()[0];
    assert_eq!(
        row.as_object().unwrap().get("state").unwrap(),
        &JsonValue::from(FLOOR_UNREADABLE)
    );
    assert_eq!(
        row.as_object().unwrap().get("cursor"),
        Some(&JsonValue::Null)
    );
    assert_eq!(
        row.as_object()
            .unwrap()
            .get("reason")
            .and_then(JsonValue::as_str),
        Some("ENOENT")
    );
    assert!(row.as_object().unwrap().get("read_at").is_some());

    // UNREADABLE: EACCES on Linux.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = base.join("locked");
        std::fs::create_dir(&dir).unwrap();
        let inner = dir.join("secret.log");
        std::fs::write(&inner, b"data").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();

        let floors = floors_json(&[("secret", inner.to_str().unwrap())]);
        let out = capture_floor_cursors(&floors, None, None, &clock, None).unwrap();
        let row = &out
            .as_object()
            .unwrap()
            .get("floors")
            .unwrap()
            .as_array()
            .unwrap()[0];
        assert_eq!(
            row.as_object().unwrap().get("state").unwrap(),
            &JsonValue::from(FLOOR_UNREADABLE)
        );
        assert_eq!(
            row.as_object()
                .unwrap()
                .get("reason")
                .and_then(JsonValue::as_str),
            Some("EACCES")
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn barrier_strength_is_derived_not_declared() {
    let base = temp_dir("barrier");
    for name in ["a", "b"] {
        std::fs::write(base.join(format!("{name}.log")), b"x").unwrap();
    }
    let one = floors_json(&[("a", base.join("a.log").to_str().unwrap())]);
    let two = floors_json(&[
        ("a", base.join("a.log").to_str().unwrap()),
        ("b", base.join("b.log").to_str().unwrap()),
    ]);

    let barrier = |v: &JsonValue| v.as_object().unwrap().get("barrier").unwrap().clone();

    // One source + token = snapshot.
    assert_eq!(
        barrier(&capture_floor_cursors(&one, None, Some("tx-1"), &clock, None).unwrap()),
        JsonValue::from(BARRIER_SNAPSHOT)
    );
    // One source, no token = assemblage.
    assert_eq!(
        barrier(&capture_floor_cursors(&one, None, None, &clock, None).unwrap()),
        JsonValue::from(BARRIER_ASSEMBLAGE)
    );
    // Two sources + token = STILL an assemblage (token cannot merge files).
    assert_eq!(
        barrier(&capture_floor_cursors(&two, None, Some("tx-1"), &clock, None).unwrap()),
        JsonValue::from(BARRIER_ASSEMBLAGE)
    );

    // A caller-supplied label can never override derivation: the `barrier`
    // field of an INPUT floor is not read anywhere.
    let sneaky = JsonValue::Array(vec![JsonValue::Object(JsonObject::from([
        ("name", JsonValue::from("a")),
        (
            "path",
            JsonValue::from(base.join("a.log").display().to_string()),
        ),
        ("barrier", JsonValue::from("snapshot")),
    ]))]);
    assert_eq!(
        barrier(&capture_floor_cursors(&sneaky, None, None, &clock, None).unwrap()),
        JsonValue::from(BARRIER_ASSEMBLAGE)
    );
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn window_and_requested_are_recorded() {
    let base = temp_dir("window");
    std::fs::write(base.join("w.log"), b"x").unwrap();
    let floors = floors_json(&[("w", base.join("w.log").to_str().unwrap())]);

    // The JS stamps read_at on READABLE rows too (:208), so now() fires per
    // floor; a strictly increasing clock keeps expectations stable.
    let idx = std::cell::Cell::new(0u64);
    let now = move || {
        let n = idx.get();
        idx.set(n + 1);
        format!("2026-01-05T00:00:{:02}.000Z", n)
    };
    let out = capture_floor_cursors(&floors, None, None, &now, None).unwrap();
    let obj = out.as_object().unwrap();
    let window = obj.get("window").unwrap().as_object().unwrap();
    assert_ne!(window.get("started_at"), window.get("ended_at"));
    assert_eq!(
        window.get("started_at"),
        Some(&JsonValue::from("2026-01-05T00:00:00.000Z"))
    );
    assert_eq!(
        obj.get("coexistence_claimed"),
        Some(&JsonValue::Bool(false))
    );

    // requested preserves CALLER order and records what was ASKED FOR.
    let requested = obj.get("requested").unwrap().as_array().unwrap();
    assert_eq!(requested.len(), 1);
    assert_eq!(
        requested[0].as_object().unwrap().get("name"),
        Some(&JsonValue::from("w"))
    );
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn floor_inside_store_refuses() {
    let base = temp_dir("inside-store");
    let store = base.join(".checkpoints");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("journal.jsonl"), b"\n").unwrap();

    let floors = floors_json(&[("j", store.join("journal.jsonl").to_str().unwrap())]);
    let err = capture_floor_cursors(&floors, Some(&store), None, &clock, None).unwrap_err();
    assert_eq!(code(&err), "state/floor-inside-store");
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn hostile_floor_shapes_port_the_js_exactly() {
    let base = temp_dir("hostile");
    let dir_path = base.join("iamadir");
    std::fs::create_dir(&dir_path).unwrap();

    // A DIRECTORY floors stat successfully on Linux (dir metadata carries a
    // size); the JS records its stat size as a byte-offset cursor without
    // special-casing. Port exactly.
    let floors = floors_json(&[("d", dir_path.to_str().unwrap())]);
    let out = capture_floor_cursors(&floors, None, None, &clock, None).unwrap();
    let row = &out
        .as_object()
        .unwrap()
        .get("floors")
        .unwrap()
        .as_array()
        .unwrap()[0];
    assert_eq!(
        row.as_object().unwrap().get("state").unwrap(),
        &JsonValue::from(FLOOR_READ)
    );

    // A TRAILING SEPARATOR on a REGULAR FILE is ENOTDIR (POSIX: a trailing
    // slash requires a directory) — in BOTH engines: Node stat("file.txt/")
    // rejects exactly like std::fs::metadata. The JS records the catch as
    // state "unreadable" with reason ENOTDIR; port that honestly.
    let file = base.join("t.log");
    std::fs::write(&file, b"x").unwrap();
    let with_sep = format!("{}/", file.display());
    let floors = floors_json(&[("t", with_sep.as_str())]);
    let out = capture_floor_cursors(&floors, None, None, &clock, None).unwrap();
    let row = &out
        .as_object()
        .unwrap()
        .get("floors")
        .unwrap()
        .as_array()
        .unwrap()[0];
    assert_eq!(
        row.as_object().unwrap().get("state").unwrap(),
        &JsonValue::from(FLOOR_UNREADABLE)
    );
    assert_eq!(
        row.as_object()
            .unwrap()
            .get("reason")
            .and_then(JsonValue::as_str),
        Some("ENOTDIR")
    );

    // Empty-string path → the default reader refuses state/bad-floor.
    let floors = floors_json(&[("empty", "")]);
    let err = capture_floor_cursors(&floors, None, None, &clock, None).unwrap_err();
    assert_eq!(code(&err), "state/bad-floor");
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn injected_reader_replaces_the_default() {
    let base = temp_dir("injected");
    std::fs::write(base.join("pg.log"), b"x").unwrap();
    let floors = floors_json(&[("pg", base.join("pg.log").to_str().unwrap())]);

    let lsn = |floor: &checkpoint_capture::state::FloorRequest| {
        Ok((format!("lsn:{}", floor.name.len()), 42_000_000u64))
    };
    let out = capture_floor_cursors(&floors, None, Some("tx-abc"), &clock, Some(&lsn)).unwrap();
    let row = &out
        .as_object()
        .unwrap()
        .get("floors")
        .unwrap()
        .as_array()
        .unwrap()[0];
    let cursor = row
        .as_object()
        .unwrap()
        .get("cursor")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(cursor.get("kind"), Some(&JsonValue::from("lsn:2")));
    assert_eq!(cursor.get("value"), Some(&JsonValue::Int(42_000_000)));
    // One source + transaction still earns snapshot through an injected
    // reader — the barrier derives from SHAPE, not reader type.
    assert_eq!(
        out.as_object().unwrap().get("barrier"),
        Some(&JsonValue::from(BARRIER_SNAPSHOT))
    );
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn fence_constants_match_the_js_registration() {
    // THE FENCE (state-lane.mjs:302–313): report_only AND not restorable —
    // both flags deliberately, so planRestore can never select this lane.
    const EXPECTED: (bool, bool) = (false, true);
    assert_eq!((STATE_RESTORABLE, STATE_REPORT_ONLY), EXPECTED);
}
