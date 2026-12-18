//! The starter `.ckptignore` that `ckpt init` offers a new project.
//!
//! The content policy of Workspaces v1 is one visible file: everything is
//! project data except what `.ckptignore` names. A new project has no such
//! file, so init writes one that lists the regenerable outputs of the
//! toolchains it can see at the project root (a `Cargo.toml` means `target/`,
//! and so on), with a header that says what the file is and how to change it.
//!
//! Three rules keep it harmless:
//!
//! - an existing `.ckptignore` (or anything else at that name, a dangling
//!   symlink included) is never touched;
//! - no markers, no file: an empty policy file would only be noise, and the
//!   absence already means "everything is saved";
//! - the file is created with `create_new`, so a concurrent writer wins
//!   cleanly instead of being overwritten.
//!
//! Detection looks at the root only, by name; it reads no file contents. A
//! monorepo's nested toolchains are the user's to add.

use std::io::Write;
use std::path::{Path, PathBuf};

use checkpoint_capture::IGNORE_FILE;

/// Marker file at the project root, and the regenerable outputs it implies.
/// Deliberately short and uncontroversial: each entry is something its
/// toolchain recreates from the sources. `go.mod` has no entry because Go's
/// build cache lives outside the project.
const MARKERS: &[(&str, &[&str])] = &[
    ("Cargo.toml", &["target/"]),
    ("package.json", &["node_modules/"]),
    ("pyproject.toml", &[".venv/", "__pycache__/"]),
    ("requirements.txt", &[".venv/", "__pycache__/"]),
    ("setup.py", &[".venv/", "__pycache__/"]),
    ("build.gradle", &["build/", ".gradle/"]),
    ("build.gradle.kts", &["build/", ".gradle/"]),
    ("pom.xml", &["target/"]),
];

/// A marker found at the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detected {
    pub marker: &'static str,
    pub patterns: &'static [&'static str],
}

/// Which markers are present, given a way to ask whether a name exists at
/// the root. Pure: the caller supplies the question.
pub fn detect(has: &dyn Fn(&str) -> bool) -> Vec<Detected> {
    MARKERS
        .iter()
        .filter(|(marker, _)| has(marker))
        .map(|(marker, patterns)| Detected { marker, patterns })
        .collect()
}

/// The distinct patterns, in first-seen order.
pub fn patterns_of(detected: &[Detected]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for found in detected {
        for pattern in found.patterns {
            if !out.contains(pattern) {
                out.push(pattern);
            }
        }
    }
    out
}

/// The file body for what was detected.
pub fn render(detected: &[Detected]) -> String {
    let mut text = String::from(
        "# .ckptignore: what `ckpt save` leaves out of a checkpoint.\n\
         #\n\
         # Everything NOT listed here is saved: code, docs, reports, notes.\n\
         # The lines below are regenerable build output and installed\n\
         # dependencies, found from the files at the project root. Delete a\n\
         # line to save that content; add a line to leave more out.\n\
         #\n\
         # This is not gitignore: `dir/` matches that directory at any depth,\n\
         # a leading `/` anchors a pattern to the project root, `*` stays\n\
         # within one name, `**` crosses directories, and there is no `!`.\n",
    );
    let mut written: Vec<&str> = Vec::new();
    for found in detected {
        let fresh: Vec<&str> = found
            .patterns
            .iter()
            .copied()
            .filter(|pattern| !written.contains(pattern))
            .collect();
        if fresh.is_empty() {
            continue;
        }
        text.push_str(&format!("\n# {}\n", found.marker));
        for pattern in fresh {
            text.push_str(pattern);
            text.push('\n');
            written.push(pattern);
        }
    }
    text
}

/// What offering the starter file did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Starter {
    /// The file was created.
    Written {
        path: PathBuf,
        patterns: Vec<String>,
        markers: Vec<String>,
    },
    /// Something already exists at `.ckptignore`; it was left alone.
    Existing,
    /// No known toolchain marker at the root, so nothing was written.
    NothingDetected,
    /// The file could not be written; init itself is unaffected.
    Failed { reason: String },
}

/// Offer a starter `.ckptignore` at `root`. Never overwrites.
pub fn write_starter(root: &Path) -> Starter {
    let target = root.join(IGNORE_FILE);
    // Any existing entry counts, a symlink (even a dangling one) included.
    if std::fs::symlink_metadata(&target).is_ok() {
        return Starter::Existing;
    }
    let detected = detect(&|name| std::fs::symlink_metadata(root.join(name)).is_ok());
    if detected.is_empty() {
        return Starter::NothingDetected;
    }
    let body = render(&detected);
    let created = checkpoint_fs::wait_limit::bounded(|| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
    })
    .and_then(|mut file| file.write_all(body.as_bytes()));
    match created {
        Ok(()) => Starter::Written {
            path: target,
            patterns: patterns_of(&detected)
                .into_iter()
                .map(str::to_string)
                .collect(),
            markers: detected
                .iter()
                .map(|found| found.marker.to_string())
                .collect(),
        },
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Starter::Existing,
        Err(err) => Starter::Failed {
            reason: err.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn present(names: &'static [&'static str]) -> impl Fn(&str) -> bool {
        move |name| names.contains(&name)
    }

    fn temp(tag: &str) -> checkpoint_testdir::TestDir {
        let dir =
            std::env::temp_dir().join(format!("ckpt-ws-starter-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        checkpoint_testdir::TestDir::adopt(dir)
    }

    #[test]
    fn markers_map_to_their_regenerable_outputs() {
        let found = detect(&present(&["Cargo.toml", "package.json", "README.md"]));
        assert_eq!(patterns_of(&found), ["target/", "node_modules/"]);
        let found = detect(&present(&["pyproject.toml", "requirements.txt"]));
        assert_eq!(patterns_of(&found), [".venv/", "__pycache__/"]);
        let found = detect(&present(&["build.gradle.kts"]));
        assert_eq!(patterns_of(&found), ["build/", ".gradle/"]);
        assert_eq!(
            patterns_of(&detect(&present(&["pom.xml", "Cargo.toml"]))),
            ["target/"]
        );
    }

    #[test]
    fn go_and_unknown_projects_detect_nothing() {
        assert!(detect(&present(&["go.mod", "main.go"])).is_empty());
        assert!(detect(&present(&[])).is_empty());
    }

    #[test]
    fn the_body_explains_itself_and_lists_each_pattern_once() {
        let body = render(&detect(&present(&[
            "Cargo.toml",
            "pom.xml",
            "package.json",
        ])));
        assert!(body.contains("Everything NOT listed here is saved"));
        assert!(body.contains("Delete a\n# line to save that content"));
        let ignore = checkpoint_capture::parse_ignore(&body);
        assert_eq!(ignore, ["target/", "node_modules/"]);
    }

    #[test]
    fn written_when_absent_and_listing_what_was_found() {
        let dir = temp("write");
        std::fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(dir.join("package.json"), "{}\n").unwrap();
        let outcome = write_starter(&dir);
        let Starter::Written {
            path,
            patterns,
            markers,
        } = outcome
        else {
            panic!("expected a written starter, got {outcome:?}");
        };
        assert_eq!(path, dir.join(".ckptignore"));
        assert_eq!(patterns, ["target/", "node_modules/"]);
        assert_eq!(markers, ["Cargo.toml", "package.json"]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            checkpoint_capture::parse_ignore(&text),
            ["target/", "node_modules/"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_existing_ckptignore_is_never_overwritten() {
        let dir = temp("existing");
        std::fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        std::fs::write(dir.join(".ckptignore"), "mine/\n").unwrap();
        assert_eq!(write_starter(&dir), Starter::Existing);
        assert_eq!(
            std::fs::read_to_string(dir.join(".ckptignore")).unwrap(),
            "mine/\n"
        );
        // Even an empty one is somebody's decision.
        std::fs::write(dir.join(".ckptignore"), "").unwrap();
        assert_eq!(write_starter(&dir), Starter::Existing);
        assert_eq!(
            std::fs::read_to_string(dir.join(".ckptignore")).unwrap(),
            ""
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_markers_writes_no_file() {
        let dir = temp("none");
        std::fs::write(dir.join("notes.md"), "hi\n").unwrap();
        assert_eq!(write_starter(&dir), Starter::NothingDetected);
        assert!(!dir.join(".ckptignore").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_at_the_name_is_left_alone() {
        let dir = temp("dangling");
        std::fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        std::os::unix::fs::symlink("nowhere", dir.join(".ckptignore")).unwrap();
        assert_eq!(write_starter(&dir), Starter::Existing);
        assert!(!dir.join("nowhere").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
