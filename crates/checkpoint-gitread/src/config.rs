//! A strict reader of git's config file syntax.
//!
//! It reads values as DATA. It never expands `~`, never runs a `!` alias,
//! never follows `include`/`includeIf` (those make the whole file a refusal),
//! and treats any syntax it does not know as [`Reason::BadConfig`]. What the
//! rest of the crate does with the values is limited to a small, fixed set of
//! keys (see `repo.rs`); every other key is only ever listed.

use crate::budget::Budget;
use crate::error::{ct, Reason, Result};
use crate::retained::{Buffer, Charged, Retained};

/// Which file an entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigOrigin {
    /// `<common dir>/config`.
    Common,
    /// `<git dir>/config.worktree` (only read when
    /// `extensions.worktreeConfig` is on).
    Worktree,
}

/// One `key = value` line, with its section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEntry {
    /// Lowercased section name.
    pub section: String,
    /// Subsection, case preserved (lowercased for the deprecated
    /// `[section.sub]` spelling, as git does).
    pub subsection: Option<String>,
    /// Lowercased key.
    pub key: String,
    /// `None` for a bare key (`[core] bare` means true).
    pub value: Option<String>,
    pub origin: ConfigOrigin,
}

impl ConfigEntry {
    /// A borrowed display value spelling `section.subsection.key`.
    pub fn full_key(&self) -> ConfigKey<'_> {
        ConfigKey(self)
    }
}

/// A borrowed configuration key. Formatting into caller-owned text is explicit.
#[derive(Clone, Copy)]
pub struct ConfigKey<'a>(&'a ConfigEntry);
impl std::fmt::Display for ConfigKey<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let e = self.0;
        match &e.subsection {
            Some(s) => write!(f, "{}.{}.{}", e.section, s, e.key),
            None => write!(f, "{}.{}", e.section, e.key),
        }
    }
}

/// The parsed local configuration (common file, then the per-worktree file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    entries: Retained<Vec<ConfigEntry>>,
}

const MAX_ENTRIES: usize = 200_000;

impl Config {
    pub(crate) fn from_entries(entries: Retained<Vec<ConfigEntry>>) -> Config {
        Config { entries }
    }

    /// Every entry in file order (the common file first).
    pub fn entries(&self) -> &[ConfigEntry] {
        &self.entries
    }

    /// The last value set for `section[.subsection].key` (git's "last one
    /// wins"). `section` and `key` are matched case-insensitively.
    pub fn get(&self, section: &str, subsection: Option<&str>, key: &str) -> Option<&ConfigEntry> {
        self.entries.iter().rev().find(|e| {
            e.section.eq_ignore_ascii_case(section)
                && e.subsection.as_deref() == subsection
                && e.key.eq_ignore_ascii_case(key)
        })
    }

    /// Every value, in order.
    pub fn get_all<'a>(
        &'a self,
        section: &'a str,
        subsection: Option<&'a str>,
        key: &'a str,
    ) -> impl Iterator<Item = &'a ConfigEntry> + 'a {
        self.entries.iter().filter(move |e| {
            e.section.eq_ignore_ascii_case(section)
                && e.subsection.as_deref() == subsection
                && e.key.eq_ignore_ascii_case(key)
        })
    }

    /// Distinct subsection names of a section, in first-seen order.
    pub fn subsections<'a>(&'a self, section: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.entries.iter().enumerate().filter_map(move |(i, e)| {
            if !e.section.eq_ignore_ascii_case(section) {
                return None;
            }
            let name = e.subsection.as_deref()?;
            if self.entries[..i].iter().any(|old| {
                old.section.eq_ignore_ascii_case(section) && old.subsection.as_deref() == Some(name)
            }) {
                None
            } else {
                Some(name)
            }
        })
    }

    /// A boolean the way git reads one; `Ok(None)` when unset.
    pub fn get_bool(
        &self,
        section: &str,
        subsection: Option<&str>,
        key: &str,
    ) -> Result<Option<bool>> {
        match self.get(section, subsection, key) {
            None => Ok(None),
            Some(e) => parse_bool(e.value.as_deref()).map(Some).ok_or_else(|| {
                crate::error::CannotTell::new(
                    Reason::ConfigValue,
                    format!("{} = {:?} is not a boolean", e.full_key(), e.value),
                )
            }),
        }
    }
}

fn parse_bool(v: Option<&str>) -> Option<bool> {
    let Some(v) = v else { return Some(true) };
    if v.is_empty() {
        return Some(false);
    }
    if ["true", "yes", "on"]
        .iter()
        .any(|s| v.eq_ignore_ascii_case(s))
    {
        return Some(true);
    }
    if ["false", "no", "off"]
        .iter()
        .any(|s| v.eq_ignore_ascii_case(s))
    {
        return Some(false);
    }
    // git_parse_maybe_bool falls back to an integer; `k`/`m`/`g` suffixes
    // only scale, so zero-ness is decided by the digits.
    let digits = v.trim_end_matches(['k', 'm', 'g', 'K', 'M', 'G']);
    let n: i64 = digits.parse().ok()?;
    Some(n != 0)
}

/// Parse one config file. Includes, odd syntax and non-UTF-8 are refusals.
pub(crate) fn parse(
    bytes: &[u8],
    origin: ConfigOrigin,
    budget: &Budget,
) -> Result<Retained<Vec<ConfigEntry>>> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    if std::str::from_utf8(bytes).is_err() {
        return ct(Reason::BadConfig, "the config file is not valid UTF-8");
    }
    // git reads config as C strings: a NUL ends a value early. Refuse rather
    // than guess what a program that stops there would see.
    if bytes.contains(&0) {
        return ct(Reason::BadConfig, "the config file contains a NUL byte");
    }
    let mut output = budget.output();
    let mut p = Parser {
        b: bytes,
        i: 0,
        budget,
    };
    let mut out = Buffer::new(budget);
    let mut section: Option<(Charged<String>, Option<Charged<String>>)> = None;
    loop {
        p.skip_ws();
        let Some(c) = p.peek() else { break };
        match c {
            b'#' | b';' => p.skip_line(),
            b'[' => {
                p.i += 1;
                let (name, sub) = p.header()?;
                if name.as_str() == "include" || name.as_str() == "includeif" {
                    return ct(
                        Reason::ConfigInclude,
                        format!("the config has an [{name}] section; includes are never followed"),
                    );
                }
                section = Some((name, sub));
            }
            c if c.is_ascii_alphabetic() => {
                let Some((sec, sub)) = &section else {
                    return ct(Reason::BadConfig, "a key before any section header");
                };
                let key = p.key()?;
                p.skip_blanks();
                let value = match p.peek() {
                    Some(b'=') => {
                        p.i += 1;
                        Some(p.value()?)
                    }
                    // git allows nothing but a line end between a bare key
                    // and what follows (not even a comment).
                    None | Some(b'\n') => {
                        p.skip_line();
                        None
                    }
                    // A carriage return only counts as part of a CRLF line end.
                    Some(b'\r') if p.b.get(p.i + 1) == Some(&b'\n') => {
                        p.skip_line();
                        None
                    }
                    Some(c) => {
                        return ct(
                            Reason::BadConfig,
                            format!("unexpected byte {c:#04x} after key {key:?}"),
                        )
                    }
                };
                if out.len() >= MAX_ENTRIES {
                    return ct(Reason::BudgetCount, "too many config entries");
                }
                out.push(ConfigEntry {
                    section: output.string(sec)?,
                    subsection: sub.as_ref().map(|s| output.string(s)).transpose()?,
                    key: output.absorb(key),
                    value: value.map(|v| output.absorb(v)),
                    origin,
                })?;
            }
            c => {
                return ct(
                    Reason::BadConfig,
                    format!("unexpected byte {c:#04x} at offset {}", p.i),
                )
            }
        }
    }
    let out = output.absorb(out.finish());
    Ok(output.finish(out))
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    budget: &'a Budget,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.i += 1;
        }
    }

    fn skip_blanks(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.i += 1;
        }
    }

    fn skip_line(&mut self) {
        while let Some(c) = self.peek() {
            self.i += 1;
            if c == b'\n' {
                break;
            }
        }
    }

    /// After `[`: `name]`, `name "sub"]`, or the deprecated `name.sub]`.
    fn header(&mut self) -> Result<(Charged<String>, Option<Charged<String>>)> {
        let start = self.i;
        while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || c == b'-' || c == b'.')
        {
            self.i += 1;
        }
        let raw = copy_lower(&self.b[start..self.i], self.budget)?;
        if raw.is_empty() {
            return ct(Reason::BadConfig, "an empty section name");
        }
        match self.peek() {
            Some(b']') => {
                self.i += 1;
                match raw.split_once('.') {
                    Some((s, sub)) if !s.is_empty() && !sub.is_empty() => Ok((
                        copy_text(s.as_bytes(), self.budget)?,
                        Some(copy_text(sub.as_bytes(), self.budget)?),
                    )),
                    Some(_) => ct(Reason::BadConfig, format!("section [{raw}]")),
                    None => Ok((raw, None)),
                }
            }
            Some(b' ' | b'\t') => {
                if raw.contains('.') {
                    return ct(Reason::BadConfig, format!("section [{raw} \"...\"]"));
                }
                self.skip_blanks();
                if self.peek() != Some(b'"') {
                    return ct(Reason::BadConfig, "expected a quoted subsection");
                }
                self.i += 1;
                let mut sub = Buffer::new(self.budget);
                loop {
                    match self.peek() {
                        None | Some(b'\n') => {
                            return ct(Reason::BadConfig, "an unterminated subsection")
                        }
                        Some(b'"') => {
                            self.i += 1;
                            break;
                        }
                        Some(b'\\') => {
                            self.i += 1;
                            match self.peek() {
                                None | Some(b'\n') => {
                                    return ct(Reason::BadConfig, "an unterminated subsection")
                                }
                                Some(c) => {
                                    sub.push(c)?;
                                    self.i += 1;
                                }
                            }
                        }
                        Some(c) => {
                            sub.push(c)?;
                            self.i += 1;
                        }
                    }
                }
                if self.peek() != Some(b']') {
                    return ct(Reason::BadConfig, "expected ] after the subsection");
                }
                self.i += 1;
                let sub = sub.finish().utf8()?;
                Ok((raw, Some(sub)))
            }
            _ => ct(Reason::BadConfig, "a malformed section header"),
        }
    }

    fn key(&mut self) -> Result<Charged<String>> {
        let start = self.i;
        while matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || c == b'-') {
            self.i += 1;
        }
        copy_lower(&self.b[start..self.i], self.budget)
    }

    /// After `=`.
    fn value(&mut self) -> Result<Charged<String>> {
        self.skip_blanks();
        let mut out = Buffer::new(self.budget);
        let mut keep = 0usize;
        let mut quoted = false;
        loop {
            let Some(c) = self.peek() else {
                if quoted {
                    return ct(Reason::BadConfig, "an unterminated quote in a value");
                }
                break;
            };
            self.i += 1;
            match c {
                b'\n' => {
                    if quoted {
                        return ct(Reason::BadConfig, "a newline inside a quoted value");
                    }
                    break;
                }
                b'\\' => {
                    // git commits pending whitespace before it reads the escape.
                    keep = out.len();
                    let Some(n) = self.peek() else {
                        return ct(Reason::BadConfig, "a trailing backslash");
                    };
                    self.i += 1;
                    match n {
                        b'n' => out.push(b'\n')?,
                        b't' => out.push(b'\t')?,
                        b'b' => out.push(8)?,
                        b'"' => out.push(b'"')?,
                        b'\\' => out.push(b'\\')?,
                        b'\n' => continue,
                        b'\r' if self.peek() == Some(b'\n') => {
                            self.i += 1;
                            continue;
                        }
                        _ => return ct(Reason::BadConfig, "an unknown backslash escape"),
                    }
                    keep = out.len();
                }
                b'"' => {
                    quoted = !quoted;
                    keep = out.len();
                }
                b'#' | b';' if !quoted => {
                    self.skip_line();
                    break;
                }
                // Interior whitespace is kept as written; trailing whitespace is trimmed.
                b' ' | b'\t' | b'\r' if !quoted => out.push(c)?,
                _ => {
                    out.push(c)?;
                    keep = out.len();
                }
            }
        }
        out.truncate(keep);
        out.finish().utf8()
    }
}

fn copy_text(source: &[u8], budget: &Budget) -> Result<Charged<String>> {
    let memory = budget.reserve(source.len() as u64)?;
    let mut out = Vec::new();
    out.try_reserve_exact(source.len())
        .map_err(|_| crate::CannotTell::new(Reason::BudgetMemory, "allocate config text"))?;
    out.extend_from_slice(source);
    Charged::new(out, memory).utf8()
}
fn copy_lower(source: &[u8], budget: &Budget) -> Result<Charged<String>> {
    let memory = budget.reserve(source.len() as u64)?;
    let mut out = Vec::new();
    out.try_reserve_exact(source.len())
        .map_err(|_| crate::CannotTell::new(Reason::BudgetMemory, "allocate config key"))?;
    out.extend(source.iter().map(u8::to_ascii_lowercase));
    Charged::new(out, memory).utf8()
}

pub(crate) fn merge(
    first: &[ConfigEntry],
    second: &[ConfigEntry],
    budget: &Budget,
) -> Result<Retained<Vec<ConfigEntry>>> {
    let mut output = budget.output();
    let count = first
        .len()
        .checked_add(second.len())
        .ok_or_else(|| crate::CannotTell::new(Reason::BudgetSize, "config entry count overflow"))?;
    let mut entries = output.vec(count)?;
    for e in first.iter().chain(second) {
        entries.push(ConfigEntry {
            section: output.string(&e.section)?,
            subsection: e
                .subsection
                .as_ref()
                .map(|s| output.string(s))
                .transpose()?,
            key: output.string(&e.key)?,
            value: e.value.as_ref().map(|s| output.string(s)).transpose()?,
            origin: e.origin,
        });
    }
    Ok(output.finish(entries))
}

impl Default for Config {
    fn default() -> Self {
        Config::from_entries(
            Budget::new(&crate::Limits::default())
                .output()
                .finish(Vec::new()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Retained<Vec<ConfigEntry>>> {
        parse(
            s.as_bytes(),
            ConfigOrigin::Common,
            &Budget::new(&crate::Limits::default()),
        )
    }

    #[test]
    fn plain_file() {
        let e = p("[core]\n\tbare = false\n\tfilemode = true\n[remote \"origin\"]\n\turl = https://x/y.git\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n").unwrap();
        assert_eq!(e.len(), 4);
        assert_eq!(e[2].full_key().to_string(), "remote.origin.url");
        assert_eq!(e[2].value.as_deref(), Some("https://x/y.git"));
    }

    #[test]
    fn quoting_comments_and_continuations() {
        let e = p("[a]\nk = \"x  y\" ; comment\nm = one \\\ntwo\nn = a#b\nbare\n").unwrap();
        assert_eq!(e[0].value.as_deref(), Some("x  y"));
        assert_eq!(e[1].value.as_deref(), Some("one two"));
        assert_eq!(e[2].value.as_deref(), Some("a"));
        assert_eq!(e[3].value, None);
    }

    #[test]
    fn deprecated_and_quoted_subsections() {
        let e = p("[branch.Main]\nremote = o\n[branch \"Fe\\\"at\"]\nx = 1\n").unwrap();
        assert_eq!(e[0].subsection.as_deref(), Some("main"));
        assert_eq!(e[1].subsection.as_deref(), Some("Fe\"at"));
    }

    #[test]
    fn includes_are_refused_whatever_their_case() {
        for s in [
            "[include]\npath = x\n",
            "[INCLUDE]\npath = x\n",
            "[includeIf \"gitdir:/x/\"]\npath = x\n",
        ] {
            assert_eq!(p(s).unwrap_err().reason, Reason::ConfigInclude, "{s}");
        }
    }

    #[test]
    fn odd_syntax_is_refused() {
        for s in [
            "k = v\n",
            "[a\nk = v\n",
            "[a]\nk = \"unterminated\n",
            "[a]\nk = v\\q\n",
            "[a]\n= v\n",
            "[a]\nk v\n",
            "[a \"x\" y]\n",
        ] {
            assert!(p(s).is_err(), "{s:?}");
        }
        assert!(parse(
            b"[a]\nk = \xff\n",
            ConfigOrigin::Common,
            &Budget::new(&crate::Limits::default())
        )
        .is_err());
    }

    #[test]
    fn booleans() {
        let c = Config::from_entries(
            p("[a]\nt = yes\nf = off\nn = 0\nm = 2\nb\ne =\nz = maybe\n").unwrap(),
        );
        assert_eq!(c.get_bool("a", None, "t").unwrap(), Some(true));
        assert_eq!(c.get_bool("a", None, "f").unwrap(), Some(false));
        assert_eq!(c.get_bool("a", None, "n").unwrap(), Some(false));
        assert_eq!(c.get_bool("a", None, "m").unwrap(), Some(true));
        assert_eq!(c.get_bool("a", None, "b").unwrap(), Some(true));
        assert_eq!(c.get_bool("a", None, "e").unwrap(), Some(false));
        assert_eq!(c.get_bool("a", None, "missing").unwrap(), None);
        assert_eq!(
            c.get_bool("a", None, "z").unwrap_err().reason,
            Reason::ConfigValue
        );
    }
}
