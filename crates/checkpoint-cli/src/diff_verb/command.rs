use std::io::Write;
use std::path::PathBuf;

use checkpoint_diff::{diff_command, Detail, DiffCommandForm, DiffCommandRequest};
use checkpoint_format::error::refusal;
use checkpoint_format::{stringify_json, ApiNumber, JsonObject, JsonValue};
use checkpoint_fs::lexical_resolve;

use crate::args::{js_number, ParsedArgs};
use crate::emit::emit_with_notice_text;
use crate::open;
use crate::store::CliError;

use super::render::{escape_text, render_diff};

pub(crate) fn cmd_diff(parsed: &ParsedArgs, stdout: &mut impl Write) -> Result<i32, CliError> {
    // Ordering: the store/key open precedes diff-specific flag checks.
    let (opened, _) = open(parsed)?;
    let budget = number_flag(parsed, "budget", 256.0 * 1024.0, false)?;
    let context = number_flag(parsed, "context", 3.0, true)?;
    // `path.resolve(flags.root ?? cwd)` is evaluated for every form.
    let root = resolve_root(parsed)?;
    let detail = Detail::parse(parsed.flag("detail").unwrap_or("hunks"))?;
    let to = parsed.positional.get(1).cloned();
    let form = if parsed.flag_bool("since-fork") {
        DiffCommandForm::SinceFork { to }
    } else if let Some(to) = to {
        DiffCommandForm::Checkpoint { to }
    } else {
        DiffCommandForm::Tree { root }
    };
    let request = DiffCommandRequest {
        from: parsed.positional.first().cloned(),
        form,
        paths: parsed.rest.clone(),
        detail,
        budget_bytes: ApiNumber::finite(budget).expect("non-finite refused"),
        context: ApiNumber::finite(context).expect("non-finite refused"),
    };
    let result = diff_command(&opened.store, &request)?;
    let lines = if parsed.flag_bool("json") {
        Vec::new()
    } else {
        render_diff(&result)
    };
    emit_with_notice_text(parsed, &result, &lines, stdout, escape_text)?;
    Ok(0)
}

fn number_flag(
    parsed: &ParsedArgs,
    name: &str,
    default: f64,
    require_integer: bool,
) -> Result<f64, CliError> {
    let Some(raw) = parsed.flag(name) else {
        return Ok(default);
    };
    let number = js_number(raw);
    if !number.is_finite() || (require_integer && number.fract() != 0.0) {
        let rendered = stringify_json(&JsonValue::from(raw))
            .expect("ordinary CLI strings are persistable JSON values");
        let message = if require_integer {
            format!("--{name} takes a whole number of lines; got {rendered}")
        } else {
            format!("--{name} takes a number of bytes; got {rendered}")
        };
        return Err(refusal(
            "cli/usage",
            message,
            JsonObject::from([(name, JsonValue::from(raw))]),
        )
        .into());
    }
    Ok(number)
}

fn resolve_root(parsed: &ParsedArgs) -> Result<PathBuf, CliError> {
    let cwd = std::env::current_dir()?;
    let joined = match parsed.flag("root") {
        Some(path) if PathBuf::from(path).is_absolute() => PathBuf::from(path),
        Some(path) => cwd.join(path),
        None => crate::store::default_tree_root(parsed)?,
    };
    Ok(lexical_resolve(&joined))
}
