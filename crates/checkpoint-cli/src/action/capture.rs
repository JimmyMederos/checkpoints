use super::*;
use checkpoint_capture::{
    observe_tree, read_ignore, Boundary, CaptureRequest, IgnoreSet, WalkEntryKind,
};
use checkpoint_format::hash_canonical;
use checkpoint_fs::PlatformRootedDir;
use checkpoint_store::save::{
    captured_files_lane_with_notices, checkpoint_if_changed, CheckpointArgs,
};
use checkpoint_workspace::policy::detect;

// Applies even when .ckptignore is empty. These are literal, case-sensitive
// path rules, never a claim to recognize the contents of a file.
const PRIVATE: &[&str] = &[
    ".checkpoints",
    ".env",
    ".env.*",
    ".envrc",
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".claude/settings.local.json",
    ".codex/auth.json",
    "credentials.json",
    "id_rsa",
    "id_ed25519",
    "*.key",
    "*.pem",
    "*.p12",
    "*.pfx",
];

pub(super) fn check_root(root: &Path) -> Result<(), CliError> {
    if root.parent().is_none()
        || std::env::var_os("HOME").is_some_and(|s| Path::new(&s) == root)
        || root
            .iter()
            .any(|name| name == ".git" || name == ".checkpoints")
        || ["/dev", "/sys", "/proc"]
            .iter()
            .any(|p| root.starts_with(p))
        || (root.join("HEAD").try_exists()?
            && root.join("objects").try_exists()?
            && root.join("refs").try_exists()?)
    {
        return Err(fail(
            "action/root",
            "Choose a project directory outside Git metadata, account state and system directories.",
        ));
    }
    // Anchored rules would change meaning relative to a subdirectory.
    for parent in root.ancestors() {
        if parent != root
            && (parent.join(".git").try_exists()? || parent.join(".ckptignore").try_exists()?)
        {
            return Err(fail(
                "action/root",
                "Use the project root so the project's .ckptignore applies.",
            ));
        }
        if parent.join(".git").try_exists()? {
            break;
        }
    }
    Ok(())
}

fn policy(root: &Path) -> Result<(IgnoreSet, String, &'static str), CliError> {
    check_root(root)?;
    let mut ignore = read_ignore(&PlatformRootedDir::open(root)?)?;
    let mut source = "project";
    if ignore.source().is_none() && root.join(".git").is_file() {
        let unknown = || {
            fail(
            "action/policy",
            "Cannot establish the primary project's exclusions. Add .ckptignore to this checkout.",
        )
        };
        let (common, linked) =
            checkpoint_workspace::protect::repository(root)?.ok_or_else(unknown)?;
        if linked {
            let main = common
                .parent()
                .filter(|dir| {
                    common.ends_with(".git")
                        && checkpoint_workspace::protect::top(dir).as_deref() == Some(*dir)
                })
                .ok_or_else(unknown)?;
            ignore = read_ignore(&PlatformRootedDir::open(main)?)?;
            source = "primary";
        }
    }
    if ignore.source().is_none() {
        source = "detected";
        let rules = detect::detect(root)
            .into_iter()
            .filter(|d| d.kind != detect::Kind::DotnetBin)
            .map(|d| d.pattern())
            .collect();
        ignore = IgnoreSet::explicit(None, rules);
    }
    let extra = PRIVATE.iter().map(|s| String::from(*s)).collect::<Vec<_>>();
    let ignore = ignore.with_patterns(&extra);
    let digest = hash_canonical(&Value::Array(vec![source.into(), patterns(&ignore)]))?;
    Ok((ignore, digest, source))
}

fn patterns(ignore: &IgnoreSet) -> Value {
    Value::Array(ignore.patterns().iter().cloned().map(Value::from).collect())
}

fn compare(expected: Option<&str>, actual: &str) -> Result<(), CliError> {
    if expected.is_some_and(|e| e != actual) {
        return Err(fail(
            "action/policy",
            "The exclusions changed. Check action preview. Use recover for a separate copy of the saved files.",
        ));
    }
    Ok(())
}

pub(super) fn check_policy(root: &Path, expected: &str) -> Result<(), CliError> {
    let (ignore, digest, _) = policy(root)?;
    compare(Some(expected), &digest)?;
    check_boundary(root, &ignore)
}

pub(super) fn preview(root: &Path, p: &ParsedArgs, out: &mut impl Write) -> Result<i32, CliError> {
    let (ignore, digest, source) = policy(root)?;
    let seen = observe_tree(
        &PlatformRootedDir::open(root)?,
        &Boundary::new(root),
        &ignore,
        Default::default(),
        Default::default(),
    )?;
    let mut bytes = 0;
    let mut included = Vec::new();
    let mut excluded = Vec::new();
    let mut blocked = Vec::new();
    let mut lines = vec![format!(
        "Project {root:?} with {source} rules and action exclusions"
    )];
    for e in &seen.walk.entries {
        if let WalkEntryKind::File { size, .. } = e.kind {
            bytes += size;
        }
        included.push(Value::from(e.path.as_str()));
    }
    for (s, why) in seen
        .ignored
        .iter()
        .map(|r| (&r.path, "rule"))
        .chain(seen.protected.iter().map(|s| (s, "protected")))
    {
        lines.push(format!("  omit {s:?} ({why})"));
        excluded.push(Value::from(JsonObject::from([
            ("path", s.clone().into()),
            ("reason", why.into()),
        ])));
    }
    for (s, why) in seen
        .unreadable
        .iter()
        .map(|r| (r.path.as_str(), r.code.as_str()))
        .chain(
            seen.walk
                .skipped
                .iter()
                .map(|r| (r.path.as_str(), r.kind.as_str())),
        )
        .chain(nested(&seen).map(|s| (s, "nested repository")))
        .chain(seen.walk.mounts.iter().map(|s| (s.as_str(), "mount")))
        .chain(
            seen.walk
                .nested_worktrees
                .iter()
                .map(|s| (s.as_str(), "linked checkout")),
        )
        .chain(
            seen.walk
                .mount_table_unreadable
                .iter()
                .map(|_| (".", "mount table unavailable")),
        )
    {
        lines.push(format!("  blocked {s:?} ({why:?})"));
        blocked.push(Value::from(JsonObject::from([
            ("path", s.into()),
            ("reason", why.into()),
        ])));
    }
    let ok = blocked.is_empty();
    lines.push(format!(
        "{} files and links, {bytes} file bytes. Use --json for the full path list.",
        included.len()
    ));
    lines.push("Local saves are unencrypted. Check private paths, including Git-ignored files, before running.".into());
    let doc = JsonObject::from([
        ("root", text(root)?.into()),
        ("policy", digest.into()),
        ("source", source.into()),
        ("patterns", patterns(&ignore)),
        ("bytes", (bytes as i64).into()),
        ("included", Value::Array(included)),
        ("excluded", Value::Array(excluded)),
        ("blocked", Value::Array(blocked)),
    ]);
    emit(p, &doc.into(), &lines, out)?;
    Ok(if ok { 0 } else { 3 })
}

pub(super) fn save(
    vault: &Vault,
    root: &Path,
    expected: Option<&str>,
) -> Result<(String, String), CliError> {
    vault.check(root)?;
    let (ignore, policy, _) = policy(root)?;
    compare(expected, &policy)?;
    check_boundary(root, &ignore)?;
    let opened = crate::store::resolve_store(&store_args(vault, root, false)?)?;
    let publisher = checkpoint_store::Publisher::open(&opened.root)?;
    let _hold = checkpoint_verbs::interrupted::refuse_while_restore_open_unless_beside(
        &vault.store,
        "save/interrupted-restore-present",
        root,
        "main",
    )?;
    let request = CaptureRequest {
        store_root: Some(vault.store.clone()),
        ignore: Some(ignore),
        ..Default::default()
    };
    let (files, notices) = captured_files_lane_with_notices(&publisher, root, &request)?;
    if !notices.is_empty() {
        return Err(fail(
            "action/incomplete",
            "Capture skipped paths. Check action preview and explicitly exclude anything outside this action.",
        ));
    }
    vault.check(root)?;
    compare(Some(&policy), &self::policy(root)?.1)?;
    let ts = checkpoint_store::init::iso_ms_utc(crate::mutations::now_epoch_ms() as i64);
    let receipt = checkpoint_if_changed(
        &publisher,
        opened.config.project_id().unwrap_or(""),
        opened.config.root_id().unwrap_or(""),
        crate::mutations::now_epoch_ms,
        &CheckpointArgs {
            lanes: vec![("files".to_owned(), files)],
            producer_app: "ckpt",
            producer_version: env!("CARGO_PKG_VERSION"),
            ts: &ts,
            parent: None,
            head: Some("main"),
            promote: false,
            source_tree: Some(root),
            message: None,
        },
    )?;
    Ok((receipt.record.id().as_str().to_owned(), policy))
}

pub(super) fn check_target(root: &Path, path: &Path) -> Result<String, CliError> {
    let outside = || {
        fail(
            "action/not-covered",
            "The requested tool path is outside action coverage.",
        )
    };
    let rel = text(path.strip_prefix(root).map_err(|_| outside())?)?;
    let (ignore, _, _) = policy(root)?;
    if checkpoint_capture::walk::protected_boundary(&Boundary::new(root), rel).is_some()
        || checkpoint_capture::is_ignored(rel, &ignore)
        || rel == checkpoint_capture::IGNORE_FILE
        || PlatformRootedDir::open(root)?
            .metadata(rel)?
            .is_some_and(|e| e.kind != checkpoint_fs::EntryKind::File)
    {
        return Err(outside());
    }
    Ok(rel.to_owned())
}

// Git metadata is deliberately outside the files lane. An undo of a
// deleted nested repository cannot bring its index and refs back.
fn nested(seen: &checkpoint_capture::ObservedWalk) -> impl Iterator<Item = &str> {
    seen.protected
        .iter()
        .filter_map(|s| s.strip_suffix("/.git"))
}

fn check_boundary(root: &Path, ignore: &IgnoreSet) -> Result<(), CliError> {
    let seen = observe_tree(
        &PlatformRootedDir::open(root)?,
        &Boundary::new(root),
        ignore,
        Default::default(),
        Default::default(),
    )?;
    if nested(&seen).next().is_some() || !seen.walk.nested_worktrees.is_empty() {
        return Err(fail(
            "action/incomplete",
            "A nested repository would lose its Git metadata if removed. Work in that repository separately or explicitly exclude it in .ckptignore.",
        ));
    }
    if !seen.unreadable.is_empty()
        || !seen.walk.skipped.is_empty()
        || !seen.walk.mounts.is_empty()
        || seen.walk.mount_table_unreadable.is_some()
    {
        return Err(fail(
            "action/incomplete",
            "This tree has unreadable or unsupported entries. Check action preview.",
        ));
    }
    Ok(())
}
