//! The commands ckpt prints, run as a person runs them: pasted into PowerShell.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use super::finish;
use super::ws_sandbox::{self, Out};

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

/// What stands between backticks in `text` and begins with `head`: up to as
/// many as stand before it. A path outside of a command can have one too.
pub fn starting<'a>(text: &'a str, head: &str) -> Vec<&'a str> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices(head) {
        let before = &text[..at];
        let fence = before.len() - before.trim_end_matches('`').len();
        let command = &text[at..];
        let mut end = 0;
        while let Some(next) = command[end..].find('`').filter(|_| fence > 0) {
            let next = end + next;
            let rest = &command[next..];
            let run = rest.len() - rest.trim_start_matches('`').len();
            if run == fence {
                found.push(&command[..next]);
                break;
            }
            end = next + run;
        }
    }
    found
}

/// The commands between backticks in `text` that name `flag`.
pub fn advised<'a>(text: &'a str, flag: &str) -> Vec<&'a str> {
    let all = starting(text, "ckpt ").into_iter();
    all.filter(|part| part.contains(flag)).collect()
}
