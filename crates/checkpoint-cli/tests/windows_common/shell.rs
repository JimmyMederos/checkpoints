//! The commands ckpt prints, run as a person runs them: pasted into PowerShell.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use super::finish;
use super::ws_sandbox::{self, Out};

#[path = "../cli/advised.rs"]
mod printed;
#[allow(unused_imports)] // Not every file uses both.
pub use printed::{advised, starting};

/// PowerShell in `dir`, as the person who pastes an advised command has it. It
/// is ended after two minutes, as a command that asks a question would wait for
/// ever.
pub fn pasted(dir: &Path, command: &str) -> Out {
    let ckpt = format!("& '{}'", ws_sandbox::BIN.replace('\'', "''"));
    let command = match command.strip_prefix("ckpt ") {
        Some(rest) => format!("{ckpt} {rest}"),
        None => command.to_string(),
    };
    let child = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("{command}; exit $LASTEXITCODE"))
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = finish::finish(child, Duration::from_secs(120), &command);
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}
