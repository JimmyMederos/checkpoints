//! A flag a command does not take is refused for that command, even when
//! another command takes it. The command's help page is the one list, so
//! help, the allow-list and the parser cannot disagree.
#![cfg(unix)]

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

fn run(cwd: &std::path::Path, args: &[&str]) -> (i32, String, String) {
    let output = Command::new(BIN)
        .current_dir(cwd)
        .args(args)
        .env("HOME", cwd)
        .output()
        .unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn scratch(tag: &str) -> checkpoint_testdir::TestDir {
    let dir = std::env::temp_dir().join(format!("ckpt-flags-{tag}-{}", std::process::id()));
    let _ = checkpoint_testdir::remove_tree(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    checkpoint_testdir::TestDir::adopt(dir)
}

/// Every command crossed with every flag it does not take: exit 2,
/// cli/unknown-flag, naming the command, and nothing created. The refusal
/// comes before the store is looked for, so it is safe to try on the
/// destructive ones.
#[test]
fn every_command_refuses_every_flag_it_does_not_take() {
    let dir = scratch("matrix");
    let flags = checkpoint_cli::args::known_flags();
    let mut tried = 0;
    for name in checkpoint_cli::help::command_names() {
        let taken = checkpoint_cli::help::flags_of(name).expect("a page");
        let words: Vec<&str> = name.split(' ').collect();
        for (flag, takes_value) in &flags {
            if taken.iter().any(|t| t == flag) {
                continue;
            }
            let mut args = words.clone();
            let long = format!("--{flag}");
            args.push(&long);
            if *takes_value {
                args.push("x");
            }
            let (code, stdout, stderr) = run(&dir, &args);
            assert_eq!(code, 2, "{args:?}: {stdout}{stderr}");
            if *flag == "json" {
                let doc = checkpoint_format::parse_json(&stdout).unwrap();
                let field = |key| {
                    doc.as_object()
                        .and_then(|o| o.get(key))
                        .and_then(checkpoint_format::JsonValue::as_str)
                };
                assert_eq!(field("code"), Some("cli/unknown-flag"));
                assert!(field("message")
                    .unwrap()
                    .contains(&format!("`ckpt {name}`")));
                tried += 1;
                continue;
            }
            assert!(
                stderr.starts_with("REFUSED [cli/unknown-flag]"),
                "{args:?}: {stderr}"
            );
            assert!(
                stderr.contains(&format!("`ckpt {name}`")),
                "{args:?}: {stderr}"
            );
            tried += 1;
        }
    }
    assert!(tried > 500, "{tried}");
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "something was created"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_named_cases_from_the_review_are_refused_and_change_nothing() {
    let dir = scratch("named");
    assert_eq!(run(&dir, &["init", "--project", "p"]).0, 0);
    std::fs::write(dir.join("f.txt"), "x\n").unwrap();
    assert_eq!(run(&dir, &["save"]).0, 0);
    let heads = run(&dir, &["heads", "--json"]).1;
    for args in [
        vec!["fork", "main", "side", "--yes", "-m", "hi"],
        vec!["heads", "-m", "x"],
        vec!["verify", "-m", "x"],
        vec!["log", "--files"],
        vec!["delete", "main", "--dry-run"],
        vec!["undo", "--dry-run"],
        vec!["redo", "--yes"],
        vec!["overwrite", "main", "main", "--dry-run"],
        vec!["gc", "--force"],
    ] {
        let (code, stdout, stderr) = run(&dir, &args);
        assert_eq!(code, 2, "{args:?}: {stdout}{stderr}");
        assert!(
            stderr.starts_with("REFUSED [cli/unknown-flag]"),
            "{args:?}: {stderr}"
        );
    }
    assert_eq!(
        run(&dir, &["heads", "--json"]).1,
        heads,
        "a refused command changed the store"
    );
    // What each command does take still works, the common flags included.
    for args in [
        vec!["save", "--files", "-m", "again", "--allow-unchanged"],
        vec!["heads", "--all", "--json", "--lock-timeout", "5"],
        vec!["gc", "--dry-run"],
        vec!["fork", "main", "side", "--yes"],
    ] {
        let (code, stdout, stderr) = run(&dir, &args);
        assert_eq!(code, 0, "{args:?}: {stdout}{stderr}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
