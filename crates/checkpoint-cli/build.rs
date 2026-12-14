//! Records the commit `ckpt --version` prints (`version.rs`).
//!
//! A release build sets `CKPT_BUILD_COMMIT` itself and that value is used as
//! is (set it empty to record none). Otherwise, when this crate is built from
//! the checkpoints repository's own git checkout, the short commit is
//! recorded, with `+dirty` when a source the binary is built from differs
//! from it (`build/commit.rs`). Anything else (no git, a source tarball, a copy
//! vendored inside another repository, a git that fails) records nothing and
//! the build goes on. No network, no dependencies.

use std::path::PathBuf;

#[path = "build/commit.rs"]
mod commit;

fn main() {
    println!("cargo:rerun-if-env-changed={}", commit::VAR);
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").map_or_else(PathBuf::new, PathBuf::from);
    let (value, watch) = commit::record(std::env::var(commit::VAR).ok(), &manifest);
    for path in &watch {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    if let Some(value) = value {
        println!("cargo:rustc-env={}={value}", commit::VAR);
    }
}
