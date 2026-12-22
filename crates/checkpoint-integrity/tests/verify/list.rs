//! File lists stored in parts: every part is an object, and a broken one is
//! one finding that names the files it has.

use super::support::{
    field, findings, fixture_copy, object_path, put, set_lane_of_tip, state_of,
    tip_with_list_in_parts,
};
use checkpoint_format::JsonValue;
use checkpoint_history::store::StoreReader;
use checkpoint_integrity::verify::{
    render_verify, verify_store, VERIFY_DAMAGED, VERIFY_INTACT, VERIFY_UNKNOWN_SCHEMA,
};

const FILES: usize = 700;

fn verify(store: &std::path::Path, read_data: bool) -> JsonValue {
    verify_store(&StoreReader::new(store), read_data, || 0.0).expect("verify")
}

/// The findings that are not "intact", as (state, question, covers).
fn trouble(verdict: &JsonValue) -> Vec<(String, String, String)> {
    let text = |row, key| {
        let text = field(row, key).and_then(JsonValue::as_str);
        text.unwrap_or_default().to_string()
    };
    findings(verdict)
        .iter()
        .map(|row| (text(row, "state"), text(row, "q"), text(row, "covers")))
        .filter(|(state, ..)| state != VERIFY_INTACT)
        .collect()
}

#[test]
fn every_part_is_checked_and_a_broken_one_is_said_once_with_its_files() {
    let store = fixture_copy("diff-and-fork", "list-parts");
    let before = verify(&store, true);
    assert_eq!(state_of(&before), VERIFY_INTACT, "{before:?}");
    let parts = tip_with_list_in_parts(&store, FILES);
    // A second checkpoint with nearly the same list, so most parts are shared.
    let again = tip_with_list_in_parts(&store, FILES - 1);
    let part = parts.iter().find(|part| again.contains(part)).unwrap();
    assert_eq!(state_of(&verify(&store, true)), VERIFY_INTACT);

    let path = object_path(&store, part);
    let good = std::fs::read(&path).unwrap();
    for (tag, bytes) in [
        ("missing", None),
        ("damaged", Some(b"not it".as_slice())),
        ("empty", Some(b"".as_slice())),
    ] {
        match bytes {
            Some(bytes) => std::fs::write(&path, bytes).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }
        for read_data in [true, false] {
            let verdict = verify(&store, read_data);
            assert_eq!(state_of(&verdict), VERIFY_DAMAGED, "{tag} {read_data}");
            let trouble: Vec<_> = trouble(&verdict)
                .into_iter()
                .filter(|(state, ..)| state == VERIFY_DAMAGED)
                .collect();
            assert_eq!(trouble.len(), 1, "{tag} {read_data}: {trouble:?}");
            assert!(
                trouble[0].2.starts_with("the files from \"dir/"),
                "{tag} {read_data}: {trouble:?}"
            );
            let shown = render_verify(&verdict).join("\n");
            assert!(shown.contains(&trouble[0].2), "{shown}");
        }
        std::fs::write(&path, &good).unwrap();
        assert_eq!(state_of(&verify(&store, true)), VERIFY_INTACT);
    }
}

#[test]
fn an_unknown_part_is_damage_and_an_unknown_codec_is_a_newer_ckpt() {
    let payload = |hash: &str| {
        format!(r#"{{"ignore":{{"patterns":[]}},"parts":[{{"first":"a","hash":"{hash}"}}]}}"#)
    };
    for (tag, part) in [
        ("rows", r#"{"rows":[]}"#),
        ("more", r#"{"files":[],"more":1}"#),
        ("kind", r#"{"files":[{"kind":"pipe","path":"a"}]}"#),
        ("empty", r#"{"files":[]}"#),
        ("text", "part"),
    ] {
        let store = fixture_copy("diff-and-fork", &format!("list-unknown-{tag}"));
        let part = put(&store, part.as_bytes());
        set_lane_of_tip(&store, "files", 2, &payload(&part));
        let verdict = verify(&store, true);
        let expected = (
            VERIFY_DAMAGED.to_string(),
            "list-part-reads".to_string(),
            "the files from \"a\" to the end of the list".to_string(),
        );
        assert_eq!(trouble(&verdict), [expected], "{tag}");
    }

    let store = fixture_copy("diff-and-fork", "list-codec");
    set_lane_of_tip(&store, "files", 3, &payload(&"ab".repeat(32)));
    let verdict = verify(&store, true);
    assert_eq!(state_of(&verdict), VERIFY_UNKNOWN_SCHEMA);
    let trouble = trouble(&verdict);
    assert_eq!(trouble.len(), 1, "{trouble:?}");
    assert_eq!(trouble[0].1, "lane-manifest-decodes");
}

/// A list that has a part in a wrong place says nothing about that part. The
/// checkpoint that has it right is still looked at in full.
#[test]
fn a_part_misplaced_in_one_checkpoint_does_not_hide_damage_in_another() {
    let row = |path: &str, hash: &str| {
        format!(r#"{{"hash":"{hash}","kind":"file","mode":420,"path":"{path}","size":1}}"#)
    };
    // `verify` goes by record id: both orders are met among these.
    for at in 0..8 {
        let store = fixture_copy("diff-and-fork", &format!("list-place-{at}"));
        let gone = checkpoint_format::sha256_hex(format!("gone {at}").as_bytes());
        let kept = put(&store, b"k");
        let files = format!(r#"{{"files":[{},{}]}}"#, row("a", &gone), row("b", &kept));
        let part = put(&store, files.as_bytes());
        for first in ["a", "0"] {
            let payload = format!(
                r#"{{"ignore":{{"patterns":["{at}"]}},"parts":[{{"first":"{first}","hash":"{part}"}}]}}"#
            );
            set_lane_of_tip(&store, "files", 2, &payload);
        }
        let verdict = verify(&store, true);
        let of = |id: &str| {
            let is = |row: &&JsonValue| {
                field(row, "id").and_then(JsonValue::as_str) == Some(id)
                    && field(row, "state").and_then(JsonValue::as_str) != Some(VERIFY_INTACT)
            };
            findings(&verdict).iter().filter(is).count()
        };
        assert_eq!(of(&gone), 1, "the missing content is found");
        assert_eq!(of(&part), 1, "and the wrong place");
    }
}
