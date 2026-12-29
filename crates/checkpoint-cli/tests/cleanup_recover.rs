//! Standalone archive recovery, even on hosts that hide other processes.
#![cfg(target_os = "linux")]
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::{
    canonical_bytes, parse_json_bytes, sha256_hex, JsonObject, JsonValue as Value,
};
use checkpoint_testdir::TestDir;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use ws_sandbox::{get, git, int, text, BIN};

struct Archive {
    base: TestDir,
    dir: PathBuf,
    content: Vec<u8>,
    receipt: String,
}

fn mode(path: &Path, bits: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
}

impl Archive {
    fn new() -> Self {
        let base = TestDir::new("ckpt-archive-recover");
        mode(&base, 0o700);
        let key = sha256_hex(base.join(".git").as_os_str().as_encoded_bytes());
        let dir = base.join(format!("state/ckpt/output-{}/archive 'one'", &key[..24]));
        fs::create_dir_all(&dir).unwrap();
        for path in dir.ancestors().take(3) {
            mode(path, 0o700);
        }
        let mut content = vec![5; 1 << 20];
        content[..20].copy_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\x3e\0");
        let hash = sha256_hex(&content);
        fs::write(base.join("original"), &content).unwrap();
        let packed = Command::new("/usr/bin/gzip")
            .env_clear()
            .arg("-n1c")
            .arg(base.join("original"))
            .output()
            .unwrap();
        assert!(packed.status.success());
        let mut files = Vec::new();
        for (name, bits) in [
            ("target/debug/demo", "0700"),
            ("target/release/demo", "0755"),
        ] {
            let gzip = format!("{name}.gz");
            let member = dir.join(&gzip);
            fs::create_dir_all(member.parent().unwrap()).unwrap();
            fs::write(&member, &packed.stdout).unwrap();
            mode(&member, 0o600);
            files.push(Value::Object(JsonObject::from([
                ("source", name.into()),
                ("gzip", gzip.into()),
                ("mode", bits.into()),
                ("sha256", hash.as_str().into()),
                ("original_bytes", (content.len() as i64).into()),
                // Informational only. A receipt never supplies a command to run.
                (
                    "unpack_argv",
                    Value::Array(vec!["touch".into(), "should-never-exist".into()]),
                ),
            ])));
        }
        let doc = Value::Object(JsonObject::from([
            ("schema", 1i64.into()),
            ("worktree", "/removed/old tree".into()),
            ("directory", "/previous/archive".into()),
            ("files", Value::Array(files)),
        ]));
        let receipt = String::from_utf8(canonical_bytes(&doc).unwrap()).unwrap();
        fs::write(dir.join("manifest.json"), &receipt).unwrap();
        mode(&dir.join("manifest.json"), 0o600);
        Self {
            base,
            dir,
            content,
            receipt,
        }
    }

    fn cli(&self, args: &[&str], status: i32) -> Value {
        let out = Command::new(BIN)
            .current_dir(&*self.base)
            .env("HOME", &*self.base)
            .env("XDG_STATE_HOME", self.base.join("state"))
            .env("CKPT_SUDO_SCAN", "invalid")
            .env("GZIP", "--invalid")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(status), "{args:?}: {out:?}");
        parse_json_bytes(&out.stdout).unwrap()
    }

    fn recover(&self, to: &str, code: i32) -> Value {
        self.cli(
            &["cleanup", "recover", self.dir.to_str().unwrap(), to],
            code,
        )
    }

    fn no_partial(&self) {
        assert!(!self.base.join("out").exists());
        assert!(!fs::read_dir(&*self.base).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".ckpt-recover")));
    }
}

#[test]
fn history_finds_the_new_location_and_recovers_without_the_original_tree() {
    let a = Archive::new();
    mode(&a.base, 0o775);
    git(&a.base, &["init", "-q", "-b", "main"]);
    // The fixture's private state is inside a Git repository, so action
    // lookup correctly refuses it. Archive search remains available.
    let search = a.cli(&["find", "demo"], 3);
    assert_eq!(int(&search, &["total"]), 2);
    let first = &get(&search, &["matches"]).as_array().unwrap()[0];
    assert_eq!(text(first, &["source"]), "archive");
    assert_eq!(text(first, &["verification"]), "not_checked");
    let find = |q| {
        let history = a.cli(&["cleanup", "history", ".", "--find", q], 0);
        let project = &get(&history, &["projects"]).as_array().unwrap()[0];
        get(project, &["archives"]).as_array().unwrap().to_vec()
    };
    assert!(find("wrong path").is_empty());
    let rows = find("OLD tree");
    assert_eq!(rows.len(), 1);
    let args = get(&rows[0], &["recovery_argv"])
        .as_array()
        .unwrap()
        .iter()
        .map(|word| word.as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        args,
        [
            "ckpt",
            "cleanup",
            "recover",
            a.dir.to_str().unwrap(),
            "./ckpt-recovered"
        ]
    );
    let result = a.cli(&args[1..], 0);
    assert_eq!(text(&result, &["action"]), "recover");
    assert_eq!(int(&result, &["files"]), 2);
    let dest = a.base.join("ckpt-recovered");
    assert_eq!(
        fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
        0o700
    );
    for (name, bits) in [("target/debug/demo", 0o700), ("target/release/demo", 0o755)] {
        let file = dest.join(name);
        assert!(fs::read(&file).unwrap() == a.content);
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            bits
        );
        assert!(a.dir.join(format!("{name}.gz")).exists());
    }
    assert_eq!(
        fs::read_to_string(a.dir.join("manifest.json")).unwrap(),
        a.receipt
    );
    assert!(!a.base.join("should-never-exist").exists());
    fs::write(dest.join("keep"), "draft").unwrap();
    a.cli(&args[1..], 1);
    assert_eq!(fs::read_to_string(dest.join("keep")).unwrap(), "draft");
}

#[test]
fn corrupt_second_member_cannot_leave_a_partially_recovered_tree() {
    let a = Archive::new();
    let second = a.dir.join("target/release/demo.gz");
    let original = fs::read(&second).unwrap();
    fs::write(&second, &original[..original.len() - 4]).unwrap();
    a.recover("out", 1);
    a.no_partial();
    assert!(a.dir.join("target/debug/demo.gz").exists());
    fs::write(&second, original).unwrap();
    a.recover("out", 0);
}

#[test]
fn untrusted_paths_modes_lengths_and_hashes_are_refused() {
    let a = Archive::new();
    let hash = sha256_hex(&a.content);
    for (from, bad) in [
        ("target/debug/demo", "target/release/demo"),
        ("target/debug/demo", "../../escape"),
        ("target/debug/demo.gz", "/etc/passwd"),
        ("0700", "4700"),
        ("0700", "0777"),
        ("1048576", "1048575"),
        ("1048576", "1048577"),
        ("1048576", "999999999"),
        (&hash, &"f".repeat(64)),
        ("\"schema\":1", "\"schema\":2"),
        ("\"schema\":1", "\"schema\":2,\"schema\":1"),
    ] {
        let corrupt = a.receipt.replace(from, bad);
        assert_ne!(corrupt, a.receipt);
        fs::write(a.dir.join("manifest.json"), corrupt).unwrap();
        a.recover("out", 1);
        a.no_partial();
    }
    assert!(!a.base.join("escape").exists());
}

#[test]
fn refuses_symlinks_and_overlapping_output() {
    let a = Archive::new();
    symlink(&*a.base, a.base.join("link")).unwrap();
    a.recover("link/out", 1);
    a.recover(a.dir.join("out").to_str().unwrap(), 1);
    assert!(!a.dir.join("out").exists());
    symlink(&a.dir, a.base.join("alias")).unwrap();
    a.cli(&["cleanup", "recover", "alias", "out"], 1);
    let member = a.dir.join("target/debug/demo.gz");
    fs::rename(&member, a.base.join("moved")).unwrap();
    symlink(a.base.join("moved"), &member).unwrap();
    a.recover("out", 1);
    a.no_partial();
    fs::remove_file(&member).unwrap();
    fs::hard_link(a.base.join("moved"), &member).unwrap();
    a.recover("out", 1);
    a.no_partial();
    symlink(a.base.join("original"), a.base.join("out")).unwrap();
    a.recover("out", 1);
    assert!(a.base.join("out").is_symlink());
    assert!(fs::read(a.base.join("original")).unwrap() == a.content);
}

#[test]
fn recovery_is_explicit_and_rejects_apply_flags() {
    let a = Archive::new();
    let path = a.dir.to_str().unwrap();
    a.cli(&["cleanup", "recover", path], 2);
    a.cli(&["cleanup", "recover", path, "out", "--yes"], 2);
    a.no_partial();
}

#[test]
fn interrupted_archives_keep_history_partial_and_never_offer_recovery() {
    let a = Archive::new();
    git(&a.base, &["init", "-q", "-b", "main"]);
    fs::remove_file(a.dir.join("manifest.json")).unwrap();
    let doc = a.cli(&["cleanup", "history", "."], 3);
    assert_eq!(get(&doc, &["incomplete"]), &true.into());
    let project = &get(&doc, &["projects"]).as_array().unwrap()[0];
    let row = &get(project, &["archives"]).as_array().unwrap()[0];
    assert_eq!(text(row, &["verification"]), "unreadable");
    assert!(!row.as_object().unwrap().contains_key("recovery_argv"));
}

#[test]
fn find_copies_one_verified_archive_member_as_private_data() {
    let a = Archive::new();
    git(&a.base, &["init", "-q", "-b", "main"]);
    let search = a.cli(&["find", "demo"], 3);
    let first = &get(&search, &["matches"]).as_array().unwrap()[0];
    let key = text(first, &["pick"]);
    let preview = a.cli(&["find", "demo", "--pick", key], 0);
    assert_eq!(get(&preview, &["search_incomplete"]), &true.into());
    assert_eq!(text(&preview, &["preview_state"]), "too-large");
    assert_eq!(get(&preview, &["text"]), &Value::Null);
    a.cli(&["find", "demo", "--pick", key, "--into", "one"], 0);
    let member = a.base.join("one/target/debug/demo");
    assert!(fs::read(&member).unwrap() == a.content);
    assert_eq!(
        fs::metadata(member).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!a.base.join("one/target/release").exists());
    fs::write(a.dir.join("target/debug/demo.gz"), b"broken").unwrap();
    a.cli(&["find", "demo", "--pick", key, "--into", "out"], 1);
    a.no_partial();
}
