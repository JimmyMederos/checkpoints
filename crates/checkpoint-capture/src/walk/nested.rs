//! Is a directory below the root a linked Git worktree?
//!
//! `git worktree add .claude/worktrees/x` puts another checkout inside the
//! project: somebody else's working tree, with its own branch and its own
//! checkpoints, not files of this project. It is told by its `.git`, a FILE
//! that names `<repository>/worktrees/<id>`. A submodule's names
//! `<repository>/modules/<name>`, and a clone's `.git` is a directory: both
//! are project content.

use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind, RootedDir};

/// What a `.git` that is not a directory says about the directory it is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Nested {
    /// A linked worktree.
    Worktree,
    /// It cannot be read, or says nothing Git writes.
    CannotTell,
}

/// A path and the `gitdir: ` before it.
const GIT_FILE: ByteBudget = ByteBudget {
    role: "git-file",
    bytes: 16 * 1024,
};

/// `rel` holds `listing`. `None`: not a linked worktree.
pub(super) fn nested_worktree<D: DirHandle + Sync>(
    root: &RootedDir<D>,
    dir: &D,
    rel: &str,
    listing: &[DirEntryInfo],
) -> Option<Nested> {
    let folds = cfg!(any(windows, target_os = "macos"));
    let dot = listing
        .iter()
        .find(|e| e.name == ".git" || (folds && e.name.eq_ignore_ascii_case(".git")))?;
    let name = dot.name.to_str()?;
    let at = format!("{rel}/{name}");
    let kind = match dot.kind {
        EntryKind::Unknown => match root.walk_metadata(dir, name, &at) {
            Ok(meta) => meta?.kind,
            Err(_) => return Some(Nested::CannotTell),
        },
        kind => kind,
    };
    match kind {
        EntryKind::Dir => None,
        EntryKind::File => match root.read_file_bounded(&at, GIT_FILE) {
            Ok(text) => classify(&text?),
            Err(_) => Some(Nested::CannotTell),
        },
        _ => Some(Nested::CannotTell),
    }
}

fn classify(text: &[u8]) -> Option<Nested> {
    let line = text.split(|&b| b == b'\n').next().unwrap_or_default();
    let Some(path) = std::str::from_utf8(line)
        .ok()
        .and_then(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return Some(Nested::CannotTell);
    };
    let parts: Vec<&str> = path
        .split(|c| c == '/' || (cfg!(windows) && c == '\\'))
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let [repository @ .., "worktrees", _id] = parts.as_slice() else {
        return None;
    };
    // `.git/modules/a/worktrees/b` is a worktree of the submodule `a` or the
    // submodule `a/worktrees/b`.
    let submodules = repository
        .iter()
        .skip_while(|part| **part != ".git")
        .any(|part| *part == "modules");
    Some(if submodules {
        Nested::CannotTell
    } else {
        Nested::Worktree
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_git_file_that_names_a_worktree_entry_is_a_linked_worktree() {
        let told = |text: &str| classify(text.as_bytes());
        for text in [
            "gitdir: /home/u/proj/.git/worktrees/w1\n",
            "gitdir: ../../../.git/worktrees/w1",
            "gitdir: /srv/bare.git/worktrees/w1/\n",
            "gitdir: C:/proj/.git/worktrees/modules\n",
            "gitdir: /home/u/modules/proj/.git/worktrees/w1\n",
        ] {
            assert_eq!(told(text), Some(Nested::Worktree), "{text}");
        }
        for text in [
            "gitdir: ../.git/modules/lib\n",
            "gitdir: /p/.git/worktrees/w1/modules/lib\n",
            "gitdir: /elsewhere/separate.git\n",
        ] {
            assert_eq!(told(text), None, "{text}");
        }
        for text in [
            "",
            "gitdir:\n",
            "not a git file\n",
            "gitdir: /p/.git/modules/lib/worktrees/x\n",
        ] {
            assert_eq!(told(text), Some(Nested::CannotTell), "{text}");
        }
        assert_eq!(classify(b"gitdir: /\xff/x\n"), Some(Nested::CannotTell));
    }
}
