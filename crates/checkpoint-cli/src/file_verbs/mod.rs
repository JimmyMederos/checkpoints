//! Private CLI adapters for file-bearing verbs.

mod load;
mod resolve;
mod take;

pub(crate) use load::cmd_load;
pub(crate) use resolve::{cmd_resolve, resolution_flag};
pub(crate) use take::cmd_take;

/// Qualify recovery commands from the restore engine with the CLI's store flag.
pub(crate) fn restore_store_in_recovery(text: &str, store: Option<&str>) -> String {
    let Some(store) = store else {
        return text.to_string();
    };
    let mut rewritten = String::new();
    let mut copied = 0;
    for (start, suffix) in text.match_indices("ckpt ") {
        let indented = text[..start]
            .rsplit_once('\n')
            .is_some_and(|(_, line)| !line.is_empty() && line.bytes().all(|byte| byte == b' '));
        if start != 0 && text.as_bytes()[start - 1] != b'`' && !indented {
            continue;
        }
        let after_ckpt = start + suffix.len();
        let rest = &text[after_ckpt..];
        let Some((verb, tail)) = ["load", "restore-files", "take"]
            .into_iter()
            .find_map(|verb| rest.strip_prefix(verb).map(|tail| (verb, tail)))
        else {
            continue;
        };
        let end = [" --continue", " --abort"]
            .iter()
            .find_map(|flag| {
                let after = tail.strip_prefix(flag)?;
                (after.starts_with([' ', '`', '\n']) || after.is_empty())
                    .then(|| after_ckpt + verb.len() + flag.len())
            })
            .or_else(|| {
                (verb == "restore-files" && indented && tail.starts_with(' '))
                    .then(|| after_ckpt + verb.len())
            });
        let Some(end) = end else { continue };
        if text[end..].starts_with(" --store=") {
            continue;
        }
        if store.contains(['\u{fffd}', '=']) {
            return format!("{text}\nPass the same --store path you used.");
        }
        rewritten.push_str(&text[copied..end]);
        rewritten.push_str(" --store=");
        rewritten.push_str(&checkpoint_format::shell_quote(store));
        copied = end;
    }
    rewritten.push_str(&text[copied..]);
    rewritten
}

pub(crate) fn restore_error_with_store(
    mut error: crate::store::CliError,
    parsed: &crate::args::ParsedArgs,
) -> crate::store::CliError {
    if let (Some(store), crate::store::CliError::Checkpoint(error)) =
        (parsed.flag("store"), &mut error)
    {
        if error.code.starts_with("restore/") {
            error.message = restore_store_in_recovery(&error.message, Some(store));
        }
        if !matches!(
            error.code,
            "ceremony/confirmation-required" | "cli/no-confirmation"
        ) {
            if let Some(hint) = error
                .detail
                .get("recover")
                .and_then(checkpoint_format::JsonValue::as_str)
            {
                let hint = restore_store_in_recovery(hint, Some(store));
                error
                    .detail
                    .set("recover", checkpoint_format::JsonValue::from(hint));
            }
        }
    }
    error
}
