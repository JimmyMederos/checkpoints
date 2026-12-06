//! Render restore commands from their arguments before interpolating them into advice.

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::path::Path;

use checkpoint_format::shell_quote;

#[derive(Default)]
struct Invocation {
    store: Option<OsString>,
    accept_different_root: bool,
    root_from_cwd: bool,
}

thread_local! {
    static INVOCATION: RefCell<Invocation> = const {
        RefCell::new(Invocation {
            store: None,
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
    struct RestoreInvocation(Invocation);
    impl Drop for RestoreInvocation {
        fn drop(&mut self) {
            INVOCATION.with(|current| current.replace(std::mem::take(&mut self.0)));
        }
    }
    let _restore = RestoreInvocation(INVOCATION.with(|current| {
        current.replace(Invocation {
            store: store.map(OsStr::to_os_string),
            accept_different_root,
            root_from_cwd,
        })
    }));
    run()
}

#[derive(Clone, Copy)]
pub enum Root<'a> {
    Explicit(&'a Path),
    WorkingDirectory(&'a Path),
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
    Guidance(&'static str),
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
        let shell = self.copyable()?;
        let longest = shell.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(longest + 1);
        Some(format!("{fence}{shell}{fence}"))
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
            Suggestion::Guidance(message) => (*message).to_owned(),
        }
    }
}

/// The shared builder for load, restore-files, and their recovery commands.
/// `action` is a recovery flag. The record supplies the root for these forms.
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
    let root = destination.root.map(|root| match root {
        Root::Explicit(path) | Root::WorkingDirectory(path) => path.as_os_str(),
        Root::Template(name) => OsStr::new(name),
    });
    let fallback = || {
        RestoreCommand(Suggestion::Guidance(match (destination.root, invocation.store.is_some()) {
            (Some(Root::WorkingDirectory(_)), true) =>
                "Rerun the same command from the original working directory with the same --store path you used.",
            (Some(Root::WorkingDirectory(_)), false) =>
                "Rerun the same command from the original working directory.",
            (Some(Root::Explicit(_)), true) =>
                "Rerun the same command with the same --root and --store paths you used.",
            (Some(Root::Explicit(_)), false) =>
                "Rerun the same command with the same --root path you used.",
            (_, true) => "Rerun the same command with the same --store path you used.",
            (_, false) => "Rerun the same command with the original arguments.",
        }))
    };
    let mut shell = format!("ckpt {verb}");
    if let Some(reference) = reference {
        shell.push(' ');
        if !reference.is_empty()
            && !reference.starts_with('-')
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

    for (flag, path) in [("store", invocation.store.as_deref()), ("root", root)] {
        if let Some(path) = path {
            let Some(path) = path.to_str() else {
                return fallback();
            };
            shell.push_str(&format!(" --{flag}={}", shell_quote(path)));
        }
    }
    if let Some(at) = destination.at.filter(|value| !value.is_empty()) {
        shell.push_str(" --at ");
        shell.push_str(&shell_quote(at));
    }
    if destination.accept_different_root
        || (invocation.accept_different_root && matches!(verb, "load" | "restore-files" | "take"))
    {
        shell.push_str(" --accept-different-root");
    }
    for flag in flags {
        shell.push(' ');
        shell.push_str(flag);
    }
    // Terminal line discipline can rewrite control characters as a command is
    // pasted, even inside shell quotes. Only publish an entirely copyable line.
    if shell.chars().any(char::is_control) {
        fallback()
    } else {
        RestoreCommand(Suggestion::Copyable(shell))
    }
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
    command.describe(str::to_owned)
}
