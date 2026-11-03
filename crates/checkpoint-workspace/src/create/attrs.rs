//! Could `git checkout` write anything other than the raw blob bytes?
//!
//! `ws new` writes a commit's blobs verbatim. That equals what `git
//! checkout` writes only when no checkout-time conversion applies: no smudge
//! filter (LFS included), no `ident` expansion, no working-tree encoding, no
//! LF-to-CRLF conversion, symlinks written as links, no sparse checkout, no
//! submodule recursion. This module decides that question conservatively from
//! git's configuration (every level, as `git var -l` reports it, includes
//! resolved) and from every attributes source git would read (each
//! `.gitattributes` in the tree, `info/attributes`, the global and the system
//! file). Any line it cannot rule out is a reason to let git do the checkout
//! (the slow path); a false alarm costs time, a miss would cost bytes.
//!
//! What counts as harmless, so the common pinning rules (`* text=auto`,
//! `*.md text eol=lf`, `*.png binary`) keep the fast path on a platform whose
//! native line ending is LF:
//!
//! - `text`, `text=auto`, `-text`, `crlf`, `-crlf`, `crlf=input`, `eol=lf`:
//!   on checkout these convert only towards CRLF, and only when the output
//!   line ending is CRLF, which needs `eol=crlf`, `core.eol=crlf` or
//!   `core.autocrlf=true` (each of which is a reason to fall back).
//! - any attribute git does not use for conversion (`diff`, `merge`,
//!   `linguist-*`, `export-ignore`, ...), and anything unset (`-x`) or
//!   unspecified (`!x`) except as listed.
//!
//! Everything else that names `filter`, `ident`, `working-tree-encoding`,
//! `eol`, `text` or `crlf` is a reason.

/// Why the fast path is off, in words for the output.
pub type Reason = String;

/// The configuration facts that matter, read from `git var -l`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckoutConfig {
    /// `core.autocrlf` is true somewhere (or holds a value not understood).
    pub autocrlf: Option<Reason>,
    /// `core.eol = crlf` somewhere (or a value not understood).
    pub eol_crlf: bool,
    /// Some other setting that changes what a checkout writes.
    pub other: Option<Reason>,
    /// The global and system attributes files git reads, as git names them.
    pub attribute_files: Vec<String>,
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

/// Parse `git var -l` output. Each line is `name=value` (or a bare `name`);
/// a value with a newline in it can make a later line look like another key,
/// which can only add reasons or attribute files here, never remove one.
pub fn parse_git_var(text: &str) -> CheckoutConfig {
    let mut config = CheckoutConfig::default();
    for line in text.lines() {
        let (key, value) = match line.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (line, None),
        };
        let lower = key.to_ascii_lowercase();
        match lower.as_str() {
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
            "submodule.recurse" => {
                if truthy(value) != Some(false) {
                    config.other = Some(
                        "submodule.recurse is on, so git would check out submodules too"
                            .to_string(),
                    );
                }
            }
            _ => {
                if key == "GIT_ATTR_GLOBAL" || key == "GIT_ATTR_SYSTEM" {
                    if let Some(path) = value.filter(|v| !v.is_empty()) {
                        config.attribute_files.push(path.to_string());
                    }
                }
            }
        }
    }
    config
}

/// The attribute tokens of one attributes line: everything after the
/// pattern (or after the macro name of an `[attr]` line). Comments and
/// blank lines have none.
fn attribute_tokens(line: &str) -> Vec<&str> {
    let line = line.trim_start_matches([' ', '\t', '\r', '\n']);
    if line.is_empty() || line.starts_with('#') {
        return Vec::new();
    }
    let rest = if let Some(quoted) = line.strip_prefix('"') {
        // A C-quoted pattern: skip to the closing quote (backslash escapes
        // one character). An unterminated quote leaves the whole line as
        // tokens, which can only add reasons.
        let bytes = quoted.as_bytes();
        let mut i = 0;
        let mut end = None;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b'"' => {
                    end = Some(i + 1);
                    break;
                }
                _ => i += 1,
            }
        }
        match end {
            Some(end) => &quoted[end.min(quoted.len())..],
            None => line,
        }
    } else {
        match line.find([' ', '\t', '\r']) {
            Some(at) => &line[at..],
            None => "",
        }
    };
    rest.split([' ', '\t', '\r', '\n'])
        .filter(|t| !t.is_empty())
        .collect()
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

/// The first reason in one attributes file's text, if any. `source` names
/// the file for the message.
pub fn scan_attributes(text: &[u8], source: &str, eol_crlf: bool) -> Option<Reason> {
    let text = String::from_utf8_lossy(text);
    for (number, line) in text.split('\n').enumerate() {
        for token in attribute_tokens(line) {
            if let Some(why) = token_reason(token, eol_crlf) {
                return Some(format!("{source}:{}: {why}", number + 1));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harmless_rules_keep_the_fast_path() {
        let text = b"# comment\n\n* text=auto\n*.md text eol=lf\n*.png binary\n\
                     *.rs diff=rust linguist-generated -text\nsrc/** text eol=lf\n\
                     [attr]mine -diff -merge\n\"a b\" -filter !ident\n";
        assert_eq!(scan_attributes(text, "x", false), None);
    }

    #[test]
    fn each_conversion_is_a_reason() {
        for line in [
            "*.bin filter=lfs diff=lfs merge=lfs -text",
            "* filter",
            "*.c ident",
            "*.txt working-tree-encoding=UTF-16",
            "*.bat eol=crlf",
            "*.x eol",
            "*.y text=weird",
            "*.z crlf=yes",
            "[attr]lfsish filter=lfs",
            "\"quoted name\" filter=x",
            "\"unterminated filter=x",
        ] {
            assert!(
                scan_attributes(line.as_bytes(), "f", false).is_some(),
                "{line}"
            );
        }
        // core.eol = crlf turns plain text rules into conversions.
        assert!(scan_attributes(b"* text=auto", "f", true).is_some());
        assert!(scan_attributes(b"* crlf", "f", true).is_some());
        assert!(scan_attributes(b"* -text", "f", true).is_none());
        assert!(scan_attributes(b"* eol=lf", "f", true).is_none());
    }

    #[test]
    fn the_reason_names_the_file_and_line() {
        let why =
            scan_attributes(b"*.md text\n*.png filter=lfs\n", "a/.gitattributes", false).unwrap();
        assert!(why.starts_with("a/.gitattributes:2:"), "{why}");
        assert!(why.contains("filter=lfs"));
    }

    #[test]
    fn git_var_settings() {
        let c = parse_git_var(
            "filter.lfs.smudge=git-lfs smudge -- %f\ncore.autocrlf=input\ncore.eol=lf\n\
             GIT_ATTR_SYSTEM=/etc/gitattributes\nGIT_ATTR_GLOBAL=/h/.config/git/attributes\n",
        );
        assert_eq!(c.autocrlf, None);
        assert!(!c.eol_crlf);
        assert_eq!(c.other, None);
        assert_eq!(
            c.attribute_files,
            ["/etc/gitattributes", "/h/.config/git/attributes"]
        );
        assert!(parse_git_var("core.autocrlf=true\n").autocrlf.is_some());
        assert!(parse_git_var("core.autocrlf\n").autocrlf.is_some());
        assert!(parse_git_var("core.autocrlf=maybe\n").autocrlf.is_some());
        assert!(parse_git_var("core.autocrlf=false\n").autocrlf.is_none());
        assert!(parse_git_var("core.eol=crlf\n").eol_crlf);
        assert!(parse_git_var("core.symlinks=false\n").other.is_some());
        assert!(parse_git_var("core.symlinks=true\n").other.is_none());
        assert!(parse_git_var("core.sparsecheckout=true\n").other.is_some());
        assert!(parse_git_var("submodule.recurse=true\n").other.is_some());
        // A global filter definition alone converts nothing.
        assert_eq!(
            parse_git_var("filter.lfs.process=git-lfs filter-process\n"),
            CheckoutConfig::default()
        );
    }
}
