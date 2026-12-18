//! `config.worktree` without `core.bare` and `core.worktree`, filtered in
//! process: what `git config --file <copy> --unset-all` does to the copy
//! `git worktree add` makes, with no git process, temporary file or
//! repository discovery involved.
//!
//! The text is read as git's config parser reads it: section headers
//! (`[core]`, `[core "sub"]`, the legacy `[core.sub]`, and a variable after a
//! header on the same line), comments (`#`, `;`), quoted values with escapes,
//! and a backslash before the line end continuing a value. Only a variable
//! named `bare` or `worktree` (any case) directly in a `core` section is
//! dropped, with every line it spans; every other byte is kept as it was.
//! Text git would refuse to read is refused here too.

/// `text` without the `core.bare` and `core.worktree` variables.
pub(crate) fn without_bare_and_worktree(text: &str) -> Result<String, String> {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut core = false;
    let mut i = 0;
    // Git skips a UTF-8 byte order mark at the start of the file.
    if text.starts_with('\u{feff}') {
        out.push('\u{feff}');
        i = '\u{feff}'.len_utf8();
    }
    while i < b.len() {
        let start = i;
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r') {
            i += 1;
        }
        let Some(&c) = b.get(i) else {
            out.push_str(&text[start..]);
            break;
        };
        match c {
            b'\n' => {
                i += 1;
                out.push_str(&text[start..i]);
            }
            b'#' | b';' => {
                i = line_end(b, i);
                out.push_str(&text[start..i]);
            }
            b'[' => {
                let (end, is_core) = header(b, i)?;
                core = is_core;
                out.push_str(&text[start..end]);
                // A variable may follow on the same line: the loop reads it.
                i = end;
            }
            c if c.is_ascii_alphabetic() => {
                let mut name_end = i + 1;
                while name_end < b.len()
                    && (b[name_end].is_ascii_alphanumeric() || b[name_end] == b'-')
                {
                    name_end += 1;
                }
                let end = value_end(b, name_end)?;
                let name = text[i..name_end].to_ascii_lowercase();
                if !(core && (name == "bare" || name == "worktree")) {
                    out.push_str(&text[start..end]);
                }
                i = end;
            }
            _ => return Err(unreadable(i)),
        }
    }
    Ok(out)
}

fn unreadable(at: usize) -> String {
    format!("config.worktree is not valid git configuration (at byte {at})")
}

/// Just past the end of the line at `i` (its newline included).
fn line_end(b: &[u8], i: usize) -> usize {
    b[i..]
        .iter()
        .position(|&c| c == b'\n')
        .map_or(b.len(), |n| i + n + 1)
}

/// The section header at `i` (`[`): just past its `]`, and whether it is
/// the `core` section itself (no subsection).
fn header(b: &[u8], i: usize) -> Result<(usize, bool), String> {
    let mut j = i + 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'-' || b[j] == b'.') {
        j += 1;
    }
    let name = &b[i + 1..j];
    if name.is_empty() {
        return Err(unreadable(i));
    }
    match b.get(j) {
        Some(b']') => Ok((j + 1, name.eq_ignore_ascii_case(b"core"))),
        Some(b' ' | b'\t' | b'\r') => {
            while j < b.len() && matches!(b[j], b' ' | b'\t' | b'\r') {
                j += 1;
            }
            if b.get(j) != Some(&b'"') {
                return Err(unreadable(j));
            }
            j += 1;
            loop {
                match b.get(j) {
                    Some(b'"') => break,
                    Some(b'\\') if b.get(j + 1).is_some_and(|&c| c != b'\n') => j += 2,
                    Some(b'\n') | Some(b'\\') | None => return Err(unreadable(j)),
                    Some(_) => j += 1,
                }
            }
            if b.get(j + 1) != Some(&b']') {
                return Err(unreadable(j + 1));
            }
            Ok((j + 2, false))
        }
        _ => Err(unreadable(j)),
    }
}

/// Just past the end of the variable whose name ends at `j`: its value, if
/// any, through every continued line, and the newline that ends it.
fn value_end(b: &[u8], mut j: usize) -> Result<usize, String> {
    while j < b.len() && matches!(b[j], b' ' | b'\t') {
        j += 1;
    }
    // A name without a value ends the line; git refuses a comment there.
    match b.get(j) {
        None => return Ok(j),
        Some(b'\n') => return Ok(j + 1),
        Some(b'\r') if b.get(j + 1) == Some(&b'\n') => return Ok(j + 2),
        Some(b'=') => j += 1,
        Some(_) => return Err(unreadable(j)),
    }
    let (mut quoted, mut comment) = (false, false);
    while j < b.len() {
        let c = b[j];
        j += 1;
        match c {
            b'\n' if quoted && !comment => return Err(unreadable(j - 1)),
            b'\n' => return Ok(j),
            _ if comment => {}
            b'#' | b';' if !quoted => comment = true,
            b'"' => quoted = !quoted,
            b'\\' => match b.get(j) {
                // A continued line, also written with CRLF.
                Some(b'\n') => j += 1,
                Some(b'\r') if b.get(j + 1) == Some(&b'\n') => j += 2,
                Some(b't' | b'b' | b'n' | b'"' | b'\\') => j += 1,
                // Git accepts a backslash as the file's last byte.
                None => {}
                _ => return Err(unreadable(j - 1)),
            },
            _ => {}
        }
    }
    if quoted && !comment {
        return Err(unreadable(j));
    }
    Ok(j)
}

#[cfg(test)]
mod tests {
    use super::without_bare_and_worktree as filter;

    const CASES: &[&str] = &[
        "[core]\n\tbare = false\n\tworktree = /elsewhere\n\tfilemode = true\n[ckpt]\n\tkept = yes\n",
        "[Core]\n\tBARE\n\tWorkTree=/a\n",
        "[core] worktree = /inline\n\tsymlinks = false\n",
        "[core \"sub\"]\n\tbare = true\n[core.legacy]\n\tworktree = /kept\n",
        "[user]\n\tbare = kept\n[core]\n\tworktree = \"/a;b#c\" ; comment\n\tpager = less\n",
        "[core]\n\tworktree = /first\\\n/continued\n\tautocrlf = input\n",
        "[core]\r\n\tbare = false\r\n\teditor = vi\r\n",
        "# leading comment\n; another\n\n[core]\n\t# bare = commented\n\tbare = true # trailing\n",
        "[core]\n\tbare-ish = kept\n\tbareword = kept\n",
        "[core]\n\tworktree = \"quoted \\\" \\\\ value\"\n[alias]\n\tst = status\n",
        "",
        "[core]",
        "[core]\n\tbare",
        "\u{feff}[core]\n\tbare = false\n\teditor = vi\n",
        "[core]\n\teditor = vi\\",
        "[core\r\"sub\"]\n\tbare = true\n",
    ];

    #[test]
    fn drops_only_the_two_core_variables() {
        assert_eq!(
            filter(CASES[0]).unwrap(),
            "[core]\n\tfilemode = true\n[ckpt]\n\tkept = yes\n"
        );
        assert_eq!(filter(CASES[1]).unwrap(), "[Core]\n");
        assert_eq!(filter(CASES[2]).unwrap(), "[core]\tsymlinks = false\n");
        assert_eq!(filter(CASES[3]).unwrap(), CASES[3]);
        assert_eq!(
            filter(CASES[4]).unwrap(),
            "[user]\n\tbare = kept\n[core]\n\tpager = less\n"
        );
        assert_eq!(filter(CASES[5]).unwrap(), "[core]\n\tautocrlf = input\n");
        assert_eq!(filter(CASES[6]).unwrap(), "[core]\r\n\teditor = vi\r\n");
        assert_eq!(
            filter(CASES[7]).unwrap(),
            "# leading comment\n; another\n\n[core]\n\t# bare = commented\n"
        );
        assert_eq!(filter(CASES[8]).unwrap(), CASES[8]);
        assert_eq!(filter(CASES[12]).unwrap(), "[core]\n");
        assert_eq!(
            filter(CASES[13]).unwrap(),
            "\u{feff}[core]\n\teditor = vi\n"
        );
        assert_eq!(filter(CASES[14]).unwrap(), CASES[14]);
        assert_eq!(filter(CASES[15]).unwrap(), CASES[15]);
    }

    #[test]
    fn refuses_what_git_cannot_read() {
        for bad in [
            "[core\n",
            "[core ]\n",
            "[core \"open\n",
            "[core]\n\tworktree = \"open\n",
            "[core]\n\t= value\n",
            "[core]\n\tbare true\n",
            "[core]\n\tworktree = bad \\q escape\n",
            "[core]\n\tbare # comment\n",
            "[core]\n\tfilemode ; comment\n",
            "[core]\n\teditor\r= vi\n",
            "[core]\n\tbare\r",
        ] {
            assert!(filter(bad).is_err(), "{bad:?}");
        }
    }

    /// The same variables survive as when git filters a copy itself.
    #[test]
    fn agrees_with_git_unset_all() {
        let base = std::env::temp_dir().join(format!(
            "ckpt-worktree-config-filter-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let _cleanup = checkpoint_testdir::TestDir::adopt(base.clone());
        std::fs::create_dir_all(&base).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&base)
                .env("GIT_CEILING_DIRECTORIES", &base)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap()
        };
        for (n, case) in CASES.iter().enumerate() {
            let ours = base.join(format!("ours-{n}"));
            let theirs = base.join(format!("theirs-{n}"));
            std::fs::write(&ours, filter(case).unwrap()).unwrap();
            std::fs::write(&theirs, case).unwrap();
            for key in ["core.bare", "core.worktree"] {
                let out = git(&[
                    "config",
                    "--file",
                    theirs.to_str().unwrap(),
                    "--unset-all",
                    key,
                ]);
                assert!(
                    matches!(out.status.code(), Some(0 | 5)),
                    "{case:?}: {out:?}"
                );
            }
            let list = |path: &std::path::Path| {
                let out = git(&["config", "--file", path.to_str().unwrap(), "--list", "-z"]);
                assert!(out.status.success(), "{case:?}: {out:?}");
                out.stdout
            };
            assert_eq!(list(&ours), list(&theirs), "{case:?}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
