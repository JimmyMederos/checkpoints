#![cfg(test)]

use super::*;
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
