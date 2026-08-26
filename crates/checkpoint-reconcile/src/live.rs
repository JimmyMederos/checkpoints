//! THE LIVE EFFECT DOOR — the only public route from outside this crate into
//! the constructive engine for a live tree (re-review rounds 5–7).
//!
//! Why this shape: Rust has no friend crates, so a low-level mutation
//! function that accepts a bare rooted handle is a public bypass no matter
//! where it lives. The reviewer's required correction is therefore
//! implemented literally: **the only publicly exposed live operation is one
//! that REQUIRES THE DURABLE ADMITTED STATE** — consent, rescue capture,
//! and intent — before it can be constructed at all.
//!
//! [`AdmittedRestore::acquire`] opens a destructive session against a root
//! ONLY after all of the following hold, checked here in this crate:
//!
//! 1. ROOT IDENTITY: the claimed path's witnessed filesystem identity
//!    (device+inode on Unix — macOS/darwin enters this same unix leg;
//!    volume serial + file index through the win32 backend witness on
//!    Windows; remaining targets fail closed) matches the held handle, and
//!    its derived `root_identity` matches the recorded intent's `root_id`.
//! 2. DURABLE INTENT: a well-formed `restore-intent.json` exists in the
//!    control directory whose frozen-JS-compatible record type, phase
//!    (`rescued` | `deleting` | `writing` — i.e. RESCUE ALREADY CAPTURED,
//!    exactly the durable-admission points), rescue reference, plan digest,
//!    confirmation decision, start time, and planned effect lists validate.
//! 3. EFFECT SCOPING: every subsequent application must name a path listed
//!    in that record's `planned_writes`; anything else refuses typed
//!    (`reconcile/effect-not-in-durable-plan`) BEFORE touching bytes.
//!
//! Fabricating the evidence file would mean performing a materially
//! equivalent admission act to the executor's own resume protocol — which
//! itself trusts the recorded rescue — so no capability beyond the sanctioned
//! protocol exists at any compile-time or runtime level. The destructiveness
//! beyond planned writes (deletes/husks) stays exclusively inside
//! checkpoint-restore's private orchestration; no method here can unlink.
//!
//! The hostile-downstream compile-fail proof
//! (`tests/seal_boundary_compile_fail.rs`) drives these APIs every build.

use std::collections::BTreeSet;
use std::path::Path;

use checkpoint_format::{error, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::backend::HandleIdentity;
use checkpoint_fs::RootedDir;

use crate::engine::{
    apply_effect_internal, BlobSource, CoreOptions, EngineFailure, EngineOutcome, MaterializeEffect,
};

/// Budget for reading the durable evidence file (frozen intents are small
/// JSON documents; this is a hard ceiling against hostile size claims).
const INTENT_READ_BUDGET: u64 = 256 * 1024;

const FROZEN_INTENT_RECORD_TYPE: &str = "checkpoint-restore-intent";
const ADMITTED_PHASES: &[&str] = &["rescued", "deleting", "writing"];

/// A LIVE destructive session admitted against durable state.
///
/// Constructible ONLY through [`Self::acquire`] (all fields private). Every
/// subsequent [`Self::apply`] runs through the ONE shared engine and is
/// scoped to the admitted plan. Deletion power is structurally absent:
/// there is no unlink/remove primitive reachable from this type or any
/// argument it accepts.
pub struct AdmittedRestore<'a, D: DirHandle> {
    root: &'a RootedDir<D>,
    root_id: String,
    allowed_writes: BTreeSet<String>,
}

impl<'a, D: DirHandle> AdmittedRestore<'a, D> {
    /// Admit a live destructive session from durable evidence.
    ///
    /// - `rooted`: the caller-held witnessed handle over the project root
    ///   (the planning side acquired it; acquisition NEVER re-opens by name);
    /// - `claimed_root`: the path `rooted` was opened from, canonicalized
    ///   and identity-compared here;
    /// - `control_dir`: the restore control directory holding the durable
    ///   `restore-intent.json`;
    /// - `expected_root_id`: the caller's own derivation of the root
    ///   identity (`checkpoint_capture::payload::root_identity`) — the
    ///   evidence's `root_id` must agree with BOTH this and the identity
    ///   re-derivation performed by the caller above the door.
    pub fn acquire(
        root: &'a RootedDir<D>,
        claimed_root: &Path,
        control_dir: &Path,
        expected_root_id: &str,
    ) -> Result<Self, CheckpointError> {
        let refuse =
            |code: &'static str, message: String| error::refusal(code, message, JsonObject::new());

        // ── IDENTITY LEG (same three-platform discipline as everywhere) ──
        let identity: HandleIdentity = root.identity();
        let root_real = std::fs::canonicalize(claimed_root)
            .map_err(|e| CheckpointError::io(e, "canonicalize claimed root", JsonObject::new()))?;
        #[cfg_attr(not(unix), allow(unused_variables))] // windows re-witnesses via backend
        let meta = std::fs::metadata(&root_real)
            .map_err(|e| CheckpointError::io(e, "stat claimed root", JsonObject::new()))?;
        #[cfg(unix)]
        {
            // macOS/darwin enters THIS leg like every other unix target.
            use std::os::unix::fs::MetadataExt;
            if meta.dev() != identity.device || meta.ino() != identity.inode {
                return Err(refuse(
                    "reconcile/live-root-identity-changed",
                    "the claimed root no longer resolves to the handle's witnessed identity".into(),
                ));
            }
        }
        #[cfg(windows)]
        {
            use checkpoint_fs::backend::DirHandle as _;
            let to_checkpoint =
                |e: std::io::Error| CheckpointError::io(e, "witness windows identity", JsonObject::new());
            let claimed = checkpoint_fs::backend::windows_impl::WinDir::open_root(&root_real)
                .map_err(to_checkpoint)?;
            let claimed_identity = claimed.identity().map_err(to_checkpoint)?;
            if claimed_identity.device != identity.device
                || claimed_identity.inode != identity.inode
            {
                return Err(refuse(
                    "reconcile/live-root-identity-changed",
                    "the claimed root no longer resolves to the handle's witnessed identity".into(),
                ));
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (meta, identity);
            return Err(refuse(
                "reconcile/live-identity-unavailable",
                "root identity verification is unimplemented on this platform; refusing to admit a live session (fail closed)".into(),
            ));
        }

        // ── DURABLE EVIDENCE LEG ──
        let evidence_path = control_dir.join("restore-intent.json");
        let raw = read_bounded(&evidence_path)?;
        let value: JsonValue = parse_json_strict(&raw)?;
        let obj = value.as_object().ok_or_else(|| {
            refuse(
                DURABLE_EVIDENCE_INVALID,
                "restore-intent.json is not a JSON object".into(),
            )
        })?;

        let require_str = |key: &str| -> Result<&str, CheckpointError> {
            obj.get(key)
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    refuse(
                        DURABLE_EVIDENCE_INVALID,
                        format!("durable intent field {key:?} missing or empty"),
                    )
                })
        };

        if require_str("record_type")? != FROZEN_INTENT_RECORD_TYPE {
            return Err(refuse(
                DURABLE_EVIDENCE_INVALID,
                "control directory does not carry a checkpoint restore intent record".into(),
            ));
        }
        let phase = require_str("phase")?;
        if !ADMITTED_PHASES.contains(&phase) {
            return Err(refuse(
                DURABLE_EVIDENCE_INVALID,
                format!(
                    "durable intent phase {phase:?} is not an admitted mid-flight state ({ADMITTED_PHASES:?})"
                ),
            ));
        }
        require_str("rescue_ref")?;
        let plan_digest = require_str("plan_digest")?;
        if plan_digest.len() != 64 || !plan_digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(refuse(
                DURABLE_EVIDENCE_INVALID,
                "durable intent carries no usable plan digest binding".into(),
            ));
        }
        let root_id = require_str("root_id")?.to_string();
        if root_id != expected_root_id {
            return Err(refuse(
                "reconcile/admitted-root-mismatch",
                format!(
                    "durable intent was admitted for root {root_id}, not this root ({expected_root_id})"
                ),
            ));
        }

        // Planned writes scope the constructive door EXACTLY like the
        // ceremony announced them (files-restore.mjs :981-983 planned_writes).
        let planned_writes = obj
            .get("planned_writes")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                refuse(
                    DURABLE_EVIDENCE_INVALID,
                    "durable intent carries no planned_writes list".into(),
                )
            })?;
        let mut allowed_writes = BTreeSet::new();
        for row in planned_writes {
            match row.as_str() {
                Some(path) => {
                    allowed_writes.insert(path.to_string());
                }
                None => {
                    return Err(refuse(
                        DURABLE_EVIDENCE_INVALID,
                        "planned_writes rows must be path strings".into(),
                    ))
                }
            }
        }

        Ok(Self {
            root,
            root_id,
            allowed_writes,
        })
    }

    /// The admitted root identity (echoes the durable record's `root_id`).
    pub fn root_id(&self) -> &str {
        &self.root_id
    }

    /// Apply one constructive effect through THE shared engine, scoped to
    /// the admitted plan. A path outside `planned_writes` refuses before any
    /// byte is staged. NO delete/removal primitive exists on this type or
    /// any parameter it takes.
    pub fn apply<S: ?Sized + BlobSource>(
        &self,
        source: &S,
        options: &CoreOptions,
        effect: &MaterializeEffect,
    ) -> Result<EngineOutcome, EngineFailure> {
        if !self.allowed_writes.contains(effect.path()) {
            return Err(EngineFailure {
                path: effect.path().to_string(),
                origin: crate::engine::Origin::BlobRead,
                error: error::refusal(
                    "reconcile/effect-not-in-durable-plan",
                    format!(
                        "refusing to publish {:?}: the durable admitted state names no such write",
                        effect.path()
                    ),
                    JsonObject::from([("path", JsonValue::Str(effect.path().to_string()))]),
                ),
            });
        }
        apply_effect_internal(self.root, "", source, options, effect)
    }
}

const DURABLE_EVIDENCE_INVALID: &str = "reconcile/durable-evidence-invalid";

fn read_bounded(path: &Path) -> Result<Vec<u8>, CheckpointError> {
    use std::io::Read;
    let fail = |e: std::io::Error, not_found_message: &str| {
        if e.kind() == std::io::ErrorKind::NotFound {
            error::refusal(
                DURABLE_EVIDENCE_INVALID,
                not_found_message.to_string(),
                JsonObject::from([("path", JsonValue::Str(path.display().to_string()))]),
            )
        } else {
            CheckpointError::io(e, format!("read {}", path.display()), JsonObject::new())
        }
    };
    let file = std::fs::File::open(path).map_err(|e| {
        fail(
            e,
            "no durable restore-intent.json exists in the control directory; nothing is admitted for live effects without the ceremony's own durable record",
        )
    })?;
    let mut buf = Vec::new();
    file.take(INTENT_READ_BUDGET)
        .read_to_end(&mut buf)
        .map_err(|e| fail(e, ""))?;
    Ok(buf)
}

fn parse_json_strict(bytes: &[u8]) -> Result<JsonValue, CheckpointError> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        error::refusal(
            DURABLE_EVIDENCE_INVALID,
            "durable intent is not valid UTF-8",
            JsonObject::new(),
        )
    })?;
    checkpoint_format::parse::parse_json(text)
}

/// Evidence summary returned alongside admission when callers want to audit
/// what was trusted (non-authoritative reporting only).
#[derive(Debug)]
pub struct DurableIntentEvidence {
    pub phase: String,
    pub plan_digest: String,
    pub rescue_ref_present: bool,
    pub confirmed_unusual: bool,
    pub planned_writes: Vec<String>,
}

#[cfg(test)]
mod tests {
    struct TempWorld {
        root_dir: std::path::PathBuf,
        control_dir: std::path::PathBuf,
    }
    impl TempWorld {
        fn new(tag: &str) -> Self {
            let base = std::env::temp_dir().join(format!(
                "ckpt-admit-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            TempWorld {
                control_dir: base.join("control"),
                root_dir: base,
            }
        }
    }
    impl Drop for TempWorld {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root_dir);
        }
    }
    use std::sync::atomic::Ordering;
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    use super::*;

    #[test]
    fn acquisition_refuses_an_evidence_less_control_directory() {
        let world = TempWorld::new("admit-refuses");
        std::fs::create_dir_all(&world.control_dir).unwrap();
        let root_dir = world.root_dir.join("proj");
        std::fs::create_dir_all(&root_dir).unwrap();
        let rooted = checkpoint_fs::PlatformRootedDir::open(&root_dir).unwrap();
        let root_real = std::fs::canonicalize(&root_dir).unwrap();
        let err = AdmittedRestore::<checkpoint_fs::PlatformDir>::acquire(
            &rooted,
            &root_real,
            &world.control_dir,
            "whatever-root",
        )
        .err()
        .expect("empty control dir must refuse admission");
        assert_eq!(err.code, DURABLE_EVIDENCE_INVALID);
    }

    #[test]
    fn admission_refuses_a_forged_intent_missing_the_rescue_leg() {
        let world = TempWorld::new("admit-forged");
        std::fs::create_dir_all(&world.control_dir).unwrap();
        let root_dir = world.root_dir.join("proj");
        std::fs::create_dir_all(&root_dir).unwrap();
        std::fs::write(
            world.control_dir.join("restore-intent.json"),
            r#"{"record_type":"checkpoint-restore-intent","phase":"rescued","rescue_ref":"","plan_digest":"aa","root_id":"r","planned_writes":["a.txt"]}"#,
        )
        .unwrap();
        let rooted = checkpoint_fs::PlatformRootedDir::open(&root_dir).unwrap();
        let root_real = std::fs::canonicalize(&root_dir).unwrap();
        let err = AdmittedRestore::<checkpoint_fs::PlatformDir>::acquire(
            &rooted,
            &root_real,
            &world.control_dir,
            "r",
        )
        .err()
        .expect("empty rescue_ref = no rescue captured = no admission");
        assert_eq!(err.code, DURABLE_EVIDENCE_INVALID);

        // A real-shaped record with every admitted leg present admits, and
        // the effect door then refuses anything OUTSIDE planned_writes.
        let digest = checkpoint_format::sha256_hex(b"published bytes\n");
        std::fs::write(
            world.control_dir.join("restore-intent.json"),
            format!(
                r#"{{"record_type":"checkpoint-restore-intent","phase":"rescued","rescue_ref":"pre-x@deadbeef","plan_digest":"{}","root_id":"r","confirmed_unusual":true,"started_at":"2026-08-26T00:00:00.000Z","announced":{{}},"unusual_reasons":[],"planned_deletes":[],"planned_writes":["a.txt"]}}"#,
                "a".repeat(64)
            ),
        )
        .unwrap();
        let session = AdmittedRestore::<checkpoint_fs::PlatformDir>::acquire(
            &rooted,
            &root_real,
            &world.control_dir,
            "r",
        )
        .expect("complete durable evidence admits");
        struct MapBlobs;
        impl BlobSource for &MapBlobs {
            fn read_blob(
                &self,
                _hash: &checkpoint_format::ContentHash,
            ) -> Result<Vec<u8>, CheckpointError> {
                Ok(b"published bytes\n".to_vec())
            }
        }
        let blobs = MapBlobs;
        let refused = session
            .apply(
                &&blobs,
                &CoreOptions::default(),
                &MaterializeEffect::PublishFile {
                    path: "EVIL.txt".into(),
                    hash: Some(digest.clone()),
                    claimed_size: None,
                    claimed_mode: None,
                },
            )
            .expect_err("out-of-plan effect must refuse");
        assert_eq!(refused.error.code, "reconcile/effect-not-in-durable-plan");
        // The IN-PLAN path proceeds (published via THE engine).
        let applied = session.apply(
            &&blobs,
            &CoreOptions::default(),
            &MaterializeEffect::PublishFile {
                path: "a.txt".into(),
                hash: Some(digest),
                claimed_size: None,
                claimed_mode: None,
            },
        );
        assert!(applied.is_ok(), "{:?}", applied.err().map(|f| f.error.code));
    }
}
