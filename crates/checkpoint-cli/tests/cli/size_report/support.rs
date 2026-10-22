use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ckpt-cli-size-{tag}-{}-{}-{}",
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
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
pub(super) struct Outcome {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

fn run(program: &Path, cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("CHECKPOINT_RS_BUDGET_OVERRIDES")
        .output()
        .unwrap();
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn rust(cwd: &Path, args: &[&str]) -> Outcome {
    run(Path::new(BIN), cwd, args)
}

pub(super) fn node(cwd: &Path, args: &[&str]) -> Outcome {
    let script = js_oracle("bin/checkpoint.mjs");
    let mut node_args = vec![script.to_str().unwrap()];
    node_args.extend_from_slice(args);
    run(Path::new("node"), cwd, &node_args)
}

pub(super) fn tree_bytes(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn visit(base: &Path, path: &Path, rows: &mut Vec<(String, Vec<u8>)>) {
        let mut entries = std::fs::read_dir(path)
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let child = entry.path();
            let rel = child
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                rows.push((format!("d:{rel}"), Vec::new()));
                visit(base, &child, rows);
            } else if kind.is_symlink() {
                rows.push((
                    format!("l:{rel}"),
                    std::fs::read_link(child)
                        .unwrap()
                        .to_string_lossy()
                        .as_bytes()
                        .to_vec(),
                ));
            } else {
                rows.push((format!("f:{rel}"), std::fs::read(child).unwrap()));
            }
        }
    }
    let mut rows = Vec::new();
    visit(root, root, &mut rows);
    rows
}

/// The retired JS engine, reached only by `#[ignore]`d differential tests.
fn js_oracle(rel: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("CHECKPOINT_JS_ORACLE")
        .expect("set CHECKPOINT_JS_ORACLE to the retired JS checkpoint-engine package directory");
    std::path::PathBuf::from(dir).join(rel)
}
