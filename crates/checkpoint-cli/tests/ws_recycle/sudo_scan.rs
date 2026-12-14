//! A recycle that cannot inspect some of the user's processes (issue #104):
//! the fallback says the warm build was lost, names the processes and what
//! to run, and `CKPT_SUDO_SCAN=1` is the standing opt-in to `--sudo-scan`.
//! None of these runs sudo: the helper is pointed at a path that does not
//! exist, so even the opted-in scan stops at the helper check.

use super::*;

/// A process of the user that marks itself not dumpable, so the holder
/// scan cannot read its `/proc` links without privilege (as `ssh-agent`
/// and `systemd --user` do). Killed on drop.
struct Undumpable(std::process::Child);

impl Undumpable {
    fn start(w: &World) -> Self {
        let ready = w.base.join("undumpable.ready");
        let child = std::process::Command::new("python3")
            .arg("-I")
            .arg("-c")
            .arg(concat!(
                "import ctypes,sys,time\n",
                "assert ctypes.CDLL(None).prctl(4,0,0,0,0)==0\n", // PR_SET_DUMPABLE 0
                "open(sys.argv[1],'w').close()\n",
                "time.sleep(120)\n",
            ))
            .arg(&ready)
            .current_dir(&w.base)
            .spawn()
            .unwrap();
        let running = Undumpable(child);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(std::time::Instant::now() < deadline, "never became ready");
            std::thread::sleep(Duration::from_millis(10));
        }
        running
    }

    fn pid(&self) -> i64 {
        i64::from(self.0.id())
    }
}

impl Drop for Undumpable {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn no_helper(w: &World) -> (&'static str, String) {
    (
        "CKPT_HOLDER_SCAN",
        w.base
            .join("no-helper/ckpt-holder-scan")
            .to_string_lossy()
            .into_owned(),
    )
}

fn strings(doc: &checkpoint_format::JsonValue, path: &[&str]) -> Vec<String> {
    get(doc, path)
        .as_array()
        .unwrap_or_else(|| panic!("{path:?} is not an array"))
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn an_uninspectable_process_names_the_lost_warm_build_and_what_to_run() {
    let (w, c1, c2) = world("recycle-uninspectable");
    agent_day(&w, "agent-1", &c1);
    let agent = Undumpable::start(&w);
    let env = [no_helper(&w)];

    // A look: nothing is made, so the same command with --sudo-scan is next.
    let args = [
        "ws",
        "new",
        "agent-2",
        "--recycle",
        "--rev",
        &c2,
        "--dry-run",
        "--json",
    ];
    let out = w.ckpt_within(&env, &args, LIMIT);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(get(&doc, &["recycle", "fallback"]).as_bool(), Some(true));
    assert_eq!(
        get(&doc, &["recycle", "warm_build_lost"]).as_bool(),
        Some(true)
    );
    let row = &get(&doc, &["recycle", "considered"]).as_array().unwrap()[0];
    assert_eq!(text(row, &["name"]), "agent-1");
    assert_eq!(text(row, &["code"]), "ws/cannot-tell");
    assert!(
        text(row, &["reason"]).contains("cannot be inspected without privilege"),
        "{}",
        text(row, &["reason"])
    );
    let listed = get(row, &["uninspectable"])
        .as_array()
        .unwrap()
        .iter()
        .find(|p| get(p, &["pid"]).as_int() == Some(agent.pid()))
        .expect("the undumpable process is named");
    assert_eq!(text(listed, &["command"]), "python3");
    let reason = text(&doc, &["recycle", "reason"]);
    assert!(reason.contains("agent-1"), "{reason}");
    assert!(reason.contains("ckpt ws setup-holder-scan"), "{reason}");
    assert!(reason.contains("CKPT_SUDO_SCAN=1"), "{reason}");
    let mut again = vec!["ckpt".to_string()];
    again.extend(args.iter().map(|a| a.to_string()));
    again.push("--sudo-scan".to_string());
    assert_eq!(
        strings(&doc, &["recycle", "next"]),
        ["ckpt ws setup-holder-scan".to_string(), again.join(" ")]
    );

    // --no-fallback refuses, with the same advice in its details.
    let out = w.ckpt_within(
        &env,
        &[
            "ws",
            "new",
            "agent-2",
            "--recycle",
            "--no-fallback",
            "--json",
        ],
        LIMIT,
    );
    assert_eq!(out.code, 1, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    assert_eq!(text(&doc, &["code"]), "ws/recycle-none");
    assert_eq!(
        strings(&doc, &["details", "next"])
            .last()
            .map(String::as_str),
        Some("ckpt ws new agent-2 --recycle --no-fallback --json --sudo-scan")
    );

    // The real run makes a fresh workspace and says, in text, what was lost.
    let out = w.ckpt_within(&env, &["ws", "new", "agent-2", "--recycle"], LIMIT);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("NOT recycled"), "{}", out.stdout);
    assert!(out.stdout.contains("warm build"), "{}", out.stdout);
    assert!(
        out.stdout.contains("run: ckpt ws setup-holder-scan\n"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .contains("run: ckpt ws new <next-name> --recycle --sudo-scan"),
        "{}",
        out.stdout
    );
    assert_eq!(text(&record_by_name(&w, "agent-1"), &["state"]), "ready");
    drop(agent);
}

#[test]
fn ckpt_sudo_scan_is_an_opt_in_read_only_by_the_verbs_that_scan() {
    let (w, c1, c2) = world("recycle-sudo-scan-env");
    agent_day(&w, "agent-1", &c1);
    let _agent = Undumpable::start(&w);
    let look = [
        "ws",
        "new",
        "agent-2",
        "--recycle",
        "--rev",
        &c2,
        "--dry-run",
        "--json",
    ];

    // Opted in: the scan goes to the helper (which is missing here, so it
    // stops before sudo) instead of naming --sudo-scan as the next step.
    let env = [no_helper(&w), ("CKPT_SUDO_SCAN", "1".to_string())];
    let out = w.ckpt_within(&env, &look, LIMIT);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    let doc = out.json();
    let row = &get(&doc, &["recycle", "considered"]).as_array().unwrap()[0];
    assert_eq!(text(row, &["code"]), "ws/cannot-tell");
    assert!(
        text(row, &["reason"]).contains("--sudo-scan failed"),
        "{}",
        text(row, &["reason"])
    );
    assert!(strings(&doc, &["recycle", "next"]).is_empty());

    // 0 is off, like unset.
    let env = [no_helper(&w), ("CKPT_SUDO_SCAN", "0".to_string())];
    let doc = w.ckpt_within(&env, &look, LIMIT).json();
    let row = &get(&doc, &["recycle", "considered"]).as_array().unwrap()[0];
    assert!(!text(row, &["reason"]).contains("--sudo-scan failed"));
    assert!(!strings(&doc, &["recycle", "next"]).is_empty());

    // Anything else is refused by a recycle, and ignored by a plain ws new.
    let env = [no_helper(&w), ("CKPT_SUDO_SCAN", "yes".to_string())];
    let out = w.ckpt_within(&env, &look, LIMIT);
    assert_eq!(out.code, 2, "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("CKPT_SUDO_SCAN"), "{}", out.stdout);
    let out = w.ckpt_within(&env, &["ws", "new", "plain", "--dry-run"], LIMIT);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
}
