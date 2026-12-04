//! Two real processes, one dead owner's lock, and the takeover window.
//!
//! A stale lock (its owner's pid is dead) is taken over by removing
//! `lock.json` and linking a fresh one. The removal re-checks, by inode, that
//! the name still denotes the file that was judged stale, and then renames it
//! away. If the check and the rename are two steps with nothing between them
//! and the rest of the world, a waiter that judged the same dead lock can be
//! descheduled between them, wake up after another waiter has already
//! installed its FRESH lock, and rename THAT away: two processes then hold
//! "the" lock at once, and a save and a collection overlap.
//!
//! The interleaving is forced, not timed. Process B is armed to stop at both
//! windows of the removal (`fs:removal-identity-checked-before-rename`, then
//! `fs:removal-renamed-before-verify`; list mode of the pause protocol), C and
//! D are plain acquirers, and every acquirer logs HELD / RELEASED to one file.
//! The law: at no point are two HELD without a RELEASED between them.
//!
//! On a correct lock C and D simply wait for B (the takeover is serialised),
//! so the harness only bounds how long it waits for an event that may
//! legitimately never come before it moves on.
//!
//! harness = false: this binary is also the holder child.

#![forbid(unsafe_code)]

#[cfg(unix)]
mod imp {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use checkpoint_store::StoreLock;

    const P1: &str = "fs:removal-identity-checked-before-rename";
    const P2: &str = "fs:removal-renamed-before-verify";

    fn log_line(log: &Path, line: &str) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }

    /// The child: acquire (waiting), log, hold until told, log, release.
    fn holder(root: &Path, name: &str, log: &Path, release: &Path) {
        let mut lock = StoreLock::new(root).expect("construct");
        match lock.acquire_waiting("takeover-probe", Some(Duration::from_secs(40))) {
            Ok(()) => {
                log_line(log, &format!("HELD {name}"));
                let deadline = Instant::now() + Duration::from_secs(60);
                while !release.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                log_line(log, &format!("RELEASED {name}"));
                let _ = lock.release();
            }
            Err(error) => log_line(log, &format!("ERR {name} {}", error.code)),
        }
    }

    struct Run {
        dir: PathBuf,
        root: PathBuf,
        log: PathBuf,
    }

    impl Run {
        fn new() -> Run {
            let dir =
                std::env::temp_dir().join(format!("ckpt-lock-takeover-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let root = dir.join("store");
            std::fs::create_dir_all(&root).unwrap();
            let log = dir.join("log");
            std::fs::write(&log, "").unwrap();
            Run { dir, root, log }
        }

        fn spawn(&self, name: &str, armed: bool) -> Child {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .arg("--holder")
                .arg(&self.root)
                .arg(name)
                .arg(&self.log)
                .arg(self.dir.join(format!("release-{name}")))
                .stdout(Stdio::null())
                .stderr(Stdio::inherit());
            if armed {
                command
                    .env("CHECKPOINT_ALLOW_PAUSE_POINTS", "1")
                    .env("CHECKPOINT_PAUSE_AT", format!("{P1},{P2}"))
                    .env("CHECKPOINT_PAUSE_SIGNAL", self.dir.join("sig"))
                    .env("CHECKPOINT_PAUSE_RELEASE", self.dir.join("rel"));
            }
            command.spawn().expect("spawn holder")
        }

        fn lines(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log)
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn wait_for(&self, what: &str, limit: Duration, done: impl Fn(&Run) -> bool) -> bool {
            let deadline = Instant::now() + limit;
            while Instant::now() < deadline {
                if done(self) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            eprintln!("(no {what} within {limit:?})");
            false
        }

        fn engaged(&self, point: &str) -> PathBuf {
            self.dir.join(format!("sig.{point}"))
        }

        fn release_point(&self, point: &str) {
            std::fs::write(self.dir.join(format!("rel.{point}")), "go").unwrap();
        }

        fn held(&self, name: &str) -> bool {
            self.lines().contains(&format!("HELD {name}"))
        }
    }

    /// Two HELD with no RELEASED between them is the failure.
    fn overlap(lines: &[String]) -> Option<String> {
        let mut holders: Vec<&str> = Vec::new();
        for line in lines {
            let mut parts = line.split_whitespace();
            match (parts.next(), parts.next()) {
                (Some("HELD"), Some(name)) => {
                    holders.push(name);
                    if holders.len() > 1 {
                        return Some(format!("{holders:?} hold the lock at once"));
                    }
                }
                (Some("RELEASED"), Some(name)) => holders.retain(|h| *h != name),
                _ => {}
            }
        }
        None
    }

    fn dead_pid() -> u32 {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    /// The hostname the lock code stamps: the kernel's on Linux, `uname`'s
    /// node name elsewhere.
    #[cfg(target_os = "linux")]
    fn hostname() -> String {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .unwrap()
            .trim()
            .to_string()
    }

    #[cfg(not(target_os = "linux"))]
    fn hostname() -> String {
        checkpoint_fs::process::host_node_name().expect("uname gives a node name")
    }

    fn takeover_never_makes_two_holders() -> Result<(), String> {
        let run = Run::new();
        // A lock whose owner is dead: every waiter will judge it stale.
        std::fs::write(
            run.root.join("lock.json"),
            format!(
                "{{\"command\":\"gone\",\"host\":\"{}\",\"pid\":{},\"started_at\":\"2026-10-21T00:00:00.000Z\"}}",
                hostname(),
                dead_pid()
            ),
        )
        .unwrap();

        // B judges it stale, passes the identity check, and stops before the rename.
        let mut b = run.spawn("b", true);
        if !run.wait_for("B at the identity check", Duration::from_secs(30), |r| {
            r.engaged(P1).exists()
        }) {
            let _ = b.kill();
            let _ = b.wait();
            return Err("B never reached the first window".into());
        }
        // C judges the same dead lock. Unprotected, it removes it and installs
        // its own fresh lock while B is stopped.
        let mut c = run.spawn("c", false);
        run.wait_for("C holding", Duration::from_secs(2), |r| r.held("c"));
        // B resumes: unprotected, it renames away whatever is at the name now.
        run.release_point(P1);
        run.wait_for("B at the verify window", Duration::from_secs(10), |r| {
            r.engaged(P2).exists()
        });
        // D arrives while the name is momentarily empty.
        let mut d = run.spawn("d", false);
        run.wait_for("D holding", Duration::from_secs(2), |r| r.held("d"));
        run.release_point(P2);
        std::thread::sleep(Duration::from_secs(1));
        let early = run.lines();

        // Let everyone finish: whoever is HELD is released in turn.
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut children = [("b", &mut b), ("c", &mut c), ("d", &mut d)];
        loop {
            for name in ["b", "c", "d"] {
                if run.held(name) {
                    std::fs::write(run.dir.join(format!("release-{name}")), "go").unwrap();
                }
            }
            let mut all_done = true;
            for (_, child) in children.iter_mut() {
                if child.try_wait().unwrap().is_none() {
                    all_done = false;
                }
            }
            if all_done || Instant::now() > deadline {
                for (_, child) in children.iter_mut() {
                    let _ = child.kill();
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let lines = run.lines();
        let _ = std::fs::remove_dir_all(&run.dir);
        if let Some(bad) = overlap(&early).or_else(|| overlap(&lines)) {
            return Err(format!("{bad}\nlog:\n{}", lines.join("\n")));
        }
        // Everyone that wanted the lock got it, one at a time.
        for name in ["c", "d"] {
            if !lines.contains(&format!("HELD {name}")) {
                return Err(format!(
                    "{name} never got the lock\nlog:\n{}",
                    lines.join("\n")
                ));
            }
        }
        Ok(())
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        if args.len() >= 6 && args[1] == "--holder" {
            holder(
                Path::new(&args[2]),
                &args[3],
                Path::new(&args[4]),
                Path::new(&args[5]),
            );
            return;
        }
        print!("a stale lock is never taken over by two processes at once: ");
        match takeover_never_makes_two_holders() {
            Ok(()) => println!("ok"),
            Err(reason) => {
                println!("FAILED\n  {reason}");
                std::process::exit(1);
            }
        }
    }
}

/// The proof needs flock (Unix); on other platforms this binary is empty.
fn main() {
    #[cfg(unix)]
    imp::main();
}
