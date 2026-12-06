//! Render restore commands from their arguments before interpolating them into advice.

use std::cell::RefCell;
use std::ffi::{OsStr, OsString};
use std::path::Path;

use checkpoint_format::shell_quote;

#[derive(Default)]
struct Invocation {
    store: Option<OsString>,
    accept_different_root: bool,
}

thread_local! {
    static INVOCATION: RefCell<Invocation> = const {
        RefCell::new(Invocation {
            store: None,
            accept_different_root: false,
        })
    };
}

/// Scope the original CLI arguments used by diagnostic commands throughout a
/// dispatch. Each suggestion supplies its applicable root and target separately.
pub fn with_invocation<T>(
    store: Option<&OsStr>,
    accept_different_root: bool,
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
        })
    }));
    run()
}

#[derive(Default)]
pub struct Destination<'a> {
    pub root: Option<&'a Path>,
    pub at: Option<&'a str>,
    pub accept_different_root: bool,
}

pub struct RestoreCommand {
    shell: String,
    guidance: String,
}

impl RestoreCommand {
    pub fn shell(&self) -> &str {
        &self.shell
    }

    pub fn guidance(&self) -> &str {
        &self.guidance
    }

    /// Delimit a command without treating a backtick inside a path as its end.
    /// A multiline command gets a fenced block so its quoted newline survives.
    pub fn code(&self) -> String {
        let longest = self
            .shell
            .split(|ch| ch != '`')
            .map(str::len)
            .max()
            .unwrap_or(0);
        if self.shell.contains('\n') {
            let fence = "`".repeat((longest + 1).max(3));
            format!("\n{fence}sh\n{}\n{fence}\n", self.shell)
        } else {
            let fence = "`".repeat(longest + 1);
            format!("{fence}{}{fence}", self.shell)
        }
    }

    /// A standalone command suggestion, including any manual path guidance.
    pub fn plain(&self) -> String {
        if self.guidance.is_empty() {
            self.shell.clone()
        } else {
            format!("{}\n{}", self.shell, self.guidance.trim_start())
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

    let mut guidance = String::new();
    let mut path_flag = |flag: &str, path: Option<&OsStr>| {
        if let Some(path) = path {
            if let Some(path) = path.to_str() {
                shell.push_str(&format!(" --{flag}={}", shell_quote(path)));
            } else {
                guidance.push_str(&format!(" Pass the same --{flag} path you used."));
            }
        }
    };
    let original_override = INVOCATION.with(|invocation| {
        let invocation = invocation.borrow();
        path_flag("store", invocation.store.as_deref());
        invocation.accept_different_root
    });
    path_flag("root", destination.root.map(Path::as_os_str));
    if let Some(at) = destination.at.filter(|value| !value.is_empty()) {
        shell.push_str(" --at ");
        shell.push_str(&shell_quote(at));
    }
    if destination.accept_different_root
        || (original_override && matches!(verb, "load" | "restore-files" | "take"))
    {
        shell.push_str(" --accept-different-root");
    }
    for flag in flags {
        shell.push(' ');
        shell.push_str(flag);
    }
    RestoreCommand { shell, guidance }
}

pub fn preview_hint(
    verb: &str,
    reference: Option<&str>,
    action: Option<&str>,
    destination: Destination<'_>,
) -> String {
    let command = render(verb, reference, action, &["--dry-run"], destination);
    format!(
        "run {} first — it prints the whole plan and touches nothing.{}",
        command.code(),
        command.guidance()
    )
}

/// Preview restoring a workspace rescue to a user-supplied empty directory.
pub fn preview_in_empty_dir(reference: &str) -> String {
    let command = render(
        "restore-files",
        Some(reference),
        None,
        &["--dry-run"],
        Destination {
            root: Some(Path::new("<empty dir>")),
            accept_different_root: true,
            ..Destination::default()
        },
    );
    format!("{}{}", command.code(), command.guidance())
}
