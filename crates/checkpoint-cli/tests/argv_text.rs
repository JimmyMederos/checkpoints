//! No argv panics. Arguments that are not UTF-8 are a usage error (exit 2, a
//! typed code), whichever position they are in, and nothing runs.
#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

fn run(args: &[&[u8]]) -> (i32, String, String) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "ckpt-argv-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = checkpoint_testdir::TestDir::adopt(dir);
    let output = Command::new(BIN)
        .current_dir(&dir)
        .args(args.iter().map(|a| OsStr::from_bytes(a)))
        .env("HOME", dir.path())
        .output()
        .unwrap();
    drop(dir);
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn an_argument_that_is_not_utf8_is_a_usage_error_wherever_it_stands() {
    let cases: Vec<Vec<&[u8]>> = vec![
        vec![b"save", b"-m", b"bad\xff"],
        vec![b"heads", b"--store", b"\xff"],
        vec![b"heads", b"--store=\xff"],
        vec![b"\xff"],
        vec![b"load", b"main", b"--", b"\xfe\xfe"],
        vec![b"take", b"main", b"--yes", b"--", b"\xc3\x28"],
        vec![b"help", b"\xff"],
        vec![b"--help", b"\xff"],
    ];
    for args in cases {
        let (code, stdout, stderr) = run(&args);
        let shown: Vec<String> = args
            .iter()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        assert_eq!(code, 2, "{shown:?}: {stdout}{stderr}");
        assert!(
            stderr.starts_with("REFUSED [cli/argument-not-utf8]"),
            "{shown:?}: {stderr}"
        );
        assert!(!stderr.contains("panicked"), "{shown:?}: {stderr}");
        assert!(stdout.is_empty(), "{shown:?}: {stdout}");
    }
}

#[test]
fn with_json_the_refusal_is_the_usual_envelope() {
    let (code, stdout, _) = run(&[b"--json", b"save", b"-m", b"bad\xff"]);
    assert_eq!(code, 2, "{stdout}");
    let doc = checkpoint_format::parse_json(&stdout).expect("one JSON document");
    let object = doc.as_object().unwrap();
    assert_eq!(
        object.get("ok"),
        Some(&checkpoint_format::JsonValue::Bool(false))
    );
    assert_eq!(
        object.get("code").and_then(|c| c.as_str()),
        Some("cli/argument-not-utf8")
    );
    assert_eq!(object.get("exit").and_then(|c| c.as_int()), Some(2));
}
