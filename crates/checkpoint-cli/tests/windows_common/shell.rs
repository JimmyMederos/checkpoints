//! The commands ckpt prints, run as a person runs them: pasted into PowerShell.

use std::path::Path;
use std::process::Command;

use super::ws_sandbox::{self, Out};

/// PowerShell in `dir`, as the person who pastes an advised command has it.
pub fn pasted(dir: &Path, command: &str) -> Out {
    let ckpt = format!("& '{}'", ws_sandbox::BIN.replace('\'', "''"));
    let command = match command.strip_prefix("ckpt ") {
        Some(rest) => format!("{ckpt} {rest}"),
        None => command.to_string(),
    };
    let out = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("{command}; exit $LASTEXITCODE"))
        .current_dir(dir)
        .output()
        .unwrap();
    Out {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// The commands between backticks in `text` that name `flag`.
pub fn advised<'a>(text: &'a str, flag: &str) -> Vec<&'a str> {
    text.split('`')
        .filter(|part| part.starts_with("ckpt ") && part.contains(flag))
        .collect()
}
