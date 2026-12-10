//! A capped sweep must carry deferred members into the survivor pack,
//! including when interrupted before it records the admitted removal.

use super::{add_packed_garbage, fixture, readable, resume, rows_of, run_dirs, Command, CLOCK};
use checkpoint_format::JsonValue;

pub(super) fn run() {
    let root = fixture("bounded-packed-sweep");
    let (old_pack, orphans, survivor) = add_packed_garbage(&root, 3);
    let seam = "gc:pack-old-removed-rows-unwritten";
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--probe", root.to_str().unwrap()])
        .env("CHECKPOINT_ALLOW_CRASH_POINTS", "1")
        .env("CHECKPOINT_CRASH_AT", seam)
        .env("CHECKPOINT_RS_NOW_MS", CLOCK)
        .env("CHECKPOINT_RS_TEST_GC_RECEIPT_LIMIT", "3500")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains(&format!("CRASH-POINT {seam}")),
        "{stdout}{stderr}"
    );

    let runs = run_dirs(&root);
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert!(!old_pack.exists());
    assert!(!run.join("swept.jsonl").exists());

    let decisions = rows_of(&run.join("decisions.jsonl"));
    let [decision] = decisions.as_slice() else {
        panic!("the cap should admit one packed object: {decisions:?}");
    };
    let admitted = decision.get("id").and_then(JsonValue::as_str).unwrap();
    assert!(orphans.iter().any(|id| id == admitted));
    for id in &orphans {
        assert_eq!(readable(&root, id), id != admitted, "{id}");
    }
    assert!(readable(&root, &survivor));

    resume(&root, run);
    let recovered = rows_of(&run.join("swept.jsonl"));
    assert!(
        recovered.iter().any(|row| {
            row.get("id").and_then(JsonValue::as_str) == Some(admitted)
                && row.get("present") == Some(&JsonValue::Bool(true))
        }),
        "{recovered:?}"
    );
    assert!(recovered
        .iter()
        .all(|row| row.get("id").and_then(JsonValue::as_str) == Some(admitted)));
    assert!(orphans.iter().all(|id| !readable(&root, id)));
    assert!(readable(&root, &survivor));
    std::fs::remove_dir_all(root).unwrap();
}
