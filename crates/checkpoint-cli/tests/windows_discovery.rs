//! Windows store discovery: the walk starts from plain `current_dir()`
//! (`C:\...`) while `home_dirs()` canonicalizes `%USERPROFILE%` to a verbatim
//! `\\?\C:\...` path (docs/HAZARDS.md H182, issue #72). The stop above home
//! compares canonical paths lazily (falling back to stripped plain paths
//! case-insensitively) so a store in home's parent is never adopted while
//! user-facing output stays plain.

#![cfg(windows)]

mod windows_common;

use std::path::Path;
use std::process::Command;

use windows_common::{must_succeed, Outcome, Scratch};

fn ckpt_with_home(cwd: &Path, home: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(args)
        .current_dir(cwd)
        .env("USERPROFILE", home)
        .env_remove("HOME")
        .env_remove("HOMEDRIVE")
        .env_remove("HOMEPATH")
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("spawn ckpt");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn discovery_from_a_plain_path_stops_above_home_and_never_adopts_parent_store() {
    let scratch = Scratch::new("discover-stop-above-home");
    let plain_base = scratch.dir.clone();
    let plain_home = plain_base.join("home");
    let plain_proj = plain_home.join("work").join("app");
    let sibling_proj = plain_base.join("sibling").join("app");
    std::fs::create_dir_all(&plain_proj).unwrap();
    std::fs::create_dir_all(&sibling_proj).unwrap();
    std::fs::write(plain_proj.join("a.txt"), "hello\n").unwrap();
    std::fs::write(sibling_proj.join("b.txt"), "sibling\n").unwrap();

    // Confirm the bug's premise on this machine: cwd is plain, canonical home
    // is verbatim `\\?\...`.
    assert!(
        !plain_proj.to_string_lossy().starts_with(r"\\?\"),
        "expected plain path: {}",
        plain_proj.display()
    );
    assert!(
        std::fs::canonicalize(&plain_home)
            .unwrap()
            .to_string_lossy()
            .starts_with(r"\\?\"),
        "expected verbatim canonical home"
    );

    // Plant a valid store in the parent of `%USERPROFILE%`.
    must_succeed(ckpt_with_home(
        &plain_base,
        &plain_home,
        &["init", "--project", "outside"],
    ));
    let before = must_succeed(ckpt_with_home(
        &plain_base,
        &plain_home,
        &["heads", "--json"],
    ))
    .stdout;

    // Neither a directory inside home nor a sibling under home's parent may
    // climb into home's parent and adopt its `.checkpoints`.
    for cwd in [&plain_proj, &sibling_proj] {
        for verb in ["save", "heads"] {
            let out = ckpt_with_home(cwd, &plain_home, &[verb]);
            assert_eq!(out.code, 1, "{} [{verb}]\n{}", cwd.display(), out.text());
            assert!(
                out.stderr.starts_with("REFUSED [cli/no-project]"),
                "{} [{verb}]\n{}",
                cwd.display(),
                out.text()
            );
            assert!(
                out.stderr.contains("home directory"),
                "{} [{verb}]\n{}",
                cwd.display(),
                out.text()
            );
        }
    }

    let after = must_succeed(ckpt_with_home(
        &plain_base,
        &plain_home,
        &["heads", "--json"],
    ))
    .stdout;
    assert_eq!(after, before, "the parent store must stay untouched");

    // A store in home itself works from home and refuses from below.
    must_succeed(ckpt_with_home(
        &plain_home,
        &plain_home,
        &["init", "--project", "athome"],
    ));
    must_succeed(ckpt_with_home(&plain_home, &plain_home, &["save"]));
    let below = ckpt_with_home(&plain_proj, &plain_home, &["save"]);
    assert_eq!(below.code, 1, "{}", below.text());
    assert!(
        below.stderr.starts_with("REFUSED [cli/discovered-home]"),
        "{}",
        below.text()
    );
    assert!(
        below.stderr.contains("in your home directory"),
        "{}",
        below.text()
    );
}

#[test]
fn discovery_through_a_junction_to_home_never_climbs_out_into_its_parent() {
    let scratch = Scratch::new("discover-home-junction");
    let plain_home = scratch.path("real-parent").join("home");
    let plain_proj_in_home = plain_home.join("work").join("app");
    let other_parent = scratch.path("other-parent");
    std::fs::create_dir_all(&plain_proj_in_home).unwrap();
    std::fs::create_dir_all(&other_parent).unwrap();
    std::fs::write(plain_proj_in_home.join("a.txt"), "hello\n").unwrap();

    // Plant a store in `other-parent` and place a junction to `home` inside it.
    must_succeed(ckpt_with_home(
        &other_parent,
        &plain_home,
        &["init", "--project", "other-parent"],
    ));
    let home_junction = other_parent.join("home-jct");
    scratch.junction(&home_junction, &plain_home);

    let out = ckpt_with_home(
        &home_junction.join("work").join("app"),
        &plain_home,
        &["save"],
    );
    assert_eq!(out.code, 1, "{}", out.text());
    assert!(
        out.stderr.starts_with("REFUSED [cli/no-project]"),
        "{}",
        out.text()
    );
    assert!(out.stderr.contains("home directory"), "{}", out.text());
}
