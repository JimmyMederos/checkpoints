//! `ckpt --version` and `ckpt version`: which build this is. Answered before
//! anything is parsed or opened, so it works without a store and on every
//! platform. Any other use of the word falls through to the usual parsing
//! and its errors.

use std::io::Write;

use checkpoint_format::{JsonObject, JsonValue};

/// The release version, from the workspace manifest.
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The commit the binary was built from, when the build named one: release
/// builds set `CKPT_BUILD_COMMIT`; otherwise `build.rs` records the checkout's
/// short commit (`+dirty` when a tracked file differs), or nothing without git.
pub(crate) const BUILD_COMMIT: Option<&str> = option_env!("CKPT_BUILD_COMMIT");

/// `Some(exit code)` when `argv` asks for the version, alone or with
/// `--json`; `None` for anything else.
pub(crate) fn answer(
    argv: &[String],
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Option<i32> {
    let mut json = false;
    let mut asked = false;
    for arg in argv {
        match arg.as_str() {
            "--json" if !json => json = true,
            "--version" | "version" if !asked => asked = true,
            _ => return None,
        }
    }
    if !asked {
        return None;
    }
    let commit = BUILD_COMMIT.filter(|c| !c.is_empty());
    let text = if json {
        let mut object = JsonObject::from([
            ("version", JsonValue::from(VERSION)),
            ("os", JsonValue::from(std::env::consts::OS)),
            ("arch", JsonValue::from(std::env::consts::ARCH)),
        ]);
        object.set("commit", commit.map_or(JsonValue::Null, JsonValue::from));
        match crate::emit::pretty(&JsonValue::Object(object)) {
            Ok(text) => text,
            Err(err) => {
                let _ = writeln!(stderr, "ckpt: {err}");
                return Some(1);
            }
        }
    } else {
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        match commit {
            Some(commit) => format!("ckpt {VERSION} ({commit}, {os} {arch})"),
            None => format!("ckpt {VERSION} ({os} {arch})"),
        }
    };
    if let Err(err) = writeln!(stdout, "{text}").and_then(|()| stdout.flush()) {
        let _ = writeln!(stderr, "ckpt: could not write to stdout: {err}");
        return Some(1);
    }
    Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(words: &[&str]) -> (Option<i32>, String) {
        let argv: Vec<String> = words.iter().map(|w| w.to_string()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = answer(&argv, &mut out, &mut err);
        (code, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_flag_and_the_word_both_print_the_version() {
        for words in [&["--version"][..], &["version"]] {
            let (code, out) = run(words);
            assert_eq!(code, Some(0));
            assert!(out.starts_with(&format!("ckpt {VERSION} (")), "{out}");
        }
    }

    #[test]
    fn json_names_version_platform_and_commit() {
        let (code, out) = run(&["--version", "--json"]);
        assert_eq!(code, Some(0));
        let value = checkpoint_format::parse::parse_json(out.trim()).unwrap();
        let JsonValue::Object(object) = value else {
            panic!("{out}")
        };
        assert_eq!(object.get("version"), Some(&JsonValue::from(VERSION)));
        assert_eq!(
            object.get("os"),
            Some(&JsonValue::from(std::env::consts::OS))
        );
        assert!(object.get("commit").is_some());
    }

    #[test]
    fn any_other_use_falls_through() {
        for words in [
            &[][..],
            &["save", "--version"],
            &["version", "extra"],
            &["--version", "--version"],
            &["--json"],
            &["--version", "--store", "x"],
        ] {
            assert_eq!(run(words).0, None, "{words:?}");
        }
    }
}
