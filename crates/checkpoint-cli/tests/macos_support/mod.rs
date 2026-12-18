use std::path::{Path, PathBuf};
use std::process::Command;

/// An image attach and its retries can take longer than the usual seam timeout.
// Shared by every macOS test target; only the late-mount ones use it.
#[allow(dead_code)]
pub(super) const IMAGE_PAUSE_TIMEOUT_MS: &str = "180000";

/// How long a test waits for ckpt to REACH a pause point before calling it
/// a hang. The Intel macOS runner was slow enough to miss a fixed 25 s on
/// most runs (issue #149: the child was still working when it was killed),
/// so the default is 120 s and `CKPT_TEST_SEAM_REACH_SECS` overrides it.
#[allow(dead_code)]
pub(super) fn seam_reach_deadline() -> std::time::Duration {
    let secs = std::env::var("CKPT_TEST_SEAM_REACH_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(120);
    std::time::Duration::from_secs(secs)
}

pub(super) struct Scratch(pub(super) PathBuf);

impl Scratch {
    pub(super) fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("ckpt-mac-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

pub(super) struct Outcome {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

pub(super) fn ckpt(cwd: &Path, args: &[&str]) -> Outcome {
    let output = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .args(args)
        .current_dir(cwd)
        .env_remove("CHECKPOINT_ENV_KEY")
        .output()
        .expect("spawn ckpt");
    Outcome {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

pub(super) fn ok(cwd: &Path, args: &[&str]) -> Outcome {
    let outcome = ckpt(cwd, args);
    assert_eq!(
        outcome.code, 0,
        "{args:?}\nstdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
    outcome
}

/// Every file and directory under `dir` with its size and contents, sorted.
pub(super) fn listing(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let meta = std::fs::symlink_metadata(entry.path()).unwrap();
            let rel = entry
                .path()
                .strip_prefix(base)
                .unwrap()
                .display()
                .to_string();
            if meta.is_dir() {
                out.push((rel, Vec::new()));
                walk(&entry.path(), base, out);
            } else {
                out.push((rel, std::fs::read(entry.path()).unwrap_or_default()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// `hdiutil` on the path, run to completion.
/// One disk-image test at a time: attaching images in parallel on a slow
/// runner (Intel) took longer than a save's 30 s pause point waits.
pub(super) fn one_image_test_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static IMAGES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    IMAGES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Right after a detach the disk-image helper can still be busy, and the next
/// `create` or `attach` fails with "Resource busy". That is retried a few
/// times; any other failure is not.
pub(super) fn hdiutil(args: &[&str]) {
    let mut attempt = 1;
    loop {
        let output = Command::new("hdiutil")
            .args(args)
            .output()
            .expect("spawn hdiutil");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        print!("{stdout}");
        eprint!("{stderr}");
        if output.status.success() {
            return;
        }
        let busy = stderr.contains("Resource busy");
        assert!(
            busy && attempt < 5,
            "hdiutil {args:?}: {} (attempt {attempt})",
            output.status
        );
        if args.first() == Some(&"create") {
            if let Some(image) = args.last() {
                let _ = std::fs::remove_file(format!("{image}.sparseimage"));
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2 * attempt));
        attempt += 1;
    }
}

/// Detaches the image when the test ends, however it ends.
pub(super) struct Attached(pub(super) PathBuf);

impl Drop for Attached {
    fn drop(&mut self) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(&self.0)
            .status();
    }
}
