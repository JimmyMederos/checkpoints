//! A store whose config is damaged is a damaged store, not "no store here":
//! each verb names the file and points away from `ckpt init`. Verify reports
//! damage (exit 1), and the other verbs refuse to open the store (exit 3).
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct World {
    base: PathBuf,
}

impl World {
    fn new(tag: &str) -> World {
        let base = std::env::temp_dir().join(format!("ckpt-damaged-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home/proj/src")).unwrap();
        let w = World {
            base: fs::canonicalize(&base).unwrap(),
        };
        fs::write(w.proj().join("a.txt"), "a\n").unwrap();
        assert_eq!(w.run(&w.proj(), &["init", "--project", "p"]).0, 0);
        assert_eq!(w.run(&w.proj(), &["save"]).0, 0);
        w
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    fn config(&self) -> PathBuf {
        self.proj().join(".checkpoints/store.json")
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> (i32, String, String) {
        let output = Command::new(BIN)
            .current_dir(cwd)
            .args(args)
            .env("HOME", self.base.join("home"))
            .env_remove("CHECKPOINT_ENV_KEY")
            .output()
            .unwrap();
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

const VERBS: &[&[&str]] = &[
    &["heads"],
    &["verify"],
    &["log"],
    &["show"],
    &["journal"],
    &["graph"],
    &["save"],
    &["gc"],
    &["gc", "--yes"],
    &["undo"],
    &["fork", "main", "x", "--yes"],
    &["load", "main", "--yes"],
    &["ids"],
];

#[test]
fn a_damaged_config_is_never_reported_as_no_store_by_any_verb() {
    let w = World::new("config");
    let good = fs::read(w.config()).unwrap();
    for damage in [
        b"{".to_vec(),
        b"[]".to_vec(),
        b"\"text\"".to_vec(),
        b"null".to_vec(),
        b"{}".to_vec(),
        Vec::new(),
        b"{\"project_id\": 7}".to_vec(),
    ] {
        fs::write(w.config(), &damage).unwrap();
        for args in VERBS {
            // From the project, and from a subdirectory that finds it.
            for cwd in [w.proj(), w.proj().join("src")] {
                let (code, stdout, stderr) = w.run(&cwd, args);
                let what = format!(
                    "{:?} {args:?} from {}: {stdout}{stderr}",
                    String::from_utf8_lossy(&damage),
                    cwd.display()
                );
                let (expected_exit, expected_code) = if args[0] == "verify" {
                    (1, "verify/damaged-store-config")
                } else {
                    (3, "store/config-unreadable")
                };
                assert_eq!(code, expected_exit, "{what}");
                assert!(
                    stderr.starts_with(&format!("REFUSED [{expected_code}]")),
                    "{what}"
                );
                assert!(stderr.contains("store.json"), "{what}");
                assert!(!stderr.contains("init"), "{what}");
                assert!(!stderr.contains("no store here"), "{what}");
            }
        }
        // The machine envelope says the same.
        let (code, stdout, _) = w.run(&w.proj(), &["heads", "--json"]);
        assert_eq!(code, 3, "{stdout}");
        assert!(
            stdout.contains("\"code\": \"store/config-unreadable\""),
            "{stdout}"
        );
        assert!(stdout.contains("\"exit\": 3"), "{stdout}");
    }
    // The damage was only ever in the file; mend it and the store is back.
    fs::write(w.config(), &good).unwrap();
    assert_eq!(w.run(&w.proj(), &["heads"]).0, 0);
}

#[test]
fn a_dot_checkpoints_without_a_config_is_damaged_too_and_the_nearest_one_wins() {
    let w = World::new("missing");
    // Removed config.
    let good = fs::read(w.config()).unwrap();
    fs::remove_file(w.config()).unwrap();
    let (code, stdout, stderr) = w.run(&w.proj().join("src"), &["heads"]);
    assert_eq!(code, 3, "{stdout}{stderr}");
    assert!(
        stderr.starts_with("REFUSED [store/config-unreadable]"),
        "{stderr}"
    );
    assert!(
        stderr.contains("store.json") && !stderr.contains("init"),
        "{stderr}"
    );
    fs::write(w.config(), &good).unwrap();
    // An empty nearer .checkpoints is not skipped for the good outer one.
    fs::create_dir_all(w.proj().join("src/.checkpoints")).unwrap();
    let (code, stdout, stderr) = w.run(&w.proj().join("src"), &["save"]);
    assert_eq!(code, 3, "{stdout}{stderr}");
    assert!(
        stderr.starts_with("REFUSED [store/config-unreadable]"),
        "{stderr}"
    );
    assert!(stderr.contains("src/.checkpoints"), "{stderr}");
}

#[test]
fn a_store_that_does_not_exist_still_says_to_init() {
    let w = World::new("absent");
    let empty = w.base.join("home/elsewhere");
    fs::create_dir_all(&empty).unwrap();
    let (code, _, stderr) = w.run(&empty, &["heads"]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.starts_with("REFUSED [cli/no-project]"), "{stderr}");
    assert!(stderr.contains("ckpt init"), "{stderr}");
    let (code, _, stderr) = w.run(&empty, &["heads", "--store", "nowhere"]);
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("ckpt init"), "{stderr}");
}
