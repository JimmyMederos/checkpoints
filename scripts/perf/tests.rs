use super::*;

/// One test's run directory, removed when the test ends. The driver itself
/// keeps every run it makes (there is no recursive cleanup in it); its own
/// tests must not leave thousands of `ckpt-perf-*` directories in /tmp.
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scratch() -> Scratch {
    Scratch(fresh_directory(&std::env::temp_dir()).unwrap())
}

#[test]
fn fixtures_are_exact_distinct_and_never_overwrite() {
    let work = scratch();
    let root = work.join("source");
    let case = Case {
        name: "test",
        count: 3,
        size: 64,
    };
    fixture(&root, case).unwrap();
    check_fixture(&root, case, false).unwrap();
    assert_eq!(
        fs::read(root.join(filename(1))).unwrap()[..8],
        1_u64.to_le_bytes()
    );
    assert_ne!(contents(0, 64, false), contents(1, 64, false));
    assert!(fixture(&root, case).is_err());
    assert!(write_new(&root.join(filename(0)), b"overwrite").is_err());
    edit_preserving_mtime(&root, case).unwrap();
    check_fixture(&root, case, true).unwrap();
    assert!(check_fixture(&root, case, false).is_err());
    fs::write(root.join(filename(2)), b"bad").unwrap();
    assert!(check_fixture(&root, case, true).is_err());
}

#[test]
fn exclusive_run_directories_preserve_existing_parent_contents() {
    let parent = scratch();
    write_new(&parent.join("sentinel"), b"keep me").unwrap();
    let a = fresh_directory(&parent).unwrap();
    let b = fresh_directory(&parent).unwrap();
    assert_ne!(a, b);
    assert_eq!(a.parent(), Some(parent.as_path()));
    assert_eq!(fs::read(parent.join("sentinel")).unwrap(), b"keep me");
    assert!(a.is_dir() && b.is_dir());
}

#[test]
fn scalar_contract_refuses_missing_duplicate_wrong_and_nested_only_fields() {
    scalar("{\n  \"unchanged\": true\n}", "unchanged", 2, "true").unwrap();
    scalar("{\r\n  \"unchanged\": true,\r\n}", "unchanged", 2, "true").unwrap();
    for output in [
        "{}",
        "  \"unchanged\": false,",
        "    \"unchanged\": true,",
        "  \"unchanged\": true,\n  \"unchanged\": true",
    ] {
        assert!(scalar(output, "unchanged", 2, "true").is_err(), "{output}");
    }
    assert!(scalar("    \"files_differing\": 10,", "files_differing", 4, "1").is_err());
}

#[test]
fn even_median_averages_middle_values_and_ranges_include_every_sample() {
    assert_eq!(stats(vec![9., 1., 2., 6.]), (1., 4., 9.));
    assert_eq!(stats(vec![3., 1., 2.]), (1., 2., 3.));
}

#[test]
fn incomplete_samples_cannot_produce_successful_summary() {
    let root = scratch();
    assert!(summaries(&root, &[], 2).is_err());
    assert!(!root.join("SUCCESS").exists());
}

#[test]
fn duplicate_missing_out_of_range_and_invalid_duration_samples_refuse() {
    let samples: Vec<_> = CASES
        .iter()
        .flat_map(|case| {
            ["save", "diff"].into_iter().flat_map(move |verb| {
                (0..2).flat_map(move |binary| {
                    (0..2).map(move |round| Sample {
                        case: case.name,
                        verb,
                        binary,
                        round,
                        seconds: 1.0,
                    })
                })
            })
        })
        .collect();
    for replacement in [
        samples[1].clone(),
        Sample {
            round: 2,
            ..samples[0].clone()
        },
        Sample {
            seconds: f64::NAN,
            ..samples[0].clone()
        },
    ] {
        let mut invalid = samples.clone();
        invalid[0] = replacement;
        assert!(summaries(&scratch(), &invalid, 2).is_err());
    }
    let mut missing = samples.clone();
    missing.pop();
    assert!(summaries(&scratch(), &missing, 2).is_err());
    summaries(&scratch(), &samples, 2).unwrap();
}

#[test]
fn failed_run_retains_failure_receipt_and_exact_owned_path() {
    let parent = scratch();
    let error = smoke(&parent.join("missing-binary"), &parent)
        .unwrap_err()
        .to_string();
    let children: Vec<_> = fs::read_dir(&parent)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(children.len(), 1);
    let run = &children[0];
    assert!(error.contains(&run.display().to_string()), "{error}");
    assert!(run.join("FAILED.txt").is_file());
    assert!(!run.join("SUCCESS").exists());
}

#[test]
fn false_successful_cli_keeps_diagnostics_and_never_marks_success() {
    let parent = scratch();
    let source = parent.join("fake.rs");
    write_new(
        &source,
        br#"fn main() { println!("{{\n  \"unchanged\": false\n}}"); }"#,
    )
    .unwrap();
    let binary = parent.join(if cfg!(windows) { "fake.exe" } else { "fake" });
    let output = Command::new("rustc")
        .arg("--edition=2021")
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let error = smoke(&binary, &parent).unwrap_err().to_string();
    assert!(error.contains("expected unique unchanged=true"), "{error}");
    let runs: Vec<_> = fs::read_dir(&parent)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("ckpt-perf-")
        })
        .collect();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].join("FAILED.txt").is_file());
    assert!(!runs[0].join("SUCCESS").exists());
    assert!(error.contains("diagnostic logs"));
    assert!(runs[0]
        .join("1000smallfiles/source/file-0000.bin")
        .is_file());
}

#[cfg(windows)]
#[test]
fn directory_checks_refuse_a_real_windows_junction_without_touching_target() {
    let root = scratch();
    let target = root.join("target-directory");
    fs::create_dir(&target).unwrap();
    write_new(&target.join("sentinel"), b"keep me").unwrap();
    let link = root.join("junction");
    let output = Command::new("cmd.exe")
        .current_dir(&root)
        .args(["/d", "/c", "mklink", "/J", "junction", "target-directory"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    assert!(plain_directory(&link).is_err());
    assert_eq!(fs::read(target.join("sentinel")).unwrap(), b"keep me");
}

#[test]
fn failed_children_preserve_command_output_and_status() {
    let root = scratch();
    let mut runner = Runner {
        logs: root.clone(),
        next: 0,
    };
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("cmd.exe");
        command.args(["/d", "/c", "echo stdout & echo stderr 1>&2 & exit /b 7"]);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("sh");
        command.args(["-c", "echo stdout; echo stderr >&2; exit 7"]);
        command
    };
    let error = runner.successful(&mut command).unwrap_err().to_string();
    assert!(error.contains("0000"), "{error}");
    assert!(fs::read_to_string(root.join("0000.stdout"))
        .unwrap()
        .contains("stdout"));
    assert!(fs::read_to_string(root.join("0000.stderr"))
        .unwrap()
        .contains("stderr"));
    assert!(fs::read_to_string(root.join("0000.status.txt"))
        .unwrap()
        .contains('7'));
    assert!(root.join("0000.command.txt").is_file());
}

#[test]
fn spawn_failure_retains_exact_command_path() {
    let root = scratch();
    let mut runner = Runner {
        logs: root.clone(),
        next: 0,
    };
    let error = runner
        .successful(&mut Command::new(root.join("missing-binary")))
        .unwrap_err()
        .to_string();
    assert!(error.contains("0000"));
    assert!(root.join("0000.command.txt").is_file());
    assert!(fs::read_to_string(root.join("0000.status.txt"))
        .unwrap()
        .contains("spawn failed"));
}

#[test]
fn regular_file_checks_refuse_links() {
    let root = scratch();
    let target = root.join("target");
    write_new(&target, b"sentinel").unwrap();
    let link = root.join("link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(&target, &link).unwrap();
    assert!(plain_file(&link).is_err());
    assert_eq!(fs::read(target).unwrap(), b"sentinel");
}

#[test]
fn parser_rejects_odd_zero_and_unbounded_rounds_before_running() {
    let root = scratch();
    let binary = std::env::current_exe().unwrap();
    for rounds in ["0", "1", "3", "1002", "garbage"] {
        let args = vec![
            root.as_os_str().into(),
            binary.as_os_str().into(),
            binary.as_os_str().into(),
            "a".into(),
            "b".into(),
            rounds.into(),
        ];
        assert!(Options::parse(args).is_err());
    }
    let args = vec![
        root.as_os_str().into(),
        binary.as_os_str().into(),
        binary.as_os_str().into(),
        "a".into(),
        "b".into(),
        "2".into(),
        "--smoke".into(),
    ];
    let parsed = Options::parse(args).unwrap();
    assert_eq!(parsed.rounds, 2);
    assert!(parsed.smoke);
}
