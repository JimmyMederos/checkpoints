use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use checkpoint_format::{parse_json, JsonValue};
use checkpoint_workspace::registry::{Record, Registry};

use super::macos_support::{hdiutil, ok, Attached, Outcome, Scratch};

pub(super) struct Repo {
    pub scratch: Scratch,
    pub project: PathBuf,
}

impl Repo {
    pub fn new(tag: &str) -> Self {
        Self::on(tag, None)
    }

    pub fn on(tag: &str, separate_git_dir: Option<&Path>) -> Self {
        let scratch = Scratch::new(tag);
        let project = scratch.0.join("project");
        fs::create_dir(&project).unwrap();
        let mut init = vec!["init", "-q", "-b", "main"];
        if let Some(path) = separate_git_dir {
            init.extend(["--separate-git-dir", path.to_str().unwrap()]);
        }
        git(&project, &init);
        git(&project, &["config", "user.name", "Workspace Test"]);
        git(
            &project,
            &["config", "user.email", "workspace@example.invalid"],
        );
        fs::create_dir(project.join("src")).unwrap();
        fs::write(project.join("src/file.txt"), b"first\n").unwrap();
        git(&project, &["add", "src"]);
        git(&project, &["commit", "-qm", "first"]);
        ok(&project, &["init", "--project", tag]);
        // Keep the verifier and clean-index assertions focused on tracked data.
        let exclude = git(&project, &["rev-parse", "--git-path", "info/exclude"]);
        fs::OpenOptions::new()
            .append(true)
            .open(project.join(exclude.trim()))
            .unwrap()
            .write_all(b"\n.checkpoints/\n.ckptignore\n")
            .unwrap();
        Self { scratch, project }
    }

    pub fn registry(&self) -> Registry {
        Registry::open(self.project.join(".checkpoints"))
    }

    pub fn record(&self, name: &str) -> Record {
        self.registry().resolve(name).unwrap()
    }

    pub fn create(&self, name: &str) -> PathBuf {
        ok(&self.project, &["ws", "new", name, "--detach"]);
        PathBuf::from(self.record(name).path)
    }

    pub fn case_sensitive(&self) -> bool {
        let first = self.scratch.0.join("Case-Rule");
        fs::write(&first, b"case witness").unwrap();
        let sensitive = !self.scratch.0.join("case-rule").exists();
        fs::remove_file(first).unwrap();
        match std::env::var("CKPT_TEST_APFS_CASE").as_deref() {
            Ok("sensitive") => assert!(sensitive),
            Ok("insensitive") => assert!(!sensitive),
            _ => {}
        }
        sensitive
    }
}

pub(super) fn git(dir: &Path, args: &[&str]) -> String {
    git_input(dir, args, b"")
}

pub(super) fn git_input(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// The entries of `dir` (none when it does not exist).
pub(super) fn entries(dir: &Path) -> Vec<String> {
    match fs::read_dir(dir) {
        Ok(read) => {
            let mut names: Vec<String> = read
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => panic!("{}: {err}", dir.display()),
    }
}

/// The one entry of `dir`.
pub(super) fn only_entry(dir: &Path) -> PathBuf {
    let names = entries(dir);
    assert_eq!(names.len(), 1, "{}: {names:?}", dir.display());
    dir.join(&names[0])
}

pub(super) fn field<'a>(doc: &'a JsonValue, name: &str) -> &'a JsonValue {
    doc.as_object()
        .and_then(|obj| obj.get(name))
        .unwrap_or_else(|| panic!("missing {name} in {doc:?}"))
}

pub(super) fn json(out: &Outcome, code: i32) -> JsonValue {
    assert_eq!(out.code, code, "{}\n{}", out.stdout, out.stderr);
    parse_json(&out.stdout).unwrap_or_else(|err| panic!("{err:?}: {}", out.stdout))
}

pub(super) fn image(scratch: &Path, fs_type: &str) -> PathBuf {
    let stem = scratch.join(format!("image-{fs_type}"));
    if fs_type == "ExFAT" {
        let path = stem.with_extension("dmg");
        hdiutil(&[
            "create",
            "-size",
            "64m",
            "-layout",
            "NONE",
            "-fs",
            fs_type,
            "-volname",
            "CKPTWS",
            path.to_str().unwrap(),
        ]);
        path
    } else {
        hdiutil(&[
            "create",
            "-type",
            "SPARSE",
            "-size",
            "32m",
            "-fs",
            fs_type,
            "-volname",
            "ckpt-workspace",
            stem.to_str().unwrap(),
        ]);
        stem.with_extension("sparseimage")
    }
}

pub(super) fn attach(image: &Path, mount: &Path) -> Attached {
    let device = fs::metadata(mount).unwrap().dev();
    // APFS images honour ownership like the volumes they stand in for. exFAT
    // has no owners to honour: attached with `-owners on` its root is not
    // the runner's to read, and every exFAT fixture on main attaches plainly.
    let owners: &[&str] = if image.extension().is_some_and(|ext| ext == "dmg") {
        &[]
    } else {
        &["-owners", "on"]
    };
    let mut args = vec!["attach"];
    args.extend_from_slice(owners);
    args.extend(["-nobrowse", "-mountpoint", mount.to_str().unwrap()]);
    args.push(image.to_str().unwrap());
    hdiutil(&args);
    let attached = Attached(mount.to_path_buf());
    assert_ne!(fs::metadata(mount).unwrap().dev(), device);
    attached
}

pub(super) fn paused(repo: &Repo, args: &[&str], seam: &str, change: impl FnOnce()) -> Outcome {
    let signal = repo.scratch.0.join("signal");
    let release = repo.scratch.0.join("release");
    let _ = fs::remove_file(&signal);
    let _ = fs::remove_file(&release);
    let mut child = Command::new(env!("CARGO_BIN_EXE_ckpt"))
        .current_dir(&repo.project)
        .args(args)
        .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
        .env("CHECKPOINT_PAUSE_AT", seam)
        .env("CHECKPOINT_PAUSE_SIGNAL", &signal)
        .env("CHECKPOINT_PAUSE_RELEASE", &release)
        // A change that attaches a disk image can outlast the default wait.
        .env(
            "CHECKPOINT_PAUSE_TIMEOUT_MS",
            super::macos_support::IMAGE_PAUSE_TIMEOUT_MS,
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wait = super::macos_support::seam_reach_deadline();
    let deadline = Instant::now() + wait;
    while !signal.exists() {
        let exited = child.try_wait().unwrap();
        if exited.is_some() || Instant::now() >= deadline {
            let how = match exited {
                Some(status) => format!("ckpt exited first ({status})"),
                None => format!("ckpt was still running after {wait:?} and was killed"),
            };
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!(
                "never reached {seam}: {how}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    change();
    fs::write(release, b"go").unwrap();
    let out = child.wait_with_output().unwrap();
    Outcome {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}
