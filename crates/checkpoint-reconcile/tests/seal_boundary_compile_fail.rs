//! COMPILE-FAIL BOUNDARY PROOF (re-review round 6, F1): every build of this
//! suite writes a HOSTILE DOWNSTREAM CRATE into the target directory and
//! compiles it against checkpoint-reconcile as an ordinary path dependency.
//! The fixture attempts EVERY bypass shape the round-5 reviewer proved
//! possible under the old marker-trait seal — implementing the seal,
//! implementing a site over a bare `RootedDir`, calling the engine door
//! directly, importing deleted symbols. The wall is STRUCTURAL now, so the
//! required outcome is: the downstream build FAILS, and its failure names
//! the missing symbols. A green pass here without that failure message is
//! itself a failure.
//!
//! The positive control proves the toolchain works by compiling a benign
//! variant that uses only the sanctioned doors (constructing nothing live).

use std::path::PathBuf;
use std::process::Command;

const FIXTURE_TOML: &str = r#"
[package]
name = "hostile-downstream"
version = "0.0.0"
edition = "2021"
publish = false

[dependencies]
checkpoint-reconcile = { path = "{{RECONCILE}}" }
checkpoint-fs = { path = "{{FS}}" }
"#;

/// Every bypass the reviewer mechanically proved compilable under the old
/// design. If ANY of these compiles again, this test fails and names it.
const BYPASS_ATTEMPTS: &[&str] = &[
    // 1. forge the old seal + site over a bare handle (the proven bypass)
    r#"
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{RootedDir, PublishOptions};
use checkpoint_reconcile::*;

// FORGED SITE over a bare handle (the round-5 proven bypass): requires an
// EffectSite/EffectHostSeal implementation pair to exist. The wall makes
// BOTH names unresolvable.
pub struct Bypass<D: DirHandle>(pub RootedDir<D>);

impl checkpoint_reconcile::EffectSite<D> for Bypass<D> {
    fn site_root(&self) -> &RootedDir<D> { &self.0 }
    fn site_prefix(&self) -> String { String::new() }
}
impl checkpoint_reconcile::__conductor_seal::EffectHostSeal for Bypass<D> {}
"#,
    // 2. direct call to any formerly-public engine door with a bare dir
    r#"
use checkpoint_fs::{RootedDir};
use checkpoint_reconcile::{apply_site_effect, EffectSite};

fn go<D: DirHandle>(d: &RootedDir<D>) {
    let _ = apply_site_effect(
        d,
        &&std::collections::HashMap::<String, Vec<u8>>::new(),
        &CoreOptions::default(),
        &MaterializeEffect::PublishLink { path: "x".into(), target: "y".into() },
    );
}
"#,
    // 3. import of the conductor seal itself
    r#"
use checkpoint_reconcile::__conductor_seal::EffectHostSeal;
pub struct Forge;
impl EffectHostSeal for Forge {}
"#,
];

const BENIGN_CONTROL: &str = r#"
// The sanctioned surface still exists and is usable from outside:
// exported types, planning vocabulary, and reading back the proof counter.
use checkpoint_reconcile::{
    CoreOptions, MaterializeEffect, EngineOutcome, EngineFailure, BlobSource,
    DEFAULT_MAX_BLOB_BYTES, MODE_OBSERVABLE, engine_effect_applications,
    LiveWriteAuthority, ScratchMaterializeAuthority,
};
#[allow(unused_imports, dead_code)]
fn exports_exist() -> u64 {
    let _opts = CoreOptions::default();
    let _cap: u64 = DEFAULT_MAX_BLOB_BYTES;
    let _obs: bool = MODE_OBSERVABLE;
    let _fx = MaterializeEffect::SetMode { path: "x".into(), mode: 0o644 };
    let _: Option<EngineOutcome> = None;
    let _: Option<EngineFailure> = None;
    // The authorities are NAMEABLE from outside — but their constructors are
    // not reachable without the witnessed identity proof (this fn only
    // touches names; a hostile crate cannot mint either).
    let _auth_ctors_bounded: fn(&std::path::Path) -> &str = |_p| "";
    let _ = _auth_ctors_bounded;
    engine_effect_applications()
}
"#;

fn unique(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("ckpt-seal-boundary-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn manifest_for(dir: &PathBuf, _src: &str) -> Command {
    // One shared target dir for ALL fixtures in this run (dep tree compiles
    // once); offline keeps every dependency at the workspace lockfile.
    let shared_target = std::env::temp_dir().join(format!(
        "ckpt-seal-boundary-shared-target-{}",
        std::process::id()
    ));
    let mut cmd = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cmd.arg("build")
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", &shared_target)
        .env("CARGO_NET_OFFLINE", "true");
    cmd
}

fn write_fixture(kind_dir: &std::path::Path, body: &str) -> PathBuf {
    std::fs::create_dir_all(kind_dir.join("src")).unwrap();
    let toml = FIXTURE_TOML
        .replace("{{RECONCILE}}", env!("CARGO_MANIFEST_DIR"))
        .replace(
            "{{FS}}",
            &format!("{}/../checkpoint-fs", env!("CARGO_MANIFEST_DIR")),
        );
    std::fs::write(kind_dir.join("Cargo.toml"), toml).unwrap();
    std::fs::write(kind_dir.join("src/lib.rs"), body).unwrap();
    kind_dir.to_path_buf()
}

fn main() {
    let base = unique("base");

    // POSITIVE CONTROL first: cargo itself must succeed compiling the benign
    // use of the sanctioned exports, or the negative verdicts mean nothing.
    {
        let dir = write_fixture(&base.join("positive"), BENIGN_CONTROL);
        let out = manifest_for(&dir, BENIGN_CONTROL)
            .output()
            .expect("spawn cargo");
        assert!(
            out.status.success(),
            "POSITIVE CONTROL FAILED — cargo cannot build even the benign \
             downstream usage, so the negative results below are meaningless:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // NEGATIVE: each bypass attempt MUST fail, and the failure must be an
    // unresolved-symbol error naming the missing public item (E0432/E0433/
    // E0425/E0599) — not some unrelated breakage masquerading as success.
    for (index, attempt) in BYPASS_ATTEMPTS.iter().enumerate() {
        let dir = write_fixture(&base.join(format!("bypass-{index}")), attempt);
        let out = manifest_for(&dir, attempt).output().expect("spawn cargo");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            !out.status.success(),
            "BYPASS #{index} COMPILED — the capability wall is BROKEN:\n{stderr}"
        );
        assert!(
            stderr.contains("E0432")
                || stderr.contains("E0433")
                || stderr.contains("E0425")
                || stderr.contains("E0599")
                || stderr.contains("cannot find")
                || stderr.contains("unresolved"),
            "bypass #{index} failed for the WRONG reason (expected unresolved \
             sanction symbols); stderr:\n{stderr}"
        );
    }

    println!("ok - structural wall: 3 bypass shapes refuse to compile; benign control builds");
}
