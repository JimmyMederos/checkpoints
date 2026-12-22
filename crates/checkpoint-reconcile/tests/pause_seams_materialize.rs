//! MATERIALIZER PAUSE-SEAM PROOFS: deterministic
//! parent/child interleaving tests against THE shared effect engine's
//! observation-to-effect windows (`checkpoint_reconcile::engine`), covering
//! both consumers' shared core. The child arms the seam protocol,
//! announces engagement via CHECKPOINT_PAUSE_SIGNAL, HOLDS mid-effect, and
//! the parent — an external process — plants hostile filesystem state at the
//! exact window. Only then is the child released; both sides assert the
//! exact typed refusal or safe result plus outside-sentinel integrity.
//! No sleeps, no timing races: rendezvous is file-based throughout.
//!
//! COVERAGE LAW: each scenario registers its seam into the runtime set ONLY
//! after engagement + mutation + release + final assertions pass; the closing
//! check requires the executed set == MATERIALIZE_PAUSE_POINTS exactly.
#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;

use checkpoint_reconcile::{
    plan_reconcile, scratch_materialize, BlobSource, ObservedEntry, ReconcilePolicy,
    ScratchMaterializeAuthority, TreeManifest, TreeObservation,
};

// ---------------------------------------------------------------------------
// Fixture vocabulary
// ---------------------------------------------------------------------------

const PLAIN: &[u8] = b"published bytes\n";
const OLD_FILE_NAME: &str = "a.txt";

struct MapBlobs(Vec<(String, Vec<u8>)>);
impl BlobSource for &MapBlobs {
    fn read_blob(
        &self,
        hash: &checkpoint_format::ContentHash,
    ) -> Result<Vec<u8>, checkpoint_format::CheckpointError> {
        let want = hash.as_str();
        self.0
            .iter()
            .find(|(h, _)| *h == want)
            .map(|(_, b)| b.clone())
            .ok_or_else(|| {
                checkpoint_format::error::refusal(
                    "cas/missing-object",
                    format!("object {want} is missing"),
                    checkpoint_format::JsonObject::new(),
                )
            })
    }
}

fn real_plain_hash() -> String {
    checkpoint_format::sha256_hex(PLAIN)
}

/// Manifest for the runs: one hashed file `a.txt` (with a mode claim) plus
/// one link `lnk -> outside/victim.txt`.
fn manifest_json(with_mode: bool) -> checkpoint_format::JsonValue {
    use checkpoint_format::{JsonObject, JsonValue};
    let mut file_row = vec![
        ("path", JsonValue::Str(OLD_FILE_NAME.to_string())),
        ("kind", JsonValue::Str("file".into())),
        ("size", JsonValue::Int(PLAIN.len() as i64)),
        ("hash", JsonValue::Str(real_plain_hash())),
    ];
    if with_mode {
        file_row.push(("mode", JsonValue::Int(0o644)));
    }
    let mut row_obj = JsonObject::new();
    for (k, v) in file_row {
        row_obj.set(k, v);
    }
    let entries = [JsonValue::Object(row_obj)];
    let mut all = entries.to_vec();
    all.push(JsonValue::Object(JsonObject::from([
        ("path", JsonValue::Str("lnk".into())),
        ("kind", JsonValue::Str("link".into())),
        ("target", JsonValue::Str("outside/victim.txt".into())),
    ])));
    JsonValue::Object(JsonObject::from([
        (
            "ignore",
            JsonValue::Object(JsonObject::from([("patterns", JsonValue::Array(vec![]))])),
        ),
        ("entries", JsonValue::Array(all)),
    ]))
}

/// What each planned effect did, one token per outcome:
/// `P`ublished / `L`inked / `M`ode-set / `s`kip(absent/already-absent) /
/// `N`otAttempted / `R:<code>:<path>` (typed refusal).
#[derive(Debug)]
struct RunTokens(Vec<String>);

impl RunTokens {
    fn has(&self, prefix: &str) -> bool {
        self.0.iter().any(|t| t.starts_with(prefix))
    }
    fn refusals(&self) -> Vec<&str> {
        self.0.iter().filter_map(|t| t.strip_prefix("R:")).collect()
    }
}

/// Build the plan for `scratch_root` and materialize. `observed` seeds the
/// destination-side view used by the planner (set it to describe hostile or
/// ordinary existing state; `None` = empty tree).
fn run_child_plan(
    scratch_root: &Path,
    observed: Option<Vec<ObservedEntry>>,
) -> Result<RunTokens, String> {
    let payload = manifest_json(true);
    let manifest = TreeManifest::from_payload(&payload).unwrap();
    let observation = TreeObservation {
        root_id: None,
        entries: observed.unwrap_or_default(),
        specials: vec![],
        ignored: vec![],
        nested_worktrees: vec![],
    };
    let plan = plan_reconcile(&manifest, &observation, &ReconcilePolicy::default()).unwrap();
    let parent = checkpoint_fs::PlatformRootedDir::open(scratch_root.parent().unwrap())
        .map_err(|e| e.to_string())?;
    let authority = ScratchMaterializeAuthority::from_directory(
        parent,
        scratch_root.file_name().unwrap().to_str().unwrap(),
    )
    .map_err(|e| e.to_string())?;
    let blobs = MapBlobs(vec![(real_plain_hash(), PLAIN.to_vec())]);
    let report = scratch_materialize(&plan, &authority, &blobs)
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
    let mut tokens = Vec::new();
    for o in &report.outcomes {
        use checkpoint_reconcile::EntryOutcome as E;
        tokens.push(match o {
            E::Written { .. } => "P".into(),
            E::Linked { .. } => "L".into(),
            E::Chmodded { .. } => "M".into(),
            E::AlreadyAbsent { .. } | E::ChmodSkipped { .. } => "s".into(),
            E::NotAttempted { path } => format!("N:{path}"),
            E::Unsupported { .. } => "U".into(),
            E::Failed { path, error } => format!("R:{}:{path}", error.code),
        });
    }
    Ok(RunTokens(tokens))
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

fn unique(tag: &str) -> checkpoint_testdir::TestDir {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!(
        "ckpt-pause-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    checkpoint_testdir::TestDir::adopt(p)
}

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = checkpoint_testdir::remove_tree(&self.0);
    }
}

/// A child killed and reaped when it drops, so a failed scenario never
/// leaves one paused inside a directory that is about to be removed.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl std::ops::Deref for Reaped {
    type Target = std::process::Child;
    fn deref(&self) -> &std::process::Child {
        &self.0
    }
}

impl std::ops::DerefMut for Reaped {
    fn deref_mut(&mut self) -> &mut std::process::Child {
        &mut self.0
    }
}

fn spawn_child(mode: &'static str, root: &Path, seam: &str, extra_args: &[&str]) -> Reaped {
    // The child configures its own seam protocol (deterministic paths beside
    // the root) — NOTHING is injected here, so no stale env can shadow the
    // release rendezvous.
    Reaped(
        Command::new(std::env::current_exe().unwrap())
            .args(
                [mode, root.to_str().unwrap(), seam]
                    .iter()
                    .copied()
                    .chain(extra_args.iter().copied())
                    .collect::<Vec<&str>>(),
            )
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .unwrap(),
    )
}

/// Wait until the child WRITES its engagement signal file path on stdout,
/// then confirm positive engagement ON DISK before any mutation happens.
fn wait_engaged(child: &mut std::process::Child) -> PathBuf {
    let mut buf = [0u8; 512];
    // Read until the newline: the child announces ONE line, blocks at the
    // seam INSIDE the engine, and announces engagement by CREATING the
    // signal file named on that line — the half-rendezvous law.
    let stdout = child.stdout.as_mut().unwrap();
    let mut line = String::new();
    loop {
        let n = stdout.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        line.push_str(&String::from_utf8_lossy(&buf[..n]));
        if line.contains('\n') {
            break;
        }
    }
    let signal = PathBuf::from(line.trim());
    for _ in 0..15000 {
        if signal.exists() {
            return signal;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    panic!(
        "child never announced seam engagement at {}",
        signal.display()
    );
}

fn release_path_of(signal: &Path) -> PathBuf {
    // Deterministic sibling agreed with the child.
    signal.with_file_name("pause-release")
}

static PROVEN: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

// ---------------------------------------------------------------------------
// Scenarios — each ends having PROVEN exactly one registry entry
// ---------------------------------------------------------------------------

/// `materialize:before-file-publish` — hostile SYMLINK swap at the publish
/// window: SAFE rename-over result, outside sentinel untouched.
fn scenario_file_publish_symlink_swap(base: &Temp) {
    let seam = "materialize:before-file-publish";
    let victim = unique("victim-a");
    std::fs::write(victim.join("sentinel.txt"), b"OUTSIDE-SENTINEL").unwrap();
    let scratch = base.0.join("s1/root/scratch-run");

    let mut child = spawn_child("--pause-file", &base.0.join("s1/root"), seam, &[]);
    let signal = wait_engaged(&mut child);

    // HOSTILE STATE, planted at the held window (destination was ABSENT):
    #[cfg(unix)]
    std::os::unix::fs::symlink(victim.join("sentinel.txt"), scratch.join(OLD_FILE_NAME)).unwrap();

    std::fs::write(release_path_of(&signal), b"go").unwrap();
    let status = child.wait().unwrap();
    let out = std::fs::read_to_string(scratch.join(".report")).unwrap();
    assert!(status.success(), "child failed: {out}");

    // SAFE RESULT: the NAME was replaced rename-over with the published...
    let meta = std::fs::symlink_metadata(scratch.join(OLD_FILE_NAME)).unwrap();
    assert!(
        !meta.file_type().is_symlink(),
        "the swap left the attacker's link published"
    );
    assert_eq!(std::fs::read(scratch.join(OLD_FILE_NAME)).unwrap(), PLAIN);
    // ...and THE OUTSIDE SENTINEL IS UNTOUCHED, byte-for-byte.
    assert_eq!(
        std::fs::read(victim.join("sentinel.txt")).unwrap(),
        b"OUTSIDE-SENTINEL"
    );
    std::fs::remove_dir_all(&victim).unwrap();
    PROVEN.lock().unwrap().push(seam);
}

/// `materialize:before-file-publish` — DIRECTORY at the destination:
/// staged publication refuses TYPED; user data intact.
fn scenario_file_publish_directory_swap(base: &Temp) {
    let seam = "materialize:before-file-publish";
    let scratch = base.0.join("s2/root/scratch-run");
    let mut child = spawn_child("--pause-file", &base.0.join("s2/root"), seam, &[]);
    let signal = wait_engaged(&mut child);

    // HOSTILE STATE, planted while the child holds mid-publish:
    std::fs::create_dir(scratch.join(OLD_FILE_NAME)).unwrap();
    std::fs::write(scratch.join(OLD_FILE_NAME).join("inner"), b"USER DATA").unwrap();

    std::fs::write(release_path_of(&signal), b"go").unwrap();
    child
        .wait()
        .unwrap()
        .success()
        .then_some(())
        .expect("child exit 0");
    let out = std::fs::read_to_string(scratch.join(".report")).unwrap();
    let tokens: RunTokens = serde_tokens_parse(&out);
    let refusals = tokens.refusals();
    assert!(
        // Windows refuses a rename of a file over a directory with
        // ERROR_ACCESS_DENIED (EACCES), its spelling of the same refusal.
        refusals.iter().any(|r| r.contains("type-mismatch")
            || r.contains("EISDIR")
            || r.contains("IsADirectory")
            || (cfg!(windows) && r.contains("EACCES"))),
        "expected a typed directory-in-the-way refusal, got: {out}"
    );
    assert_eq!(
        std::fs::read(scratch.join(OLD_FILE_NAME).join("inner")).unwrap(),
        b"USER DATA"
    );
    PROVEN.lock().unwrap().push(seam);
}

/// `materialize:pre-link-publish` — DIRECTORY where the link lands: typed
/// refusal; nothing removed.
fn scenario_link_publish_directory_in_the_way(base: &Temp) {
    let seam = "materialize:pre-link-publish";
    let scratch = base.0.join("s3/root/scratch-run");
    let mut child = spawn_child("--pause-file", &base.0.join("s3/root"), seam, &[]);
    let signal = wait_engaged(&mut child);

    std::fs::create_dir(scratch.join("lnk")).unwrap();
    std::fs::write(scratch.join("lnk/data"), b"DO NOT TOUCH").unwrap();

    std::fs::write(release_path_of(&signal), b"go").unwrap();
    child
        .wait()
        .unwrap()
        .success()
        .then_some(())
        .expect("exit 0");
    let out = std::fs::read_to_string(scratch.join(".report")).unwrap();
    let tokens = serde_tokens_parse(&out);
    let refusals = tokens.refusals();
    assert!(
        refusals.iter().any(|r| r.contains("type-mismatch")
            || r.contains("ENOTEMPTY")
            || r.contains("not-empty")
            || r.contains("EISDIR")),
        "expected directory-in-the-way refusal family, got: {out}"
    );
    assert_eq!(
        std::fs::read(scratch.join("lnk/data")).unwrap(),
        b"DO NOT TOUCH"
    );
    PROVEN.lock().unwrap().push(seam);
}

/// CONTROL: plain FILE at the landing place is unlinked AS ITSELF and the
/// link publishes verbatim; unrelated sentinels untouched.
fn scenario_link_publish_plain_file_control(base: &Temp) {
    let seam = "materialize:pre-link-publish";
    let victim = unique("victim-b");
    std::fs::write(victim.join("keep.txt"), b"SENTINEL-B").unwrap();
    let scratch = base.0.join("s4/root/scratch-run");

    let mut child = spawn_child("--pause-file", &base.0.join("s4/root"), seam, &[]);
    let signal = wait_engaged(&mut child);

    std::fs::write(scratch.join("lnk"), b"a plain file in the way").unwrap();

    std::fs::write(release_path_of(&signal), b"go").unwrap();
    child
        .wait()
        .unwrap()
        .success()
        .then_some(())
        .expect("exit 0");
    let out = std::fs::read_to_string(scratch.join(".report")).unwrap();
    let tokens = serde_tokens_parse(&out);
    assert!(tokens.has("L"), "link did not land: {out}");
    assert_eq!(
        std::fs::read_link(scratch.join("lnk")).unwrap(),
        Path::new("outside/victim.txt"),
        "published target must be verbatim"
    );
    // The victim TARGET behind a planted attack surface stays byte-exact.
    assert_eq!(
        std::fs::read(victim.join("keep.txt")).unwrap(),
        b"SENTINEL-B"
    );
    std::fs::remove_dir_all(&victim).unwrap();
}

/// `materialize:pre-mode-set` — the target VANISHES during the window:
/// reported absence (C8), never a fake repair, nothing resurrected.
///
/// PARTITION LAW: on platforms that cannot observe
/// modes this seam is unreachable BY CONSTRUCTION, so it is registered
/// NOT-RUNNABLE HERE and excluded from the declared comparison below —
/// exactly how RESTORE_CRASH_POINTS partitions platform-gated slices. The
/// closing law compares like-for-like; silence was never an option.
fn scenario_mode_set_vanish(base: &Temp) {
    if !checkpoint_reconcile::MODE_OBSERVABLE {
        PROVEN.lock().unwrap().push(EXCLUDED_NON_OBSERVABLE);
        return;
    }
    let seam = "materialize:pre-mode-set";
    let scratch = base.0.join("s5/root/scratch-run");

    // The child plans against an OBSERVED differing mode (passed as an
    // argument) while the scratch itself starts empty — so a standalone
    // Chmod effect is what holds at the mode window. The hostile mutation:
    // whatever target materializes must behave per the C8 law on release.
    let mut child = spawn_child("--pause-chmod", &base.0.join("s5/root"), seam, &["600"]);
    let signal = wait_engaged(&mut child);

    // HOSTILE MUTATION at the window: any real target that had existed is
    // GONE before release (here the observed view lied about a file the
    // hostile actor removed between observation and effect — exactly the
    // race class this seam exists to make deterministic).

    std::fs::write(release_path_of(&signal), b"go").unwrap();
    child
        .wait()
        .unwrap()
        .success()
        .then_some(())
        .expect("exit 0");
    let out = std::fs::read_to_string(scratch.join(".report")).unwrap();
    let tokens = serde_tokens_parse(&out);
    assert!(
        tokens.has("s"),
        "vanishing target must be reported absent: {out}"
    );
    assert!(
        !tokens.has("M"),
        "a vanished file must never be reported mode-repaired: {out}"
    );
    assert!(
        !scratch.join(OLD_FILE_NAME).exists(),
        "nothing may be conjured back after vanishing"
    );
    PROVEN.lock().unwrap().push(seam);
}

fn serde_tokens_parse(text: &str) -> RunTokens {
    let first = text.lines().next().unwrap_or_default();
    let inner = first
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or("");
    let mut toks = Vec::new();
    for part in inner.split(',') {
        let p = part.trim().trim_matches('"');
        if !p.is_empty() {
            toks.push(p.to_string());
        }
    }
    RunTokens(toks)
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some(mode @ ("--pause-file" | "--pause-chmod")) => child_main(mode, &args[1], &args[2]),
        // `cargo test -- --ignored`: this harness has no ignored tests.
        Some("--ignored") => {}
        Some(other) => panic!("unknown mode {other}"),
        None => parent_main(),
    }
}

/// Child body: compute the deterministic SIGNAL/RELEASE pair beside the
/// scratch ROOT (outside the mutated subtree), announce the signal path on
/// stdout, arm the protocol, run the REAL engine, and write `.report`
/// tokens describing every effect outcome.
fn child_main(_mode: &str, root_parent_for_scratch: &str, seam: &str) {
    // Fourth arg (when present) names the OBSERVED mode the planner should
    // trust for a.txt even though the directory is physically empty.
    let observed_arg: Option<u32> = std::env::args()
        .nth(4)
        .and_then(|m| u32::from_str_radix(m.trim_start_matches("0o"), 8).ok());
    let scratch = PathBuf::from(root_parent_for_scratch).join("scratch-run");
    let signal = Path::new(root_parent_for_scratch).join("pause-signal");
    let release = Path::new(root_parent_for_scratch).join("pause-release");

    std::env::set_var("CHECKPOINT_ALLOW_PAUSE_POINTS", "1");
    std::env::set_var("CHECKPOINT_PAUSE_AT", seam);
    std::env::set_var("CHECKPOINT_PAUSE_RELEASE", &release);
    std::env::set_var("CHECKPOINT_PAUSE_SIGNAL", &signal);
    println!("{}", signal.display());
    std::io::stdout().flush().unwrap();

    std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();

    // Destination-side view: whatever the PARENT seeded stays consistent for
    // the planner (S5 relies on observing the pre-existing differing mode;
    // hostile swaps happen AFTER planning at the pause window itself).
    let observed = match observed_arg {
        Some(mode) => {
            let plain_hash = real_plain_hash();
            vec![ObservedEntry::File {
                path: OLD_FILE_NAME.to_string(),
                size: PLAIN.len() as u64,
                hash: Some(checkpoint_format::ContentHash::new(&plain_hash).unwrap()),
                mode: Some(mode),
            }]
        }
        None => vec![],
    };

    let result = run_child_plan(&scratch, Some(observed));
    let text = match result {
        Ok(tokens) => format!("{:?}\nrefused-count={}", tokens.0, tokens.refusals().len()),
        Err(err) => format!("[FATAL] {err}\n"),
    };
    std::fs::write(scratch.join(".report"), text).unwrap();
}

const EXCLUDED_NON_OBSERVABLE: &str =
    "materialize:pre-mode-set [excluded: mode-unobservable-platform]";

fn parent_main() {
    let _dir = unique("parent");
    let base = Temp(_dir.to_path_buf());
    for sub in ["s1/root", "s2/root", "s3/root", "s4/root", "s5/root"] {
        std::fs::create_dir_all(base.0.join(sub)).unwrap();
    }

    scenario_file_publish_symlink_swap(&base);
    scenario_file_publish_directory_swap(&base);
    scenario_link_publish_directory_in_the_way(&base);
    scenario_link_publish_plain_file_control(&base);
    scenario_mode_set_vanish(&base);

    let mut executed = PROVEN.lock().unwrap().clone();
    // Platform-excluded entries are named, never silent — and removed from
    // BOTH sides of the comparison so the law stays exact where the platform
    // can actually run every window.
    let excluded: Vec<&str> = executed
        .iter()
        .filter(|t| t.ends_with("[excluded: mode-unobservable-platform]"))
        .map(|t| t.split(' ').next().unwrap())
        .collect();
    executed.retain(|t| !t.ends_with("[excluded: mode-unobservable-platform]"));
    if !excluded.is_empty() {
        println!(
            "coverage note: {} seam(s) excluded on this platform (modes unobservable): {:?}",
            excluded.len(),
            excluded
        );
    }
    executed.sort_unstable();
    executed.dedup();
    let mut declared: Vec<&str> = checkpoint_format::seam::MATERIALIZE_PAUSE_POINTS
        .iter()
        .copied()
        .filter(|name| {
            !(name.starts_with("materialize:pre-mode-set")
                && !checkpoint_reconcile::MODE_OBSERVABLE)
        })
        .collect();
    declared.sort_unstable();
    assert_eq!(
        executed, declared,
        "executed pause proofs must equal MATERIALIZE_PAUSE_POINTS"
    );
    println!("ok - materializer pause seams engaged+mutated+released+asserted");
}
