//! `parseArgs` from `bin/checkpoint.mjs`, ported exactly: the value-pinned
//! allow-list, the `--` operand separator, and the `cli/flag-missing-value`
//! refusal for a value-taking flag with no value.

use checkpoint_format::error::{refusal, CheckpointError};
use checkpoint_format::{JsonObject, JsonValue};

/// A flag's value: bare flags are the boolean `true`, exactly as the JS Map.
#[derive(Debug, Clone, PartialEq)]
pub enum FlagValue {
    Bare,
    Value(String),
}

#[derive(Debug, Clone, Default)]
pub struct ParsedArgs {
    pub command: String,
    pub positional: Vec<String>,
    /// Insertion-ordered, like the JS `Map`.
    pub flags: Vec<(String, FlagValue)>,
    /// Everything after a bare `--` — operand text, never a flag.
    pub rest: Vec<String>,
}

impl ParsedArgs {
    /// `flags.get(name)`: the value, `Some("")`-never (the parser refuses an
    /// empty value), or None when the flag was not passed. A bare flag reads
    /// as present-but-valueless; use [`flag_bool`] for those.
    pub fn flag(&self, name: &str) -> Option<&str> {
        self.flags.iter().rev().find_map(|(n, v)| {
            if n == name {
                match v {
                    FlagValue::Value(s) => Some(s.as_str()),
                    FlagValue::Bare => None,
                }
            } else {
                None
            }
        })
    }

    /// `Boolean(flags.get(name))` for the boolean flags.
    pub fn flag_bool(&self, name: &str) -> bool {
        self.flags.iter().any(|(n, _)| n == name)
    }
}

/// The value-pinned allow-list (`takesValue`). A flag missing from it becomes
/// the boolean `true` and its "value" falls through to the positionals.
const TAKES_VALUE: [&str; 15] = [
    "store", "project", "head", "against", "limit", "scopes", "key-file", "lanes", "root", "at",
    "state", "detail", "budget", "context", "into",
];

/// `parseArgs(argv)`. EVERYTHING AFTER A BARE `--` IS OPERAND TEXT, never a
/// flag and never a ref.
pub fn parse_args(argv: &[String]) -> Result<ParsedArgs, CheckpointError> {
    let mut flags: Vec<(String, FlagValue)> = Vec::new();
    let mut positional: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    let mut operands_only = false;

    let mut index = 0;
    while index < argv.len() {
        let token = &argv[index];
        if operands_only {
            // MUTANT:separator-does-not-end-the-flags
            rest.push(token.clone());
            index += 1;
            continue;
        }
        if token == "--" {
            operands_only = true;
            index += 1;
            continue;
        }
        if !token.starts_with("--") {
            positional.push(token.clone());
            index += 1;
            continue;
        }
        let body = &token[2..];
        // JS `body.split("=")` destructured as `[name, inline]`: the inline
        // value ends at the SECOND `=` — `--store=a=b` yields value "a".
        let mut parts = body.split('=');
        let name = parts.next().unwrap_or("");
        let inline = parts.next().map(str::to_string);
        let takes_value = TAKES_VALUE.contains(&name);
        if takes_value {
            let value: Option<&str> = inline
                .as_deref()
                .or_else(|| argv.get(index + 1).map(String::as_str));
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
            flags.push((
                name.to_string(),
                FlagValue::Value(value.expect("checked above").to_string()),
            ));
        } else {
            flags.push((name.to_string(), FlagValue::Bare));
        }
        index += 1;
    }

    let command = positional
        .first()
        .cloned()
        .unwrap_or_else(|| "help".to_string());
    let positional = positional.into_iter().skip(1).collect();
    Ok(ParsedArgs {
        command,
        positional,
        flags,
        rest,
    })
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
    fn unknown_flags_become_boolean_true() {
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
    fn a_second_equals_is_dropped_exactly_as_js_split() {
        // JS `const [name, inline] = body.split("=")` — "--store=a=b" is
        // name "store", inline "a"; the "=b" tail is gone.
        let parsed = args(&["verify", "--store=a=b"]).unwrap();
        assert_eq!(parsed.flag("store"), Some("a"));
    }
}
