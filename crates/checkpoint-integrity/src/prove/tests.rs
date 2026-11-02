#![cfg(test)]

use super::readback::{count_of, mode_verdict, readback_code, row, slice12, tally};
use super::render::HEADLINE_PROVED;
use super::{
    render_prove, ENTRY_CANNOT_TELL, ENTRY_MATCHED, ENTRY_MISSING, ENTRY_WRONG_BYTES, PROVED,
};
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

fn finding(path: &str, state: &str) -> JsonValue {
    row(&[
        ("path", JsonValue::from(path)),
        ("state", JsonValue::from(state)),
    ])
}

#[test]
fn the_verdict_is_the_worst_per_entry_outcome() {
    let tally_of = |states: &[&str]| {
        tally(
            &states
                .iter()
                .map(|state| finding("x", state))
                .collect::<Vec<_>>(),
        )
    };
    // wrong-bytes and missing both force not-proved; cannot-tell alone
    // is its own answer, never a rounded-down pass.
    assert!(count_of(&tally_of(&[ENTRY_MATCHED]), ENTRY_MATCHED) == 1);
    let counts = tally_of(&[ENTRY_MATCHED, ENTRY_CANNOT_TELL]);
    assert_eq!(count_of(&counts, ENTRY_CANNOT_TELL), 1);
    assert_eq!(count_of(&counts, ENTRY_WRONG_BYTES), 0);
    let counts = tally_of(&[ENTRY_CANNOT_TELL, ENTRY_MISSING, ENTRY_WRONG_BYTES]);
    assert_eq!(count_of(&counts, ENTRY_MISSING), 1);
    assert_eq!(count_of(&counts, ENTRY_WRONG_BYTES), 1);
}

#[test]
fn mode_verdict_is_the_four_js_answers() {
    assert_eq!(
        mode_verdict(None, None, true),
        vec![("mode", JsonValue::from("unclaimed"))]
    );
    assert_eq!(
        mode_verdict(Some(0o755), None, false),
        vec![("mode", JsonValue::from("unenforceable"))]
    );
    assert_eq!(
        mode_verdict(Some(0o755), Some(0o755), true),
        vec![("mode", JsonValue::from("matched"))]
    );
    assert_eq!(
        mode_verdict(Some(0o755), Some(0o644), true),
        vec![
            ("mode", JsonValue::from("differs")),
            ("mode_expected", JsonValue::Int(0o755)),
            ("mode_actual", JsonValue::Int(0o644)),
        ]
    );
}

#[test]
fn readback_code_maps_the_handle_refusals_onto_the_js_errnos() {
    let dir = checkpoint_format::error::refusal(
        "fs/type-mismatch",
        "x",
        JsonObject::from([("actual", JsonValue::from("directory"))]),
    );
    assert_eq!(readback_code(&dir), "EISDIR");
    let component = checkpoint_format::error::refusal(
        "fs/type-mismatch",
        "x",
        JsonObject::from([("actual", JsonValue::from("non-directory component"))]),
    );
    assert_eq!(readback_code(&component), "ENOTDIR");
    let io = CheckpointError::io(
        std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        "x",
        JsonObject::new(),
    );
    assert_eq!(readback_code(&io), "EACCES");
}

#[test]
fn slice12_mirrors_the_js_detail_wording() {
    assert_eq!(slice12(Some("0123456789abcdef0000")), "0123456789ab");
    assert_eq!(slice12(None), "undefined");
}

#[test]
fn render_prove_is_the_js_receipt_shape() {
    let result = JsonValue::Object(JsonObject::from([
        ("state", JsonValue::from(PROVED)),
        (
            "checkpoint",
            JsonValue::Object(JsonObject::from([
                ("id", JsonValue::from("006a12dda325")),
                ("short_serial", JsonValue::from("006a12dd")),
            ])),
        ),
        ("target", JsonValue::from("/tmp/prove-x")),
        ("kept", JsonValue::Bool(false)),
        ("temporary", JsonValue::Bool(true)),
        (
            "entries",
            JsonValue::Object(JsonObject::from([
                ("total", JsonValue::Int(2)),
                ("bytes", JsonValue::Int(23)),
            ])),
        ),
        (
            "counts",
            JsonValue::Object(JsonObject::from([
                (ENTRY_MATCHED, JsonValue::Int(2)),
                (ENTRY_WRONG_BYTES, JsonValue::Int(0)),
                (ENTRY_MISSING, JsonValue::Int(0)),
                (ENTRY_CANNOT_TELL, JsonValue::Int(0)),
            ])),
        ),
        ("findings", JsonValue::Array(vec![])),
        ("tree", JsonValue::Null),
    ]));
    let lines = render_prove(&result);
    assert_eq!(lines[0], HEADLINE_PROVED);
    assert_eq!(
        lines[1],
        "checkpoint 006a12dd restored into /tmp/prove-x (deleted after this run)"
    );
    assert_eq!(
            lines[2],
            "2 manifest entries: 2 matched, 0 wrong bytes, 0 missing, 0 cannot-tell — 23 B read back and re-hashed"
        );
    assert!(lines
        .last()
        .unwrap()
        .starts_with("Nothing in your working tree was read for the restore"));
}

mod judge_failures {
    use super::super::orchestration::{judge_failures, RehearsalFailure};
    use checkpoint_format::error::refusal;
    use checkpoint_format::{CheckpointError, ContentHash, JsonObject, JsonValue};
    use checkpoint_reconcile::plan::Effect;
    use checkpoint_reconcile::EntryOutcome;

    fn file(path: &str, hash: &str) -> Effect {
        Effect::CreateFile {
            path: path.to_string(),
            hash: Some(hash.to_string()),
            size: None,
            mode: None,
        }
    }

    fn failed(path: &str, code: &'static str, errno: Option<&str>) -> EntryOutcome {
        let mut detail = JsonObject::new();
        if let Some(errno) = errno {
            detail.set("code", JsonValue::from(errno));
        }
        EntryOutcome::Failed {
            path: path.to_string(),
            error: refusal(code, "m", detail),
        }
    }

    fn not_attempted(path: &str) -> EntryOutcome {
        EntryOutcome::NotAttempted {
            path: path.to_string(),
        }
    }

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn missing_b(hash: &ContentHash) -> Result<(), CheckpointError> {
        if hash.as_str() == B {
            Err(refusal("cas/missing-object", "gone", JsonObject::new()))
        } else {
            Ok(())
        }
    }

    /// H126: a scratch failure first in the plan (ENOSPC writing the
    /// rehearsal) says nothing about the store, so a missing object behind
    /// it is still found and outranks it.
    #[test]
    fn damage_behind_a_scratch_failure_is_still_found() {
        let effects = [file("a", A), file("b", B)];
        let outcomes = [failed("a", "ENOSPC", None), not_attempted("b")];
        match judge_failures(&effects, &outcomes, &missing_b) {
            Some(RehearsalFailure::Damaged(error)) => assert_eq!(error.code, "cas/missing-object"),
            other => panic!("damage outranks the scratch failure: {other:?}"),
        }
        // With nothing damaged, the scratch failure is answered as itself.
        let outcomes = [failed("a", "ENOSPC", None), not_attempted("b")];
        match judge_failures(&effects, &outcomes, &|_| Ok(())) {
            Some(RehearsalFailure::Other(error)) => assert_eq!(error.code, "ENOSPC"),
            other => panic!("the scratch failure as itself: {other:?}"),
        }
        // An object behind it that cannot be read is cannot-tell about the
        // store, which outranks the scratch failure.
        let outcomes = [failed("a", "ENOSPC", None), not_attempted("b")];
        let unreadable_b = |hash: &ContentHash| {
            if hash.as_str() == B {
                let detail = JsonObject::from([("code", JsonValue::from("EACCES"))]);
                Err(refusal("cas/object-unreadable", "denied", detail))
            } else {
                Ok(())
            }
        };
        match judge_failures(&effects, &outcomes, &unreadable_b) {
            Some(RehearsalFailure::CannotTell(error)) => {
                assert_eq!(error.code, "cas/object-unreadable")
            }
            other => panic!("cannot-tell outranks the scratch failure: {other:?}"),
        }
    }

    /// Each address is read once, however many entries share it, and an
    /// address that already failed is not read again.
    #[test]
    fn each_object_is_read_once() {
        let effects = [file("a", A), file("a2", A), file("b", B), file("b2", B)];
        let outcomes = [
            failed("a", "cas/object-unreadable", Some("EACCES")),
            not_attempted("a2"),
            not_attempted("b"),
            not_attempted("b2"),
        ];
        let reads = std::cell::RefCell::new(Vec::new());
        let judged = judge_failures(&effects, &outcomes, &|hash| {
            reads.borrow_mut().push(hash.as_str().to_string());
            missing_b(hash)
        });
        assert_eq!(*reads.borrow(), vec![B.to_string()]);
        assert!(matches!(judged, Some(RehearsalFailure::Damaged(_))));
    }
}
