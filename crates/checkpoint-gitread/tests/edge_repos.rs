//! Differential test: every answer of the reader, on repositories the test
//! builds itself with a trusted git, is compared with git's. Repositories
//! git understands and we do not are checked to be refused with the right
//! typed reason; damaged ones to be refused, never answered wrongly.
//!
//! Linux only: the rooted backend that the reader reads through is
//! certified there.
#![cfg(target_os = "linux")]

mod common;

use std::path::Path;
use std::process::Command;

use checkpoint_gitread::Reason;
use common::*;

const CASES: &[(&str, E)] = &[
    ("d_clean", E::Same),
    ("d_odd", E::Same),
    ("d_many", E::Same),
    ("d_pack", E::Same),
    ("d_pack_ref_delta", E::Same),
    ("d_remote", E::Same),
    ("d_detached", E::Same),
    ("d_unborn", E::Same),
    ("d_unborn_branch", E::Same),
    ("d_tags", E::Same),
    ("d_dangling_symref", E::Same),
    ("d_worktrees", E::Same),
    ("d_wt1", E::Same),
    ("d_wt2", E::Same),
    ("d_wtcfg", E::Same),
    ("d_wtc", E::Same),
    ("d_sepgit", E::Same),
    ("d_sub", E::Same),
    ("d_sub/sub", E::Same),
    ("d_shallow", E::Same),
    // Refused by shape.
    ("d_sha256", E::Open(Reason::Sha256)),
    ("d_reftable", E::Open(Reason::Reftable)),
    ("d_partial", E::Open(Reason::PartialClone)),
    ("d_barecfg", E::Open(Reason::BareRepository)),
    ("d_replace", E::Open(Reason::ReplaceRefs)),
    ("d_replace_packed", E::Open(Reason::ReplaceRefs)),
    ("d_grafts", E::Open(Reason::Grafts)),
    ("d_ext", E::Open(Reason::UnknownExtension)),
    ("d_ext0", E::Open(Reason::UnknownExtension)),
    ("d_ver2", E::Open(Reason::UnknownFormatVersion)),
    ("d_alt", E::Open(Reason::Alternates)),
    ("d_include", E::Open(Reason::ConfigInclude)),
    ("d_includeif", E::Open(Reason::ConfigInclude)),
    ("d_badconfig", E::Open(Reason::BadConfig)),
    ("d_badbool", E::Open(Reason::ConfigValue)),
    ("d_bad_head", E::Open(Reason::GarbageHead)),
    ("d_bad_head_sym", E::Open(Reason::GarbageHead)),
    ("d_bad_packed", E::Open(Reason::BadPackedRefs)),
    ("d_gitlink_symlink", E::Open(Reason::Layout)),
    // Refused by what the question needs.
    (
        "d_bad_ref",
        E::Sections(&[("head", Reason::BadRef), ("tree", Reason::BadRef)]),
    ),
    (
        "d_missing_tree",
        E::Sections(&[("tree", Reason::MissingObject)]),
    ),
    (
        "d_corrupt_loose",
        E::Sections(&[("tree", Reason::CorruptObject)]),
    ),
    (
        "d_pack_trailer",
        E::Sections(&[("tree", Reason::PackChecksum)]),
    ),
    ("d_idx_flip", E::Sections(&[("tree", Reason::PackChecksum)])),
];

fn build_edge(dir: &Path) {
    let out = Command::new("bash")
        .arg(scripts_dir().join("mkedge.sh"))
        .arg(dir)
        .output()
        .expect("run mkedge.sh");
    assert!(
        out.status.success() || dir.join("d_basic").exists(),
        "mkedge.sh failed"
    );
}

#[test]
fn edge_repos_match_git_or_are_refused_with_the_right_reason() {
    if !have_git() {
        println!("SKIPPED (git is not installed): the differential test needs a trusted git");
        return;
    }
    let scratch = Scratch::new("edge");
    let root = match std::env::var_os("CKPT_GITREAD_EDGE_DIR") {
        Some(d) => std::path::PathBuf::from(d),
        None => {
            build_edge(scratch.path());
            scratch.path().to_path_buf()
        }
    };
    let failures: Vec<String> = CASES
        .iter()
        .filter_map(|(name, expect)| check_case(&root, name, expect).err())
        .collect();
    assert!(failures.is_empty(), "\n{}\n", failures.join("\n"));
}
