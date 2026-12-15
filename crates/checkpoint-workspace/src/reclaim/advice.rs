//! The commands a reclaim tells its user to run, where Windows needs another
//! one than Linux: a verb this build refuses there is never advised, and a
//! shell command is PowerShell's.

use std::path::Path;

/// `text` as one argument of the shell the advice is for.
pub(crate) fn quoted(text: &str) -> String {
    if cfg!(windows) {
        format!("'{}'", text.replace('\'', "''"))
    } else {
        crate::restore::git::q(text)
    }
}

/// `text` as [`move_back`] takes it where it has always been quoted: for a
/// POSIX shell here, by `move_back` itself on Windows.
pub(super) fn posix(text: &str) -> String {
    if cfg!(windows) {
        text.to_string()
    } else {
        quoted(text)
    }
}

/// Move the tree `from` back to `to`.
pub(super) fn move_back(from: &str, to: &str) -> String {
    if cfg!(windows) {
        format!(
            "Move-Item -LiteralPath {} -Destination {}",
            quoted(from),
            quoted(to)
        )
    } else {
        format!("mv {from} {to}")
    }
}

/// Remove the folder `path` with everything in it.
pub(super) fn remove_folder(path: &str) -> String {
    if cfg!(windows) {
        format!("Remove-Item -Recurse -Force -LiteralPath {}", quoted(path))
    } else {
        format!("rm -rf -- {}", quoted(path))
    }
}

/// The tree is not where its record says.
pub(super) fn tree_moved(recorded: &str) -> String {
    if cfg!(windows) {
        format!("if it moved, move it back to {recorded}")
    } else {
        "if it moved, `ckpt ws adopt <new path>` follows it".to_string()
    }
}

/// The recorded path leads to a tree at `now`.
pub(super) fn path_resolves_elsewhere(recorded: &str, now: &Path) -> String {
    let now = now.display();
    if cfg!(windows) {
        format!(
            "{recorded} now resolves to {now} (a link or a moved folder on the way to it), so \
             nothing was changed; put the workspace back at its registered path first"
        )
    } else {
        format!(
            "{recorded} now resolves to {now}, not the registered {recorded}; `ckpt ws adopt` \
             the new location first"
        )
    }
}

/// The tree at `path` has lost its marker.
pub(super) fn marker_missing(path: &str) -> String {
    if cfg!(windows) {
        "Windows cannot repair that yet (`ws adopt` runs on Linux only): save what you need \
         from it and remove the folder yourself"
            .to_string()
    } else {
        format!("`ckpt ws adopt {path}` repairs it")
    }
}

/// How an unfinished `ws new` of `name` is ended.
pub(super) fn unfinished_new(name: &str) -> String {
    if cfg!(windows) {
        "Windows cannot finish or undo that yet (`--continue` and `--abandon` run on Linux \
         only), so it cannot be reclaimed"
            .to_string()
    } else {
        format!(
            "finish it with `ckpt ws new {name} --continue` (or undo it with `--abandon`) before \
             reclaiming it"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_is_told_powershell_commands_and_no_verb_it_refuses() {
        assert_eq!(quoted(r"C:\it's"), r"'C:\it''s'");
        let all = [
            move_back(r"C:\a b", r"C:\c"),
            remove_folder(r"C:\a b"),
            tree_moved(r"C:\a"),
            path_resolves_elsewhere(r"C:\a", Path::new(r"C:\b")),
            marker_missing(r"C:\a"),
            unfinished_new("w"),
        ];
        for text in all {
            for refused in [
                "`ckpt ws adopt",
                "`ckpt ws new",
                "`ckpt ws restore",
                "mv ",
                "rm ",
            ] {
                assert!(!text.contains(refused), "{text}");
            }
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn the_other_platforms_keep_their_words() {
        assert_eq!(move_back("/t/x", "/w"), "mv /t/x /w");
        assert_eq!(remove_folder("/a b"), "rm -rf -- '/a b'");
        assert_eq!(
            path_resolves_elsewhere("/a", Path::new("/b")),
            "/a now resolves to /b, not the registered /a; `ckpt ws adopt` the new location first"
        );
    }
}
