//! Suggestions based on root markers are never installed as ignore rules.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use super::support::BIN;

struct Project(PathBuf);

impl Project {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ckpt-init-starter-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Project(dir)
    }

    fn touch(&self, rel: &str) {
        fs::write(self.0.join(rel), "x\n").unwrap();
    }

    fn ignore_file(&self) -> PathBuf {
        self.0.join(".ckptignore")
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn init(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let output = Command::new(BIN)
        .current_dir(cwd)
        .arg("init")
        .args(args)
        .output()
        .expect("spawn ckpt");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn recognised_tools_only_suggest_anchored_rules() {
    let project = Project::new("suggest");
    project.touch("Cargo.toml");
    project.touch("package.json");
    let (code, stdout, stderr) = init(&project.0, &["--project", "demo"]);
    assert_eq!(code, 0, "{stderr}");
    for hint in [
        "No .ckptignore written",
        "/target/ /node_modules/",
        "can exclude tracked source",
    ] {
        assert!(stdout.contains(hint), "{stdout}");
    }
    assert!(!project.ignore_file().exists());
}

#[test]
fn json_distinguishes_a_suggestion_from_a_written_policy() {
    let project = Project::new("json");
    project.touch("pyproject.toml");
    let (code, stdout, stderr) = init(&project.0, &["--project", "demo", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    let doc = checkpoint_format::parse_json(&stdout).unwrap();
    let body = doc.as_object().unwrap();
    assert!(body.get("starter_ignore").is_none());
    let suggestion = body.get("suggested_ignore").unwrap().as_object().unwrap();
    let patterns: Vec<&str> = suggestion
        .get("patterns")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(patterns, ["/.venv/", "/__pycache__/"]);
    assert!(!project.ignore_file().exists());
}

#[test]
fn reinitialising_preserves_and_warns_about_existing_rules() {
    let project = Project::new("existing");
    project.touch("Cargo.toml");
    let rules = "# mine\ntarget/\nextra/\n";
    fs::write(project.ignore_file(), rules).unwrap();
    for _ in 0..2 {
        let (code, stdout, stderr) = init(&project.0, &["--project", "demo"]);
        assert_eq!(code, 0, "{stderr}");
        assert!(stdout.contains("tracked source at any depth"), "{stdout}");
        assert_eq!(fs::read_to_string(project.ignore_file()).unwrap(), rules);
    }
}

#[test]
fn no_markers_means_no_file() {
    let project = Project::new("none");
    project.touch("notes.md");
    project.touch("go.mod");
    let (code, stdout, stderr) = init(&project.0, &["--project", "demo"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(!stdout.contains(".ckptignore"), "{stdout}");
    assert!(!project.ignore_file().exists());
}

#[test]
fn root_names_the_project_directory_independently_of_the_working_directory() {
    let project = Project::new("root-flag");
    let cwd = Project::new("root-flag-cwd");
    project.touch("pom.xml");
    cwd.touch("Cargo.toml");
    let store = cwd.0.join("elsewhere-store");
    let (code, stdout, stderr) = init(
        &cwd.0,
        &[
            "--project",
            "demo",
            "--store",
            store.to_str().unwrap(),
            "--root",
            project.0.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(stdout.contains("pom.xml"), "{stdout}");
    assert!(!stdout.contains("Cargo.toml"), "{stdout}");
    assert!(!project.ignore_file().exists());
    assert!(!cwd.ignore_file().exists());
}

#[test]
fn a_plain_save_and_size_report_refuse_malformed_ignore_files_in_json() {
    let project = Project::new("encoding");
    project.touch("notes");
    assert_eq!(init(&project.0, &[]).0, 0);
    for bytes in [b"\xff\xfen\0".as_slice(), b"n\0o\0", b"notes\n\xff"] {
        fs::write(project.ignore_file(), bytes).unwrap();
        for verb in ["save", "size-report"] {
            let out = Command::new(BIN)
                .current_dir(&project.0)
                .args([verb, "--json"])
                .output()
                .unwrap();
            let text = String::from_utf8(out.stdout).unwrap();
            assert!(!out.status.success(), "{verb} {text}");
            let doc = checkpoint_format::parse_json(&text).unwrap();
            let err = doc.as_object().unwrap();
            assert_eq!(
                err.get("code").and_then(|v| v.as_str()),
                Some("files/ignore-encoding"),
                "{verb} {text}"
            );
            assert!(
                text.contains(".ckptignore") && text.contains("UTF-8"),
                "{text}"
            );
        }
    }
}

#[test]
fn explicit_rules_still_govern_plain_captures() {
    let project = Project::new("explicit");
    project.touch("Cargo.toml");
    fs::create_dir_all(project.0.join("src/target")).unwrap();
    project.touch("src/target/option.rs");
    fs::write(project.ignore_file(), "target/\n").unwrap();
    assert_eq!(init(&project.0, &[]).0, 0);
    let report = Command::new(BIN)
        .current_dir(&project.0)
        .args(["size-report", "--json"])
        .output()
        .unwrap();
    assert!(report.status.success());
    let text = String::from_utf8_lossy(&report.stdout);
    // The explicit, unanchored target/ rule leaves Cargo.toml and .ckptignore.
    assert!(text.contains("\"total_files\": 2"), "{text}");
}
