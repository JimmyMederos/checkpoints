//! The `.ckptignore` in the directory now, as a plan carries it.
//!
//! The restore may replace that file, so the patterns are read once, when the
//! plan is made. They are recorded in the intent: `--continue` and `--abort`
//! go by them as well as by the file they find.

use checkpoint_capture::ignore::is_ignored;
use checkpoint_fs::apfs::ApfsNamePolicy;
use checkpoint_fs::ntfs::fold_for_ntfs;

use crate::announce::Announcement;
use crate::ignored::rules;

/// See [`super::RestorePlan::current_ignore`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CurrentIgnore {
    pub patterns: Vec<String>,
    /// How many paths are left alone for these patterns alone (the
    /// checkpoint's own do not cover them). A directory is one path.
    pub left_alone: usize,
}

impl CurrentIgnore {
    /// Put into the announcement what these patterns mean for it: how much is
    /// left alone, and which files the restore replaces or removes although
    /// they are named, each with the pattern that names it. `fold`: the
    /// destination opens one spelling under another, so the file there may be
    /// named although the checkpoint's spelling of it is not.
    pub(super) fn apply_to(
        &self,
        announcement: &mut Announcement,
        apfs: Option<ApfsNamePolicy>,
        fold: bool,
    ) {
        announcement.left_by_current_ignore = self.left_alone;
        let spelled = |text: &str| match fold {
            true => fold_for_ntfs(text),
            false => text.to_string(),
        };
        let sets: Vec<_> = self
            .patterns
            .iter()
            .map(|pattern| (pattern, rules(&[spelled(pattern)], apfs)))
            .collect();
        let overwritten = announcement.overwrites.iter().map(|row| &row.path);
        let deleted = announcement.deletes.iter().map(|row| &row.path);
        let mut replaced: Vec<(String, String)> = overwritten
            .chain(deleted)
            .filter_map(|path| {
                let name = spelled(path);
                let (pattern, _) = sets.iter().find(|(_, set)| is_ignored(&name, set))?;
                Some((path.clone(), pattern.to_string()))
            })
            .collect();
        replaced.sort();
        announcement.replaces_ignored = replaced;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::announce::OverwriteRow;

    /// The checkpoint holds `.env`, the directory has `.ENV`, and that is how
    /// `.ckptignore` spells it.
    #[test]
    fn a_file_named_under_another_spelling_counts_where_names_fold() {
        let current = CurrentIgnore {
            patterns: vec!["*.log".to_string(), ".ENV".to_string()],
            left_alone: 0,
        };
        for (fold, expected) in [
            (true, vec![(".env".into(), ".ENV".into())]),
            (false, vec![]),
        ] {
            let mut announcement = Announcement {
                overwrites: vec![OverwriteRow {
                    path: ".env".to_string(),
                    bytes_at_risk: 1,
                    new_size: Some(1),
                    is_link: false,
                }],
                ..Default::default()
            };
            current.apply_to(&mut announcement, None, fold);
            assert_eq!(announcement.replaces_ignored, expected);
        }
    }
}
