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

use checkpoint_gitread::{ReachOpts, Reason, ReflogScope};
use common::*;

const CASES: &[(&str, E)] = &[
    ("d_basic", E::Same),
    ("d_clean", E::Same),
    ("d_v2", E::Same),
    ("d_v3", E::Same),
    ("d_v4", E::Same),
    ("d_assume", E::Same),
    ("d_uc", E::Same),
    ("d_fsm", E::Same),
    ("d_sparse_plain", E::Same),
    ("d_modeonly", E::Same),
    ("d_filemode_off", E::Same),
    ("d_typechg", E::Same),
    ("d_racy", E::Same),
    ("d_odd", E::Same),
    ("d_ignored_tracked", E::Same),
    ("d_many", E::Same),
    ("d_ita_tracked", E::Same),
    ("d_empty_changed", E::Same),
    ("d_pack", E::Same),
    ("d_pack_ref_delta", E::Same),
    ("d_stash", E::Same),
    ("d_reflog", E::Same),
    ("d_remote", E::Same),
    ("d_upstream_gone", E::Same),
    ("d_detached", E::Same),
    ("d_unborn", E::Same),
    ("d_unborn_staged", E::Same),
    ("d_unborn_branch", E::Same),
    ("d_conflict", E::Same),
    ("d_tags", E::Same),
    ("d_dangling_symref", E::Same),
    ("d_worktrees", E::Same),
    ("d_wt1", E::Same),
    ("d_wt2", E::Same),
    ("d_wt4", E::Same),
    ("d_wtcfg", E::Same),
    ("d_wtc", E::Same),
    ("d_sepgit", E::Same),
    ("d_sub", E::Same),
    ("d_sub/sub", E::Same),
    ("d_nested", E::Same),
    ("d_crlf", E::Raw),
    ("d_attr", E::Raw),
    ("d_shallow", E::HistoryRefused(Reason::Shallow)),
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
    ("d_bad_head", E::Open(Reason::GarbageHead)),
    ("d_bad_head_sym", E::Open(Reason::GarbageHead)),
    ("d_bad_packed", E::Open(Reason::BadPackedRefs)),
    ("d_gitlink_symlink", E::Open(Reason::Layout)),
    // Refused by what the question needs.
    (
        "d_split",
        E::Sections(&[
            ("status", Reason::SplitIndex),
            ("untracked", Reason::SplitIndex),
            ("staged_lost", Reason::SplitIndex),
        ]),
    ),
    (
        "d_sparse",
        E::Sections(&[
            ("status", Reason::SparseIndex),
            ("untracked", Reason::SparseIndex),
            ("staged_lost", Reason::SparseIndex),
        ]),
    ),
    (
        "d_bad_ref",
        E::Sections(&[("refs", Reason::BadRef), ("history", Reason::BadRef)]),
    ),
    (
        "d_missing_tree",
        E::Sections(&[
            ("status", Reason::MissingObject),
            ("staged_lost", Reason::MissingObject),
        ]),
    ),
    (
        "d_missing_parent",
        E::Sections(&[("history", Reason::MissingObject)]),
    ),
    (
        "d_bad_index",
        E::Sections(&[
            ("status", Reason::CorruptIndex),
            ("untracked", Reason::CorruptIndex),
            ("staged_lost", Reason::CorruptIndex),
        ]),
    ),
    (
        "d_trunc_index",
        E::Sections(&[
            ("status", Reason::CorruptIndex),
            ("untracked", Reason::CorruptIndex),
            ("staged_lost", Reason::CorruptIndex),
        ]),
    ),
    (
        "d_empty_index_file",
        E::Sections(&[
            ("status", Reason::CorruptIndex),
            ("untracked", Reason::CorruptIndex),
            ("staged_lost", Reason::CorruptIndex),
        ]),
    ),
    (
        "d_corrupt_loose",
        E::Sections(&[
            ("status", Reason::CorruptObject),
            ("staged_lost", Reason::CorruptObject),
        ]),
    ),
    (
        "d_pack_trailer",
        E::Sections(&[
            ("status", Reason::PackChecksum),
            ("history", Reason::PackChecksum),
        ]),
    ),
    (
        "d_idx_flip",
        E::Sections(&[
            ("status", Reason::PackChecksum),
            ("history", Reason::PackChecksum),
        ]),
    ),
    (
        "d_reflog_bad",
        E::Sections(&[
            ("reflogs", Reason::BadReflog),
            ("history", Reason::BadReflog),
        ]),
    ),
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
    let mut report = Vec::new();
    let mut failures = Vec::new();
    for (name, expect) in CASES {
        if let Err(f) = check_case(&root, name, expect, &mut report) {
            failures.push(f);
        }
    }
    for l in &report {
        println!("{l}");
    }
    assert!(failures.is_empty(), "\n{}\n", failures.join("\n"));
    protective_answers(&root);
}

/// Reflog-only work and the stash survive in the answers a protecting caller
/// asks for; checked against git on the repositories built for it.
fn protective_answers(root: &Path) {
    let r = open_repo(&root.join("d_reflog")).unwrap();
    let only = r
        .reflog_only(ReflogScope::Current, ReachOpts::default())
        .unwrap();
    let git_only = git_text(
        &root.join("d_reflog"),
        &[
            "rev-list",
            "--single-worktree",
            "--reflog",
            "--not",
            "--glob=refs/*",
        ],
    )
    .unwrap();
    assert!(only.count > 0, "the fixture must have reflog-only commits");
    assert_eq!(only.count as usize, git_only.lines().count());
    let r = open_repo(&root.join("d_stash")).unwrap();
    assert_eq!(r.stashes().unwrap().len(), 3);
    assert!(
        r.stashes().unwrap()[0].message.contains("WIP")
            || r.stashes().unwrap()[0].message.contains("On ")
    );
    // Linked worktrees: scope AllWorktrees sees at least what Current sees.
    let r = open_repo(&root.join("d_wt1")).unwrap();
    let cur = r
        .reflog_only(ReflogScope::Current, ReachOpts::default())
        .unwrap();
    let all = r
        .reflog_only(ReflogScope::AllWorktrees, ReachOpts::default())
        .unwrap();
    assert!(all.count >= cur.count);
    let ws = r.worktrees().unwrap();
    assert!(
        ws[0].is_main
            && ws
                .iter()
                .any(|w| w.is_current && w.id.as_deref() == Some("d_wt1"))
    );
    assert!(ws.iter().any(|w| w.locked.as_deref() == Some("because")));
}
