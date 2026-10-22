use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

pub(super) struct World {
    pub(super) root: PathBuf,
    pub(super) store: PathBuf,
}

impl World {
    pub(super) fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "ckpt-cli-gc-{tag}-{}-{}-{}",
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
        let store = root.join("store");
        std::fs::create_dir(&root).unwrap();
        let script = js_oracle("bin/checkpoint.mjs");
        let initialized = Command::new("node")
            .args([
                script.to_str().unwrap(),
                "--store",
                store.to_str().unwrap(),
                "--project",
                "gc-test",
                "init",
            ])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(initialized.status.success());
        copy_fixture_contents(
            &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../checkpoint-conformance/fixtures/full-lanes"),
            &store,
        );
        Self { root, store }
    }

    pub(super) fn add_old_garbage(&self) {
        let source = std::fs::read_dir(self.store.join("records"))
            .unwrap()
            .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
            .next()
            .unwrap()
            .unwrap()
            .path();
        let checkpoint_format::JsonValue::Object(mut record) =
            checkpoint_format::parse_json(&std::fs::read_to_string(source).unwrap()).unwrap()
        else {
            unreachable!()
        };
        record.remove("id");
        record.remove("integrity");
        record.set("parents", checkpoint_format::JsonValue::Array(Vec::new()));
        record.set(
            "short_serial",
            checkpoint_format::JsonValue::from("gc-cli-orphan"),
        );
        let id = checkpoint_format::records::compute_id(&record).unwrap();
        record.set("id", checkpoint_format::JsonValue::from(id.clone()));
        let integrity = checkpoint_format::records::compute_integrity(&record).unwrap();
        record.set("integrity", checkpoint_format::JsonValue::from(integrity));
        let record_path = self
            .store
            .join("records")
            .join(id.shard())
            .join(format!("{id}.json"));
        std::fs::create_dir_all(record_path.parent().unwrap()).unwrap();
        std::fs::write(
            &record_path,
            checkpoint_format::canonicalize(&checkpoint_format::JsonValue::Object(record)).unwrap(),
        )
        .unwrap();
        let blob_bytes = b"gc cli orphan blob\n";
        let blob = checkpoint_format::sha256_hex(blob_bytes);
        let blob_path = self.store.join("objects").join(&blob[..2]).join(blob);
        std::fs::create_dir_all(blob_path.parent().unwrap()).unwrap();
        std::fs::write(&blob_path, blob_bytes).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        for path in [record_path, blob_path] {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();
        }
    }

    pub(super) fn current_record_path(&self) -> PathBuf {
        let head = std::fs::read_dir(self.store.join("heads"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let value = checkpoint_format::parse_json(&std::fs::read_to_string(head).unwrap()).unwrap();
        let id = value
            .as_object()
            .unwrap()
            .get("checkpoint_id")
            .and_then(checkpoint_format::JsonValue::as_str)
            .unwrap();
        self.store
            .join("records")
            .join(&id[..2])
            .join(format!("{id}.json"))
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
    run(Path::new(BIN), &[], world, args)
}

pub(super) fn node(world: &World, args: &[&str]) -> Outcome {
    let script = js_oracle("bin/checkpoint.mjs");
    run(Path::new("node"), &[script.to_str().unwrap()], world, args)
}

fn run(program: &Path, prefix: &[&str], world: &World, args: &[&str]) -> Outcome {
    let mut full = prefix.to_vec();
    full.extend(["--store", world.store.to_str().unwrap()]);
    full.extend_from_slice(args);
    let output = Command::new(program)
        .args(full)
        .current_dir(&world.root)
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

pub(super) fn tree_bytes(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if entry.file_type().unwrap().is_dir() {
                out.push((format!("d:{rel}"), Vec::new()));
                walk(base, &path, out);
            } else {
                out.push((format!("f:{rel}"), std::fs::read(path).unwrap()));
            }
        }
    }
    let mut rows = Vec::new();
    walk(root, root, &mut rows);
    rows
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn copy_fixture_contents(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == "store.json" {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// The retired JS engine, reached only by `#[ignore]`d differential tests.
fn js_oracle(rel: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("CHECKPOINT_JS_ORACLE")
        .expect("set CHECKPOINT_JS_ORACLE to the retired JS checkpoint-engine package directory");
    std::path::PathBuf::from(dir).join(rel)
}
