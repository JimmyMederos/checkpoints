//! The branch that a `ws new` made, on Windows: its log says which run made it,
//! so that letting go of the run can take it away again when nothing else
//! happened to it.

use std::path::Path;

use crate::register::gitio::{self, Answer};

/// What the log of the branch says of the run whose private registration is
/// `private`: no other run has the same.
pub(crate) fn branch_made_by(private: &Path) -> String {
    let op = private
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!(
        "ckpt ws new: made by {}",
        op.trim_start_matches(".ckpt-wsnew-")
    )
}

/// Does `log`, the whole log of a branch, say that the run of `message` made it
/// at `commit`, and nothing more?
fn made_once(log: &str, commit: &str, message: &str) -> bool {
    let mut lines = log.lines();
    let (Some(line), None) = (lines.next(), lines.next()) else {
        return false;
    };
    let Some((head, said)) = line.split_once('\t') else {
        return false;
    };
    let mut ids = head.split(' ');
    let (old, new) = (ids.next().unwrap_or(""), ids.next().unwrap_or(""));
    !old.is_empty() && old.bytes().all(|b| b == b'0') && new == commit && said == message
}

/// Remove `branch`, which the run whose private registration was `private` made
/// at `commit`, when nothing else happened to it: no worktree has it, and its
/// log has that run's one line. Git compares the commit as it removes it. `Err`:
/// why the branch is kept.
pub(crate) fn take_branch_back(
    common: &Path,
    branch: &str,
    commit: &str,
    private: &Path,
) -> Result<(), String> {
    match super::branch_in_use(common, branch, None) {
        Answer::Yes(None) => {}
        Answer::Yes(Some(other)) => {
            return Err(format!("{} has it checked out", other.display()));
        }
        Answer::No => return Err("git did not say whether a worktree has it".to_string()),
        Answer::Unknown(why) => return Err(why),
    }
    let log = common.join("logs").join("refs").join("heads").join(branch);
    match gitio::read_small(&log) {
        Ok(Some(log)) if made_once(&log, commit, &branch_made_by(private)) => {}
        Ok(Some(_)) => return Err("its log shows more than its making".to_string()),
        Ok(None) => return Err("it has no log that shows who made it".to_string()),
        Err(why) => return Err(why),
    }
    let full = format!("refs/heads/{branch}");
    gitio::write(common, &[], None, &["update-ref", "-d", &full, commit]).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_branch_with_the_one_line_of_the_run_is_its_own() {
        let private = Path::new("g")
            .join("ckpt-staging")
            .join(".ckpt-wsnew-ws-01-ab");
        let message = branch_made_by(&private);
        assert_eq!(message, "ckpt ws new: made by ws-01-ab");
        let line =
            |old: &str, new: &str, said: &str| format!("{old} {new} N <m> 1 +0000\t{said}\n");
        let made = line("0000", "c1", &message);
        assert!(made_once(&made, "c1", &message));
        for other in [
            String::new(),
            line("0000", "c2", &message),
            line("c0", "c1", &message),
            line("0000", "c1", "branch: Created from HEAD"),
            format!("{made}{}", line("c1", "c2", "commit: mine")),
            // Moved away and back.
            format!("{made}{}{}", line("c1", "c2", "x"), line("c2", "c1", "y")),
        ] {
            assert!(!made_once(&other, "c1", &message), "{other}");
        }
    }
}
