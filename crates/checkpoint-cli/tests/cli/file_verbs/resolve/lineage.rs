use super::super::support::{run, run_crash, run_paused};
use super::field;
use super::{
    assert_nothing_changed, code_of, edit_all, edited, files, interrupted_load, interrupted_take,
    project, record, record_file_of, rewrite_record, write, LOAD_YES,
};

/// `--abort` puts back the checkpoint `lineage.rescue_id` names. That id must be
/// the tip of the rescue head the record names, or an ancestor of that tip.
#[test]
fn a_rescue_id_that_its_head_does_not_lead_to_is_refused() {
    let args_list: [&[&str]; 2] = [
        &["load", "--abort", "--dry-run"],
        &["load", "--abort", "--yes", "--confirm-unusual"],
    ];
    // (a) the id is another real checkpoint (the target), the reference says
    // otherwise; (b) both agree on the wrong checkpoint, so only the head can
    // tell; (c) the head is gone; (d) the record names no head.
    for (case, says) in [
        ("id-only", "different checkpoint"),
        ("id-and-reference", "forked from it"),
        ("ancestor-of-fork", "does not lead to it"),
        ("head-gone", "no longer exists"),
        ("no-head", "names no rescue head"),
    ] {
        let temp = if case == "ancestor-of-fork" {
            // Two saved checkpoints, so the one the rescue was forked from has a
            // parent of its own.
            let temp = project("h4-rescue-id-ancestor-of-fork");
            write(
                &temp,
                "a.txt",
                "second a
",
            );
            let save = run(
                &temp.0,
                &["save", "--root", "./work", "--store", ".checkpoints"],
            );
            assert_eq!(save.code, 0, "{}", save.stderr);
            edit_all(&temp);
            let crashed = run_crash(&temp.0, "restore:mid-write", &LOAD_YES);
            assert_ne!(crashed.code, 0, "{}", crashed.stderr);
            temp
        } else {
            interrupted_load(&format!("h4-rescue-id-{case}"))
        };
        let rec = record(&temp);
        let id = field(&rec, &["lineage", "rescue_id"])
            .as_str()
            .unwrap()
            .to_string();
        let target = field(&rec, &["lineage", "target_id"])
            .as_str()
            .unwrap()
            .to_string();
        let rescue_ref = field(&rec, &["rescue_ref"]).as_str().unwrap().to_string();
        let head = field(&rec, &["rescue_head"]).as_str().unwrap().to_string();
        let grandparent = {
            let text = std::fs::read_to_string(record_file_of(&temp, &target)).unwrap();
            text.find("\"parents\":[\"").map(|at| {
                let start = at + "\"parents\":[\"".len();
                text[start..start + 64].to_string()
            })
        };
        let bytes = rewrite_record(&temp, |text| match case {
            "ancestor-of-fork" => {
                let first = grandparent.clone().expect("the target has a parent");
                let (name, _) = rescue_ref.split_once('@').unwrap();
                text.replace(
                    &format!("\"rescue_id\": \"{id}\""),
                    &format!("\"rescue_id\": \"{first}\""),
                )
                .replace(
                    &format!("\"rescue_ref\": \"{rescue_ref}\""),
                    &format!("\"rescue_ref\": \"{name}@{}\"", &first[..8]),
                )
            }
            "id-only" => text.replace(
                &format!("\"rescue_id\": \"{id}\""),
                &format!("\"rescue_id\": \"{target}\""),
            ),
            "id-and-reference" => {
                let (name, _) = rescue_ref.split_once('@').unwrap();
                text.replace(
                    &format!("\"rescue_id\": \"{id}\""),
                    &format!("\"rescue_id\": \"{target}\""),
                )
                .replace(
                    &format!("\"rescue_ref\": \"{rescue_ref}\""),
                    &format!("\"rescue_ref\": \"{name}@{}\"", &target[..8]),
                )
            }
            "head-gone" => text.replace(
                &format!("\"rescue_head\": \"{head}\""),
                "\"rescue_head\": \"no-such-head\"",
            ),
            _ => text.replace(
                &format!("\"rescue_head\": \"{head}\""),
                "\"rescue_head\": null",
            ),
        });
        let tree = files(&temp);
        for args in args_list {
            let out = run(&temp.0, args);
            assert_eq!(out.code, 1, "{case} {args:?}: {}{}", out.stdout, out.stderr);
            assert_eq!(
                code_of(&out),
                "restore/rescue-unverified",
                "{case}: {}",
                out.stderr
            );
            assert!(out.stderr.contains("rename"), "{case}: {}", out.stderr);
            assert!(out.stderr.contains(says), "{case}: {}", out.stderr);
            assert!(
                out.stderr.contains("Nothing was changed"),
                "{case}: {}",
                out.stderr
            );
            assert_nothing_changed(&temp, &tree, &bytes);
        }
    }
}

/// The head may have moved on past the rescue (a child checkpoint on it): the
/// rescue is then an ancestor of the tip, and is trusted.
#[test]
fn a_rescue_that_is_an_ancestor_of_its_heads_tip_is_trusted() {
    let temp = interrupted_load("h4-ancestor");
    let head = field(&record(&temp), &["rescue_head"])
        .as_str()
        .unwrap()
        .to_string();
    let publisher = checkpoint_store::Publisher::open(&temp.0.join(".checkpoints")).unwrap();
    checkpoint_store::checkpoint(
        &publisher,
        "resolve",
        "root",
        || 1_767_225_600_000,
        &checkpoint_store::CheckpointArgs {
            head: Some(head.as_str()),
            ..checkpoint_store::CheckpointArgs::new(vec![], "2026-08-25T12:00:00.000Z")
        },
    )
    .unwrap();
    let out = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert_eq!(files(&temp), edited());
}

/// A scope in the record is put through the validation a typed path gets.
#[test]
fn a_scope_in_the_record_is_validated_like_a_path_typed_on_the_command_line() {
    let cases = [
        ("a path outside the root", "\"../outside.txt\""),
        (
            "an absolute path elsewhere",
            "\"/etc/passwd\", \"C:/Windows/x.txt\"",
        ),
        ("protected metadata", "\".git/config\""),
        ("an empty scope", ""),
        ("not normalized", "\"dir//z.txt\", \"./dir/a.txt\""),
    ];
    for (label, scope) in cases {
        let temp = interrupted_take(&format!("h4-scope-{}", label.replace(' ', "-")));
        let bytes = rewrite_record(&temp, |text| {
            let start = text.find("\"scope\": [").unwrap() + "\"scope\": [".len();
            let end = start + text[start..].find(']').unwrap();
            format!("{}{}{}", &text[..start], scope, &text[end..])
        });
        let tree = files(&temp);
        for args in [
            vec!["take", "--abort", "--dry-run"],
            vec!["take", "--continue", "--dry-run"],
            vec!["take", "--abort", "--yes", "--confirm-unusual"],
        ] {
            let out = run(&temp.0, &args);
            assert_eq!(
                out.code, 1,
                "{label} {args:?}: {}{}",
                out.stdout, out.stderr
            );
            assert_eq!(
                code_of(&out),
                "restore/record-scope-invalid",
                "{label} {args:?}: {}",
                out.stderr
            );
            assert!(out.stderr.contains("rename"), "{label}: {}", out.stderr);
            assert_nothing_changed(&temp, &tree, &bytes);
        }
    }
}

/// R11. After a pass that stopped, the record's own rescue (`rescue_ref`,
/// `rescue_head`, `lineage.rescue_id`) is still the ORIGINAL one, not the
/// pass's, and `--abort` goes back to the tree before the first restore, not
/// to the half-switched tree the failed pass rescued. (Survivor: the intent's
/// rescue replaced by the new one.)
#[test]
fn a_stopped_pass_leaves_the_records_own_rescue_the_original_one() {
    let temp = interrupted_load("m5-r11");
    let before = record(&temp);
    let original = (
        field(&before, &["rescue_ref"])
            .as_str()
            .unwrap()
            .to_string(),
        field(&before, &["rescue_head"])
            .as_str()
            .unwrap()
            .to_string(),
        field(&before, &["lineage", "rescue_id"])
            .as_str()
            .unwrap()
            .to_string(),
    );
    let args = ["load", "--continue", "--yes", "--confirm-unusual"];
    let out = run_paused(&temp.0, "restore:written-before-verify", &args, || {
        write(&temp, "c.txt", "someone else wrote this\n");
    });
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let after = record(&temp);
    assert_eq!(
        field(&after, &["rescue_ref"]).as_str(),
        Some(original.0.as_str())
    );
    assert_eq!(
        field(&after, &["rescue_head"]).as_str(),
        Some(original.1.as_str())
    );
    assert_eq!(
        field(&after, &["lineage", "rescue_id"]).as_str(),
        Some(original.2.as_str())
    );
    let later = field(&after, &["lineage", "later_rescues"])
        .as_array()
        .unwrap();
    assert_eq!(later.len(), 1);
    assert_ne!(
        field(&later[0], &["rescue_head"]).as_str(),
        Some(original.1.as_str())
    );
    assert_ne!(
        field(&later[0], &["rescue_ref"]).as_str(),
        Some(original.0.as_str())
    );
    // The tree the failed pass left is NOT what abort goes back to.
    write(&temp, "a.txt", "mine after the stopped pass\n");
    let abort = run(&temp.0, &["load", "--abort", "--yes", "--confirm-unusual"]);
    assert_eq!(abort.code, 0, "{}{}", abort.stdout, abort.stderr);
    assert_eq!(files(&temp), edited());
}
