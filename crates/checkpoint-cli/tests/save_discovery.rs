//! `ckpt save` with no flags, and the other verbs that look for a store:
//! the project is found the way git finds `.git`, and a wrong answer must be
//! impossible to act on.
//!
//! These are the proofs for docs/HAZARDS.md H60-H66. Each runs the real
//! binary in a scratch "home": `HOME` is set to a directory inside the
//! scratch area, so the walk's stop above `$HOME` is exercised and nothing on
//! the host can be found by accident.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const BIN: &str = env!("CARGO_BIN_EXE_ckpt");

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

/// `<base>/home/proj` is the project; `<base>/home` is `$HOME`.
struct World {
    base: PathBuf,
}

impl World {
    fn new(tag: &str) -> World {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ckpt-find-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("home/proj/src/deep")).unwrap();
        let world = World {
            base: fs::canonicalize(&base).unwrap(),
        };
        fs::write(world.proj().join("README.md"), "the project\n").unwrap();
        fs::write(world.proj().join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        fs::write(world.proj().join("src/deep/x.txt"), "deep\n").unwrap();
        world
    }

    fn home(&self) -> PathBuf {
        self.base.join("home")
    }

    fn proj(&self) -> PathBuf {
        self.base.join("home/proj")
    }

    fn store(&self) -> PathBuf {
        self.proj().join(".checkpoints")
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .current_dir(cwd)
            .args(args)
            .env("HOME", self.home())
            // A shell sets PWD to the path as typed, links included.
            .env("PWD", cwd)
            .env_remove("CHECKPOINT_ENV_KEY")
            .env_remove("CHECKPOINT_RS_NOW_MS")
            .env_remove("CHECKPOINT_ALLOW_CRASH_POINTS")
            .env_remove("CHECKPOINT_CRASH_AT");
        command
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Out {
        let output = self.command(cwd, args).output().expect("spawn ckpt");
        Out {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// `ckpt init` in the project, then the first `ckpt save` with no flags.
    fn initialised_and_saved(tag: &str) -> World {
        let world = World::new(tag);
        let out = world.run(&world.proj(), &["init", "--project", "demo"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let out = world.run(&world.proj(), &["save"]);
        assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
        world
    }

    /// The heads document of the store that `cwd` finds.
    fn heads(&self, cwd: &Path) -> String {
        let out = self.run(cwd, &["heads", "--json"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        out.stdout
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(&self.base)
            .output();
        let _ = checkpoint_testdir::remove_tree(&self.base);
    }
}

#[path = "save_discovery/discovery.rs"]
mod discovery;
#[path = "save_discovery/home_guard.rs"]
mod home_guard;
#[path = "save_discovery/ownership.rs"]
mod ownership;
fn root_line(proj: &Path) -> String {
    format!("(root {})", proj.display())
}

fn mounts_available(test: &str) -> bool {
    let ok = Command::new("sudo")
        .args(["-n", "true"])
        .output()
        .is_ok_and(|out| out.status.success());
    if !ok {
        println!("SKIPPED (needs passwordless sudo): {test}");
        eprintln!("SKIPPED (needs passwordless sudo): {test}");
    }
    ok
}

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Run `script` as root in a private mount namespace; its output and the
/// last `RC=` line come back.
fn in_private_mounts(script: &str) -> (i32, String) {
    let output = Command::new("sudo")
        .args([
            "-n",
            "unshare",
            "--mount",
            "--propagation",
            "private",
            "/bin/sh",
            "-c",
            script,
        ])
        .output()
        .expect("spawn sudo unshare");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let rc = all
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("RC="))
        .unwrap_or_else(|| panic!("no RC= line:\n{all}"))
        .trim()
        .parse()
        .unwrap();
    (rc, all)
}

fn user_name() -> String {
    let out = Command::new("id").arg("-un").output().expect("id -un");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn ckpt_as_user(w: &World, cwd: &Path, args: &[&str]) -> String {
    let args: String = args.iter().map(|a| format!(" {}", sh_quote(a))).collect();
    format!(
        "cd {cwd} && {{ sudo -n -u {user} env HOME={home} {bin}{args} 2>&1; echo \"RC=$?\"; }}",
        cwd = sh_quote(cwd.to_str().unwrap()),
        user = sh_quote(&user_name()),
        home = sh_quote(w.home().to_str().unwrap()),
        bin = sh_quote(BIN),
    )
}

// ------------------- H68: a store in $HOME is not the store of a directory under it

/// A store in `$HOME`, saved from there, and an un-inited `~/code/newproj`.
fn home_store(tag: &str) -> (World, PathBuf) {
    let w = World::new(tag);
    assert_eq!(w.run(&w.home(), &["init", "--project", "home"]).code, 0);
    let out = w.run(&w.home(), &["save"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let newproj = w.home().join("code/newproj");
    fs::create_dir_all(&newproj).unwrap();
    fs::write(
        newproj.join("n.txt"),
        "new
",
    )
    .unwrap();
    (w, newproj)
}

// ------------- H68: the home store is refused however home is (or is not) found

/// Run with `HOME` set, empty or unset, and a stand-in for the account
/// database (`CHECKPOINT_RS_PASSWD_FILE`) naming `account_home` for this user
/// (or nobody, when `None`).
fn run_as(
    w: &World,
    cwd: &Path,
    args: &[&str],
    home_env: Option<&str>,
    account_home: Option<&Path>,
) -> Out {
    let uid = String::from_utf8_lossy(&Command::new("id").arg("-u").output().unwrap().stdout)
        .trim()
        .to_string();
    let passwd = w.base.join("passwd");
    let line = match account_home {
        Some(home) => format!("someone:x:{uid}:{uid}::{}:/bin/sh\n", home.display()),
        None => "nobody:x:65534:65534::/nonexistent:/bin/false\n".to_string(),
    };
    fs::write(&passwd, line).unwrap();
    let mut command = Command::new(BIN);
    command
        .current_dir(cwd)
        .args(args)
        .env("PWD", cwd)
        .env("CHECKPOINT_RS_PASSWD_FILE", &passwd)
        .env("CHECKPOINT_ALLOW_TEST_HOOKS", "1")
        .env_remove("CHECKPOINT_ENV_KEY")
        .env_remove("CHECKPOINT_RS_NOW_MS")
        .env_remove("USERPROFILE");
    match home_env {
        Some(value) => command.env("HOME", value),
        None => command.env_remove("HOME"),
    };
    let output = command.output().expect("spawn ckpt");
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}
