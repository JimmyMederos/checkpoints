//! Could `git checkout` write anything other than the raw blob bytes?
//!
//! `ws new` writes a commit's blobs verbatim. That equals what `git
//! checkout` writes only when no checkout-time conversion applies: no smudge
//! filter (LFS included), no `ident` expansion, no working-tree encoding, no
//! LF-to-CRLF conversion, symlinks written as links, no sparse checkout, no
//! submodule recursion. The attributes themselves are asked of git (`git
//! check-attr`, see `create::AttrCheck`); this module judges git's answers
//! ([`checked_reason`]) and the configuration as `git config -l -z` reports it
//! ([`parse_git_config`]). A false alarm costs time, a miss would cost bytes.
//!
//! What counts as harmless, so the common pinning rules (`* text=auto`,
//! `*.md text eol=lf`, `*.png binary`) keep the fast path on a platform whose
//! native line ending is LF:
//!
//! - `text`, `text=auto`, unset `text`, `crlf`, unset `crlf`, `crlf=input`,
//!   `eol=lf`: on checkout these convert only towards CRLF, and only when the
//!   output line ending is CRLF, which needs `eol=crlf`, `core.eol=crlf` or
//!   `core.autocrlf=true` (each of which is a reason to fall back).
//! - anything unset or unspecified.
//!
//! Every other value of `filter`, `ident`, `working-tree-encoding`, `eol`,
//! `text` or `crlf` is a reason.

/// Why the fast path is off, in words for the output.
pub type Reason = String;

/// The configuration facts that matter, read from `git config -l -z`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckoutConfig {
    /// `core.autocrlf` is true somewhere (or holds a value not understood).
    pub autocrlf: Option<Reason>,
    /// `core.eol = crlf` somewhere (or a value not understood).
    pub eol_crlf: bool,
    /// Some other setting that changes what a checkout writes.
    pub other: Option<Reason>,
}

fn truthy(value: Option<&str>) -> Option<bool> {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        // `key` alone (no `=`) is true in git config.
        None => Some(true),
        Some(v) => match v.as_str() {
            "true" | "yes" | "on" | "1" => Some(true),
            "false" | "no" | "off" | "0" | "" => Some(false),
            _ => None,
        },
    }
}

/// Parse `git config -l -z` output: entries end in NUL, each `name` LF
/// `value` (or a bare `name`, a boolean true). Unambiguous: a name holds no
/// LF and a value is read whole, `=` included (review 2, finding 3: the
/// line form `name=value` of `git var -l` cut `includeIf.onbranch:a=*.path`
/// at its first `=`).
///
/// The configuration is the one the PROJECT sees. The new
/// worktree has another git directory and another branch, so a conditional
/// include that could apply to one and not the other (`onbranch:`, a
/// `gitdir:` pattern that is not a plain directory prefix outside the common
/// directory, any condition this does not know) is a reason; so is
/// `attr.tree` (attributes read from another tree).
pub fn parse_git_config(text: &str, common_dir: &std::path::Path) -> CheckoutConfig {
    let mut config = CheckoutConfig::default();
    for entry in text.split('\0').filter(|e| !e.is_empty()) {
        let (key, value) = match entry.split_once('\n') {
            Some((k, v)) => (k, Some(v)),
            None => (entry, None),
        };
        let lower = key.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("includeif.") {
            let Some(condition) = rest.strip_suffix(".path") else {
                config.other = Some(format!(
                    "the configuration has a conditional include key this check does not \
                     read ({key})"
                ));
                continue;
            };
            {
                // The condition keeps its case in the original key.
                let original = &key["includeif.".len()..key.len() - ".path".len()];
                if !include_is_worktree_neutral(original, condition, common_dir) {
                    config.other = Some(format!(
                        "the configuration has a conditional include ({key}) that may apply \
                         to the new worktree and not to the project, or the other way round"
                    ));
                }
            }
            continue;
        }
        match lower.as_str() {
            "attr.tree" => {
                config.other =
                    Some("attr.tree is set, so git reads attributes from another tree".to_string());
            }
            "core.autocrlf" => {
                if value.map(|v| v.trim().eq_ignore_ascii_case("input")) == Some(true) {
                    continue;
                }
                match truthy(value) {
                    Some(false) => {}
                    Some(true) => {
                        config.autocrlf = Some(
                            "core.autocrlf is true, so git converts line endings to CRLF on \
                             checkout"
                                .to_string(),
                        )
                    }
                    None => {
                        config.autocrlf = Some(format!(
                            "core.autocrlf has a value this check does not understand ({:?})",
                            value.unwrap_or("")
                        ))
                    }
                }
            }
            "core.eol" => {
                let v = value.unwrap_or("").trim().to_ascii_lowercase();
                if !matches!(v.as_str(), "lf" | "native" | "") {
                    config.eol_crlf = true;
                }
            }
            "core.symlinks" => {
                if truthy(value) != Some(true) {
                    config.other = Some(
                        "core.symlinks is false, so git writes symbolic links as plain files"
                            .to_string(),
                    );
                }
            }
            "core.sparsecheckout" => {
                if truthy(value) != Some(false) {
                    config.other = Some("sparse checkout is on (core.sparseCheckout)".to_string());
                }
            }
            "submodule.recurse" if truthy(value) != Some(false) => {
                config.other = Some(
                    "submodule.recurse is on, so git would check out submodules too".to_string(),
                );
            }
            _ => {}
        }
    }
    config
}

/// Whether an `includeIf.<condition>.path` applies alike to the project and
/// to a new linked worktree of the same repository: `hasconfig:` (the same
/// configuration), or a `gitdir:` / `gitdir/i:` plain absolute directory
/// prefix (ending in `/`, no glob, `~/` allowed) that does not lie inside the
/// common directory (every git directory of the repository is the common
/// directory or below it).
fn include_is_worktree_neutral(original: &str, lower: &str, common_dir: &std::path::Path) -> bool {
    if lower.starts_with("hasconfig:") {
        return true;
    }
    let pattern = if let Some(p) = lower.strip_prefix("gitdir/i:") {
        p
    } else if lower.starts_with("gitdir:") {
        &original["gitdir:".len()..]
    } else {
        return false;
    };
    if !pattern.ends_with('/') || pattern.contains(['*', '?', '[', '\\']) {
        return false;
    }
    let expanded = match pattern.strip_prefix("~/") {
        Some(rest) => match std::env::var_os("HOME") {
            Some(home) => std::path::Path::new(&home).join(rest),
            None => return false,
        },
        None if pattern.starts_with('/') => std::path::PathBuf::from(pattern),
        None => return false,
    };
    let common = checkpoint_fs::ntfs::canonicalize_plain(common_dir)
        .unwrap_or_else(|_| common_dir.to_path_buf());
    let lower_common = common.to_string_lossy().to_ascii_lowercase();
    let lower_pattern = expanded.to_string_lossy().to_ascii_lowercase();
    !(expanded.starts_with(&common) || lower_pattern.starts_with(&lower_common))
}

/// Why this attribute token could make checkout write something other than
/// the blob, given the configuration; `None` when it cannot.
fn token_reason(token: &str, eol_crlf: bool) -> Option<Reason> {
    if token.starts_with('-') || token.starts_with('!') {
        // Unset or unspecified: never a conversion (`-text` turns
        // conversion off).
        return None;
    }
    let (name, value) = match token.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (token, None),
    };
    let says = |why: &str| Some(format!("attribute `{token}` {why}"));
    match name {
        "filter" => says("runs a filter driver on checkout"),
        "ident" => says("expands $Id$ on checkout"),
        "working-tree-encoding" => says("re-encodes the file on checkout"),
        "eol" => match value {
            Some("lf") => None,
            _ => says("can write CRLF line endings"),
        },
        "text" => match value {
            None | Some("auto") if !eol_crlf => None,
            None | Some("auto") => says("converts to CRLF because core.eol is crlf"),
            Some(_) => says("has a value this check does not understand"),
        },
        "crlf" => match value {
            None if !eol_crlf => None,
            Some("input") => None,
            None => says("converts to CRLF because core.eol is crlf"),
            Some(_) => says("has a value this check does not understand"),
        },
        _ => None,
    }
}

/// Why an attribute as `git check-attr` reports it for one path (`attr`,
/// and `value`: `unspecified`, `set`, `unset` or the value) makes checkout
/// write something other than the blob, given `core.eol`; `None` when it
/// cannot.
pub fn checked_reason(attr: &str, value: &str, eol_crlf: bool) -> Option<Reason> {
    let token = match value {
        "unspecified" | "unset" => return None,
        "set" => attr.to_string(),
        other => format!("{attr}={other}"),
    };
    token_reason(&token, eol_crlf)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lines `name=value` as `git config -l -z` would print them.
    fn parse_git_var_t(text: &str) -> CheckoutConfig {
        let z: String = text
            .lines()
            .map(|l| match l.split_once('=') {
                Some((k, v)) => format!("{k}\n{v}\0"),
                None => format!("{l}\0"),
            })
            .collect();
        parse_git_config(&z, std::path::Path::new("/nonexistent/repo/.git"))
    }

    #[test]
    fn a_condition_with_an_equals_sign_is_still_a_condition() {
        let z = "includeif.onbranch:agent=*.path\n/inc\0";
        let c = parse_git_config(z, std::path::Path::new("/nonexistent/repo/.git"));
        assert!(c.other.is_some());
        let c = parse_git_config(
            "includeif.gitdir:/x/.where\n/inc\0",
            std::path::Path::new("/r"),
        );
        assert!(c.other.is_some(), "an include key that is not .path");
    }

    #[test]
    fn conditional_includes_that_may_differ_are_reasons() {
        for key in [
            "includeif.onbranch:agent-*.path=/x",
            "includeIf.gitdir:**/worktrees/**.path=/x",
            "includeif.gitdir:/nonexistent/repo/.git/worktrees/.path=/x",
            "includeif.gitdir:relative/.path=/x",
            "includeif.gitdir:/abs/no-slash.path=/x",
            "includeif.weird:thing.path=/x",
            "attr.tree=HEAD",
        ] {
            assert!(parse_git_var_t(key).other.is_some(), "{key}");
        }
        for key in [
            "includeif.gitdir:/home/someone/src/.path=/x",
            "includeif.gitdir/i:/HOME/someone/SRC/.path=/x",
            "includeif.hasconfig:remote.*.url:https://x/**.path=/x",
        ] {
            assert!(parse_git_var_t(key).other.is_none(), "{key}");
        }
    }

    #[test]
    fn check_attr_answers() {
        assert_eq!(checked_reason("text", "auto", false), None);
        assert_eq!(checked_reason("text", "set", false), None);
        assert_eq!(checked_reason("eol", "lf", false), None);
        assert_eq!(checked_reason("filter", "unspecified", false), None);
        assert_eq!(checked_reason("crlf", "input", false), None);
        assert!(checked_reason("eol", "crlf", false).is_some());
        assert!(checked_reason("filter", "lfs", false).is_some());
        assert!(checked_reason("ident", "set", false).is_some());
        assert!(checked_reason("working-tree-encoding", "UTF-16", false).is_some());
        assert!(checked_reason("text", "auto", true).is_some());
        assert!(checked_reason("text", "unset", true).is_none());
    }

    #[test]
    fn git_var_settings() {
        let c = parse_git_var_t(
            "filter.lfs.smudge=git-lfs smudge -- %f\ncore.autocrlf=input\ncore.eol=lf\n\
             GIT_ATTR_SYSTEM=/etc/gitattributes\nGIT_ATTR_GLOBAL=/h/.config/git/attributes\n",
        );
        assert_eq!(c.autocrlf, None);
        assert!(!c.eol_crlf);
        assert_eq!(c.other, None);
        assert!(parse_git_var_t("core.autocrlf=true\n").autocrlf.is_some());
        assert!(parse_git_var_t("core.autocrlf\n").autocrlf.is_some());
        assert!(parse_git_var_t("core.autocrlf=maybe\n").autocrlf.is_some());
        assert!(parse_git_var_t("core.autocrlf=false\n").autocrlf.is_none());
        assert!(parse_git_var_t("core.eol=crlf\n").eol_crlf);
        assert!(parse_git_var_t("core.symlinks=false\n").other.is_some());
        assert!(parse_git_var_t("core.symlinks=true\n").other.is_none());
        assert!(parse_git_var_t("core.sparsecheckout=true\n")
            .other
            .is_some());
        assert!(parse_git_var_t("submodule.recurse=true\n").other.is_some());
        // A global filter definition alone converts nothing.
        assert_eq!(
            parse_git_var_t("filter.lfs.process=git-lfs filter-process\n"),
            CheckoutConfig::default()
        );
    }
}
