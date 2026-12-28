//! `.ckptignore` — parse + match semantics. This is NOT
//! gitignore and deliberately smaller:
//!
//! - a leading `/` anchors the pattern to the capture root;
//! - a trailing `/` means the thing AND everything beneath it — and because
//!   this is folded into a dotAll `(?:/.*)?` tail, `build` and `build/` are the
//!   SAME pattern here;
//! - `*` matches within one segment (`[^/]*`, crossing line terminators), `**`
//!   matches across segments and line terminators alike (dotAll `.*`, including
//!   mid-segment: `a**b` → `a.*b`, which can span `/`);
//! - unanchored patterns may begin at the start of the path or after any `/`
//!   (dotAll `(?:.*/)?`), even when an earlier segment contains a line
//!   terminator (`\n`, `\r`, U+2028, U+2029);
//! - there is NO negation: a leading `!` is an ordinary literal character.
//!   A pattern like `!.git/config` can therefore only ever match paths that
//!   literally contain a `!…` segment — it cannot pull an ignored path back
//!   into a capture. (Boundary protection does not rely on this; see
//!   [`crate::walk`] for the boundary-before-ignore precedence.)
//!
//! The matcher below implements this equivalent dotAll regex construction
//! without pulling in a regex engine: the generated grammar is only literals,
//! `[^/]*`, dotAll `.*` and `/`, so a small NFA over parsed tokens is exact
//! and polynomially bounded. Every pattern covers any descendant of a path it
//! matches, so directory pruning during capture walks and full-path checks
//! during restore planning always agree.

use checkpoint_fs::apfs::ApfsNamePolicy;
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{ByteBudget, RootedDir};

use checkpoint_format::CheckpointError;
use std::collections::HashSet;

mod matcher;
#[cfg(test)]
mod tests;

use matcher::Compiled;

/// The one ignore file this lane reads. Never gitignore, never a global config.
pub const IGNORE_FILE: &str = ".ckptignore";

/// An ignore set: where it came from and its patterns. `source` is
/// `Some(IGNORE_FILE)` when read from the root and whatever the caller
/// supplied otherwise; `None` + empty patterns is "no ignore file", which is
/// a real absence, never a silent empty set.
///
/// The patterns are compiled once, when the set is built, so the per-entry
/// walk never re-parses them. The fields are private so the compiled form
/// can never drift from the text it was compiled from.
#[derive(Debug, Clone)]
pub struct IgnoreSet {
    source: Option<String>,
    patterns: Vec<String>,
    compiled: Vec<Compiled>,
    apfs: Option<ApfsNamePolicy>,
    required: HashSet<String>,
}

impl PartialEq for IgnoreSet {
    fn eq(&self, other: &Self) -> bool {
        // `compiled` is a pure function of the patterns and name policy.
        self.source == other.source
            && self.patterns == other.patterns
            && self.apfs == other.apfs
            && self.required == other.required
    }
}

impl Eq for IgnoreSet {}

impl IgnoreSet {
    /// The `{source: null, patterns: []}` shape used when the root has
    /// no `.ckptignore`.
    pub fn none() -> Self {
        Self::explicit(None, Vec::new())
    }

    /// A set parsed from a `.ckptignore` body.
    pub fn from_text(text: &str) -> Self {
        Self::explicit(Some(IGNORE_FILE.to_string()), parse_ignore(text))
    }

    /// A caller-supplied set.
    pub fn explicit(source: Option<String>, patterns: Vec<String>) -> Self {
        let compiled = patterns.iter().map(|p| Compiled::new(p)).collect();
        IgnoreSet {
            source,
            patterns,
            compiled,
            apfs: None,
            required: HashSet::new(),
        }
    }

    /// Compare ignore patterns as destination names, leaving the original
    /// pattern text intact for capture and reporting.
    pub fn for_apfs(mut self, policy: ApfsNamePolicy) -> Self {
        self.compiled = self
            .patterns
            .iter()
            .map(|p| Compiled::for_apfs(p, policy))
            .collect();
        self.apfs = Some(policy);
        self
    }

    /// Keep the restore's witnessed paths and their ancestors reachable in
    /// a rescue walk. The original ignore patterns still apply to siblings
    /// and are kept in the capture payload.
    pub fn with_required_paths(mut self, paths: &[&str]) -> Self {
        for path in paths {
            self.required.insert((*path).to_string());
            for (at, _) in path.match_indices('/') {
                self.required.insert(path[..at].to_string());
            }
        }
        self
    }

    /// This set and `more`: a path either names is ignored (no pattern can
    /// take a path back out).
    pub fn with_patterns(self, more: &[String]) -> Self {
        let mut patterns = self.patterns;
        for pattern in more {
            if !patterns.contains(pattern) {
                patterns.push(pattern.clone());
            }
        }
        let source = self
            .source
            .or_else(|| (!more.is_empty()).then(|| IGNORE_FILE.to_string()));
        let both = Self::explicit(source, patterns);
        let mut both = match self.apfs {
            Some(policy) => both.for_apfs(policy),
            None => both,
        };
        both.required = self.required;
        both
    }

    /// Where the set came from (`None` when there was no ignore file).
    pub fn source(&self) -> Option<&str> {
        self.source.as_deref()
    }

    /// The patterns, in file order.
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }
}

/// Skip a single leading UTF-8 byte order mark before parsing. Otherwise
/// the first private path or comment quietly turns into a different pattern.
/// Parse an ignore-file body into patterns: lines split on `\r?\n`, each trimmed; blank
/// lines and `#` comments dropped. No other magic — in particular `!` has no
/// meaning here.
pub fn parse_ignore(text: &str) -> Vec<String> {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Only an absent file means there are no explicit rules.
pub fn read_ignore<D: DirHandle>(root: &RootedDir<D>) -> Result<IgnoreSet, CheckpointError> {
    match read_ignore_text(root)? {
        None => Ok(IgnoreSet::none()),
        Some(text) => Ok(IgnoreSet::from_text(&text)),
    }
}

/// Read once for both matching and hashing. Never replace invalid bytes
/// with a different pattern. NUL cannot occur in a path, and is common in
/// UTF-16 files without a byte order mark that happen to be valid UTF-8.
pub fn read_ignore_text<D: DirHandle>(
    root: &RootedDir<D>,
) -> Result<Option<String>, CheckpointError> {
    const IGNORE_BUDGET: ByteBudget = ByteBudget::custom("files-ignore", 1024 * 1024);
    let Some(bytes) = root.read_file_bounded(IGNORE_FILE, IGNORE_BUDGET)? else {
        return Ok(None);
    };
    String::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
        .map(Some)
        .ok_or_else(|| {
            checkpoint_format::error::refusal(
                "files/ignore-encoding",
                ".ckptignore must be UTF-8 text without NUL bytes",
                checkpoint_format::JsonObject::new(),
            )
        })
}

/// Does a repo-relative POSIX path match one ignore pattern? See the module docs for
/// the semantics. This compiles the pattern on every call; anything that
/// tests many paths should build an [`IgnoreSet`] and use [`is_ignored`].
pub fn ignore_matches(rel_path: &str, pattern: &str) -> bool {
    Compiled::new(pattern).matches(rel_path)
}

/// A `.ckptignore` line that excludes `rel_path`: the path anchored to the
/// root, for a refusal to quote. Only `*` is special in a pattern, so the
/// line is the path itself, except where a line cannot spell it: a line
/// break inside a name becomes `*`, and a `*` is appended after trailing
/// whitespace that reading the file would trim. Those, and a `*` in the
/// name, can make the line cover a few neighbors too; it always covers
/// `rel_path`.
pub fn exact_ignore_line(rel_path: &str) -> String {
    let mut line = String::with_capacity(rel_path.len() + 2);
    line.push('/');
    line.extend(
        rel_path
            .chars()
            .map(|c| if matches!(c, '\n' | '\r') { '*' } else { c }),
    );
    if line.ends_with(char::is_whitespace) {
        line.push('*');
    }
    line
}

/// Is this path covered by the given ignore set?
pub fn is_ignored(rel_path: &str, ignore: &IgnoreSet) -> bool {
    if ignore.compiled.is_empty() || ignore.required.contains(rel_path) {
        return false;
    }
    let comparison;
    let rel_path = if let Some(policy) = ignore.apfs {
        comparison = rel_path
            .split('/')
            .map(|part| matcher::apfs_text(policy, part))
            .collect::<Vec<_>>()
            .join("/");
        comparison.as_str()
    } else {
        rel_path
    };
    ignore
        .compiled
        .iter()
        .any(|pattern| pattern.matches(rel_path))
}

/// Does a selector name this manifest path? `""` is the whole root; a
/// selector otherwise matches itself or a subtree separated by `/`.
pub fn in_selection(selectors: &[String], rel_path: &str) -> bool {
    in_selection_for(selectors, rel_path, None)
}

/// Restore selection using the held destination's component comparison.
pub fn in_selection_for(
    selectors: &[String],
    rel_path: &str,
    apfs: Option<ApfsNamePolicy>,
) -> bool {
    selectors.iter().any(|selector| {
        if let Some(policy) = apfs {
            return policy.contains(selector, rel_path);
        }
        selector.is_empty()
            || rel_path == selector
            || rel_path
                .strip_prefix(selector.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Can a path belong to the selection or lead to a selected descendant?
pub fn intersects_selection_for(
    selectors: &[String],
    path: &str,
    apfs: Option<ApfsNamePolicy>,
) -> bool {
    in_selection_for(selectors, path, apfs)
        || selectors.iter().any(|selector| match apfs {
            Some(names) => names.contains(path, selector),
            None => selector
                .strip_prefix(path)
                .is_some_and(|rest| rest.starts_with('/')),
        })
}
