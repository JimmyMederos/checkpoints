//! What NTFS (and Win32 on top of it) will and will not do with a name.
//!
//! Two pure functions, no I/O, the same on every OS so the planner can judge a
//! checkpoint captured on Linux before a Windows restore touches anything
//! (docs/HAZARDS.md W5, W8):
//!
//! - [`fold_for_ntfs`]: the key two names must NOT share if they are to be
//!   written as two files. NTFS compares names through its `$UpCase` table,
//!   one UTF-16 code unit at a time, with no context. Rust's
//!   `str::to_lowercase` is not that function: it applies the word-final
//!   sigma rule (`ΑΣ` lowercases to `ας`, but `ασ` stays `ασ`, while NTFS
//!   pairs `Σ` with `σ` everywhere), so a manifest holding both spellings
//!   passed the old check and wrote one file over the other.
//! - [`unwritable_reason`]: why a single path component cannot be created on
//!   NTFS through Win32, or `None`.
//!
//! Direction of error. A fold that pairs names NTFS keeps apart refuses a
//! restore that would have worked (the person is told which two names and
//! what to do). A fold that fails to pair names NTFS joins silently destroys
//! one of them. So the fold is deliberately the coarsest reasonable one:
//! per code point, lowercase(uppercase(c)) using only SIMPLE (one-to-one)
//! mappings, which pairs everything NTFS pairs and, for a few code points
//! (the Kelvin sign, dotless i, supplementary-plane letters), more.

/// One code point's simple uppercase mapping: the mapping when it is a single
/// code point, else the character itself (`ß` has only the full mapping `SS`,
/// which is not a simple one, so it stays `ß`).
fn simple_upper(c: char) -> char {
    let mut it = c.to_uppercase();
    match (it.next(), it.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

/// One code point's simple lowercase mapping, as [`simple_upper`]. This is
/// `char::to_lowercase`, which carries no context (the final-sigma rule exists
/// only in `str::to_lowercase`); `İ` has only a full mapping (`i` + a
/// combining dot) and stays `İ`.
fn simple_lower(c: char) -> char {
    let mut it = c.to_lowercase();
    match (it.next(), it.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// The comparison key for case-insensitive NTFS names. Two path components
/// that NTFS treats as one name have the same key; see the module comment for
/// the direction in which this errs.
pub fn fold_for_ntfs(name: &str) -> String {
    name.chars()
        .map(|c| simple_lower(simple_upper(c)))
        .collect()
}

/// Win32 refuses a component longer than 255 UTF-16 code units.
const MAX_COMPONENT_UTF16: usize = 255;

/// Device names Win32 resolves to a device whatever directory they are in and
/// whatever extension follows (`aux.txt` is the AUX device).
const DEVICE_BASES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];

/// Why NTFS (through Win32) cannot create this ONE path component, or `None`
/// when it can. Never consulted on Linux captures: Linux may hold any of
/// these names; this is for judging a restore whose destination is Windows.
pub fn unwritable_reason(component: &str) -> Option<&'static str> {
    if component.is_empty() {
        return Some("empty name");
    }
    if component
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c < ' ')
    {
        // `:` is also the alternate-data-stream separator (`file:stream`).
        return Some(
            "a character Windows forbids in names (< > : \" / \\ | ? * or a control character)",
        );
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return Some(
            "a name that ends in a dot or a space (Windows strips it, so it names another file)",
        );
    }
    if component.encode_utf16().count() > MAX_COMPONENT_UTF16 {
        return Some("a name longer than 255 characters");
    }
    // Reserved device names, with or without an extension, any case. Win32
    // also ignores spaces between the base and the extension (`con .txt`).
    let base = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ');
    let upper = base.to_ascii_uppercase();
    if DEVICE_BASES.contains(&upper.as_str()) {
        return Some("a reserved device name (Windows opens the device instead of a file)");
    }
    // COM1..COM9 and LPT1..LPT9, and their superscript forms COM¹ COM² COM³.
    for prefix in ["COM", "LPT"] {
        if let Some(rest) = upper.strip_prefix(prefix) {
            let mut chars = rest.chars();
            if let (Some(d), None) = (chars.next(), chars.next()) {
                if matches!(d, '1'..='9' | '\u{00B9}' | '\u{00B2}' | '\u{00B3}') {
                    return Some(
                        "a reserved device name (Windows opens the device instead of a file)",
                    );
                }
            }
        }
    }
    None
}

/// Every component of a `/`-separated manifest path, first offender wins.
pub fn unwritable_path_reason(path: &str) -> Option<&'static str> {
    path.split('/').find_map(unwritable_reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(a: &str, b: &str) {
        assert_eq!(fold_for_ntfs(a), fold_for_ntfs(b), "{a:?} vs {b:?}");
    }

    fn apart(a: &str, b: &str) {
        assert_ne!(fold_for_ntfs(a), fold_for_ntfs(b), "{a:?} vs {b:?}");
    }

    #[test]
    fn a_word_final_sigma_pairs_with_the_other_sigmas_as_ntfs_does() {
        // The PR #3 review's F3: str::to_lowercase maps the final capital
        // sigma to the final small sigma, so the two spellings of one NTFS
        // name did not fold together.
        assert_ne!(
            "ΑΣ".to_lowercase(),
            "ασ".to_lowercase(),
            "premise of the bug"
        );
        same("ΑΣ", "ασ");
        same("ΑΣ", "ας");
        same("ασ", "ας");
        same("ΟΔΥΣΣΕΥΣ", "οδυσσευς");
    }

    #[test]
    fn plain_ascii_and_accented_case_pairs_fold_together() {
        same("README.md", "readme.MD");
        same("Ünïcode", "üNÏCODE");
        same("Дом", "дОМ");
    }

    #[test]
    fn code_points_that_are_not_one_to_one_do_not_fold_by_surprise() {
        // ß has no simple uppercase: it stays itself, and stays apart from ss.
        apart("ß", "ss");
        apart("ß", "SS");
        // İ (U+0130) lowercases to two code points: kept as itself.
        apart("İ", "i");
        same("İ", "İ");
    }

    #[test]
    fn the_coarse_side_pairs_what_ntfs_may_pair() {
        // Kelvin sign and the dotless i uppercase/lowercase into ASCII
        // letters; a refusal of an extra pair is the safe error.
        same("\u{212A}", "k");
        same("ı", "I");
        // The capital sharp s lowercases to ß.
        same("ẞ", "ß");
        // Titlecase digraph, all three forms.
        same("ǅ", "ǆ");
        same("ǅ", "Ǆ");
    }

    #[test]
    fn different_letters_stay_different() {
        apart("a", "b");
        apart("σ", "τ");
        apart("a.txt", "a.tx");
    }

    #[test]
    fn components_windows_cannot_create_are_named() {
        for bad in [
            "pipe|x",
            "q?mark",
            "s*tar",
            "lt<x",
            "gt>x",
            "dq\"x",
            "ctl\u{1}x",
            "tab\tx",
            "a:b",
            "a:b:$DATA",
            "trail.",
            "trail ",
            "aux",
            "AUX.txt",
            "Con",
            "nul.tar.gz",
            "COM1",
            "lpt9.log",
            "COM\u{00B9}",
            "con .txt",
            "CONIN$",
            "conout$.x",
        ] {
            assert!(unwritable_reason(bad).is_some(), "{bad:?} must be refused");
        }
        let long = "x".repeat(256);
        assert!(unwritable_reason(&long).is_some());
    }

    #[test]
    fn components_windows_can_create_are_not_named() {
        for good in [
            "a.txt",
            "README",
            "com10",
            "COMX",
            "console",
            "auxiliary",
            "lpt",
            "x y",
            "naïve",
            "文件",
            ".gitignore",
            ".hidden",
            "a.b.c",
            "~tmp",
            "a'b",
            "a;b",
            "a,b",
            "(x)",
            "#1",
            "name with spaces.txt",
        ] {
            assert_eq!(unwritable_reason(good), None, "{good:?} must be accepted");
        }
        assert_eq!(unwritable_reason(&"x".repeat(255)), None);
    }

    #[test]
    fn a_path_names_its_first_offending_component() {
        assert!(unwritable_path_reason("ok/dir/bad|name/file").is_some());
        assert_eq!(unwritable_path_reason("ok/dir/file"), None);
    }
}
