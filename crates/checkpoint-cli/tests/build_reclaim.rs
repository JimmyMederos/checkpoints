//! Only an explicit claim, release and fresh selection can archive external
//! Cargo output. These fixtures never create or run a real build command.
#![cfg(target_os = "linux")]
#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::JsonValue as Value;
use checkpoint_testdir::TestDir;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use ws_sandbox::{get, git, int, snapshot, text, BIN};

struct World {
    base: TestDir,
    target: PathBuf,
}

fn s(path: &Path) -> &str {
    path.to_str().unwrap()
}

const TEST: &str = "debug/build/my-lib/1234567890abcdef/out/my_lib-1234567890abcdef";

fn executable() -> Vec<u8> {
    let mut bytes = vec![7; 1 << 20];
    bytes[..20].copy_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\x3e\0");
    bytes
}

impl World {
    fn new() -> Self {
        let base = TestDir::new("cargo-reclaim");
        let project = base.join("main");
        let target = base.join("external/job '42'");
        fs::create_dir(&project).unwrap();
        git(&project, &["init", "-q", "-b", "main"]);
        git(&project, &["commit", "--allow-empty", "-qm", "base"]);
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(target.join("debug/.cargo-lock"), []).unwrap();
        fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        let w = World { base, target };
        w.binary("debug/demo", &executable());
        w.run(&["projects", "add", "."], &[0]);
        w.run(&["builds", "add", ".", s(w.target.parent().unwrap())], &[0]);
        w
    }
    fn binary(&self, rel: &str, bytes: &[u8]) {
        let file = self.target.join(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(
            file.with_extension("d"),
            format!("{}: src/lib.rs\n", s(&file)),
        )
        .unwrap();
    }
    fn run(&self, args: &[&str], expected: &[i32]) -> Value {
        let out = Command::new(BIN)
            .current_dir(self.base.join("main"))
            .env("HOME", &*self.base)
            .env("XDG_STATE_HOME", self.base.join("state"))
            .env_remove("CKPT_SUDO_SCAN")
            .env_remove("CKPT_AGENT_SESSION")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert!(
            expected.contains(&out.status.code().unwrap()),
            "{args:?}: {out:?}"
        );
        checkpoint_format::parse_json_bytes(&out.stdout).unwrap()
    }
    fn claim(&self) -> String {
        let claim = self.run(&["builds", "claim", ".", s(&self.target), "helper"], &[0]);
        text(&claim, &["claim", "claim_id"]).into()
    }
    fn release(&self) {
        self.run(&["builds", "release", &self.claim()], &[0]);
    }
    fn refusal(&self) -> String {
        let doc = self.run(&["builds", "plan", s(&self.target), "--idle", "0s"], &[1]);
        text(&doc, &["code"]).into()
    }
    fn plan(&self) -> Option<Value> {
        let doc = self.run(
            &["builds", "plan", s(&self.target), "--idle", "0s"],
            &[0, 1],
        );
        if doc.as_object().unwrap().get("code").is_some() {
            assert_eq!(text(&doc, &["code"]), "builds/incomplete", "{doc:?}");
            assert!(
                std::env::var_os("CKPT_TEST_REQUIRE_SELECTION").is_none(),
                "{doc:?}"
            );
            return None;
        }
        Some(doc)
    }
    fn apply(&self, id: &str, expected: i32) -> Value {
        self.run(
            &[
                "builds",
                "apply",
                s(&self.target),
                id,
                "--yes",
                "--idle",
                "0s",
            ],
            &[expected],
        )
    }
}

#[test]
fn requires_release_idle_and_no_active_session() {
    let w = World::new();
    assert_eq!(w.refusal(), "builds/unclaimed");
    let claim = w.claim();
    assert_eq!(w.refusal(), "builds/claimed");
    w.run(&["builds", "release", &claim], &[0]);
    let doc = w.run(&["builds", "plan", s(&w.target)], &[1]);
    assert_eq!(text(&doc, &["code"]), "builds/recent");
    w.run(&["agent", "start", "--task", "more work", "."], &[0]);
    assert_eq!(w.refusal(), "builds/in-use");
}

#[test]
fn refuses_mixed_hidden_linked_and_unrecognized_output() {
    let w = World::new();
    for rel in [
        "notes",
        "debug/.env",
        "debug/note.txt",
        "debug/build/tool/.secret",
        "debug/.fingerprint/tool/notes",
    ] {
        let path = w.target.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "keep me").unwrap();
        w.release();
        assert_eq!(w.refusal(), "builds/unsupported");
        fs::remove_file(path).unwrap();
    }
    let alias = w.base.join("outside");
    fs::hard_link(w.target.join("debug/demo"), &alias).unwrap();
    w.release();
    assert_eq!(w.refusal(), "builds/unsupported");
    fs::remove_file(&alias).unwrap();
    let lib = w.target.join("debug/libdemo.rmeta");
    fs::write(&lib, b"retained metadata").unwrap();
    fs::hard_link(lib, &alias).unwrap();
    w.release();
    assert_eq!(w.refusal(), "builds/unsupported");
    fs::remove_file(alias).unwrap();
    symlink(w.base.join("main"), w.target.join("debug/deps")).unwrap();
    w.release();
    assert_eq!(w.refusal(), "builds/special");
    fs::remove_file(w.target.join("debug/deps")).unwrap();
    fs::write(w.target.join("debug/demo.d"), "/wrong/path: src/lib.rs").unwrap();
    w.release();
    assert_eq!(w.refusal(), "builds/unsupported");
    assert!(fs::read(w.target.join("debug/demo")).unwrap() == executable());
}

#[test]
fn changed_after_release_and_replaced_target_are_preserved() {
    let w = World::new();
    w.release();
    let path = w.target.join("debug/demo");
    fs::write(&path, "new work").unwrap();
    // Deterministic even on filesystems with coarse modification times.
    fs::File::open(&path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
        .unwrap();
    assert_eq!(w.refusal(), "builds/changed");
    fs::rename(&w.target, w.base.join("moved")).unwrap();
    w.binary("debug/demo", &executable());
    assert_eq!(w.refusal(), "builds/changed");
    assert!(w.target.join("debug/demo").is_file());
}

#[test]
fn replacing_a_linked_checkout_at_the_same_path_invalidates_the_release() {
    let w = World::new();
    let main = w.base.join("main");
    let tree = w.base.join("linked");
    git(&main, &["worktree", "add", "-q", "--detach", s(&tree)]);
    let claim = w.run(
        &["builds", "claim", s(&tree), s(&w.target), "builder"],
        &[0],
    );
    w.run(
        &["builds", "release", text(&claim, &["claim", "claim_id"])],
        &[0],
    );
    git(
        &main,
        &["worktree", "move", s(&tree), s(&w.base.join("old"))],
    );
    git(&main, &["worktree", "add", "-q", "--detach", s(&tree)]);
    assert_eq!(w.refusal(), "builds/checkout");
    assert!(w.target.join("debug/demo").is_file());
}

#[test]
fn finished_agent_work_invalidates_a_previous_selection() {
    let w = World::new();
    w.release();
    let Some(plan) = w.plan() else { return };
    let session = w.run(&["agent", "start", "--task", "review", "."], &[0]);
    w.run(
        &[
            "agent",
            "finish",
            text(&session, &["session", "session_id"]),
        ],
        &[0],
    );
    assert_eq!(
        text(&w.apply(text(&plan, &["selection"]), 1), &["code"]),
        "builds/changed"
    );
    assert!(w.target.join("debug/demo").is_file());
}

#[test]
fn no_mutation_for_missing_confirmation_busy_target_or_superseded_claim() {
    let w = World::new();
    w.release();
    let before = snapshot(&w.target);
    let Some(plan) = w.plan() else { return };
    let id = text(&plan, &["selection"]);
    w.run(&["builds", "apply", s(&w.target), id, "--idle", "0s"], &[2]);
    w.run(&["builds", "plan", s(&w.target), "--yes"], &[2]);
    let lock = fs::File::open(w.target.join("debug/.cargo-lock")).unwrap();
    lock.lock().unwrap();
    assert_eq!(text(&w.apply(id, 1), &["code"]), "builds/in-use");
    drop(lock);
    w.release();
    assert_eq!(text(&w.apply(id, 1), &["code"]), "builds/changed");
    assert_eq!(snapshot(&w.target), before);
    assert!(fs::read_dir(w.base.join("state/ckpt")).unwrap().all(|e| !e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("output-")));
}

#[test]
fn verified_multi_file_receipt_recovers_to_fresh_directory() {
    let w = World::new();
    let deps = "debug/deps/other-1111111111111111";
    w.binary(TEST, &executable());
    w.binary(deps, &executable());
    let meta = w.target.join("debug/deps/libdemo-1111111111111111.rmeta");
    fs::write(&meta, b"retained metadata").unwrap();
    let cache = w.target.join("debug/incremental/my_lib/session");
    fs::create_dir_all(&cache).unwrap();
    fs::hard_link(&meta, cache.join("metadata.rmeta")).unwrap();
    w.release();
    let before = snapshot(&w.target);
    let Some(plan) = w.plan() else { return };
    assert_eq!(snapshot(&w.target), before);
    assert_eq!(get(&plan, &["files"]).as_array().unwrap().len(), 3);
    let args: Vec<_> = get(&plan, &["apply_argv"])
        .as_array()
        .unwrap()
        .iter()
        .skip(1)
        .map(|v| v.as_str().unwrap())
        .collect();
    let result = w.run(&args, &[0]);
    assert!(int(&result, &["archive_allocated_bytes"]) < int(&result, &["allocated_bytes"]));
    assert_eq!(
        int(&result, &["allocation_reduction_bytes"]),
        int(&result, &["allocated_bytes"]) - int(&result, &["archive_allocated_bytes"])
    );
    assert!(!get(&result, &["volumes"]).as_array().unwrap().is_empty());
    let archive = text(&result, &["archive", "directory"]);
    let dest = w.base.join("recovered");
    w.run(&["cleanup", "recover", archive, s(&dest)], &[0]);
    let files = get(&result, &["archive", "files"]).as_array().unwrap();
    for rel in ["debug/demo", TEST, deps] {
        let old = w.target.join(rel);
        assert!(!old.exists());
        assert!(old.with_extension("d").is_file());
        let receipt = files
            .iter()
            .find(|r| text(r, &["external_source"]) == rel)
            .unwrap();
        let recovered = dest.join(text(receipt, &["source"]));
        assert!(fs::read(&recovered).unwrap() == executable());
        assert_eq!(
            fs::metadata(recovered).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }
    assert_eq!(fs::read(&meta).unwrap(), b"retained metadata");
    assert!(w.target.join("debug/.cargo-lock").is_file());
    assert!(!w.base.join("main/.checkpoints").exists());
    w.apply(text(&plan, &["selection"]), 1);
}

#[test]
fn last_member_that_cannot_save_space_keeps_all_originals() {
    let w = World::new();
    let mut noise = executable();
    let mut seed = 43_u32;
    for byte in &mut noise[20..] {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        *byte = seed as u8;
    }
    w.binary("debug/zzz", &noise);
    w.release();
    let Some(plan) = w.plan() else { return };
    let before = snapshot(&w.target);
    for _ in 0..3 {
        let doc = w.apply(text(&plan, &["selection"]), 1);
        assert_eq!(text(&doc, &["code"]), "builds/archive");
        assert_eq!(snapshot(&w.target), before);
        let history = w.run(&["cleanup", "history", "."], &[0]);
        assert_eq!(get(&history, &["incomplete"]), &false.into());
        let project = &get(&history, &["projects"]).as_array().unwrap()[0];
        assert!(get(project, &["archives"]).as_array().unwrap().is_empty());
        for entry in fs::read_dir(w.base.join("state/ckpt")).unwrap() {
            let output = entry.unwrap();
            if output.file_name().to_string_lossy().starts_with("output-") {
                assert_eq!(fs::read_dir(output.path()).unwrap().count(), 0);
            }
        }
    }
}
