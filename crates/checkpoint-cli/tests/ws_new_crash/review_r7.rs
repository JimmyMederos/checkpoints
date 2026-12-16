//! Review round 7 reproductions.

use super::*;

fn ckpt_locks(w: &World) -> Vec<String> {
    let common = w.proj().join(".git").join("worktrees");
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&common) {
        for e in entries.flatten() {
            if let Ok(text) = std::fs::read_to_string(e.path().join("locked")) {
                if text.starts_with("ckpt ") {
                    out.push(format!("{}: {}", e.path().display(), text.trim()));
                }
            }
        }
    }
    out
}

/// The state a `git worktree repair` that failed (or a kill just before
/// it) leaves: attach moved the `.git` into the tree and removed the
/// scratch BEFORE `repair`, so the registration's `gitdir` still names
/// `<scratch>/<name>/.git`, whose parent is gone.
#[cfg(unix)]
fn repair_not_run(w: &World) -> std::path::PathBuf {
    kill(w, "ws-new:published", &[]);
    let ws = w.ws("agent");
    let scratch = w
        .ws_root_names()
        .into_iter()
        .find(|n| n.ends_with("-git"))
        .expect("the git scratch");
    let root = ws.parent().unwrap().to_path_buf();
    std::fs::rename(root.join(&scratch).join("slot-01/.git"), ws.join(".git")).unwrap();
    std::fs::remove_dir(root.join(&scratch).join("slot-01")).unwrap();
    std::fs::remove_dir(root.join(&scratch)).unwrap();
    assert_eq!(ckpt_locks(w).len(), 1, "the run's lock is on");
    ws
}

/// R7-3: a fast run stopped after the attach (`ws-new:attached-record-
/// unfinished`); the marker went. Round 7 found `--continue` advising a
/// move-away and `--continue` again, which then met `ws/new-staging-refused`.
/// Since round 8 ckpt's lock stays on until the record is ready, so the
/// registration is provably this run's: `--continue` writes the marker again
/// and finishes, with no staging refusal and no lock left.
#[test]
fn review_r7_continue_advice_after_the_attach_leads_to_a_staging_refusal() {
    let w = World::new("rv7-move-attached");
    kill(&w, "ws-new:placed-recorded", &[]);
    let ws = w.ws("agent");
    std::fs::remove_file(ws.join(".checkpoint-workspace")).unwrap();
    let out = w.ckpt(&["ws", "new", "agent", "--continue"]);
    let said = format!("{}{}", out.stdout, out.stderr);
    eprintln!("continue exit {} {}: {said}", out.code, out.code_word());
    assert_ne!(out.code_word(), "ws/new-staging-refused", "{said}");
    // Since the atomic registration a placed tree without this run's
    // marker is not proof enough (design section 4): only `--abandon` is
    // named, and it lets go with no staging refusal and no lock left.
    assert_eq!(out.code_word(), "ws/new-not-ours", "{said}");
    assert!(
        said.contains("--abandon") && !said.contains("--continue again"),
        "{said}"
    );
    let out = w.ckpt(&["ws", "new", "agent", "--abandon"]);
    assert_eq!(out.code, 0, "{}{}", out.stdout, out.stderr);
    assert!(creating(&w).is_empty());
    assert!(ckpt_locks(&w).is_empty(), "{:?}", ckpt_locks(&w));
    assert_eq!(w.git(&ws, &["status", "--porcelain"]), "");
}
