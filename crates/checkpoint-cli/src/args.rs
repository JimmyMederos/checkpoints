//! Argument parsing: the value-pinned
//! allow-list, the `--` operand separator, and the `cli/flag-missing-value`
//! refusal for a value-taking flag with no value.

use checkpoint_format::error::{refusal, CheckpointError};
use checkpoint_format::{JsonObject, JsonValue};

/// A flag's value: bare flags are the boolean `true`.
#[derive(Debug, Clone, PartialEq)]
pub enum FlagValue {
    Bare,
    Value(String),
}

#[derive(Debug, Clone, Default)]
pub struct ParsedArgs {
    pub command: String,
    pub positional: Vec<String>,
    /// Insertion-ordered, like the ECMAScript `Map`.
    pub flags: Vec<(String, FlagValue)>,
    /// Everything after a bare `--` — operand text, never a flag.
    pub rest: Vec<String>,
    /// The words as given (after the program name), for a message that
    /// shows the command line to run again.
    pub argv: Vec<String>,
}

impl ParsedArgs {
    /// The string value of a flag. Bare or absent flags return `None`.
    pub fn flag(&self, name: &str) -> Option<&str> {
        self.flags
            .iter()
            .find(|(flag, _)| flag == name)
            .and_then(|(_, value)| match value {
                FlagValue::Value(value) => Some(value.as_str()),
                FlagValue::Bare => None,
            })
    }

    /// Whether a boolean flag was passed.
    pub fn flag_bool(&self, name: &str) -> bool {
        self.flags
            .iter()
            .any(|(flag, value)| flag == name && *value == FlagValue::Bare)
    }
}

/// ECMAScript `Number(text)` coercion for CLI value flags.
pub(crate) fn js_number(raw: &str) -> f64 {
    let value = raw.trim_matches(ecmascript_whitespace);
    if value.is_empty() {
        return 0.0;
    }
    match value {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefix, base) in [
        ("0x", 16),
        ("0X", 16),
        ("0b", 2),
        ("0B", 2),
        ("0o", 8),
        ("0O", 8),
    ] {
        if let Some(digits) = value.strip_prefix(prefix) {
            return radix_number(digits, base);
        }
    }
    match value.parse::<f64>() {
        Ok(number) if number.is_finite() || number.is_nan() => number,
        Ok(number) if value.bytes().any(|byte| byte.is_ascii_digit()) => number,
        _ => f64::NAN,
    }
}

fn ecmascript_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}' | '\u{000b}' | '\u{000c}' | '\u{0020}' | '\u{00a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
                | '\u{000a}'
                | '\u{000d}'
                | '\u{2028}'
                | '\u{2029}'
    )
}

fn radix_number(digits: &str, base: u32) -> f64 {
    if digits.is_empty() {
        return f64::NAN;
    }
    let bits_per_digit = match base {
        2 => 1,
        8 => 3,
        16 => 4,
        _ => return f64::NAN,
    };
    let mut bits = Vec::with_capacity(digits.len().saturating_mul(bits_per_digit));
    for character in digits.chars() {
        let Some(value) = character.to_digit(base) else {
            return f64::NAN;
        };
        for shift in (0..bits_per_digit).rev() {
            bits.push(((value >> shift) & 1) != 0);
        }
    }
    let first = bits.iter().position(|bit| *bit).unwrap_or(bits.len());
    let bits = &bits[first..];
    if bits.is_empty() {
        return 0.0;
    }
    let mut exponent = bits.len() - 1;
    let kept = bits.len().min(53);
    let mut mantissa = bits[..kept]
        .iter()
        .fold(0_u64, |value, bit| (value << 1) | u64::from(*bit));
    mantissa <<= 53 - kept;
    if bits.len() > 53 {
        let halfway = bits[53];
        let sticky = bits[54..].iter().any(|bit| *bit);
        if halfway && (sticky || mantissa & 1 == 1) {
            mantissa += 1;
            if mantissa == (1_u64 << 53) {
                mantissa >>= 1;
                exponent += 1;
            }
        }
    }
    if exponent > 1023 {
        return f64::INFINITY;
    }
    let fraction = mantissa - (1_u64 << 52);
    f64::from_bits(((exponent as u64 + 1023) << 52) | fraction)
}

/// The value-pinned allow-list. A flag missing from it becomes
/// the boolean `true` and its "value" falls through to the positionals.
pub(crate) const TAKES_VALUE: [&str; 29] = [
    "only",
    "drive",
    "task",
    "agent",
    "target",
    "pick",
    "find",
    "store",
    "project",
    "against",
    "limit",
    "root",
    "at",
    "detail",
    "budget",
    "context",
    "into",
    "name",
    "lock-timeout",
    "message",
    "idle",
    "grace",
    "to",
    "threads",
    "rev",
    "branch",
    "path",
    "keep-removed",
    "recycle-from",
];

/// Those of them that are a folder or a file.
const PATHS: [&str; 6] = ["target", "store", "root", "to", "into", "path"];

/// No Windows path holds a `"`, but Windows PowerShell passes one: of `'C:\a
/// b\'` it makes `"C:\a b\"`, where the `\` takes the end of the quotes away,
/// and the rest of the line becomes part of the path (measured, 5.1). What was
/// meant is not known then, so nothing is done.
fn quote_in_a_path(name: &str, value: &str) -> CheckpointError {
    refusal(
        "cli/usage",
        format!(
            "--{name} has a double quote in it, which no Windows path can: {value}. Windows \
             PowerShell passes a path that has a space in it and ends in \\ like that, with what \
             follows it on the line; write it without the last \\"
        ),
        JsonObject::from([("flag", JsonValue::from(name))]),
    )
}

/// Every boolean flag some verb reads. `parse_args` still accepts any flag
/// (which its tests pin); [`reject_unknown_flags`] is the
/// separate check that a flag no verb reads is a typo, not a no-op. A verb
/// that grows a flag must add it here, or it exits 2.
pub(crate) const BOOLEAN_FLAGS: [&str; 50] = [
    "estimate",
    "exact-id",
    "allocate",
    "record",
    "no-allocate",
    "register",
    "json",
    "help",
    "yes",
    "dry-run",
    "force",
    "all",
    "quick",
    "keep",
    "no-tree",
    "load",
    "files",
    "allow-unchanged",
    "escalate",
    "since-fork",
    "confirm-unusual",
    "accept-different-root",
    "status",
    "keep-branch",
    "repack",
    "stale",
    "undo",
    "released-only",
    "sudo-scan",
    "move-back",
    "purge-only",
    "continue",
    "abort",
    "abandon",
    "no-sync",
    "sync",
    "detach",
    "recycle",
    "fresh",
    "no-fallback",
    "files-only",
    "all-foreign",
    "wait",
    "run",
    "auto",
    "verify",
    "handoff",
    "interactive",
    "output-only",
    "archive-output",
];

/// Every flag some command accepts, and whether it takes a value.
pub fn known_flags() -> Vec<(&'static str, bool)> {
    TAKES_VALUE
        .iter()
        .map(|flag| (*flag, true))
        .chain(BOOLEAN_FLAGS.iter().map(|flag| (*flag, false)))
        .collect()
}

/// Refuse a flag no verb reads (`cli/unknown-flag`, exit 2). Silently
/// ignoring `--dryrun` on a verb that then runs for real is the hazard.
pub(crate) fn reject_unknown_flags(parsed: &ParsedArgs) -> Result<(), CheckpointError> {
    for (name, _) in &parsed.flags {
        if TAKES_VALUE.contains(&name.as_str()) || BOOLEAN_FLAGS.contains(&name.as_str()) {
            continue;
        }
        // The command's own flags when it has a page, so the guess is one
        // it takes (`ws new --base` is `--rev`); every flag otherwise.
        let command = crate::flag_hint::command_name(parsed);
        let page = command
            .as_deref()
            .and_then(|command| Some((command, crate::help::flags_of(command)?)));
        let hint = match page {
            Some((command, taken)) => crate::flag_hint::hint(name, &taken, command),
            None => {
                let all = TAKES_VALUE.iter().chain(BOOLEAN_FLAGS.iter()).copied();
                match crate::flag_hint::closest(name, all) {
                    Some(known) => {
                        format!("did you mean --{known}? (`ckpt --help` lists the flags)")
                    }
                    None => "run `ckpt --help` to list the flags".to_string(),
                }
            }
        };
        return Err(refusal(
            "cli/unknown-flag",
            format!("unknown flag: --{name}"),
            JsonObject::from([
                ("flag", JsonValue::from(name.as_str())),
                ("hint", JsonValue::from(hint)),
            ]),
        ));
    }
    Ok(())
}

/// `parseArgs(argv)`. EVERYTHING AFTER A BARE `--` IS OPERAND TEXT, never a
/// flag and never a ref.
pub fn parse_args(argv: &[String]) -> Result<ParsedArgs, CheckpointError> {
    let (parsed, boolean_error) = parse_for_dispatch(argv)?;
    boolean_error.map_or(Ok(parsed), Err)
}

/// Keep the verb and flags available for the platform scope check even when
/// a boolean has invalid syntax. The error must be checked before dispatch.
pub(crate) fn parse_for_dispatch(
    argv: &[String],
) -> Result<(ParsedArgs, Option<CheckpointError>), CheckpointError> {
    let mut flags: Vec<(String, FlagValue)> = Vec::new();
    let mut positional: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    let mut operands_only = false;
    let mut boolean_error = None;

    let mut index = 0;
    while index < argv.len() {
        // Preserve a literal -i operand on every other command.
        let token = match argv[index].as_str() {
            "-m" if !operands_only => "--message",
            "-i" if !operands_only && positional.first().is_some_and(|s| s == "cleanup") => {
                "--interactive"
            }
            token => token,
        };
        if operands_only {
            // MUTANT:separator-does-not-end-the-flags
            rest.push(token.to_string());
            index += 1;
            continue;
        }
        if token == "--" {
            operands_only = true;
            index += 1;
            continue;
        }
        if !token.starts_with("--") {
            positional.push(token.to_string());
            index += 1;
            continue;
        }
        let body = &token[2..];
        let (name, inline) = body
            .split_once('=')
            .map_or((body, None), |(name, value)| (name, Some(value)));
        if TAKES_VALUE.contains(&name) {
            let value = inline.or_else(|| argv.get(index + 1).map(String::as_str));
            // A following token that is itself a flag was never this flag's
            // value — accepting it swallows the next flag as well. The inline
            // form (--flag=--literal) stays available for a value that really
            // starts with two dashes.
            let swallowed_a_flag = inline.is_none() && value.is_some_and(|v| v.starts_with("--"));
            if value.is_none() || value == Some("") || swallowed_a_flag {
                // MUTANT:flag-missing-value-tolerated
                return Err(refusal(
                    "cli/flag-missing-value",
                    format!(
                        "--{name} needs a value{}",
                        if swallowed_a_flag {
                            format!(" — got the flag \"{}\"", value.unwrap_or(""))
                        } else {
                            String::new()
                        }
                    ),
                    JsonObject::from([
                        ("flag", JsonValue::from(name)),
                        ("got", value.map(JsonValue::from).unwrap_or(JsonValue::Null)),
                        (
                            "hint",
                            JsonValue::from(format!("write --{name} <value> or --{name}=<value>")),
                        ),
                    ]),
                ));
            }
            if inline.is_none() {
                index += 1; // consume the value token
            }
            let value = value.expect("checked above");
            if cfg!(windows) && PATHS.contains(&name) && value.contains('"') {
                return Err(quote_in_a_path(name, value));
            }
            if matches!(name, "pick" | "only" | "drive")
                && flags.iter().any(|(flag, _)| flag == name)
            {
                return Err(refusal(
                    "cli/usage",
                    format!("supply --{name} only once"),
                    JsonObject::new(),
                ));
            }
            set_flag(&mut flags, name, FlagValue::Value(value.to_string()));
        } else {
            if inline.is_some() && BOOLEAN_FLAGS.contains(&name) {
                boolean_error.get_or_insert_with(|| {
                    refusal(
                        "cli/usage",
                        format!("--{name} does not take a value"),
                        JsonObject::from([("got", JsonValue::from(token))]),
                    )
                });
            }
            set_flag(
                &mut flags,
                name,
                inline.map_or(FlagValue::Bare, |value| FlagValue::Value(value.to_string())),
            );
        }
        index += 1;
    }

    let command = positional
        .first()
        .cloned()
        .unwrap_or_else(|| "help".to_string());
    let positional = positional.into_iter().skip(1).collect();
    Ok((
        ParsedArgs {
            command,
            positional,
            flags,
            rest,
            argv: argv.to_vec(),
        },
        boolean_error,
    ))
}

fn set_flag(flags: &mut Vec<(String, FlagValue)>, name: &str, value: FlagValue) {
    if let Some((_, current)) = flags.iter_mut().find(|(flag, _)| flag == name) {
        *current = value;
    } else {
        flags.push((name.to_string(), value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(argv: &[&str]) -> Result<ParsedArgs, CheckpointError> {
        parse_args(&argv.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn bare_double_dash_ends_the_flags() {
        let parsed = args(&["take", "c1", "--yes", "--", "src/", "lib/a.mjs"]).unwrap();
        assert_eq!(parsed.command, "take");
        assert_eq!(parsed.positional, vec!["c1".to_string()]);
        assert!(parsed.flag_bool("yes"));
        assert_eq!(
            parsed.rest,
            vec!["src/".to_string(), "lib/a.mjs".to_string()]
        );
    }

    #[test]
    fn boolean_flags_refuse_inline_values_even_if_repeated() {
        for flag in BOOLEAN_FLAGS {
            for value in ["", "false", "true", "0"] {
                let inline = format!("--{flag}={value}");
                let bare = format!("--{flag}");
                let err = args(&["gc", &inline, &bare]).unwrap_err();
                assert_eq!(err.code, "cli/usage");
                assert_eq!(err.detail.get("got"), Some(&JsonValue::from(inline)));
            }
        }
    }

    #[test]
    fn a_value_taking_flag_with_no_value_is_a_refusal() {
        let err = args(&["load", "main", "--yes", "--at"]).unwrap_err();
        assert_eq!(err.code, "cli/flag-missing-value");
        assert_eq!(err.message, "--at needs a value");
        assert_eq!(err.detail.get("got"), Some(&JsonValue::Null));
        assert_eq!(
            err.detail.get("hint"),
            Some(&JsonValue::from("write --at <value> or --at=<value>"))
        );
    }

    #[test]
    fn dash_i_is_specific_to_cleanup() {
        assert!(args(&["cleanup", "-i", "."])
            .unwrap()
            .flag_bool("interactive"));
        assert_eq!(args(&["cleanup", "--", "-i"]).unwrap().rest, ["-i"]);
        assert_eq!(args(&["show", "-i"]).unwrap().positional, ["-i"]);
        assert_eq!(
            args(&["save", "-m", "-i"]).unwrap().flag("message"),
            Some("-i")
        );
    }

    #[test]
    fn dash_m_is_the_short_spelling_of_message_and_only_before_the_separator() {
        let parsed = args(&["save", "-m", "fix the build"]).unwrap();
        assert_eq!(parsed.command, "save");
        assert_eq!(parsed.flag("message"), Some("fix the build"));
        assert!(parsed.positional.is_empty());
        let long = args(&["save", "--message=a b"]).unwrap();
        assert_eq!(long.flag("message"), Some("a b"));
        // After `--` it is operand text, never a flag.
        let after = args(&["take", "main", "--", "-m"]).unwrap();
        assert_eq!(after.rest, vec!["-m".to_string()]);
        assert_eq!(after.flag("message"), None);
        // No message to take is the usual refusal.
        let err = args(&["save", "-m"]).unwrap_err();
        assert_eq!(err.code, "cli/flag-missing-value");
        assert_eq!(err.message, "--message needs a value");
        let err = args(&["save", "-m", "--allow-unchanged"]).unwrap_err();
        assert_eq!(err.code, "cli/flag-missing-value");
    }

    #[test]
    fn a_flag_where_a_value_should_be_is_named_not_swallowed() {
        let err = args(&["size-report", "--limit", "--root", "x"]).unwrap_err();
        assert_eq!(err.code, "cli/flag-missing-value");
        assert_eq!(
            err.message,
            "--limit needs a value — got the flag \"--root\""
        );
        assert_eq!(err.detail.get("got"), Some(&JsonValue::from("--root")));
    }

    #[test]
    fn the_inline_form_keeps_a_dash_dash_value() {
        let parsed = args(&["log", "--limit=--weird"]).unwrap();
        assert_eq!(parsed.flag("limit"), Some("--weird"));
    }

    #[test]
    fn bare_boolean_flags_are_present() {
        let parsed = args(&["verify", "--quick", "--json"]).unwrap();
        assert!(parsed.flag_bool("quick"));
        assert!(parsed.flag_bool("json"));
        assert_eq!(parsed.flag("quick"), None);
    }

    #[test]
    fn no_command_is_help() {
        let parsed = args(&[]).unwrap();
        assert_eq!(parsed.command, "help");
    }

    #[test]
    fn empty_inline_value_refuses() {
        let err = args(&["log", "--limit="]).unwrap_err();
        assert_eq!(err.code, "cli/flag-missing-value");
    }

    #[test]
    fn an_inline_value_keeps_every_equals_after_the_first() {
        let parsed = args(&["save", "--message=a=b"]).unwrap();
        assert_eq!(parsed.flag("message"), Some("a=b"));
    }

    #[test]
    fn joined_root_and_store_keep_every_equals_in_the_path() {
        let parsed = args(&[
            "load",
            "main",
            "--root=--dest=x",
            "--store=./store=other/.checkpoints",
        ])
        .unwrap();
        assert_eq!(parsed.flag("root"), Some("--dest=x"));
        assert_eq!(parsed.flag("store"), Some("./store=other/.checkpoints"));
    }

    /// As PowerShell 5.1 passes `--store='C:\s t\' --root='C:\a b\' --yes`, and
    /// the last one alone.
    #[test]
    fn a_path_with_a_swallowed_quote_is_refused_on_windows() {
        for (flag, argv) in [
            ("root", &["load", "x", "--root=C:\\a b\" --dry-run"][..]),
            ("root", &["load", "x", "--root", "C:\\a b\""]),
            ("into", &["prove", "--into=C:\\a b\" --no-tree"]),
            (
                "store",
                &[
                    "load",
                    "x",
                    "--store=C:\\s t\" --root=C:\\a",
                    "b\"",
                    "--yes",
                ],
            ),
        ] {
            let parsed = args(argv);
            if !cfg!(windows) {
                assert!(parsed.unwrap().flag(flag).unwrap().contains('"'));
                continue;
            }
            let error = parsed.unwrap_err();
            assert_eq!(error.code, "cli/usage");
            assert_eq!(error.detail.get("flag"), Some(&JsonValue::from(flag)));
            assert!(error.message.ends_with("without the last \\"), "{error:?}");
        }
        // Other text may hold one.
        let said = args(&["save", "--message=say \"hi\""]).unwrap();
        assert_eq!(said.flag("message"), Some("say \"hi\""));
    }

    #[test]
    fn a_flag_no_verb_reads_is_refused_with_a_suggestion() {
        let parsed = args(&["load", "main", "--dryrun", "--yes"]).unwrap();
        let err = reject_unknown_flags(&parsed).unwrap_err();
        assert_eq!(err.code, "cli/unknown-flag");
        assert_eq!(err.message, "unknown flag: --dryrun");
        let hint = err.detail.get("hint").and_then(JsonValue::as_str).unwrap();
        assert!(hint.contains("--dry-run"), "{hint}");
        let err = reject_unknown_flags(&args(&["heads", "--zzz"]).unwrap()).unwrap_err();
        assert!(err.detail.get("hint").is_some());
        // The guess is one of the command's own flags, by name or synonym.
        let parsed = args(&["ws", "new", "a", "--base", "origin/main"]).unwrap();
        let err = reject_unknown_flags(&parsed).unwrap_err();
        let hint = err.detail.get("hint").and_then(JsonValue::as_str).unwrap();
        assert_eq!(
            hint,
            "did you mean --rev? (`ckpt ws new --help` lists its options)"
        );
    }

    #[test]
    fn flags_no_verb_reads_are_refused_not_silently_taken() {
        // `--head` and `--state` were accepted and then ignored by every
        // verb, so `ckpt load --head main` quietly did something else.
        for flag in ["head", "state"] {
            let parsed = args(&["load", "main", &format!("--{flag}"), "x", "--yes"]).unwrap();
            let err = reject_unknown_flags(&parsed).unwrap_err();
            assert_eq!(err.code, "cli/unknown-flag");
            assert_eq!(err.message, format!("unknown flag: --{flag}"));
        }
    }

    #[test]
    fn every_flag_the_help_text_names_is_known() {
        let parsed = args(&[
            "diff",
            "--since-fork",
            "--detail=files",
            "--budget=1",
            "--context=3",
            "--root=.",
            "--store=s",
            "--project=p",
            "--against=a",
            "--limit=1",
            "--at=1",
            "--into=i",
            "--name=n",
            "--message=m",
            "--json",
            "--yes",
            "--dry-run",
            "--force",
            "--all",
            "--quick",
            "--keep",
            "--no-tree",
            "--load",
            "--files",
            "--allow-unchanged",
            "--escalate",
            "--confirm-unusual",
            "--accept-different-root",
            "--status",
            "--keep-branch",
            "--stale",
            "--help",
        ])
        .unwrap();
        reject_unknown_flags(&parsed).unwrap();
    }
}
