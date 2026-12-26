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
/// inspect: `--sudo-scan` (`flag`, which the verb reads), or the standing
/// opt-in `CKPT_SUDO_SCAN=1` (Linux only, where the helper exists). The
/// flag wins over the variable, even over a value that would be refused. Unset, empty or `0` is off; any other
/// value is refused rather than guessed at. Called only by the verbs that
/// scan, so a stray value does not stop the others. sudo is never run
/// without one of the two.
pub(crate) fn sudo_scan_requested(flag: bool) -> Result<bool, CliError> {
    // Windows needs no helper to look at a program: the flag is taken, and the
    // verb says that it does nothing.
    if flag && !cfg!(windows) {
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

/// What a holder scan that met uninspectable processes leaves to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Need {
    /// None were met (or nothing would help).
    Nothing,
    /// They were met without `--sudo-scan`: pass it.
    SudoScan,
    /// They were met with `--sudo-scan` on, so the helper could not run or
    /// did not answer: check the setup.
    Setup,
}

impl Need {
    /// `seen`: some refusal or verdict was caused by uninspectable processes.
    pub(crate) fn of(seen: bool, sudo_scan: bool) -> Need {
        match (seen, sudo_scan) {
            (false, _) => Need::Nothing,
            (true, false) => Need::SudoScan,
            (true, true) => Need::Setup,
        }
    }
}

/// The setup command, as `next` names it.
const SETUP: &str = "ckpt ws setup-holder-scan";

/// The commands to run for `need`. For [`Need::SudoScan`]: the setup
/// command when the helper is not usable yet (judged from the helper file;
/// sudo is not run), then `instead`, or else this very command line
/// (`argv`, the words after `ckpt`) with `--sudo-scan` added. The command
/// line is left out when an argument holds a control character, which a
/// terminal could rewrite or hide as it is pasted back.
pub(crate) fn next_steps(argv: &[String], need: Need, instead: Option<&str>) -> Vec<String> {
    match need {
        Need::Nothing => Vec::new(),
        Need::Setup => vec![SETUP.to_string()],
        Need::SudoScan => {
            let mut next = Vec::new();
            if checkpoint_workspace::activity::usable_helper().is_err() {
                next.push(SETUP.to_string());
            }
            match instead {
                Some(command) => next.push(command.to_string()),
                None => next.extend(replay_with_sudo_scan(argv)),
            }
            next
        }
    }
}

/// `ckpt <argv> --sudo-scan`, quoted for a POSIX shell, with the flag before
/// a bare `--` (after it, it would be an operand). `None` when an argument
/// cannot be printed safely.
fn replay_with_sudo_scan(argv: &[String]) -> Option<String> {
    if argv.iter().any(|w| w.chars().any(char::is_control)) {
        return None;
    }
    let mut words: Vec<String> = argv.iter().map(|w| shell_word(w)).collect();
    let at = argv.iter().position(|w| w == "--").unwrap_or(words.len());
    words.insert(at, "--sudo-scan".to_string());
    Some(format!("ckpt {}", words.join(" ")))
}

/// `word` as a POSIX shell reads it: bare when it needs no quoting. A
/// leading `=` is quoted too (zsh expands `=cmd` to a path).
pub(crate) fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && !word.starts_with('=')
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@%+,".contains(&b));
    if plain {
        word.to_string()
    } else {
        checkpoint_format::posix_quote(word)
    }
}

pub(crate) fn strings_json(items: &[String]) -> JsonValue {
    JsonValue::Array(items.iter().map(|s| JsonValue::from(s.as_str())).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn suggested_command_words_are_quoted_only_when_needed() {
        assert_eq!(shell_word("--rev=main"), "--rev=main");
        assert_eq!(shell_word("agent-5"), "agent-5");
        assert_eq!(shell_word("my tree"), "'my tree'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
        assert_eq!(shell_word(""), "''");
        assert_eq!(shell_word("=ls"), "'=ls'");
        assert_eq!(shell_word("a=b"), "a=b");
    }

    #[test]
    fn the_flag_goes_before_a_bare_double_dash_and_control_characters_are_not_replayed() {
        assert_eq!(
            replay_with_sudo_scan(&words(&["ws", "new", "a", "--recycle"])).as_deref(),
            Some("ckpt ws new a --recycle --sudo-scan")
        );
        assert_eq!(
            replay_with_sudo_scan(&words(&["ws", "new", "--recycle", "--", "-a"])).as_deref(),
            Some("ckpt ws new --recycle --sudo-scan -- -a")
        );
        for bad in ["a\nb", "a\u{1b}[2Jb", "tab\there"] {
            assert_eq!(
                replay_with_sudo_scan(&words(&["ws", "new", bad])),
                None,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn what_is_next_follows_from_whether_sudo_scan_was_on() {
        assert_eq!(Need::of(false, false), Need::Nothing);
        assert_eq!(Need::of(true, false), Need::SudoScan);
        assert_eq!(Need::of(true, true), Need::Setup);
        let argv = words(&["ws", "new", "a", "--recycle"]);
        assert!(next_steps(&argv, Need::Nothing, None).is_empty());
        assert_eq!(next_steps(&argv, Need::Setup, None), [SETUP]);
        let next = next_steps(&argv, Need::SudoScan, Some("ckpt x --sudo-scan"));
        assert_eq!(next.last().map(String::as_str), Some("ckpt x --sudo-scan"));
        let next = next_steps(&argv, Need::SudoScan, None);
        assert_eq!(
            next.last().map(String::as_str),
            Some("ckpt ws new a --recycle --sudo-scan")
        );
        // A command line that cannot be printed leaves at most the setup step.
        let next = next_steps(&words(&["ws", "new", "a\n"]), Need::SudoScan, None);
        assert!(next.iter().all(|c| c == SETUP), "{next:?}");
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
