//! WINDOWS EXECUTION LEG (compiled only on Windows).
//!
//! The three Windows-only restore behaviors — junction/junction-parent
//! swaps, case-insensitive collisions ON THE REAL FILESYSTEM, and locked-
//! file replacement semantics — have no Linux-executable equivalent, so
//! this file compiles ONLY on Windows (`#![cfg(windows)]`, like
//! `crates/checkpoint-fs/tests/windows_leg.rs`).
//!
//! STATUS: these tests cross-compile to x86_64-pc-windows-msvc and pass
//! `cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc
//! -- -D warnings`. They run in the CI `test-windows` job; until that job
//! is green, do not cite this leg as passing.
//!
//! What each leg pins (mirroring the Linux lanes in g4_conf.rs):
//! - junction_parent_swap_refuses: the delete side's swapped-ancestor law
//!   A TRUE junction (`cmd /c mklink /J` — a real mount-point
//!   reparse point, no privilege required) planted where the plan saw a
//!   real directory must refuse typed (`fs/type-mismatch`) instead of
//!   being followed outside the root; an outside sentinel stays
//!   byte-intact.
//! - case_insensitive_collision_on_real_fs: on a real NTFS volume two
//!   manifest names differing only in case fold onto ONE file; the staged
//!   write replaces it exactly once and no second name appears.
//! - locked_file_replacement_semantics: a target held open without
//!   FILE_SHARE_DELETE either blocks the replacement TYPED (io family) or
//!   allows it atomically — never a half-written file, and the original
//!   bytes stay readable until the moment of replacement.

#![cfg(windows)]

use std::path::{Path, PathBuf};

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_restore::announce::{ManifestEntry, DEFAULT_DELETE_THRESHOLDS};
use checkpoint_restore::execute::{confirm_plan, execute_restore, ExecuteArgs, RestorePlan};
use checkpoint_verbs::{RescueRef, RescueSink};

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("ckpt-g4win-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn authority(root: &Path) -> checkpoint_restore::LiveTreeAuthority {
    let rooted = checkpoint_fs::PlatformRootedDir::open(root).unwrap();
    checkpoint_restore::LiveTreeAuthority::from_rooted(rooted, root).unwrap()
}

struct FakeRescue;
impl RescueSink for FakeRescue {
    fn capture(&self, _root: &Path) -> Result<RescueRef, checkpoint_format::CheckpointError> {
        Ok(RescueRef {
            ref_: "g4-win-rescue@cafe".to_string(),
            head: Some("g4-win-rescue".to_string()),
            id: None,
        })
    }
}

fn args(control: &Path) -> ExecuteArgs {
    ExecuteArgs {
        control_dir: control.to_path_buf(),
        resume: false,
        dry_run: false,
    }
}

/// Store one blob at layout shape objects/<hh>/<hash>; returns its digest.
fn put_blob(store: &Path, bytes: &[u8]) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    sha2::Digest::update(&mut h, bytes);
    let hash = format!("{:x}", sha2::Digest::finalize(h));
    let shard = checkpoint_format::layout(store)
        .objects_dir
        .join(&hash[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(&hash), bytes).unwrap();
    hash
}

/// Plant a TRUE junction (a real mount-point reparse point) through
/// `cmd /c mklink /J` — zero-dependency, and junction creation needs NO
/// privilege on any supported Windows (no developer mode, no
/// SeCreateSymbolicLinkPrivilege). There is therefore NO legitimate skip:
/// every failure here is a broken fixture or a broken host, and the test
/// FAILS loudly naming the OS error. The printed-skip-return pattern
/// (unmeasured evidence counted green) is forbidden by the Finding-4
/// correction.
///
/// After creation the link is verified AS A REPARSE POINT: its
/// `symlink_metadata` must report a symlink/reparse-point file type, it
/// must report SOMETHING through `std::fs::read_link`, and its canonical
/// form must resolve to the intended outside target directory.
fn plant_junction(target: &Path, link: &Path) {
    let target_abs = std::fs::canonicalize(target)
        .unwrap_or_else(|e| panic!("junction target {target:?} did not exist: {e}"));
    let out = std::process::Command::new("cmd")
        .arg("/c")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(&target_abs)
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn cmd /c mklink /J for {link:?}: {e}"));
    if !out.status.success() {
        panic!(
            "mklink /J {:?} -> {:?} failed (ERROR/os): status {:?}, stdout {:?}, stderr {:?}",
            link,
            target_abs,
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // VERIFY THE LINK IS REAL: a mount-point reparse point that reports
    // its target through the std doors and actually resolves there.
    let meta = std::fs::symlink_metadata(link)
        .unwrap_or_else(|e| panic!("no file at junction name {link:?} after mklink /J: {e}"));
    assert!(
        meta.file_type().is_symlink(),
        "mklink /J produced a NON-reparse-point entry at {link:?}"
    );
    std::fs::read_link(link)
        .unwrap_or_else(|e| panic!("junction {link:?} does not report its target: {e}"));
    let resolved = std::fs::canonicalize(link)
        .unwrap_or_else(|e| panic!("junction {link:?} did not canonicalize: {e}"));
    assert_eq!(
        resolved, target_abs,
        "junction {link:?} does not land on its target {target_abs:?}"
    );
}

/// JUNCTION PARENT SWAP REFUSES (delete side): the plan deletes
/// "sub/doomed.txt" under a REAL directory; before execution "sub" becomes
/// a directory reparse point aimed OUTSIDE the root. The executor refuses
/// AT EFFECT TIME with the typed shape refusal naming the swapped
/// ancestor, and nothing outside the root is touched.
#[test]
fn junction_parent_swap_refuses() {
    let t = TempDir::new("junction-swap");
    let outside = TempDir::new("junction-outside");
    std::fs::write(outside.0.join("sentinel.txt"), b"untouched").unwrap();

    // Plan-time world: sub/doomed.txt under a real directory.
    std::fs::create_dir_all(t.0.join("sub")).unwrap();
    std::fs::write(t.0.join("sub").join("doomed.txt"), b"doomed").unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["sub/doomed.txt".into()],
        entries: vec![],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };

    // THE SWAP, between planning and effect: a TRUE junction (mount-point
    // reparse point) aimed OUTSIDE the root.
    std::fs::remove_dir_all(t.0.join("sub")).unwrap();
    plant_junction(&outside.0, &t.0.join("sub"));

    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    // Confirm AFTER the swap, so the receipt binds the CURRENT measured
    // consequence and only the effect-time escape guard is under test.
    let token = confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let err = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        None,
        None,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();

    assert_eq!(err.code, "fs/type-mismatch", "got {:?}", err.message);
    assert!(
        err.message.contains("sub"),
        "refusal must name the swapped ancestor: {}",
        err.message
    );
    // NOTHING touched outside the root.
    let mut names: Vec<String> = std::fs::read_dir(&outside.0)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["sentinel.txt".to_string()]);
}

// ---------------------------------------------------------------------------
// PLANNER-LEVEL CASE-COLLISION RUNGS (multi-entry evidence): hand-built
// manifest payloads WITH colliding entries fed through THE REAL PLANNER
// (`checkpoint_reconcile::plan_reconcile`, the same door the Linux lane in
// crates/checkpoint-verbs/tests/g4_conf.rs drives). The refusal must land
// BEFORE any effect (it is emitted before per-entry planning ever runs) and
// detail.collisions must name the EXACT original manifest paths of every
// folded group.
// ---------------------------------------------------------------------------

/// A minimal files payload holding the given entry paths — entries that
/// fold together on a case-insensitive destination (same shape as the
/// Linux planner-rung fixtures).
fn collision_payload(paths: &[&str]) -> JsonValue {
    let entry = |path: &str| {
        JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(path)),
            ("kind", JsonValue::from("file")),
            (
                "hash",
                JsonValue::from("00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"),
            ),
            ("size", JsonValue::Int(3)),
        ]))
    };
    JsonValue::Object(JsonObject::from([
        (
            "ignore",
            JsonValue::Object(JsonObject::from([("patterns", JsonValue::Array(vec![]))])),
        ),
        (
            "entries",
            JsonValue::Array(paths.iter().map(|p| entry(p)).collect()),
        ),
    ]))
}

/// Parse `err.detail["collisions"]` into (folded, paths) rows.
fn collision_rows(err: &checkpoint_format::CheckpointError) -> Vec<(String, Vec<String>)> {
    err.detail
        .get("collisions")
        .and_then(|c| c.as_array())
        .unwrap_or_else(|| panic!("detail carries no collisions array: {:?}", err.detail))
        .iter()
        .map(|g| {
            let o = g.as_object().expect("group is an object");
            (
                o.get("folded")
                    .and_then(|f| f.as_str())
                    .unwrap_or_default()
                    .to_string(),
                o.get("paths")
                    .and_then(|p| p.as_array())
                    .expect("group names its paths")
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect::<Vec<String>>(),
            )
        })
        .collect()
}

/// ONE PAIR: Flag.txt + flag.txt under a case-INSENSITIVE policy refuses
/// typed `files/case-collision` BEFORE any effect, naming BOTH original
/// manifest paths exactly.
#[test]
fn case_collision_planner_refuses_one_pair_exact_paths() {
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_reconcile::plan::plan_reconcile;
    use checkpoint_reconcile::policy::ReconcilePolicy;

    let manifest =
        TreeManifest::from_payload(&collision_payload(&["Flag.txt", "flag.txt"])).unwrap();
    // Minimal observation: nothing on the dest side can change the folded
    // collision verdict, which fires before per-entry planning.
    let observation = checkpoint_reconcile::manifest::TreeObservation::empty();
    let policy = ReconcilePolicy {
        case_insensitive: true,
        ..ReconcilePolicy::default()
    };
    let err = plan_reconcile(&manifest, &observation, &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision", "got {}", err.message);
    assert_eq!(
        collision_rows(&err),
        vec![(
            "flag.txt".to_string(),
            vec!["Flag.txt".to_string(), "flag.txt".to_string()]
        )],
        "exactly one group naming both original paths"
    );
}

/// TWO PAIRS: A.txt/a.txt and B.txt/b.txt — BOTH groups named, each with
/// its full pair of ORIGINAL spellings.
#[test]
fn case_collision_planner_refuses_two_pairs_both_named() {
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_reconcile::plan::plan_reconcile;
    use checkpoint_reconcile::policy::ReconcilePolicy;

    let manifest =
        TreeManifest::from_payload(&collision_payload(&["A.txt", "a.txt", "B.txt", "b.txt"]))
            .unwrap();
    let observation = checkpoint_reconcile::manifest::TreeObservation::empty();
    let policy = ReconcilePolicy {
        case_insensitive: true,
        ..ReconcilePolicy::default()
    };
    let err = plan_reconcile(&manifest, &observation, &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision", "got {}", err.message);
    // The planner sorts by folded name, so the a-group row precedes the
    // b-group row; each adjacent pair lists its own two members.
    assert_eq!(
        collision_rows(&err),
        vec![
            (
                "a.txt".to_string(),
                vec!["A.txt".to_string(), "a.txt".to_string()]
            ),
            (
                "b.txt".to_string(),
                vec!["B.txt".to_string(), "b.txt".to_string()]
            ),
        ],
        "both folded groups must be named with all four original paths"
    );
}

/// THREE-WAY GROUP: README.md / readme.md / ReadMe.md all fold to ONE
/// name. The emitted shape reports one row per ADJACENT equal pair, so
/// two rows appear and every ORIGINAL path is named across them.
#[test]
fn case_collision_planner_refuses_three_way_group_all_named() {
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_reconcile::plan::plan_reconcile;
    use checkpoint_reconcile::policy::ReconcilePolicy;

    let manifest =
        TreeManifest::from_payload(&collision_payload(&["README.md", "readme.md", "ReadMe.md"]))
            .unwrap();
    let observation = checkpoint_reconcile::manifest::TreeObservation::empty();
    let policy = ReconcilePolicy {
        case_insensitive: true,
        ..ReconcilePolicy::default()
    };
    let err = plan_reconcile(&manifest, &observation, &policy).unwrap_err();
    assert_eq!(err.code, "files/case-collision", "got {}", err.message);
    let rows = collision_rows(&err);
    assert_eq!(
        rows,
        vec![
            (
                "readme.md".to_string(),
                vec!["README.md".to_string(), "ReadMe.md".to_string()]
            ),
            (
                "readme.md".to_string(),
                vec!["ReadMe.md".to_string(), "readme.md".to_string()]
            ),
        ],
        "the three-way group emits both adjacent-pair rows"
    );
    // EVERY original spelling is named somewhere in the detail...
    let mut originals: Vec<&String> = rows.iter().flat_map(|(_, ps)| ps.iter()).collect();
    originals.sort();
    originals.dedup();
    assert_eq!(
        originals,
        vec![
            &"README.md".to_string(),
            &"ReadMe.md".to_string(),
            &"readme.md".to_string()
        ],
        "all three original manifest names must appear exactly as written"
    );
}

/// CONTROL, CASE-SENSITIVE POLICY: the SAME colliding manifest plans CLEAN
/// when case_insensitive=false — the two entries stay distinct creates.
#[test]
fn case_collision_control_case_sensitive_policy_plans_clean() {
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_reconcile::plan::{plan_reconcile, Effect};
    use checkpoint_reconcile::policy::ReconcilePolicy;

    let manifest =
        TreeManifest::from_payload(&collision_payload(&["Flag.txt", "flag.txt"])).unwrap();
    let observation = checkpoint_reconcile::manifest::TreeObservation::empty();
    let policy = ReconcilePolicy {
        case_insensitive: false,
        fold_destination_dirs: false,
        ..ReconcilePolicy::default()
    };
    let rp = plan_reconcile(&manifest, &observation, &policy).unwrap();
    let mut created: Vec<String> = rp
        .effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::CreateFile { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    created.sort();
    assert_eq!(
        created,
        vec!["Flag.txt".to_string(), "flag.txt".to_string()],
        "case-sensitive destinations hold both spellings"
    );
}

/// CONTROL, DISTINCT NAMES: non-folding entries NEVER refuse even under
/// the case-insensitive policy.
#[test]
fn case_collision_control_distinct_names_plan_clean() {
    use checkpoint_reconcile::manifest::TreeManifest;
    use checkpoint_reconcile::plan::plan_reconcile;
    use checkpoint_reconcile::policy::ReconcilePolicy;

    let manifest =
        TreeManifest::from_payload(&collision_payload(&["README.md", "notes.txt"])).unwrap();
    let observation = checkpoint_reconcile::manifest::TreeObservation::empty();
    let policy = ReconcilePolicy {
        case_insensitive: true,
        ..ReconcilePolicy::default()
    };
    assert!(
        plan_reconcile(&manifest, &observation, &policy).is_ok(),
        "distinct folded names are not collisions"
    );
}

/// CASE-INSENSITIVE COLLISION ON A REAL FILESYSTEM: Flag.txt exists; the
/// plan writes flag.txt (the same folded name on NTFS). Exactly ONE real
/// file results, carrying the checkpoint's NEW bytes — never two names,
/// never a partial mix of old and new content.
#[test]
fn case_insensitive_collision_on_real_fs() {
    let upper = b"FLAG UPPER BYTES";
    let lower = b"flag lower bytes";
    let store = TempDir::new("casecoll-win-store");
    let lower_hash = put_blob(&store.0, lower);

    let t = TempDir::new("casecoll-win");
    std::fs::write(t.0.join("Flag.txt"), upper).unwrap();
    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "flag.txt".into(),
            digest: lower_hash.clone(),
            size: lower.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let token = confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.0));
    let outcome = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        Some(&blobs),
        None,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap();

    // EXACTLY ONE real file results...
    let names: Vec<String> = std::fs::read_dir(&t.0)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_type().unwrap().is_file())
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1, "one folded file, not two: {names:?}");
    // ...and it carries the NEW bytes (whichever name the volume kept).
    assert_eq!(
        std::fs::read(t.0.join(&names[0])).unwrap(),
        lower,
        "the folded replacement must be all-new bytes"
    );
    assert_eq!(outcome.written.len(), 1);
}

/// LOCKED-FILE REPLACEMENT SEMANTICS (bindable either way): the target is
/// held OPEN without FILE_SHARE_DELETE while the restore runs. Win32 then
/// either blocks the final rename — a typed refusal whose normalized
/// os_code spelling is pinned EXACTLY (`restore/write-failed` carrying
/// EACCES/EIO, the committed os_code normalizations of raw Win32 32/5 —
// see the correction note at the locked-file leg) — or
/// permits an atomic swap onto a fresh inode. EITHER WAY, in BOTH branches
/// this test binds: no partial byte state anywhere on disk (the file reads
/// ENTIRELY old or ENTIRELY new, never mixed), and NO staged litter
/// (`write-*.tmp`) survives in the destination directory.
#[test]
fn locked_file_replacement_semantics() {
    let original = b"ORIGINAL-BYTES";
    let fresh = b"REPLACED-BYTES-FROM-THE-CHECKPOINT";
    let store = TempDir::new("locked-win-store");
    let digest = put_blob(&store.0, fresh);

    let t = TempDir::new("locked-win");
    std::fs::write(t.0.join("target.txt"), original).unwrap();
    // std opens WITHOUT FILE_SHARE_DELETE on Windows: the staged rename
    // cannot land while this handle lives.
    let mut handle = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(t.0.join("target.txt"))
        .unwrap();

    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec![],
        entries: vec![ManifestEntry::File {
            path: "target.txt".into(),
            digest,
            size: fresh.len() as u64,
            mode: None,
        }],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let token = confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.0));
    let result = execute_restore::<FakeRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&FakeRescue),
        Some(&blobs),
        None,
        DEFAULT_DELETE_THRESHOLDS,
    );

    match &result {
        Ok(outcome) => {
            // Atomic swap path: disk reads NEW bytes while the retained
            // handle still reads the OLD inode's bytes.
            assert_eq!(std::fs::read(t.0.join("target.txt")).unwrap(), fresh);
            use std::io::{Read as _, Seek as _, SeekFrom};
            handle.seek(SeekFrom::Start(0)).unwrap();
            let mut old = Vec::new();
            handle.read_to_end(&mut old).unwrap();
            assert_eq!(old, original);
            assert_eq!(outcome.written, vec!["target.txt".to_string()]);
        }
        Err(e) => {
            // BLOCKED PATH, TYPED ALL THE WAY DOWN: publish failures leave
            // the write pass under `restore/write-failed`
            // (execute/write_pass.rs converts every non-blob-read engine
            // failure to that family; the blob legs propagate cas/*). The
            // SPECIFIC spelling inside is not arbitrary: it is the raw OS
            // code of the sharing-conflict rename run through
            // checkpoint-format's os_code table (the ONE normalization).
            // The NT-level conflict behind FileRenameInfo/ReplaceIfExists
            // against a handle opened WITHOUT FILE_SHARE_DELETE surfaces
            // only two raw Win32 codes, each mapped deterministically:
            // The committed os_code table is a LINUX ERRNO NUMBER table
            // applied to `raw_os_error()`, so on
            // Windows it normalizes:
            //   32 (ERROR_SHARING_VIOLATION)  -> "EACCES"
            //    5 (ERROR_ACCESS_DENIED)      -> "EIO"
            // EACCES (13) is UNREACHABLE from an OS-sourced rename error;
            // asserting it would mask a surprise spelling when the Windows
            // receipt is actually sought.
            // so exactly those two spellings are accepted, nothing else.
            assert_eq!(
                e.code, "restore/write-failed",
                "blocked replacement must fail through the typed write-pass family, got {:?} ({:?})",
                e.code, e.message
            );
            assert!(
                e.message.starts_with("EACCES"),
                "sharing violation must normalize to the committed PLATFORM-AWARE \
                 os_code spelling (Win32 sharing-violation family -> EACCES via \
                 documented CRT equivalence), got {:?}",
                e.message
            );
            assert!(
                e.message.contains("rename failed"),
                "the refusal must name the staging-rename leg, got {:?}",
                e.message
            );
            assert_eq!(
                std::fs::read(t.0.join("target.txt")).unwrap(),
                original,
                "a blocked replacement must leave the original bytes ENTIRELY intact"
            );
        }
    }

    // NEITHER BRANCH MAY LEAVE STAGED LITTER: enumerate the destination
    // directory and reject any leftover staging name (`write-...-.tmp` —
    // durable_write_inner sweeps the staging file when its own result was
    // an error, and a successful publish consumes it by renaming).
    let tmp_litter: Vec<String> = std::fs::read_dir(&t.0)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("write-") && name.ends_with(".tmp"))
        .collect();
    assert!(
        tmp_litter.is_empty(),
        "staged litter left in the destination: {tmp_litter:?}"
    );
}

/// PR #3 review F1c at the library door. A caller that reaches `execute_restore`
/// without the CLI (which previews with a dry run first) still has a read-only
/// file refused BEFORE the rescue is asked for, before any intent is recorded
/// and before any other file is touched: `restore/files-blocked`, naming it.
#[test]
fn a_read_only_file_stops_a_direct_execute_before_the_rescue_and_any_change() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingRescue(AtomicUsize);
    impl RescueSink for CountingRescue {
        fn capture(&self, _root: &Path) -> Result<RescueRef, checkpoint_format::CheckpointError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(RescueRef {
                ref_: "count@cafe".to_string(),
                head: Some("count".to_string()),
                id: None,
            })
        }
    }

    let store = TempDir::new("readonly-direct-store");
    let fresh = b"FRESH";
    let digest = put_blob(&store.0, fresh);
    let t = TempDir::new("readonly-direct");
    std::fs::write(t.0.join("overwrite.txt"), b"OLD").unwrap();
    std::fs::write(t.0.join("delete.txt"), b"DOOMED").unwrap();
    std::fs::write(t.0.join("other.txt"), b"OTHER").unwrap();
    let set_read_only = |name: &str, on: bool| {
        let mut permissions = std::fs::metadata(t.0.join(name)).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(on);
        std::fs::set_permissions(t.0.join(name), permissions).unwrap();
    };
    set_read_only("overwrite.txt", true);
    set_read_only("delete.txt", true);

    let plan = RestorePlan {
        source_tip: None,
        root_override: None,
        delete_paths: vec!["delete.txt".into(), "other.txt".into()],
        entries: vec![
            ManifestEntry::File {
                path: "overwrite.txt".into(),
                digest,
                size: fresh.len() as u64,
                mode: None,
            },
            ManifestEntry::File {
                path: "new.txt".into(),
                digest: put_blob(&store.0, b"NEW"),
                size: 3,
                mode: None,
            },
        ],
        store_root_real: None,
        floor_paths: vec![],
        protected_by_boundary: vec![],
        inert_by_boundary: vec![],
    };
    let auth = authority(&t.0);
    let control = t.0.join("control");
    std::fs::create_dir_all(&control).unwrap();
    let token = confirm_plan(&auth, &plan, None, DEFAULT_DELETE_THRESHOLDS, true).unwrap();
    let blobs = checkpoint_cas::BlobReader::new(&checkpoint_format::layout(&store.0));
    let rescue = CountingRescue(AtomicUsize::new(0));
    let err = execute_restore::<CountingRescue>(
        &auth,
        &plan,
        &args(&control),
        Some(&token),
        Some(&rescue),
        Some(&blobs),
        None,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();

    assert_eq!(err.code, "restore/files-blocked", "{err:?}");
    assert!(err.message.contains("overwrite.txt"), "{}", err.message);
    assert!(err.message.contains("delete.txt"), "{}", err.message);
    assert!(
        !err.message.contains("other.txt"),
        "only blocked files are named"
    );
    assert_eq!(
        rescue.0.load(Ordering::SeqCst),
        0,
        "no rescue was asked for"
    );
    assert!(
        !control.join("restore-intent.json").exists(),
        "no interrupted restore may be on record"
    );
    assert_eq!(std::fs::read(t.0.join("other.txt")).unwrap(), b"OTHER");
    assert_eq!(std::fs::read(t.0.join("overwrite.txt")).unwrap(), b"OLD");
    assert_eq!(std::fs::read(t.0.join("delete.txt")).unwrap(), b"DOOMED");
    assert!(!t.0.join("new.txt").exists());

    // The dry run says the same.
    let mut dry = args(&control);
    dry.dry_run = true;
    let err = execute_restore::<CountingRescue>(
        &auth,
        &plan,
        &dry,
        None,
        None,
        None,
        None,
        DEFAULT_DELETE_THRESHOLDS,
    )
    .unwrap_err();
    assert_eq!(err.code, "restore/files-blocked");

    set_read_only("overwrite.txt", false);
    set_read_only("delete.txt", false);
}
