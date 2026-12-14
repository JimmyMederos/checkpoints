//! `--sudo-scan` and its standing opt-in `CKPT_SUDO_SCAN=1` (issue #104),
//! and the commands a holder scan that met uninspectable processes tells
//! the person to run. sudo is never run from here.

use checkpoint_format::error::refusal;
use checkpoint_format::{JsonObject, JsonValue};

use crate::store::CliError;

/// The environment variable that makes `--sudo-scan` the default for this
/// user's recycles and stale reclaims (issue #104).
pub(crate) const SUDO_SCAN_ENV: &str = "CKPT_SUDO_SCAN";

/// Whether the holder scan may ask `sudo -n` about the processes it cannot
/// inspect: `--sudo-scan` (`flag`, which the verb reads), or the standing opt-in `CKPT_SUDO_SCAN=1` (Linux
/// only, where the helper exists). Unset, empty or `0` is off; any other
/// value is refused rather than guessed at. Called only by the verbs that
/// scan, so a stray value does not stop the others. sudo is never run
/// without one of the two.
pub(crate) fn sudo_scan_requested(flag: bool) -> Result<bool, CliError> {
    if flag {
        return Ok(true);
    }
    if !cfg!(target_os = "linux") {
        return Ok(false);
    }
    sudo_scan_from_env(std::env::var_os(SUDO_SCAN_ENV))
}

fn sudo_scan_from_env(value: Option<std::ffi::OsString>) -> Result<bool, CliError> {
    match value
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
        .map(str::trim)
    {
        None if value.is_none() => Ok(false),
        Some("" | "0") => Ok(false),
        Some("1") => Ok(true),
        _ => {
            let shown = value.map_or(String::new(), |v| v.to_string_lossy().into_owned());
            Err(refusal(
                "cli/usage",
                format!("{SUDO_SCAN_ENV} takes 1 (use --sudo-scan by default) or 0; got {shown:?}"),
                JsonObject::from([("value", JsonValue::from(shown))]),
            )
            .into())
        }
    }
}

/// What to run when a holder scan without `--sudo-scan` met processes it
/// could not inspect (`needed`): `ckpt ws setup-holder-scan` when the helper
/// is not usable yet (looked at, sudo not run), then `instead`, or else this
/// very command line with `--sudo-scan` added. Empty when not `needed`.
pub(crate) fn sudo_scan_next_steps(needed: bool, instead: Option<&str>) -> Vec<String> {
    if !needed {
        return Vec::new();
    }
    let mut next = Vec::new();
    if checkpoint_workspace::activity::usable_helper().is_err() {
        next.push("ckpt ws setup-holder-scan".to_string());
    }
    next.push(match instead {
        Some(command) => command.to_string(),
        None => {
            // `args_os`: `args` panics on an argument that is not UTF-8.
            let mut words: Vec<String> = std::env::args_os()
                .skip(1)
                .map(|w| shell_word(&w.to_string_lossy()))
                .collect();
            words.push("--sudo-scan".to_string());
            format!("ckpt {}", words.join(" "))
        }
    });
    next
}

/// `word` as a POSIX shell reads it: bare when it needs no quoting.
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@%+,".contains(&b));
    if plain {
        word.to_string()
    } else {
        checkpoint_format::shell_quote(word)
    }
}

pub(crate) fn strings_json(items: &[String]) -> JsonValue {
    JsonValue::Array(items.iter().map(|s| JsonValue::from(s.as_str())).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggested_command_words_are_quoted_only_when_needed() {
        assert_eq!(shell_word("--rev=main"), "--rev=main");
        assert_eq!(shell_word("agent-5"), "agent-5");
        assert_eq!(shell_word("my tree"), "'my tree'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
        assert_eq!(shell_word(""), "''");
        assert!(sudo_scan_next_steps(false, None).is_empty());
        let next = sudo_scan_next_steps(true, Some("ckpt x --sudo-scan"));
        assert_eq!(next.last().map(String::as_str), Some("ckpt x --sudo-scan"));
    }

    #[test]
    fn the_sudo_scan_env_is_an_explicit_opt_in_and_refuses_other_values() {
        use std::ffi::OsString;
        assert!(!sudo_scan_from_env(None).unwrap());
        for off in ["", "0", " 0 "] {
            assert!(
                !sudo_scan_from_env(Some(OsString::from(off))).unwrap(),
                "{off:?}"
            );
        }
        assert!(sudo_scan_from_env(Some(OsString::from("1"))).unwrap());
        for bad in ["yes", "true", "2", "on"] {
            assert!(
                sudo_scan_from_env(Some(OsString::from(bad))).is_err(),
                "{bad:?}"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            assert!(sudo_scan_from_env(Some(OsString::from_vec(vec![0xff]))).is_err());
        }
    }
}
