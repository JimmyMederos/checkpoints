//! THE PARITY HARNESS — the heart of the Wave C evidence.
//!
//! Every scenario builds a REAL store with the frozen JS CLI
//! (`node packages/checkpoint-engine/bin/checkpoint.mjs init/save`, mirroring
//! the JS test's `project()` helper), then runs BOTH
//! `node packages/checkpoint-engine/recover.mjs` and this crate's binary
//! against it, byte-compares the stdout receipt and the exit code, and
//! compares the reconstructed trees byte-exactly (including symlink targets
//! and, on Linux, mode bits).
//!
//! Both runs recover into the SAME `--out` path, sequentially (JS first, the
//! tree walked and removed, then Rust) — the receipt's `out` member carries
//! the resolved path, so identical paths are what makes the byte-compare
//! meaningful.
//!
//! GATE (the checkpoint-conformance pattern):
//! - default: each leg runs when `node` is on PATH; otherwise it SKIP-LOUDs
//!   on stderr and passes (an unavailable oracle is not a red, but is never
//!   silent either). The pure-Rust contract lives in `tests/behavior.rs` and
//!   the module unit tests, which always run.
//! - `CKPT_RECOVER_PARITY=certify`: node is HARD-required — an unavailable
//!   oracle FAILS the leg.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use checkpoint_format::{parse_json, sha256_hex, JsonObject, JsonValue};
use common::{put_blob, put_record, TempDir};

const CERTIFY_COMMAND: &str =
    "CKPT_RECOVER_PARITY=certify cargo test -p checkpoint-recover --test parity";

fn cli_path() -> PathBuf {
    js_oracle("bin/checkpoint.mjs")
}

fn recover_js_path() -> PathBuf {
    js_oracle("recover.mjs")
}

fn rust_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_checkpoint-recover"))
}

/// The node gate. Returns true when the oracle is runnable.
fn node_gate(test: &str) -> bool {
    let probe = Command::new("node").arg("--version").output();
    if let Ok(output) = &probe {
        if output.status.success() {
            eprintln!(
                "parity[{test}]: node {}",
                String::from_utf8_lossy(&output.stdout).trim()
            );
            return true;
        }
    }
    let detail = match &probe {
        Ok(output) => format!("`node --version` exited with {}", output.status),
        Err(err) => format!("`node` is not runnable ({err})"),
    };
    if std::env::var("CKPT_RECOVER_PARITY").as_deref() == Ok("certify") {
        panic!("parity[{test}]: certification mode and the node oracle is unavailable: {detail} — an unavailable oracle is never green");
    }
    eprintln!("================================================================================");
    eprintln!(" SKIP-LOUD parity[{test}]: node oracle unavailable ({detail}); parity leg NOT run");
    eprintln!(" hard-require the oracle: `{CERTIFY_COMMAND}`");
    eprintln!("================================================================================");
    false
}

struct Run {
    status: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_program(program: &Path, args: &[String], cwd: &Path) -> Run {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|err| panic!("cannot spawn {}: {err}", program.display()));
    Run {
        status: output.status.code().unwrap_or(-1),
        stdout: output.stdout,
        stderr: output.stderr,
    }
}

fn run_js(args: &[String], cwd: &Path) -> Run {
    let mut full = vec![recover_js_path().display().to_string()];
    full.extend(args.iter().cloned());
    run_program(Path::new("node"), &full, cwd)
}

fn run_rust(args: &[String], cwd: &Path) -> Run {
    run_program(&rust_bin(), args, cwd)
}

/// The id of the tip checkpoint from `log --limit 1 --json` output —
/// `(log.entries ?? log)[0].id ?? …[0].checkpoint_id` in the JS test.
fn log_tip_id(log_stdout: &[u8]) -> String {
    let value = parse_json(&String::from_utf8_lossy(log_stdout)).unwrap();
    let entries = value
        .as_object()
        .and_then(|log| log.get("entries"))
        .and_then(JsonValue::as_array)
        .expect("log --json must carry entries");
    entries[0]
        .as_object()
        .and_then(|entry| {
            entry
                .get("id")
                .or_else(|| entry.get("checkpoint_id"))
                .and_then(JsonValue::as_str)
        })
        .expect("log entry must carry an id")
        .to_string()
}

/// `checkpoint <args>` in `cwd`, asserted green — the JS test's `ok()`.
fn cli_ok(cwd: &Path, args: &[&str]) -> Run {
    let mut full = vec![cli_path().display().to_string()];
    full.extend(args.iter().map(|s| s.to_string()));
    let run = run_program(Path::new("node"), &full, cwd);
    assert_eq!(
        run.status,
        0,
        "`checkpoint {}` failed ({}): {}{}",
        args.join(" "),
        run.status,
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    run
}

struct Project {
    dir: TempDir,
    store: PathBuf,
    id: String,
}

/// A project with three files, saved once — the JS test's `project()`.
fn project(label: &str) -> Project {
    let dir = TempDir::new(label);
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("src/nested")).unwrap();
    std::fs::write(root.join("src/a.mjs"), "alpha\nbeta\n").unwrap();
    std::fs::write(root.join("src/nested/deep.txt"), "deep content\n").unwrap();
    std::fs::write(root.join("readme.md"), "top level\n").unwrap();
    cli_ok(&root, &["init", "--project", "recover"]);
    cli_ok(&root, &["save", "--files", "--head", "main"]);
    let log = cli_ok(&root, &["log", "--limit", "1", "--json"]);
    let id = log_tip_id(&log.stdout);
    Project {
        store: root.join(".checkpoints"),
        dir,
        id,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TreeEntry {
    File { hash: String, mode: u32 },
    Link { target: String },
}

/// Walk a reconstructed tree: relative posix path → content hash + mode bits
/// (files) or verbatim link target (symlinks). The comparator for both the
/// JS↔Rust tree equality and the rebuilt↔original equality.
fn walk_tree(root: &Path, skip_checkpoints: bool) -> BTreeMap<String, TreeEntry> {
    fn recurse(dir: &Path, prefix: &str, skip: bool, map: &mut BTreeMap<String, TreeEntry>) {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap_or_else(|err| panic!("walk {}: {err}", dir.display()))
            .collect::<Result<_, _>>()
            .unwrap();
        names.sort_by_key(|entry| entry.file_name());
        for entry in names {
            let name = entry.file_name().to_string_lossy().into_owned();
            if skip && prefix.is_empty() && name == ".checkpoints" {
                continue;
            }
            let full = entry.path();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            let meta = std::fs::symlink_metadata(&full).unwrap();
            if meta.is_dir() {
                recurse(&full, &rel, skip, map);
            } else if meta.file_type().is_symlink() {
                map.insert(
                    rel,
                    TreeEntry::Link {
                        target: std::fs::read_link(&full)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    },
                );
            } else {
                map.insert(
                    rel,
                    TreeEntry::File {
                        hash: sha256_hex(&std::fs::read(&full).unwrap()),
                        mode: file_mode(&meta),
                    },
                );
            }
        }
    }
    let mut map = BTreeMap::new();
    if root.exists() {
        recurse(root, "", skip_checkpoints, &mut map);
    }
    map
}

/// POSIX permission bits of a file (0 on platforms without chmod — the
/// mode comparisons only run where both sides can express modes).
#[cfg(unix)]
fn file_mode(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn file_mode(_meta: &std::fs::Metadata) -> u32 {
    0
}

/// Run JS then Rust against the same store with the same args (both
/// recovering into the same `--out`, sequentially), returning both runs plus
/// the tree each produced (the JS tree is walked before the directory is
/// removed for the Rust run).
fn run_pair(
    args: &[String],
    out: &Path,
    cwd: &Path,
) -> (
    Run,
    Run,
    BTreeMap<String, TreeEntry>,
    BTreeMap<String, TreeEntry>,
) {
    let js = run_js(args, cwd);
    let js_tree = walk_tree(out, false);
    if out.exists() {
        std::fs::remove_dir_all(out).unwrap();
    }
    let rust = run_rust(args, cwd);
    let rust_tree = walk_tree(out, false);
    (js, rust, js_tree, rust_tree)
}

/// Assert the core parity: same exit code, byte-identical stdout, identical
/// reconstructed trees.
fn assert_pair_parity(
    scenario: &str,
    js: &Run,
    rust: &Run,
    js_tree: &BTreeMap<String, TreeEntry>,
    rust_tree: &BTreeMap<String, TreeEntry>,
) {
    assert_eq!(
        js.status,
        rust.status,
        "{scenario}: exit codes differ (js {}, rust {})\njs stderr: {}\nrust stderr: {}",
        js.status,
        rust.status,
        String::from_utf8_lossy(&js.stderr),
        String::from_utf8_lossy(&rust.stderr)
    );
    assert_eq!(
        js.stdout,
        rust.stdout,
        "{scenario}: receipts differ\njs:\n{}\nrust:\n{}",
        String::from_utf8_lossy(&js.stdout),
        String::from_utf8_lossy(&rust.stdout)
    );
    assert_eq!(
        js_tree, rust_tree,
        "{scenario}: reconstructed trees differ (bytes, link targets, or mode bits)"
    );
}

/// The message line of a Node uncaught error (`Error: <message>` somewhere
/// in the stack dump), with the prefix stripped — stderr parity for thrown
/// paths is message parity, since the stack trace is node-internal.
fn js_error_message(run: &Run) -> String {
    String::from_utf8_lossy(&run.stderr)
        .lines()
        .find_map(|line| line.strip_prefix("Error: "))
        .unwrap_or_else(|| {
            panic!(
                "no `Error: ` line in js stderr:\n{}",
                String::from_utf8_lossy(&run.stderr)
            )
        })
        .to_string()
}

fn s(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_usage_error_is_byte_exact() {
    if !node_gate("usage") {
        return;
    }
    let dir = TempDir::new("parity-usage");
    let js = run_js(&[], dir.path());
    let rust = run_rust(&[], dir.path());
    assert_eq!(js.status, 2);
    assert_eq!(rust.status, 2);
    assert_eq!(js.stdout, rust.stdout);
    // console.error: no stack on this path, so stderr is byte-comparable.
    assert_eq!(
        js.stderr,
        rust.stderr,
        "js: {}\nrust: {}",
        String::from_utf8_lossy(&js.stderr),
        String::from_utf8_lossy(&rust.stderr)
    );
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_byte_exact_rebuild() {
    if !node_gate("byte-exact") {
        return;
    }
    let project = project("parity-exact");
    let out = project.dir.path().join("rebuilt");
    let args = s(&[
        "--store",
        &project.store.display().to_string(),
        "--ref",
        &project.id,
        "--out",
        &out.display().to_string(),
    ]);
    let (js, rust, js_tree, rust_tree) = run_pair(&args, &out, project.dir.path());
    assert_eq!(js.status, 0, "js: {}", String::from_utf8_lossy(&js.stderr));
    assert_pair_parity("byte-exact", &js, &rust, &js_tree, &rust_tree);
    // And the parity is real: the Rust tree is the ORIGINAL tree (hashes,
    // modes), nested paths included — mirroring the JS test's assertions.
    let original = walk_tree(project.dir.path(), true);
    assert_eq!(rust_tree.len(), 3);
    for (path, entry) in &rust_tree {
        assert_eq!(
            Some(entry),
            original.get(path),
            "{path} differs from original"
        );
    }
    assert!(rust_tree.contains_key("src/nested/deep.txt"));
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_negative_control_flipped_byte() {
    if !node_gate("negative-control") {
        return;
    }
    let project = project("parity-control");
    let wanted = sha256_hex(b"alpha\nbeta\n");
    let blob = project
        .store
        .join("objects")
        .join(&wanted[..2])
        .join(&wanted);
    let mut bytes = std::fs::read(&blob).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&blob, &bytes).unwrap();

    let out = project.dir.path().join("rebuilt");
    let args = s(&[
        "--store",
        &project.store.display().to_string(),
        "--ref",
        &project.id,
        "--out",
        &out.display().to_string(),
    ]);
    let (js, rust, js_tree, rust_tree) = run_pair(&args, &out, project.dir.path());
    assert_eq!(js.status, 1, "a corrupt store must exit 1");
    let js_text = String::from_utf8_lossy(&js.stdout);
    assert!(js_text.contains("\"corrupt\": 1"), "{js_text}");
    assert!(js_text.contains("\"path\": \"src/a.mjs\""), "{js_text}");
    assert!(
        js_text.contains(&wanted),
        "the manifest address is named: {js_text}"
    );
    assert!(
        js_text.contains("hashes to "),
        "the actual hash is named: {js_text}"
    );
    assert_pair_parity("negative-control", &js, &rust, &js_tree, &rust_tree);
    assert!(
        !rust_tree.contains_key("src/a.mjs"),
        "corrupt bytes were served"
    );
    assert!(
        rust_tree.contains_key("readme.md"),
        "one bad object cost the checkpoint"
    );
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_ambiguous_ref_refusal_names_the_same_candidates() {
    if !node_gate("ambiguous") {
        return;
    }
    let project = project("parity-ambiguous");
    for index in 0..12 {
        std::fs::write(
            project.dir.path().join("readme.md"),
            format!("top level {index}\n"),
        )
        .unwrap();
        cli_ok(project.dir.path(), &["save", "--files", "--head", "main"]);
    }
    let mut ids: Vec<String> = Vec::new();
    for shard in std::fs::read_dir(project.store.join("records")).unwrap() {
        let shard = shard.unwrap();
        if !shard.file_type().unwrap().is_dir() {
            continue;
        }
        for file in std::fs::read_dir(shard.path()).unwrap() {
            let name = file.unwrap().file_name().to_string_lossy().into_owned();
            if let Some(id) = name.strip_suffix(".json") {
                ids.push(id.to_string());
            }
        }
    }
    assert_eq!(ids.len(), 13);
    let shared = (0..ids.len())
        .flat_map(|i| (i + 1..ids.len()).map(move |j| (i, j)))
        .find(|(i, j)| ids[*i][..1] == ids[*j][..1])
        .map(|(i, _)| ids[i][..1].to_string())
        .expect("13 checkpoints must share a first hex character somewhere");
    let args = s(&[
        "--store",
        &project.store.display().to_string(),
        "--ref",
        &shared,
    ]);
    let js = run_js(&args, project.dir.path());
    let rust = run_rust(&args, project.dir.path());
    assert_ne!(js.status, 0, "an ambiguous reference resolved anyway (js)");
    assert_eq!(js.status, rust.status);
    assert_eq!(js.stdout, rust.stdout, "both must print no receipt");
    // The refusal message: same shape, same count, same candidate SET.
    // (Ordering inside the candidate list follows a timestamp sort whose
    // millisecond ties break on readdir order; both sides walk the same
    // directory, but the set — not the tie order — is the contract.)
    let js_msg = js_error_message(&js);
    let rust_msg = String::from_utf8_lossy(&rust.stderr).trim().to_string();
    let candidates = |msg: &str| -> (usize, Vec<String>) {
        let body = msg
            .strip_prefix(&format!("{shared} matches "))
            .unwrap_or_else(|| panic!("refusal shape drifted: {msg}"));
        let (count, rest) = body.split_once(" checkpoints: ").expect("refusal shape");
        (
            count.parse().unwrap(),
            rest.split(", ").map(str::to_string).collect(),
        )
    };
    let (js_count, mut js_candidates) = candidates(&js_msg);
    let (rust_count, mut rust_candidates) = candidates(&rust_msg);
    assert_eq!(js_count, rust_count);
    js_candidates.sort();
    rust_candidates.sort();
    assert_eq!(js_candidates, rust_candidates);
    assert!(js_count >= 2);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_list_output_is_byte_identical() {
    if !node_gate("list") {
        return;
    }
    let project = project("parity-list");
    let args = s(&["--store", &project.store.display().to_string(), "--list"]);
    let js = run_js(&args, project.dir.path());
    let rust = run_rust(&args, project.dir.path());
    assert_eq!(js.status, 0);
    assert_eq!(rust.status, 0);
    assert_eq!(
        js.stdout,
        rust.stdout,
        "js: {}\nrust: {}",
        String::from_utf8_lossy(&js.stdout),
        String::from_utf8_lossy(&rust.stdout)
    );
    let text = String::from_utf8_lossy(&rust.stdout);
    assert!(text.contains(&project.id[..12]));
    assert!(text.contains("files"));
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_verify_only_counts_and_writes_nothing() {
    if !node_gate("verify-only") {
        return;
    }
    let project = project("parity-verify");
    let out = project.dir.path().join("rebuilt");
    let args = s(&[
        "--store",
        &project.store.display().to_string(),
        "--ref",
        &project.id,
        "--out",
        &out.display().to_string(),
        "--verify-only",
    ]);
    let js = run_js(&args, project.dir.path());
    assert!(!out.exists(), "js verify-only created the out dir");
    let rust = run_rust(&args, project.dir.path());
    assert!(!out.exists(), "rust verify-only created the out dir");
    assert_eq!(js.status, 0);
    assert_eq!(rust.status, 0);
    assert_eq!(
        js.stdout,
        rust.stdout,
        "js: {}\nrust: {}",
        String::from_utf8_lossy(&js.stdout),
        String::from_utf8_lossy(&rust.stdout)
    );
    let text = String::from_utf8_lossy(&rust.stdout);
    assert!(text.contains("\"files\": 3"), "{text}");
    assert!(text.contains("\"out\": null"), "{text}");
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_no_files_lane_refusal() {
    if !node_gate("no-files-lane") {
        return;
    }
    // `save` with no lane flags mints a checkpoint carrying nothing.
    let dir = TempDir::new("parity-nolanes");
    let root = dir.path().to_path_buf();
    std::fs::write(root.join("f.txt"), "x\n").unwrap();
    cli_ok(&root, &["init", "--project", "recover"]);
    cli_ok(&root, &["save", "--head", "main"]);
    let store = root.join(".checkpoints");
    let mut ids = Vec::new();
    for shard in std::fs::read_dir(store.join("records")).unwrap() {
        for file in std::fs::read_dir(shard.unwrap().path()).unwrap() {
            let name = file.unwrap().file_name().to_string_lossy().into_owned();
            ids.push(name.strip_suffix(".json").unwrap().to_string());
        }
    }
    let id = ids.pop().unwrap();
    let args = s(&["--store", &store.display().to_string(), "--ref", &id]);
    let js = run_js(&args, &root);
    let rust = run_rust(&args, &root);
    assert_eq!(js.status, 1);
    assert_eq!(rust.status, 1);
    assert_eq!(js.stdout, rust.stdout);
    let expected = format!(
        "checkpoint {} has no files lane (it carries: nothing)",
        &id[..12]
    );
    assert_eq!(js_error_message(&js), expected);
    assert_eq!(String::from_utf8_lossy(&rust.stderr).trim(), expected);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_corrupt_blob_counting() {
    if !node_gate("corrupt-count") {
        return;
    }
    let project = project("parity-corrupt2");
    for contents in [b"alpha\nbeta\n".as_slice(), b"deep content\n".as_slice()] {
        let hash = sha256_hex(contents);
        let blob = project.store.join("objects").join(&hash[..2]).join(&hash);
        let mut bytes = std::fs::read(&blob).unwrap();
        bytes[0] ^= 0xff;
        std::fs::write(&blob, &bytes).unwrap();
    }
    let out = project.dir.path().join("rebuilt");
    let args = s(&[
        "--store",
        &project.store.display().to_string(),
        "--ref",
        &project.id,
        "--out",
        &out.display().to_string(),
    ]);
    let (js, rust, js_tree, rust_tree) = run_pair(&args, &out, project.dir.path());
    assert_eq!(js.status, 1);
    assert!(String::from_utf8_lossy(&js.stdout).contains("\"corrupt\": 2"));
    assert_pair_parity("corrupt-count", &js, &rust, &js_tree, &rust_tree);
    assert!(rust_tree.contains_key("readme.md"));
    assert_eq!(rust_tree.len(), 1);
}

// POSIX-only: symlink capture/reconstruction semantics (symlink(2)).
#[cfg(unix)]
#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_symlink_entries_reconstructed() {
    if !node_gate("symlinks") {
        return;
    }
    let dir = TempDir::new("parity-links");
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("src/nested")).unwrap();
    std::fs::write(root.join("src/a.mjs"), "alpha\nbeta\n").unwrap();
    std::fs::write(root.join("readme.md"), "top level\n").unwrap();
    std::os::unix::fs::symlink("readme.md", root.join("latest.txt")).unwrap();
    std::os::unix::fs::symlink("../readme.md", root.join("src/up.md")).unwrap();
    cli_ok(&root, &["init", "--project", "recover"]);
    cli_ok(&root, &["save", "--files", "--head", "main"]);
    let log = cli_ok(&root, &["log", "--limit", "1", "--json"]);
    let id = log_tip_id(&log.stdout);
    let store = root.join(".checkpoints");
    let out = root.join("rebuilt");
    let args = s(&[
        "--store",
        &store.display().to_string(),
        "--ref",
        &id,
        "--out",
        &out.display().to_string(),
    ]);
    let (js, rust, js_tree, rust_tree) = run_pair(&args, &out, &root);
    assert_eq!(js.status, 0, "js: {}", String::from_utf8_lossy(&js.stderr));
    assert_pair_parity("symlinks", &js, &rust, &js_tree, &rust_tree);
    assert_eq!(
        rust_tree.get("latest.txt"),
        Some(&TreeEntry::Link {
            target: "readme.md".to_string()
        })
    );
    assert_eq!(
        rust_tree.get("src/up.md"),
        Some(&TreeEntry::Link {
            target: "../readme.md".to_string()
        })
    );
    assert!(String::from_utf8_lossy(&rust.stdout).contains("\"links\": 2"));
}

// POSIX-only: symlink capture and symlink(2) EEXIST counting semantics.
#[cfg(unix)]
#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_symlink_creation_failure_is_counted_identically() {
    if !node_gate("symlink-eexist") {
        return;
    }
    let dir = TempDir::new("parity-linkfail");
    let root = dir.path().to_path_buf();
    std::fs::write(root.join("readme.md"), "top level\n").unwrap();
    std::os::unix::fs::symlink("readme.md", root.join("latest.txt")).unwrap();
    cli_ok(&root, &["init", "--project", "recover"]);
    cli_ok(&root, &["save", "--files", "--head", "main"]);
    let log = cli_ok(&root, &["log", "--limit", "1", "--json"]);
    let id = log_tip_id(&log.stdout);
    let store = root.join(".checkpoints");
    let out = root.join("rebuilt");
    let args = s(&[
        "--store",
        &store.display().to_string(),
        "--ref",
        &id,
        "--out",
        &out.display().to_string(),
    ]);
    // Obstruct the link's path with a DIRECTORY for each run in turn:
    // symlink(2) fails EEXIST and must be COUNTED, never silently dropped.
    let obstruct = |root: &Path| std::fs::create_dir_all(root.join("rebuilt/latest.txt")).unwrap();
    obstruct(&root);
    let js = run_js(&args, &root);
    assert_eq!(js.status, 1, "js: {}", String::from_utf8_lossy(&js.stdout));
    assert!(
        out.join("latest.txt").is_dir(),
        "the JS run left the obstruction directory alone"
    );
    let js_tree = walk_tree(&out, false);
    std::fs::remove_dir_all(&out).unwrap();
    obstruct(&root);
    let rust = run_rust(&args, &root);
    assert!(
        out.join("latest.txt").is_dir(),
        "the Rust run left the obstruction directory alone"
    );
    let rust_tree = walk_tree(&out, false);
    assert_pair_parity("symlink-eexist", &js, &rust, &js_tree, &rust_tree);
    let text = String::from_utf8_lossy(&rust.stdout);
    assert!(
        text.contains(
            "could not create the symlink (EEXIST) — on Windows this needs Developer Mode or an elevated shell"
        ),
        "{text}"
    );
}

// POSIX-only: mode preservation is a chmod semantic with no Windows shape.
#[cfg(unix)]
#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_mode_preservation() {
    if !node_gate("modes") {
        return;
    }
    let project = project("parity-modes");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        project.dir.path().join("src/a.mjs"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::set_permissions(
        project.dir.path().join("readme.md"),
        std::fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    cli_ok(project.dir.path(), &["save", "--files", "--head", "main"]);
    let log = cli_ok(project.dir.path(), &["log", "--limit", "1", "--json"]);
    let id = log_tip_id(&log.stdout);
    let out = project.dir.path().join("rebuilt");
    let args = s(&[
        "--store",
        &project.store.display().to_string(),
        "--ref",
        &id,
        "--out",
        &out.display().to_string(),
    ]);
    let (js, rust, js_tree, rust_tree) = run_pair(&args, &out, project.dir.path());
    assert_eq!(js.status, 0);
    assert_pair_parity("modes", &js, &rust, &js_tree, &rust_tree);
    // The walk compares mode bits already; make the observable claim explicit.
    assert_eq!(
        rust_tree.get("src/a.mjs"),
        Some(&TreeEntry::File {
            hash: sha256_hex(b"alpha\nbeta\n"),
            mode: 0o755
        })
    );
    assert!(matches!(
        rust_tree.get("readme.md"),
        Some(TreeEntry::File { mode: 0o640, .. })
    ));
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn divergence_escaping_entry_path_js_escapes_rust_refuses() {
    if !node_gate("escape") {
        return;
    }
    // CLASSIFIED DIVERGENCE (contract-compatible correction, C5 — recorded
    // in the crate docs and this lane's report): the JS
    // `path.join(out, "../escapee.txt")` writes OUTSIDE the output root;
    // this port refuses the escaping path typed (`fs/path-invalid`), counts
    // it in `bad`, exits 1, and still recovers the rest.
    let project = project("parity-escape");
    let record_path = project
        .store
        .join("records")
        .join(&project.id[..2])
        .join(format!("{}.json", project.id));
    let record = parse_json(&std::fs::read_to_string(&record_path).unwrap()).unwrap();
    let manifest_hash = record
        .as_object()
        .and_then(|r| r.get("lanes"))
        .and_then(JsonValue::as_object)
        .and_then(|lanes| lanes.get("files"))
        .and_then(JsonValue::as_object)
        .and_then(|files| files.get("manifest_hash"))
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_string();
    let manifest_path = project
        .store
        .join("objects")
        .join(&manifest_hash[..2])
        .join(&manifest_hash);
    let manifest = parse_json(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();

    // A new manifest = the captured one plus an escaping entry.
    let evil_hash = put_blob(&project.store, b"pwned\n");
    let mut manifest_obj = manifest.as_object().unwrap().clone();
    let mut payload = manifest_obj
        .get("payload")
        .unwrap()
        .as_object()
        .unwrap()
        .clone();
    let mut entries = payload.get("entries").unwrap().as_array().unwrap().to_vec();
    entries.push(JsonValue::Object(JsonObject::from([
        ("path", JsonValue::from("../escapee.txt")),
        ("kind", JsonValue::from("file")),
        ("size", JsonValue::from(6)),
        ("hash", JsonValue::from(evil_hash.as_str())),
    ])));
    payload.set("entries", JsonValue::Array(entries));
    manifest_obj.set("payload", JsonValue::Object(payload));
    let new_manifest = checkpoint_format::stringify_json(&JsonValue::Object(manifest_obj)).unwrap();
    let new_manifest_hash = put_blob(&project.store, new_manifest.as_bytes());

    // A new record naming the evil manifest (recover.mjs reads record fields
    // only; id/integrity are not verified — this is the script's own trust
    // posture, exercised deliberately).
    let evil_id = "e".repeat(64);
    put_record(
        &project.store,
        &evil_id,
        &format!(
            "{{\"ts\":\"2026-08-21T03:00:00.000Z\",\"lanes\":{{\"files\":{{\"codec_version\":1,\"manifest_hash\":\"{new_manifest_hash}\"}}}}}}"
        ),
    );

    let out = project.dir.path().join("rebuilt");
    let args = s(&[
        "--store",
        &project.store.display().to_string(),
        "--ref",
        &evil_id,
        "--out",
        &out.display().to_string(),
    ]);

    // JS: escapes — exit 0, nothing counted, the file lands OUTSIDE `out`.
    let js = run_js(&args, project.dir.path());
    assert_eq!(js.status, 0, "js: {}", String::from_utf8_lossy(&js.stderr));
    assert!(String::from_utf8_lossy(&js.stdout).contains("\"corrupt\": 0"));
    assert_eq!(
        std::fs::read(project.dir.path().join("escapee.txt")).unwrap(),
        b"pwned\n",
        "the JS really did escape the output root"
    );
    std::fs::remove_dir_all(&out).unwrap();
    std::fs::remove_file(project.dir.path().join("escapee.txt")).unwrap();

    // Rust: refused typed, counted, exit 1, nothing outside, rest recovered.
    let rust = run_rust(&args, project.dir.path());
    assert_eq!(rust.status, 1);
    let text = String::from_utf8_lossy(&rust.stdout);
    assert!(text.contains("\"corrupt\": 1"), "{text}");
    assert!(text.contains("\"path\": \"../escapee.txt\""), "{text}");
    assert!(text.contains("fs/path-invalid"), "{text}");
    assert!(
        !project.dir.path().join("escapee.txt").exists(),
        "the Rust port must not write outside --out"
    );
    let tree = walk_tree(&out, false);
    assert!(tree.contains_key("readme.md"));
    assert_eq!(tree.len(), 3);
}

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn parity_island_standalone_binary() {
    if !node_gate("island") {
        return;
    }
    // The island row of the JS battery, ported: the binary ALONE in an empty
    // directory — no packages/, no src/, no node_modules — reconstructing a
    // checkpoint. Trivially true for a static binary, asserted anyway: it
    // needs nothing but argv and the store bytes.
    let project = project("parity-island");
    let island = TempDir::new("parity-island-dir");
    let alone = island.path().join("checkpoint-recover");
    std::fs::copy(rust_bin(), &alone).unwrap();
    let names: Vec<String> = std::fs::read_dir(island.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["checkpoint-recover".to_string()],
        "the island is not empty, so this proves nothing about being alone"
    );
    let out = island.path().join("rebuilt");
    let run = run_program(
        &alone,
        &s(&[
            "--store",
            &project.store.display().to_string(),
            "--ref",
            &project.id,
            "--out",
            &out.display().to_string(),
        ]),
        island.path(),
    );
    assert_eq!(
        run.status,
        0,
        "the lone binary could not reconstruct: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let original = walk_tree(project.dir.path(), true);
    let rebuilt = walk_tree(&out, false);
    assert_eq!(rebuilt.len(), 3);
    for (path, entry) in &rebuilt {
        assert_eq!(
            Some(entry),
            original.get(path),
            "{path} differs from original"
        );
    }
}

/// The retired JS engine, reached only by `#[ignore]`d differential tests.
fn js_oracle(rel: &str) -> std::path::PathBuf {
    let dir = std::env::var_os("CHECKPOINT_JS_ORACLE")
        .expect("set CHECKPOINT_JS_ORACLE to the retired JS checkpoint-engine package directory");
    std::path::PathBuf::from(dir).join(rel)
}
