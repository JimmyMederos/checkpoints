//! Progress stays on the terminal. Retained data stays read-only and contributes
//! to the same allocation totals even when a receipt is missing or damaged.
#![cfg(target_os = "linux")]

#[path = "cli/ws_sandbox.rs"]
mod ws_sandbox;

use checkpoint_format::{
    canonical_bytes, parse_json_bytes, sha256_hex, JsonObject, JsonValue as Value,
};
use checkpoint_testdir::TestDir;
use std::fs;
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use ws_sandbox::{get, git, int, snapshot, text, BIN};

struct Fixture(TestDir);

impl Fixture {
    fn new() -> Self {
        let this = Self(TestDir::new("cleanup-visibility"));
        let main = this.0.join("main");
        fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        fs::write(main.join("tracked"), "base").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-qm", "base"]);
        this.json(&["projects", "add", "."], 0);
        this
    }

    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(self.0.join("main"))
            .env("HOME", &*self.0)
            .env("XDG_STATE_HOME", self.0.join("state"))
            .env_remove("CKPT_SUDO_SCAN");
        cmd
    }

    fn json(&self, args: &[&str], code: i32) -> Value {
        let out = self.command(BIN).args(args).arg("--json").output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
        assert!(out.stderr.is_empty(), "{out:?}");
        parse_json_bytes(&out.stdout).unwrap()
    }

    fn archives(&self) -> PathBuf {
        let key = sha256_hex(self.0.join("main/.git").as_os_str().as_encoded_bytes());
        self.0.join(format!("state/ckpt/output-{}", &key[..24]))
    }
}

fn private(path: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

fn allocated(path: &Path) -> i64 {
    fs::metadata(path).unwrap().blocks() as i64 * 512
}

#[test]
fn fresh_space_stages_and_scopes_include_account_actions_after_the_checkout_moves() {
    let f = Fixture::new();
    let args = ["cleanup", "space"];
    let empty = f.json(&args, 0);
    assert_eq!(
        get(&empty, &["retention", "automatic_expiry"]),
        &false.into()
    );
    for key in ["archives", "action_history"] {
        assert_eq!(int(&empty, &["retention", key, "allocated_bytes"]), 0);
    }
    let ms = get(&empty, &["timings_ms"]);
    let mut sum = 0;
    for key in [
        "discovery",
        "worktrees",
        "storage",
        "batch_dedup",
        "external_builds",
        "recheck",
    ] {
        let elapsed = int(ms, &[key]);
        assert!(elapsed >= 0);
        sum += elapsed;
    }
    // Each interval is independently rounded down to milliseconds.
    assert!((0..=5).contains(&(int(ms, &["total"]) - sum)));

    let other = f.0.join("unregistered");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("secret.txt"), "private content").unwrap();
    f.json(
        &[
            "action",
            "start",
            "--root",
            other.to_str().unwrap(),
            "--task",
            "private task",
        ],
        0,
    );
    fs::rename(&other, f.0.join("moved")).unwrap();
    let receipt =
        f.0.join("state/ckpt/actions")
            .join(sha256_hex(other.as_os_str().as_encoded_bytes()))
            .join("actions.json");
    let size = fs::metadata(&receipt).unwrap().len() as i64;

    let dir = f.archives().join("complete");
    private(&dir);
    let archive = dir.join("manifest.json");
    let file = JsonObject::from([
        ("source", "target/debug/tool".into()),
        ("gzip", "target/debug/tool.gz".into()),
        ("original_bytes", (1 << 20).into()),
        ("mode", "0700".into()),
        ("sha256", "0".repeat(64).into()),
    ]);
    let manifest = JsonObject::from([
        ("schema", 1.into()),
        ("worktree", "/past/private-tree".into()),
        ("directory", "/past/archive".into()),
        ("files", Value::Array(vec![file.into()])),
    ]);
    fs::write(&archive, canonical_bytes(&manifest.into()).unwrap()).unwrap();
    fs::set_permissions(&archive, fs::Permissions::from_mode(0o600)).unwrap();
    let before = snapshot(&f.0);
    let doc = f.json(&args, 0);
    let categories = get(&doc, &["filesystems"]).as_array().unwrap();
    assert_eq!(categories.len(), 1);
    let actions = get(&doc, &["retention", "action_history"]);
    assert_eq!(text(actions, &["scope"]), "account");
    assert_eq!(int(actions, &["actions"]), 1);
    assert_eq!(int(actions, &["readable_receipts"]), 1);
    assert_eq!(int(actions, &["largest_receipt_bytes"]), size);
    assert_eq!(int(actions, &["receipt_bytes"]), size);
    assert_eq!(int(actions, &["receipts_near_limit"]), 0);
    assert_eq!(
        int(actions, &["allocated_bytes"]),
        int(&categories[0], &["categories", "action_history"])
    );
    let archives = get(&doc, &["retention", "archives"]);
    assert_eq!(text(archives, &["scope"]), "registered_projects");
    assert_eq!(int(archives, &["readable_manifests"]), 1);
    assert_eq!(int(archives, &["files"]), 1);
    assert_eq!(int(archives, &["allocated_bytes"]), allocated(&archive));
    assert_eq!(
        int(&categories[0], &["allocated_bytes"]),
        allocated(&archive) + int(actions, &["allocated_bytes"])
    );
    for hidden in ["private task", "private-tree", "unregistered", "secret.txt"] {
        assert!(!format!("{doc:?}").contains(hidden));
    }
    assert_eq!(before, snapshot(&f.0));
}

#[test]
fn interrupted_history_is_counted_but_cannot_claim_a_complete_budget() {
    let f = Fixture::new();
    let dir = f.archives().join("interrupted");
    private(&dir);
    let member = dir.join("member.gz");
    fs::write(&member, [42; 8192]).unwrap();
    let outside = f.0.join("outside");
    fs::write(&outside, [3; 16384]).unwrap();
    symlink(&outside, dir.join("manifest.json")).unwrap();
    let broken = f.archives().join("broken");
    private(&broken);
    let bad = broken.join("manifest.json");
    fs::write(&bad, "{}").unwrap();
    fs::set_permissions(&bad, fs::Permissions::from_mode(0o600)).unwrap();

    let actions = f.0.join("state/ckpt/actions");
    let oversized = actions.join("unavailable");
    private(&oversized);
    let receipt = oversized.join("actions.json");
    fs::File::create(&receipt)
        .unwrap()
        .set_len((16 << 20) + 1)
        .unwrap();
    let doc = f.json(&["cleanup", "space", "--budget", "999999999"], 3);
    let issues = get(&doc, &["issues"]).as_array().unwrap();
    for issue in ["archive_receipts", "action_receipts"] {
        assert!(issues.contains(&issue.into()), "{doc:?}");
    }
    let archives = get(&doc, &["retention", "archives"]);
    assert_eq!(int(archives, &["unreadable_entries"]), 2);
    assert_eq!(
        int(archives, &["allocated_bytes"]),
        allocated(&member) + allocated(&bad)
    );
    let history = get(&doc, &["retention", "action_history"]);
    assert_eq!(int(history, &["receipt_limit_bytes"]), 16 << 20);
    assert_eq!(int(history, &["receipts_near_limit"]), 1);
    assert_eq!(int(history, &["unreadable_entries"]), 1);
    let device = &get(&doc, &["filesystems"]).as_array().unwrap()[0];
    assert_eq!(text(device, &["budget", "status"]), "unknown");
    let out = f.command(BIN).args(["cleanup", "space"]).output().unwrap();
    assert!(out.stderr.is_empty());
    let lines = String::from_utf8(out.stdout).unwrap();
    assert!(lines.contains("no automatic expiry") && lines.contains("90%"));
    assert!(lines.contains("Scan timings") && lines.contains("INCOMPLETE"));
    assert!(dir.join("manifest.json").is_symlink());
    assert_eq!(fs::read(member).unwrap(), [42; 8192]);
    assert_eq!(fs::read(outside).unwrap(), [3; 16384]);
}

#[test]
fn account_listing_limit_is_advisory_until_exceeded() {
    let f = Fixture::new();
    let actions = f.0.join("state/ckpt/actions");
    private(&actions);
    for i in 0..256 {
        fs::write(actions.join(i.to_string()), []).unwrap();
    }
    let at = f.json(&["cleanup", "space"], 3);
    let history = get(&at, &["retention", "action_history"]);
    assert_eq!(int(history, &["search_entry_limit"]), 256);
    assert_eq!(get(history, &["near_search_limit"]), &true.into());
    let issue = Value::from("action_history_limit");
    assert!(!get(&at, &["issues"]).as_array().unwrap().contains(&issue));
    fs::write(actions.join("extra"), []).unwrap();
    let over = f.json(&["cleanup", "space"], 3);
    assert!(get(&over, &["issues"]).as_array().unwrap().contains(&issue));
}

#[test]
fn ordinary_previews_report_on_terminal_stderr_only() {
    let f = Fixture::new();
    git(
        &f.0.join("main"),
        &["worktree", "add", "-q", "--detach", "../topic"],
    );
    // Separate pseudo-terminals let the test distinguish prompt output from
    // progress without linking a terminal library into the CLI.
    let script = r#"
import errno, json, os, select, subprocess, sys
def run(args, redirect=None):
    pairs = [(os.pipe if redirect==i else os.openpty)() for i in (1, 2)]
    (out, stdout), (err, stderr) = pairs
    data = {out: bytearray(), err: bytearray()}
    stdin = stdout if '-i' in args else subprocess.DEVNULL
    with subprocess.Popen([sys.argv[1], 'cleanup'] + args, stdin=stdin,
                          stdout=stdout, stderr=stderr) as proc:
        if '-i' in args:
            os.write(out, b'q\n')
        os.close(stdout)
        os.close(stderr)
        pending = [out, err]
        while pending:
            ready, _, _ = select.select(pending, [], [], 30)
            if not ready:
                proc.kill()
                raise AssertionError(args)
            for fd in ready:
                try:
                    chunk = os.read(fd, 65536)
                except OSError as e:
                    if e.errno != errno.EIO: raise
                    chunk = b''
                if not chunk:
                    pending.remove(fd)
                    os.close(fd)
                data[fd].extend(chunk)
        assert proc.wait() in (0, 3), (args, data)
    return bytes(data[out]), bytes(data[err])

start = b'Scanning linked worktrees...'
for command in ('plan', 'recommend', 'review', 'space'):
    out, err = run([command])
    assert err.startswith(start) and b'Inspected 1 of 1' in err, (command, err)
    assert start not in out, out
    out, err = run([command, '--json'])
    assert not err, err
    json.loads(out)
for redirect in (1, 2):
    out, err = run(['plan'], redirect)
    assert start not in out and not err, (out, err)
out, err = run(['-i'])
assert out.count(start) == 1 and not err, (out, err)
out, err = run(['recommend', '-i'])
assert err.startswith(start) and start not in out, (out, err)
out, err = run(['history'])
assert not err, err
"#;
    let result = f
        .command("python3")
        .args(["-I", "-c", script, BIN])
        .output();
    let out = match result {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("SKIPPED: python3 unavailable for pseudo-terminal test");
            return;
        }
        other => other.unwrap(),
    };
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
