//! Owner operations are deliberately independent of ckpt's ownership verdict.

use super::worlds::{World, write};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Nothing,
    StageEdit,
    Commit,
    DeleteTree,
}

impl Action {
    pub const ALL: [Self; 4] = [
        Self::Nothing,
        Self::StageEdit,
        Self::Commit,
        Self::DeleteTree,
    ];
}

#[derive(Default)]
pub struct Owner {
    pub files: Vec<(PathBuf, Vec<u8>)>,
    pub file_modes: BTreeMap<PathBuf, u32>,
    pub staged: Option<String>,
    pub staged_entry: Option<String>,
    pub commit: Option<String>,
    pub completed: bool,
    pub refusal: Option<String>,
}

pub fn git_works(w: &World) -> bool {
    fs::symlink_metadata(w.target.join(".git")).is_ok_and(|m| m.is_file() || m.is_dir())
        && w.git(&w.target, &["rev-parse", "--verify", "-q", "HEAD"])
            .code
            == 0
}

pub fn apply(w: &World, action: Action) -> Result<Owner, String> {
    let mut owner = Owner::default();
    match action {
        Action::Nothing => {}
        Action::DeleteTree => {
            if !w.target.is_dir() {
                return Err("target does not yet exist".into());
            }
            fs::remove_dir_all(&w.target).expect("owner removes own tree");
        }
        Action::StageEdit | Action::Commit => {
            if !git_works(w) {
                return Err("git does not yet work in target".into());
            }
            let index_lock = w.git(&w.target, &["rev-parse", "--git-path", "index.lock"]);
            let path = PathBuf::from(index_lock.text.trim());
            let path = if path.is_absolute() {
                path
            } else {
                w.target.join(path)
            };
            if index_lock.code != 0 || path.exists() {
                return Err("git index is locked; owner cannot stage".into());
            }
            let name = if action == Action::StageEdit {
                "owner-staged.txt"
            } else {
                "owner-commit.txt"
            };
            let bytes = b"the owner's bytes\n";
            write(&w.target, name, bytes);
            owner.files.push((w.target.join(name), bytes.to_vec()));
            owner.file_modes.insert(
                w.target.join(name),
                fs::symlink_metadata(w.target.join(name)).unwrap().mode() & 0o7777,
            );
            let added = w.git(&w.target, &["add", "--", name]);
            // Even a failed command can leave a staged entry. Capture only
            // this owner's path; never bless the crash's entire index.
            let entry = w.git(&w.target, &["ls-files", "--stage", "--", name]);
            if entry.code == 0 && !entry.text.trim().is_empty() {
                owner.staged = Some(name.to_owned());
                owner.staged_entry = Some(entry.text.clone());
            }
            if added.code != 0 {
                owner.refusal = Some(format!("git add exited {}: {}", added.code, added.text));
                return Ok(owner);
            }
            if owner.staged.is_none() {
                owner.refusal = Some(format!(
                    "git add succeeded but its staged entry is unreadable (exit {}): {}",
                    entry.code, entry.text
                ));
                return Ok(owner);
            }
            if action == Action::Commit {
                let committed = w.git(&w.target, &["commit", "-q", "-m", "owner commit"]);
                if committed.code != 0 {
                    owner.refusal = Some(format!(
                        "git commit exited {}: {}",
                        committed.code, committed.text
                    ));
                    return Ok(owner);
                }
                let head = w.git(&w.target, &["rev-parse", "HEAD"]);
                if head.code != 0 || head.text.trim().is_empty() {
                    owner.refusal = Some(format!(
                        "git commit succeeded but HEAD is unreadable (exit {}): {}",
                        head.code, head.text
                    ));
                    return Ok(owner);
                }
                owner.commit = Some(head.text.trim().to_owned());
                owner.staged = None;
                owner.staged_entry = None;
            }
        }
    }
    owner.completed = true;
    Ok(owner)
}

pub fn kept(w: &World, owner: &Owner) -> Vec<String> {
    let mut broken = Vec::new();
    for (path, bytes) in &owner.files {
        let mode_kept = fs::symlink_metadata(path)
            .is_ok_and(|m| m.is_file() && owner.file_modes.get(path) == Some(&(m.mode() & 0o7777)));
        if fs::read(path).as_ref().ok() != Some(bytes) || !mode_kept {
            broken.push(format!(
                "R1 owner's bytes changed or vanished: {}",
                path.display()
            ));
        }
    }
    if let Some(commit) = &owner.commit {
        let refs = w.git(
            &w.project,
            &["for-each-ref", "--contains", commit, "--format=%(refname)"],
        );
        if refs.code != 0 || refs.text.trim().is_empty() {
            broken.push(format!(
                "R1 owner's commit {commit} is on no ref: {}",
                refs.text
            ));
        }
    }
    if let Some(path) = &owner.staged {
        if !git_works(w) {
            broken.push("R1 git no longer works where the owner staged work".into());
        } else {
            let staged = w.git(
                &w.target,
                &["diff", "--cached", "--name-only", "HEAD", "--", path],
            );
            let blob = w.git(&w.target, &["show", &format!(":{path}")]);
            let entry = w.git(&w.target, &["ls-files", "--stage", "--", path]);
            if staged.code != 0
                || staged.text.trim() != path
                || blob.code != 0
                || blob.text.as_bytes() != b"the owner's bytes\n"
                || entry.code != 0
                || Some(&entry.text) != owner.staged_entry.as_ref()
            {
                broken.push(format!(
                    "R1 owner's staged entry changed: {path}: {} {}",
                    staged.text, blob.text
                ));
            }
        }
    }
    broken
}
