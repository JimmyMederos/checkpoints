//! Render restore commands from their arguments before interpolating them into advice.

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use checkpoint_format::shell_quote;

#[derive(Clone, Default)]
struct Invocation {
    store: Option<OsString>,
    recovery_store: Option<PathBuf>,
    accept_different_root: bool,
    root_from_cwd: bool,
}

thread_local! {
    static INVOCATION: RefCell<Invocation> = const {
        RefCell::new(Invocation {
            store: None,
            recovery_store: None,
            accept_different_root: false,
            root_from_cwd: false,
        })
    };
}

/// Scope the original CLI arguments used by diagnostic commands throughout a
/// dispatch. Each suggestion supplies its applicable root and target separately.
pub fn with_invocation<T>(
    store: Option<&OsStr>,
    accept_different_root: bool,
    root_from_cwd: bool,
    run: impl FnOnce() -> T,
) -> T {
    with_context(
        Invocation {
            store: store.map(OsStr::to_os_string),
            accept_different_root,
            root_from_cwd,
            ..Invocation::default()
        },
        run,
    )
}

/// Bind the store already selected by the caller for recovery advice.
pub fn with_recovery_store<T>(store: &Path, run: impl FnOnce() -> T) -> T {
    let mut invocation = INVOCATION.with(|current| current.borrow().clone());
    invocation.recovery_store = Some(store.into());
    with_context(invocation, run)
}

pub(crate) fn with_control_store<T>(control_dir: &Path, run: impl FnOnce() -> T) -> T {
    match control_dir
        .parent()
        .filter(|_| control_dir.ends_with("restore"))
    {
        Some(store) => with_recovery_store(store, run),
        None => run(),
    }
}

fn with_context<T>(invocation: Invocation, run: impl FnOnce() -> T) -> T {
    struct RestoreInvocation(Invocation);
    impl Drop for RestoreInvocation {
        fn drop(&mut self) {
            INVOCATION.with(|current| current.replace(std::mem::take(&mut self.0)));
        }
    }
    let _restore = RestoreInvocation(INVOCATION.with(|current| current.replace(invocation)));
    run()
}

#[derive(Clone, Copy)]
pub enum Root<'a> {
    Explicit(&'a Path),
    WorkingDirectory(&'a Path),
    Recorded(&'a Path),
    Template(&'static str),
}

impl<'a> Root<'a> {
    /// Classify the resolved preview root using the original CLI arguments.
    pub fn for_preview(path: &'a Path) -> Self {
        if INVOCATION.with(|invocation| invocation.borrow().root_from_cwd) {
            Self::WorkingDirectory(path)
        } else {
            Self::Explicit(path)
        }
    }
}

#[derive(Default)]
pub struct Destination<'a> {
    pub root: Option<Root<'a>>,
    pub at: Option<&'a str>,
    pub accept_different_root: bool,
}

pub struct RestoreCommand(Suggestion);

enum Suggestion {
    Copyable(String),
    Guidance(String),
}

impl RestoreCommand {
    pub fn copyable(&self) -> Option<&str> {
        match &self.0 {
            Suggestion::Copyable(shell) => Some(shell),
            Suggestion::Guidance(_) => None,
        }
    }

    /// Delimit a command without treating a backtick inside a path as its end.
    pub fn code(&self) -> Option<String> {
        self.copyable().map(fenced)
    }

    /// Write a sentence around a copyable command, or return guidance alone.
    pub fn describe(&self, sentence: impl FnOnce(&str) -> String) -> String {
        self.code()
            .map_or_else(|| self.plain(), |code| sentence(&code))
    }

    /// A standalone command suggestion or a sentence of manual guidance.
    pub fn plain(&self) -> String {
        match &self.0 {
            Suggestion::Copyable(shell) => shell.clone(),
            Suggestion::Guidance(message) => message.clone(),
        }
    }
}

/// `shell` between more backticks than it has in a row itself.
pub fn fenced(shell: &str) -> String {
    let longest = shell.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    format!("{fence}{shell}{fence}")
}

/// The shared builder for load, restore-files, and their recovery commands.
/// With a recovery `action`, `reference` describes the recorded checkpoint in
/// prose. Recovery takes its checkpoint and root from the record, with no operands.
pub fn render(
    verb: &str,
    reference: Option<&str>,
    action: Option<&str>,
    flags: &[&str],
    destination: Destination<'_>,
) -> RestoreCommand {
    INVOCATION.with(|invocation| {
        render_with_invocation(
            verb,
            reference,
            action,
            flags,
            destination,
            &invocation.borrow(),
        )
    })
}

fn render_with_invocation(
    verb: &str,
    reference: Option<&str>,
    action: Option<&str>,
    flags: &[&str],
    destination: Destination<'_>,
    invocation: &Invocation,
) -> RestoreCommand {
    let store_path = invocation
        .recovery_store
        .as_deref()
        .or_else(|| invocation.store.as_deref().map(Path::new));
    let store = store_path.and_then(absolute_argument);
    let root = destination.root.and_then(|root| match root {
        Root::Explicit(path) | Root::WorkingDirectory(path) => absolute_argument(path),
        Root::Recorded(path) => exact_recorded_path(path).then(|| path.to_path_buf()),
        Root::Template(name) => Some(PathBuf::from(name)),
    });
    let at = destination.at.filter(|value| !value.is_empty());
    let accept_different_root = destination.accept_different_root
        || (invocation.accept_different_root && matches!(verb, "load" | "restore-files" | "take"));
    let fallback = || {
        let mut guidance = if printable(verb) {
            format!("Run the {verb} verb")
        } else {
            "Run the intended restore verb".to_owned()
        };
        match reference.filter(|reference| !reference.is_empty()) {
            Some(reference) if printable(reference) => {
                let kind = if verb.starts_with("ws ") {
                    "workspace"
                } else {
                    "checkpoint"
                };
                guidance.push_str(&format!(" for {kind} “{reference}”"));
            }
            _ if action.is_some() => guidance.push_str(" for the recorded interruption"),
            Some(_) => guidance.push_str(" for the checkpoint you originally selected"),
            None if matches!(verb, "load" | "restore-files" | "take") => {
                guidance.push_str(" for the current checkpoint");
            }
            None => {}
        }
        let modes: Vec<_> = action
            .into_iter()
            .chain(flags.iter().copied())
            .chain(accept_different_root.then_some("--accept-different-root"))
            .filter(|mode| printable(mode))
            .collect();
        if !modes.is_empty() {
            guidance.push_str(" with ");
            guidance.push_str(&modes.join(", "));
        }
        if let Some(at) = at {
            if printable(at) {
                guidance.push_str(&format!(", setting --at to “{at}”"));
            } else {
                guidance.push_str(", supplying the original --at selector");
            }
        }
        match (destination.root, root.as_deref().and_then(printable_path)) {
            (Some(Root::Template(name)), _) => {
                let directory = if name == "<empty dir>" { "the empty directory" } else { "the intended destination" };
                guidance.push_str(&format!(", supplying the absolute path of {directory} with --root"));
            }
            (Some(_), Some(path)) => guidance.push_str(&format!(", setting --root to the absolute path “{path}”")),
            (Some(Root::Recorded(_)), None) => guidance.push_str(", verifying the original destination independently and supplying its absolute path with --root"),
            (Some(Root::WorkingDirectory(_)), None) => guidance.push_str(", supplying the absolute path of the original working directory with --root"),
            (Some(Root::Explicit(_)), None) => guidance.push_str(", supplying the original destination's absolute path with --root"),
            (None, _) => {}
        }
        if let Some(path) = store.as_deref().and_then(printable_path) {
            guidance.push_str(&format!(", setting --store to the absolute path “{path}”"));
        } else if store_path.is_some() || matches!(destination.root, Some(Root::Recorded(_))) {
            guidance.push_str(", supplying the original store's absolute path with --store");
        }
        guidance.push_str(". Some arguments cannot be printed safely here.");
        RestoreCommand(Suggestion::Guidance(guidance))
    };
    if (store_path.is_some() && store.is_none())
        || (destination.root.is_some() && root.is_none())
        || (matches!(destination.root, Some(Root::Recorded(_))) && store.is_none())
    {
        return fallback();
    }
    let mut shell = format!("ckpt {verb}");
    if let Some(reference) = reference.filter(|_| action.is_none()) {
        shell.push(' ');
        if !reference.is_empty()
            && !reference.starts_with('-')
            // PowerShell takes `@name` for the variable `$name`, spread out.
            && !(cfg!(windows) && reference.starts_with('@'))
            && reference
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-/@".contains(&byte))
        {
            shell.push_str(reference);
        } else {
            shell.push_str(&shell_quote(reference));
        }
    }
    if let Some(action) = action {
        shell.push(' ');
        shell.push_str(action);
    }

    for (flag, path) in [("store", store.as_deref()), ("root", root.as_deref())] {
        if let Some(path) = path {
            let Some(path) = printable_path(path) else {
                return fallback();
            };
            shell.push_str(&format!(" --{flag}={}", shell_quote(path)));
        }
    }
    if let Some(at) = at {
        shell.push_str(" --at ");
        shell.push_str(&shell_quote(at));
    }
    if accept_different_root {
        shell.push_str(" --accept-different-root");
    }
    for flag in flags {
        shell.push(' ');
        shell.push_str(flag);
    }
    // Terminal line discipline can rewrite control characters as a command is
    // pasted, even inside shell quotes. Only publish an entirely copyable line.
    if !printable(&shell) {
        fallback()
    } else {
        RestoreCommand(Suggestion::Copyable(shell))
    }
}

fn absolute_argument(path: &Path) -> Option<PathBuf> {
    let absolute = std::path::absolute(path).ok()?;
    Some(checkpoint_fs::lexical_resolve(&absolute))
}

fn printable_path(path: &Path) -> Option<&str> {
    path.to_str().filter(|path| printable(path))
}

fn exact_recorded_path(path: &Path) -> bool {
    // Older intents wrote the root with to_string_lossy. The replacement
    // character in a recorded spelling cannot prove what was on disk.
    path.is_absolute() && printable_path(path).is_some_and(|path| !path.contains('\u{fffd}'))
}

/// A record's root can be described only when its spelling is unambiguous.
pub fn recorded_root_for_advice(root: &str) -> Option<&str> {
    if !exact_recorded_path(Path::new(root)) {
        return None;
    }
    #[cfg(windows)]
    let root = root
        .strip_prefix(r"\\?\")
        .filter(|path| Path::new(path).is_absolute())
        .unwrap_or(root);
    Some(root)
}

fn printable(value: &str) -> bool {
    !value.chars().any(char::is_control)
}

pub fn preview_hint(
    verb: &str,
    reference: Option<&str>,
    action: Option<&str>,
    destination: Destination<'_>,
) -> String {
    let command = render(verb, reference, action, &["--dry-run"], destination);
    command.describe(|code| {
        format!("run {code} first — it prints the whole plan and touches nothing.")
    })
}

/// Preview restoring a workspace rescue to a user-supplied empty directory.
pub fn preview_in_empty_dir(reference: &str) -> String {
    let command = render(
        "restore-files",
        Some(reference),
        None,
        &["--dry-run"],
        Destination {
            root: Some(Root::Template("<empty dir>")),
            accept_different_root: true,
            ..Destination::default()
        },
    );
    // What follows an `&` in a path would be a command of its own there.
    let shell = if cfg!(windows) {
        " in PowerShell (never in cmd.exe)"
    } else {
        ""
    };
    command.describe(|code| format!("replace the --root value with the absolute path of an empty directory, then run {code}{shell}"))
}

pub fn preview_in_store_empty_dir(store: &Path, reference: &str) -> String {
    with_recovery_store(store, || preview_in_empty_dir(reference))
}
