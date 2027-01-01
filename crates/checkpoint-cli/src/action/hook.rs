//! Opt-in Claude Code command hook. Never emit a permission decision, store
//! tool input, or infer which pending capture a missing post event belongs to.
use super::*;
use checkpoint_format::{hash_canonical, parse_plain_json};
use std::io::Read;

const LIMIT: u64 = 16 * 1024 * 1024;

pub(super) fn run(p: &ParsedArgs) -> Result<(), CliError> {
    if p.positional.len() != 1
        || !p.rest.is_empty()
        || p.flags.len() != 1
        || !p.flag("root").is_some_and(|s| Path::new(s).is_absolute())
    {
        return Err(usage());
    }
    let root = root_path(p, false)?;
    let mut input = Vec::new();
    std::io::stdin()
        .lock()
        .take(LIMIT + 1)
        .read_to_end(&mut input)?;
    if input.len() as u64 > LIMIT {
        return Err(usage());
    }
    // Host metadata can contain fractional numbers. Only the validated
    // strings below participate in the canonical pairing digest.
    let input = std::str::from_utf8(&input).map_err(|_| usage())?;
    let event = parse_plain_json(input)?.into_object().ok_or_else(usage)?;
    let string = |k| {
        event
            .get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(usage)
    };
    let tool = string("tool_name")?;
    if !matches!(tool, "Edit" | "Write") {
        return Err(usage());
    }
    let pre = match string("hook_event_name")? {
        "PreToolUse" => true,
        "PostToolUse" | "PostToolUseFailure" => false,
        _ => return Err(usage()),
    };
    let path = event
        .get("tool_input")
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("file_path"))
        .and_then(Value::as_str)
        .ok_or_else(usage)?;
    let key = hash_canonical(&Value::Array(vec![
        "claude/v1".into(),
        string("session_id")?.into(),
        string("tool_use_id")?.into(),
        tool.into(),
        path.into(),
    ]))?;
    if !Path::new(path).is_absolute() {
        return Err(usage());
    }
    if pre {
        capture::check_target(&root, Path::new(path))?;
    }
    let vault = Vault::open(&root, pre)?;
    let mut log = History::read(&vault, &root)?;
    if pre {
        log.begin(
            &vault,
            &root,
            Some(tool),
            Some(key),
            Some(Path::new(path)),
            None,
        )?;
        Ok(())
    } else {
        log.end_hook(&vault, &root, &key)
    }
}
