use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) const C1: &str = "0a382d8865b69b2e4b7f6d01e73b2e163f9fdf6f818b794f9882214b472859e3";
pub(super) const C2: &str = "b5ba9a31df802e9de1c85fcb614db9dffd33e719e19e3a07b7679eec68a3f6bf";
pub(super) const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

pub(super) struct World {
    pub(super) root: PathBuf,
    pub(super) store: PathBuf,
}

impl World {
    pub(super) fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "ckpt-cli-diff-{tag}-{}-{}-{}",
            std::process::id(),
            {
                // The clock alone is not unique (a coarse Windows timer gives two
                // parallel tests the same reading); this counter is.
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let store = root.join("store");
        let script = js_oracle("bin/checkpoint.mjs");
        let initialized = Command::new("node")
            .args([
                script.to_str().unwrap(),
                "--store",
                store.to_str().unwrap(),
                "--project",
                "diff-test",
                "init",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            initialized.status.success(),
            "fixture store initialization failed: {}",
            String::from_utf8_lossy(&initialized.stderr)
        );
        copy_fixture_contents(&fixture_store(), &store);
        Self { root, store }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[derive(Debug)]
pub(super) struct Outcome {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

pub(super) fn rust(world: &World, args: &[&str]) -> Outcome {
    run(Path::new(BIN), world, args)
}

pub(super) fn node(world: &World, args: &[&str]) -> Outcome {
    let script = js_oracle("bin/checkpoint.mjs");
    let mut node_args = vec![
        script.to_str().unwrap(),
        "--store",
        world.store.to_str().unwrap(),
    ];
    node_args.extend_from_slice(args);
    let output = Command::new("node")
        .args(node_args)
        .current_dir(&world.root)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES")
        .output()
        .unwrap();
    outcome(output)
}

#[cfg(unix)]
pub(super) fn rust_from_deleted_cwd(world: &World, args: &[&str]) -> Outcome {
    let mut command_args = vec!["--store", world.store.to_str().unwrap()];
    command_args.extend_from_slice(args);
    run_from_deleted_cwd(Path::new(BIN), &[], world, &command_args)
}

#[cfg(unix)]
pub(super) fn node_from_deleted_cwd(world: &World, args: &[&str]) -> Outcome {
    let script = js_oracle("bin/checkpoint.mjs");
    let prefix = [script.to_str().unwrap()];
    let mut command_args = vec!["--store", world.store.to_str().unwrap()];
    command_args.extend_from_slice(args);
    run_from_deleted_cwd(Path::new("node"), &prefix, world, &command_args)
}

#[cfg(unix)]
fn run_from_deleted_cwd(program: &Path, prefix: &[&str], world: &World, args: &[&str]) -> Outcome {
    let cwd = world.root.join("vanishing-cwd");
    std::fs::create_dir(&cwd).unwrap();
    let mut shell_args = vec![
        "-c",
        "cwd=$PWD; rmdir \"$cwd\"; exec \"$@\"",
        "checkpoint-diff-cwd",
        program.to_str().unwrap(),
    ];
    shell_args.extend_from_slice(prefix);
    shell_args.extend_from_slice(args);
    let output = Command::new("bash")
        .args(shell_args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES")
        .output()
        .unwrap();
    outcome(output)
}

fn run(program: &Path, world: &World, args: &[&str]) -> Outcome {
    let mut full = vec!["--store", world.store.to_str().unwrap()];
    full.extend_from_slice(args);
    let output = Command::new(program)
        .args(full)
        .current_dir(&world.root)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES")
        .output()
        .unwrap();
    outcome(output)
}

fn outcome(output: std::process::Output) -> Outcome {
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn tree_bytes(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn visit(base: &Path, path: &Path, rows: &mut Vec<(String, Vec<u8>)>) {
        let mut entries = std::fs::read_dir(path)
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                rows.push((format!("d:{rel}"), Vec::new()));
                visit(base, &path, rows);
            } else if kind.is_symlink() {
                rows.push((
                    format!("l:{rel}"),
                    std::fs::read_link(path)
                        .unwrap()
                        .to_string_lossy()
                        .as_bytes()
                        .to_vec(),
                ));
            } else {
                rows.push((format!("f:{rel}"), std::fs::read(path).unwrap()));
            }
        }
    }
    let mut rows = Vec::new();
    visit(root, root, &mut rows);
    rows
}

fn fixture_store() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("checkpoint-conformance/fixtures/diff-and-fork")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

fn copy_fixture_contents(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == "store.json" {
            continue;
        }
        let dest = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &dest);
        } else {
            std::fs::copy(entry.path(), dest).unwrap();
        }
    }
}

/// The retired JS engine, reached only by `#[ignore]`d differential tests.
fn js_oracle(rel: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("CHECKPOINT_JS_ORACLE")
        .expect("set CHECKPOINT_JS_ORACLE to the retired JS checkpoint-engine package directory");
    std::path::PathBuf::from(dir).join(rel)
}
