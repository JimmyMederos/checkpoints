//! `ckpt --version` and `ckpt version`: which build this is. Answered before
//! anything is parsed or opened, so it works without a store and on every
//! platform. Any other use of the word falls through to the usual parsing
//! and its errors.

use std::io::Write;

use checkpoint_format::{JsonObject, JsonValue};

/// The release version, from the workspace manifest.
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The commit the binary was built from, when the build named one: release
/// builds set `CKPT_BUILD_COMMIT`; otherwise `build.rs` records the checkout's
/// short commit (`+dirty` when a source it is built from differs), or nothing without git.
pub(crate) const BUILD_COMMIT: Option<&str> = option_env!("CKPT_BUILD_COMMIT");

// Optional operations for integrations. This says which syntax the binary
// implements. Filesystem support, inspection and approval are runtime checks.
const FEATURES: &[&str] = if cfg!(target_os = "linux") {
    &[
        "action.run",
        "agent.handoff.path",
        "agent.run.record",
        "builds.plan",
        "cleanup.recommend",
        "cleanup.recommend.drive",
        "cleanup.recommend.estimate",
        "cleanup.recommend.only",
        "cleanup.review",
        "cleanup.space",
        "find.pick",
    ]
} else {
    &[]
};

/// The commit to print: an empty recorded value (`CKPT_BUILD_COMMIT=`) is none.
fn shown(commit: Option<&str>) -> Option<&str> {
    commit.filter(|c| !c.is_empty())
}

/// `Some(exit code)` when `argv` asks for the version, alone or with
/// `--json`; `None` for anything else.
pub(crate) fn answer(
    argv: &[String],
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Option<i32> {
    let mut json = false;
    let mut asked = false;
    for arg in argv {
        match arg.as_str() {
            "--json" if !json => json = true,
            "--version" | "version" if !asked => asked = true,
            _ => return None,
        }
    }
    if !asked {
        return None;
    }
    let commit = shown(BUILD_COMMIT);
    let text = if json {
        let mut object = JsonObject::from([
            ("version", JsonValue::from(VERSION)),
            ("os", JsonValue::from(std::env::consts::OS)),
            ("arch", JsonValue::from(std::env::consts::ARCH)),
        ]);
        object.set("commit", commit.map_or(JsonValue::Null, JsonValue::from));
        object.set(
            "features",
            JsonValue::Array(FEATURES.iter().copied().map(JsonValue::from).collect()),
        );
        match crate::emit::pretty(&JsonValue::Object(object)) {
            Ok(text) => text,
            Err(err) => {
                let _ = writeln!(stderr, "ckpt: {err}");
                return Some(1);
            }
        }
    } else {
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        match commit {
            Some(commit) => format!("ckpt {VERSION} ({commit}, {os} {arch})"),
            None => format!("ckpt {VERSION} ({os} {arch})"),
        }
    };
    if let Err(err) = writeln!(stdout, "{text}").and_then(|()| stdout.flush()) {
        let _ = writeln!(stderr, "ckpt: could not write to stdout: {err}");
        return Some(1);
    }
    Some(0)
}

#[cfg(test)]
#[path = "../build/commit.rs"]
mod build_commit;

#[cfg(test)]
mod tests {
    use super::*;

    fn run(words: &[&str]) -> (Option<i32>, String) {
        let argv: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = answer(&argv, &mut out, &mut err);
        (code, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_flag_and_the_word_both_print_the_version() {
        for words in [&["--version"][..], &["version"]] {
            let (code, out) = run(words);
            assert_eq!(code, Some(0));
            assert!(out.starts_with(&format!("ckpt {VERSION} (")), "{out}");
        }
    }

    #[test]
    fn json_names_version_platform_and_commit() {
        let (code, out) = run(&["--version", "--json"]);
        assert_eq!(code, Some(0));
        let value = checkpoint_format::parse::parse_json(out.trim()).unwrap();
        let JsonValue::Object(object) = value else {
            panic!("{out}")
        };
        assert_eq!(object.get("version"), Some(&JsonValue::from(VERSION)));
        assert_eq!(
            object.get("os"),
            Some(&JsonValue::from(std::env::consts::OS))
        );
        assert!(object.get("commit").is_some());
        let features = object.get("features").unwrap().as_array().unwrap();
        if cfg!(target_os = "linux") {
            assert!(features.contains(&JsonValue::from("cleanup.recommend")));
            assert!(features.contains(&JsonValue::from("agent.run.record")));
            assert!(features.contains(&JsonValue::from("find.pick")));
        } else {
            assert!(features.is_empty());
        }
    }

    #[test]
    fn any_other_use_falls_through() {
        for words in [
            &[][..],
            &["save", "--version"],
            &["version", "extra"],
            &["--version", "--version"],
            &["--json"],
            &["--version", "--store", "x"],
        ] {
            assert_eq!(run(words).0, None, "{words:?}");
        }
    }

    /// A build from this repository's checkout records its commit (12 hex
    /// digits, maybe `+dirty`), unless the build was given one.
    #[test]
    fn a_checkout_build_records_its_commit() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        if std::env::var_os(build_commit::VAR).is_some()
            || build_commit::from_checkout(manifest).is_none()
        {
            return; // not a git checkout (a tarball), or a release build
        }
        let commit = BUILD_COMMIT.expect("a checkout build records its commit");
        let sha = commit.strip_suffix("+dirty").unwrap_or(commit);
        assert_eq!(sha.len(), 12, "{commit}");
        assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()), "{commit}");
    }
}

#[cfg(test)]
mod build_script {
    use super::build_commit::{from_checkout, record};
    use checkpoint_testdir::TestDir;
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_PREFIX")
            .status()
            .is_ok_and(|s| s.success())
    }

    fn scratch(tag: &str) -> TestDir {
        let dir = std::env::temp_dir().join(format!("ckpt-build-{tag}-{}", std::process::id()));
        let _ = checkpoint_testdir::remove_tree(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TestDir::adopt(dir)
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A repository laid out like this one: `<root>/crates/checkpoint-cli`.
    fn checkout(tag: &str) -> Option<TestDir> {
        let root = scratch(tag);
        put(
            &root.join("crates/checkpoint-cli/Cargo.toml"),
            "[package]\n",
        );
        put(&root.join("crates/checkpoint-cli/src/lib.rs"), "\n");
        put(&root.join("docs/a.md"), "a\n");
        let made = git(&root, &["init", "-q"])
            && git(&root, &["add", "-A"])
            && git(&root, &["commit", "-q", "-m", "x"]);
        made.then_some(root)
    }

    #[test]
    fn this_layout_records_its_commit_and_marks_only_source_edits_dirty() {
        let Some(root) = checkout("own") else {
            return; // no git here
        };
        let manifest = root.join("crates/checkpoint-cli");
        let clean = from_checkout(&manifest).expect("a commit").commit;
        assert_eq!(clean.len(), 12, "{clean}");
        assert!(!clean.ends_with("+dirty"));
        put(&root.join("docs/a.md"), "edited\n");
        assert_eq!(from_checkout(&manifest).unwrap().commit, clean);
        put(&root.join("crates/checkpoint-cli/src/lib.rs"), "edited\n");
        let found = from_checkout(&manifest).unwrap();
        assert_eq!(found.commit, format!("{clean}+dirty"));
        assert!(found.watch.iter().all(|path| path.exists()));
    }

    #[test]
    fn a_branch_only_in_packed_refs_is_watched_through_its_directory() {
        let Some(root) = checkout("packed") else {
            return;
        };
        assert!(git(&root, &["pack-refs", "--all"]));
        let found = from_checkout(&root.join("crates/checkpoint-cli")).unwrap();
        let heads = root.join(".git/refs/heads").canonicalize().unwrap();
        assert!(
            found
                .watch
                .iter()
                .any(|p| p.canonicalize().ok() == Some(heads.clone())),
            "{:?}",
            found.watch
        );
    }

    #[test]
    fn a_given_commit_wins_and_an_empty_one_records_none() {
        let Some(root) = checkout("given") else {
            return;
        };
        let manifest = root.join("crates/checkpoint-cli");
        let (value, watch) = record(Some("abc123".to_string()), &manifest);
        assert_eq!(value.as_deref(), Some("abc123"));
        assert!(watch.is_empty());
        let (value, _) = record(Some(String::new()), &manifest);
        assert_eq!(value.as_deref(), Some(""));
        assert_eq!(super::shown(value.as_deref()), None);
        let (value, watch) = record(None, &manifest);
        assert_eq!(value.map(|v| v.len()), Some(12));
        assert!(!watch.is_empty());
    }

    #[test]
    fn a_copy_inside_another_repository_or_outside_git_records_nothing() {
        // `cargo vendor` layout: <other>/vendor/checkpoint-cli.
        let other = scratch("vendored");
        put(
            &other.join("vendor/checkpoint-cli/Cargo.toml"),
            "[package]\n",
        );
        put(&other.join("vendor/checkpoint-cli/src/lib.rs"), "\n");
        if git(&other, &["init", "-q"])
            && git(&other, &["add", "-A"])
            && git(&other, &["commit", "-q", "-m", "x"])
        {
            assert!(from_checkout(&other.join("vendor/checkpoint-cli")).is_none());
            // The same layout as ours, but the manifest is not tracked.
            put(
                &other.join("crates/checkpoint-cli/Cargo.toml"),
                "[package]\n",
            );
            assert!(from_checkout(&other.join("crates/checkpoint-cli")).is_none());
        }
        let plain = scratch("plain");
        put(
            &plain.join("crates/checkpoint-cli/Cargo.toml"),
            "[package]\n",
        );
        assert!(from_checkout(&plain.join("crates/checkpoint-cli")).is_none());
    }
}
