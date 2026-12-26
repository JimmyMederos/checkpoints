//! Read-only, single-project measurements for desktop clients on all platforms.
//! There is no activity assessment, selection ID or cleanup permission here.
use crate::args::ParsedArgs;
use crate::emit::{bytes, emit};
use crate::store::{CliError, DEFAULT_STORE_DIR};
use checkpoint_capture::{Boundary, WalkEntryKind};
use checkpoint_format::{error::refusal, JsonObject, JsonValue as Value};
use checkpoint_fs::{ntfs::same_path, PlatformRootedDir};
use checkpoint_workspace::{observe, policy, protect, Policy, PolicySource};
use std::io::Write;
use std::path::Path;

pub(crate) fn requested(args: &ParsedArgs) -> bool {
    args.command == "cleanup" && args.positional.first().is_some_and(|s| s == "inventory")
}

fn invalid(message: &str) -> CliError {
    refusal("cli/usage", message, JsonObject::new()).into()
}

fn measure(
    project: &protect::Project,
    at: &protect::Listed,
) -> Result<(i64, i64, &'static str), String> {
    let tree = at.path.as_deref().ok_or("unrepresentable path")?;
    if at.prunable.is_some() || same_path(tree, &project.dir) || !tree.is_absolute() {
        return Err("unavailable linked checkout".into());
    }
    let root = PlatformRootedDir::open(tree).map_err(|e| e.message)?;
    let linked = protect::repository(tree).map_err(|e| e.message)?;
    if !matches!(linked,Some((ref common,true)) if same_path(common,&project.common))
        || !protect::top(tree).is_some_and(|dir| same_path(&dir, tree))
    {
        return Err("Git identity changed".into());
    }
    let store = project.dir.join(DEFAULT_STORE_DIR);
    let rules = policy::resolve_in(&root, tree, &store).map_err(|e| e.code)?;
    let basis = match rules.source {
        PolicySource::Auto => "auto",
        PolicySource::Tree | PolicySource::Project => "custom",
        PolicySource::None => "none",
    };
    let policy = Policy {
        ignore: rules.ignore,
        boundary: Boundary::new(tree).with_store_root(&store),
    };
    let walked = observe::observe(&root, tree, &policy).map_err(|e| e.message)?;
    root.assert_path_binding(tree).map_err(|e| e.message)?;
    if !walked.cannot_tell.is_empty()
        || !walked.mounts.is_empty()
        || !walked.nested_worktrees.is_empty()
    {
        return Err(
            "incomplete measurement. Check unreadable paths, mounts or nested worktrees".into(),
        );
    }
    let excluded: u128 = walked
        .ignored_roots
        .iter()
        .map(|r| u128::from(r.bytes))
        .sum();
    let mut total = excluded;
    for entry in walked.entries {
        if let WalkEntryKind::File { size, .. } = entry.kind {
            total += u128::from(size);
        }
    }
    Ok((
        total.try_into().map_err(|_| "size overflow")?,
        excluded.try_into().map_err(|_| "size overflow")?,
        basis,
    ))
}

pub(crate) fn run(args: &ParsedArgs, out: &mut impl Write) -> Result<i32, CliError> {
    if args.positional.len() != 2
        || !args.rest.is_empty()
        || args.flags.iter().any(|(key, _)| key != "json")
    {
        return Err(invalid("use ckpt cleanup inventory <project> [--json]"));
    }
    let (common, _) = protect::repository(Path::new(&args.positional[1]))?
        .ok_or_else(|| invalid("inventory needs a Git repository"))?;
    let dir = common
        .parent()
        .filter(|d| {
            same_path(&d.join(".git"), &common) && protect::top(d).is_some_and(|p| same_path(&p, d))
        })
        .ok_or_else(|| invalid("inventory needs a main checkout"))?
        .to_owned();
    let project = protect::Project { dir, common };
    let mut rows = Vec::new();
    let mut lines =
        vec!["Linked worktrees · logical file sizes only. No cleanup decisions.".to_string()];
    let mut incomplete = false;
    for at in protect::worktrees(&project)? {
        let mut row = JsonObject::from([
            ("path", Value::from(at.shown.as_str())),
            (
                "branch",
                at.branch.as_deref().map_or(Value::Null, Value::from),
            ),
            ("head", at.head.as_deref().map_or(Value::Null, Value::from)),
            ("locked", at.locked.is_some().into()),
            ("selection", Value::Null),
        ]);
        match measure(&project, &at) {
            Ok((total, excluded, source)) => {
                row.set("logical_bytes", Value::Int(total));
                row.set("excluded_logical_bytes", Value::Int(excluded));
                row.set("policy", source.into());
                lines.push(format!("{}  {:?}", bytes(total as f64), at.shown));
            }
            Err(why) => {
                incomplete = true;
                row.set("logical_bytes", Value::Null);
                row.set("measurement_error", why.as_str().into());
                lines.push(format!("?  {:?}  {why:?}", at.shown));
            }
        }
        rows.push(Value::Object(row));
    }
    let doc = JsonObject::from([
        ("schema", Value::Int(1)),
        ("action", "inventory".into()),
        ("incomplete", incomplete.into()),
        ("project", project.dir.to_string_lossy().as_ref().into()),
        ("worktrees", Value::Array(rows)),
    ]);
    emit(args, &Value::Object(doc), &lines, out)?;
    Ok(if incomplete { 3 } else { 0 })
}
