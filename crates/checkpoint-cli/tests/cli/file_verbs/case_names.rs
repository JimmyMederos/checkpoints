//! Names that differ from a protected one only by case (docs/HAZARDS.md W23).
//! On a case-sensitive destination `.GIT` is not `.git`: it is project data,
//! captured by `save`, and every restore verb must bring it back. Folding the
//! boundaries everywhere left such a checkpoint unrestorable and unprovable.

#[cfg(target_os = "linux")]
use super::support::{run, tree_bytes, TempDir};

#[cfg(target_os = "linux")]
#[test]
fn a_case_variant_of_a_vcs_name_round_trips_on_a_case_sensitive_destination() {
    let temp = TempDir::new("case-variant-vcs");
    let work = temp.0.join("work");
    for dir in [".GIT/sub", ".Jj", "src/.Sl"] {
        std::fs::create_dir_all(work.join(dir)).unwrap();
    }
    std::fs::write(work.join(".GIT/sub/data.txt"), b"not a repository\n").unwrap();
    std::fs::write(work.join(".Jj/notes"), b"jj notes\n").unwrap();
    std::fs::write(work.join("src/.Sl/x"), b"x\n").unwrap();
    std::fs::write(work.join("one.txt"), b"one\n").unwrap();
    assert_eq!(run(&temp.0, &["init", "--project", "case"]).code, 0);
    let saved = run(
        &temp.0,
        &["save", "--root", "./work", "--store", ".checkpoints"],
    );
    assert_eq!(saved.code, 0, "{}", saved.stderr);

    std::fs::create_dir_all(temp.0.join("empty")).unwrap();
    let restored = run(
        &temp.0,
        &[
            "restore-files",
            "main",
            "--root",
            "./empty",
            "--accept-different-root",
            "--yes",
        ],
    );
    assert_eq!(restored.code, 0, "{}{}", restored.stdout, restored.stderr);
    assert!(
        !restored.stdout.contains("protected boundary"),
        "{}",
        restored.stdout
    );
    assert_eq!(tree_bytes(&temp.0.join("empty")), tree_bytes(&work));

    let taken_into = temp.0.join("taken");
    std::fs::create_dir_all(&taken_into).unwrap();
    let taken = run(
        &temp.0,
        &[
            "take",
            "main",
            "--root",
            "./taken",
            "--accept-different-root",
            "--yes",
            "--",
            ".GIT/sub/data.txt",
        ],
    );
    assert_eq!(taken.code, 0, "{}{}", taken.stdout, taken.stderr);
    assert_eq!(
        std::fs::read(taken_into.join(".GIT/sub/data.txt")).unwrap(),
        b"not a repository\n"
    );

    let proved = run(&temp.0, &["prove", "main", "--store", ".checkpoints"]);
    assert_eq!(proved.code, 0, "{}{}", proved.stdout, proved.stderr);
    assert!(!proved.stdout.contains("NOT PROVED"), "{}", proved.stdout);
}
