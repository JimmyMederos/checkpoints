//! `ckpt init` offers a starter `.ckptignore` from the toolchain markers at
//! the project root: written when absent, never overwritten, silent when
//! there is nothing to list.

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
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("spawn ckpt");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn a_starter_is_written_and_announced_when_the_root_has_none() {
    let project = Project::new("written");
    project.touch("Cargo.toml");
    project.touch("package.json");
    let (code, stdout, stderr) = init(&project.0, &["--project", "demo"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stdout.contains("initialized checkpoint store at"),
        "{stdout}"
    );
    assert!(
        stdout.contains("wrote a starter") && stdout.contains("target/ node_modules/"),
        "{stdout}"
    );
    assert!(
        stdout.contains("delete a line to save that content"),
        "{stdout}"
    );

    let body = fs::read_to_string(project.ignore_file()).unwrap();
    assert!(
        body.contains("Everything NOT listed here is saved"),
        "{body}"
    );
    assert!(
        body.contains("\ntarget/\n") && body.contains("\nnode_modules/\n"),
        "{body}"
    );
    // Comments explain; only the two real lines are patterns.
    let patterns: Vec<&str> = body
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    assert_eq!(patterns, ["target/", "node_modules/"]);
}

#[test]
fn the_json_payload_carries_what_was_written() {
    let project = Project::new("json");
    project.touch("pyproject.toml");
    let (code, stdout, stderr) = init(&project.0, &["--project", "demo", "--json"]);
    assert_eq!(code, 0, "{stderr}");
    let doc = checkpoint_format::parse_json(&stdout).unwrap();
    let starter = doc
        .as_object()
        .and_then(|o| o.get("starter_ignore"))
        .and_then(|v| v.as_object())
        .expect("starter_ignore");
    let patterns: Vec<&str> = starter
        .get("patterns")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(patterns, [".venv/", "__pycache__/"]);
}

#[test]
fn an_existing_ckptignore_is_never_overwritten_not_even_on_a_second_init() {
    let project = Project::new("existing");
    project.touch("Cargo.toml");
    fs::write(project.ignore_file(), "# mine\nbuild-cache/\n").unwrap();
    let (code, stdout, stderr) = init(&project.0, &["--project", "demo"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(!stdout.contains("wrote a starter"), "{stdout}");
    assert_eq!(
        fs::read_to_string(project.ignore_file()).unwrap(),
        "# mine\nbuild-cache/\n"
    );

    // A starter the user then edited survives a repeated init too.
    let again = Project::new("twice");
    again.touch("Cargo.toml");
    assert_eq!(init(&again.0, &["--project", "demo"]).0, 0);
    fs::write(again.ignore_file(), "target/\nextra/\n").unwrap();
    let (code, stdout, _) = init(&again.0, &["--project", "demo"]);
    assert_eq!(code, 0);
    assert!(!stdout.contains("wrote a starter"), "{stdout}");
    assert_eq!(
        fs::read_to_string(again.ignore_file()).unwrap(),
        "target/\nextra/\n"
    );
}

#[test]
fn no_markers_means_no_file() {
    let project = Project::new("none");
    project.touch("notes.md");
    project.touch("go.mod");
    let (code, stdout, stderr) = init(&project.0, &["--project", "demo"]);
    assert_eq!(code, 0, "{stderr}");
    assert!(!stdout.contains("wrote a starter"), "{stdout}");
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
    assert!(stdout.contains("wrote a starter"), "{stdout}");
    assert!(project.ignore_file().exists());
    assert!(
        !cwd.ignore_file().exists(),
        "the working directory is not the project root when --root is given"
    );
    let body = fs::read_to_string(project.ignore_file()).unwrap();
    assert!(body.contains("\ntarget/\n"), "{body}");
}

#[test]
fn the_starter_is_what_save_then_honours() {
    let project = Project::new("honoured");
    project.touch("Cargo.toml");
    fs::create_dir_all(project.0.join("target/debug")).unwrap();
    fs::write(project.0.join("target/debug/app"), "binary").unwrap();
    fs::create_dir_all(project.0.join("src")).unwrap();
    fs::write(project.0.join("src/main.rs"), "fn main() {}\n").unwrap();
    assert_eq!(init(&project.0, &["--project", "demo"]).0, 0);
    // What a save would capture, by the same walk: the source and the
    // policy file itself, not the build output the starter listed.
    let report = Command::new(BIN)
        .current_dir(&project.0)
        .args(["size-report", "--json"])
        .output()
        .unwrap();
    assert!(report.status.success());
    let text = String::from_utf8_lossy(&report.stdout);
    // Cargo.toml, src/main.rs and .ckptignore; not target/debug/app.
    assert!(text.contains("\"total_files\": 3"), "{text}");
}
