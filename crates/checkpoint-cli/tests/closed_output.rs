use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ckpt-closed-output-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        let project = Self(path);
        project.ok(&["init", "--project", "closed-output"]);
        project
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ckpt"));
        command
            .current_dir(&self.0)
            .env_remove("CHECKPOINT_ENV_KEY")
            .args(args);
        command
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.command(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        out
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

fn closed_pipe() -> Stdio {
    let (reader, writer) = io::pipe().unwrap();
    drop(reader);
    Stdio::from(writer)
}

#[test]
fn log_and_diff_exit_quietly_when_the_stdout_reader_closes() {
    let project = Project::new();
    fs::write(project.0.join("tracked.txt"), b"before\n").unwrap();
    project.ok(&["save", "-m", "first save"]);
    fs::write(project.0.join("tracked.txt"), b"after\n").unwrap();

    for args in [
        &["log"][..],
        &["log", "--json"],
        &["diff"],
        &["diff", "--json"],
    ] {
        assert!(!project.ok(args).stdout.is_empty(), "{args:?} must write");
        let out = project
            .command(args)
            .stdout(closed_pipe())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
    }
}

#[test]
fn a_closed_stderr_preserves_a_json_refusal_and_its_exit_code() {
    let project = Project::new();
    let out = project
        .command(&["log", "--limit", "invalid", "--json"])
        .stderr(closed_pipe())
        .output()
        .unwrap();
    let stdout = std::str::from_utf8(&out.stdout).unwrap();
    let doc = checkpoint_format::parse_json(stdout).unwrap();
    assert_eq!(
        doc.as_object().unwrap().get("exit").unwrap().as_int(),
        out.status.code().map(i64::from),
    );
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn piped_diff_escapes_controls_and_json_keeps_the_data() {
    let project = Project::new();
    fs::write(project.0.join("tracked.txt"), b"before\n").unwrap();
    project.ok(&["save"]);
    let changed = "\x1b[31mafter\x1b[0m\x07\x08\t\r\u{9b}\u{202e}\u{200b}end\r";
    fs::write(project.0.join("tracked.txt"), format!("{changed}\n")).unwrap();

    let text = project.ok(&["diff"]).stdout;
    let text = std::str::from_utf8(&text).unwrap();
    // A tab inside file content stays a tab; every other control is escaped.
    let expected = "  +\\x1b[31mafter\\x1b[0m\\x07\\x08\t\\x0d\\x9b\\u{202E}\\u{200B}end\\x0d";
    assert!(text.lines().any(|line| line == "  -before"), "{text}");
    assert!(text.lines().any(|line| line == expected), "{text}");

    let json = project.ok(&["diff", "--json"]).stdout;
    assert!(!json.contains(&0x1b));
    let parsed = checkpoint_format::parse_json_bytes(&json).unwrap();
    let mut texts = Vec::new();
    let files = parsed
        .as_object()
        .unwrap()
        .get("files")
        .unwrap()
        .as_array()
        .unwrap();
    for hunk in files[0]
        .as_object()
        .unwrap()
        .get("hunks")
        .unwrap()
        .as_array()
        .unwrap()
    {
        let lines = hunk
            .as_object()
            .unwrap()
            .get("lines")
            .unwrap()
            .as_array()
            .unwrap();
        texts.extend(lines.iter().map(|line| {
            line.as_object()
                .unwrap()
                .get("text")
                .unwrap()
                .as_str()
                .unwrap()
        }));
    }
    assert!(texts.contains(&changed));
}

#[test]
fn piped_diff_distinguishes_controls_from_their_literal_spellings() {
    let project = Project::new();
    let file = project.0.join("tracked.txt");
    fs::write(&file, b"\x1b[31m\nline\r\n").unwrap();
    project.ok(&["save"]);
    fs::write(&file, b"\\x1b[31m\nline<CR>\n").unwrap();

    let text = String::from_utf8(project.ok(&["diff"]).stdout).unwrap();
    for expected in [
        r"  -\x1b[31m",
        r"  +\\x1b[31m",
        r"  -line\x0d",
        "  +line<CR>",
    ] {
        assert!(
            text.lines().any(|line| line == expected),
            "{expected}: {text}"
        );
    }
}

#[cfg(unix)]
#[test]
fn piped_diff_escapes_file_rows_selectors_and_notices() {
    let project = Project::new();
    let name = "tracked\x1b\t\n\u{202e}\u{200b}.txt";
    let file = project.0.join(name);
    fs::write(&file, b"before\n").unwrap();
    project.ok(&["save"]);
    fs::write(&file, b"after\n").unwrap();

    let args = ["diff", "--", name, "missing\x1b\t\n.txt"];
    let text = String::from_utf8(project.ok(&args).stdout).unwrap();
    let escaped = r"tracked\x1b\x09\x0a\u{202E}\u{200B}.txt";
    let matching = format!(r"matching: {escaped}, missing\x1b\x09\x0a.txt");
    assert!(text.lines().any(|line| line == matching), "{text}");
    assert!(text.contains(&format!("~ {escaped} (")), "{text}");
    assert!(
        text.contains(r"!! missing\x1b\x09\x0a.txt matches nothing"),
        "{text}"
    );
    assert!(
        !text.contains(['\x1b', '\t', '\u{202e}', '\u{200b}']),
        "{text}"
    );
}

#[test]
fn a_key_file_one_byte_over_the_limit_refuses() {
    let project = Project::new();
    let key = project.0.join("key");
    fs::write(&key, [b'x'; 64 * 1024]).unwrap();
    project.ok(&["verify", "--key-file", key.to_str().unwrap()]);
    fs::write(&key, [b'x'; 64 * 1024 + 1]).unwrap();
    let out = project
        .command(&["verify", "--key-file", key.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc = checkpoint_format::parse_json_bytes(&out.stdout).unwrap();
    assert_eq!(
        doc.as_object().unwrap().get("code").unwrap().as_str(),
        Some("cli/key-file-too-large")
    );
}

#[cfg(unix)]
#[test]
fn a_fifo_key_file_refuses_without_a_writer() {
    use std::time::{Duration, Instant};

    let project = Project::new();
    let key = project.0.join("key");
    assert!(Command::new("mkfifo").arg(&key).status().unwrap().success());
    let mut child = project
        .command(&["verify", "--key-file", key.to_str().unwrap(), "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("--key-file waited for a FIFO writer");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc = checkpoint_format::parse_json_bytes(&out.stdout).unwrap();
    assert_eq!(
        doc.as_object().unwrap().get("code").unwrap().as_str(),
        Some("cli/key-file-not-regular")
    );
}
